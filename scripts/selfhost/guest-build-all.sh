#!/bin/sh
# guest-build-all.sh URL [JOBS] - build all of LeandrOS (scripts/build-all.sh, x86_64) inside LeandrOS.
#
# Runs INSIDE the Alpine chroot, like guest-build-kernel.sh, with the packages of `farmvm-build.sh full`. Stage 1 is the
# kernel build (guest-build-kernel.sh, offline, comparable with the host). Stage 2 is build-all.sh on the same source
# with the sibling checkouts beside it; it downloads crates and Alpine packages, so the guest needs the network.
# Stage with: LEANDROS_SELFHOST_FULL=1 scripts/selfhost/stage.sh x86_64. NOT YET RUN to its end.
set -eu
URL="${1:?usage: guest-build-all.sh URL [JOBS]}"
JOBS="${2:-8}"
W="${SELFHOST_WORK:-/build}"
export SELFHOST_WORK="$W" CARGO_HOME=/root/.cargo
now() { date +%s; }
T0=$(now)
mkdir -p "$W"
curl -fsS -o "$W/guest-build-kernel.sh" "$URL/guest-build-kernel.sh"
sh "$W/guest-build-kernel.sh" "$URL" "$JOBS"
T1=$(now)
LOG="$W/full-x86_64.log"
: > "$LOG"
say() { echo "[selfhost] $*" | tee -a "$LOG"; }
say "stage 1 (fetch, unpack, kernel): $((T1 - T0)) s"
for f in "$W"/dl/sibling-*.tar.gz; do
    [ -f "$f" ] || { say "no sibling checkouts staged (LEANDROS_SELFHOST_FULL=1): build-all would skip them"; exit 2; }
    n=${f##*/sibling-}; n=${n%.tar.gz}
    rm -rf "${W:?}/$n"
    tar -C "$W" -xzf "$f"
done

# What the pinned toolchain lacks without rustup: no "+toolchain" word, and libraries gcc does not find by itself.
RUST=/opt/rust
mkdir -p "$W/shim"
for t in cargo rustc; do
    printf '#!/bin/sh\ncase "${1:-}" in +*) shift ;; esac\nexec %s/bin/%s "$@"\n' "$RUST" "$t" > "$W/shim/$t"
    chmod +x "$W/shim/$t"
done
export PATH="$W/shim:$RUST/bin:$PATH"
GCCLIB=$(dirname "$(gcc -print-libgcc-file-name)")
UNW=$RUST/lib/rustlib/x86_64-unknown-linux-musl/lib/self-contained/libunwind.a
[ ! -f "$UNW" ] || cp "$UNW" "$GCCLIB/"
[ -f "$GCCLIB/libssp_nonshared.a" ] || ar rcs "$GCCLIB/libssp_nonshared.a"

export LEANDROS_ARTIFACTS="$W/artifacts" LEANDROS_TOOLCHAIN="$W/artifacts/llvm-musl" LEANDROS_BRUSH_UNCHECKED=1
export BUILD_JOBS=1 CARGO_BUILD_JOBS="$JOBS"
mkdir -p "$LEANDROS_ARTIFACTS"
say "build-all.sh --arch x86_64, CARGO_BUILD_JOBS=$JOBS, level '${LEANDROS_OPT_LEVEL:-default}'"
cd "$W/leandros"
RC=0
bash scripts/build-all.sh --arch x86_64 >> "$LOG" 2>&1 || RC=$?
T2=$(now)
say "build-all rc=$RC after $((T2 - T1)) s"
grep '^⏱ ' "$LOG" | tail -n 80 || true
curl -fsS -T "$LOG" "$URL/full-x86_64.log" || echo "[selfhost] upload of the log failed"
echo "SELFHOST-DONE rc=$RC"
exit "$RC"
