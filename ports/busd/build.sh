#!/usr/bin/env bash
. "$(cd "$(dirname "$0")/../.." && pwd)/scripts/lib/netretry.sh"
# Build and stage the LeandrOS D-Bus session package — static musl, both arches.
#
# busd 0.5.0 (crates.io) with every *.patch in this directory applied in name
# order. Each patch carries its own rationale in its header; see README.md.
#
# Toolchain: the nightly pinned in rust-toolchain.toml + rust-lld self-contained musl CRT on macOS.
# The `-C relocation-model=static` rustflag is MANDATORY (musl x86_64 otherwise
# defaults to static-PIE / ET_DYN at vaddr 0, which the LeandrOS loader maps onto
# the null page). Produces ET_EXEC, statically linked, first PT_LOAD @ 0x200000.
#
# ── This script owns the whole staged D-Bus payload, on purpose ───────────────
#
# `scripts/mkfs-f2fs-populated.py` builds the image by walking
# ~/code/leandros-artifacts/m5-session-ship/<arch>/ and packing whatever it
# finds. That tree is hand-synced and gitignored, so anything staged into it by
# hand drifts away from the repo silently — and it drifted in BOTH directions at
# once:
#
#   * `busd` and `session.conf` were staged before commit 84ec91a (D-Bus
#     activation) and never restaged, so the activation code was committed,
#     host-tested, and absent from every image. A boot test answering "does the
#     desktop come up" reported green while testing none of it.
#   * `dbus-run-session` drifted the OTHER way: the tree held the working
#     launcher and `ports/dbus/session-pkg/` held the superseded one that reads
#     `$!` synchronously after `&` (empty under brush -> "busd exited before
#     signaling readiness" -> exit 1, no session at all). Treating the repo as
#     the source of truth without checking would have shipped a desktop that
#     does not start.
#
# So all three files are now written here, every run, from tracked sources: two
# copied out of ports/dbus/session-pkg/ and one built. The staged tree is a
# build output for this subtree, not a place anyone edits. `scripts/build-all.sh`
# calls this before it makes an image, and mkfs re-verifies the two copied files
# byte-for-byte and refuses to build a stale image (see `_verify_dbus_staging`).
#
# Output:
#   ~/code/leandros-artifacts/m5-session-ship/<arch>/usr/libexec/busd
#   ~/code/leandros-artifacts/m5-session-ship/<arch>/usr/bin/dbus-run-session
#   ~/code/leandros-artifacts/m5-session-ship/<arch>/usr/share/dbus-1/session.conf
#   ~/code/leandros-artifacts/m5-session-ship/<arch>/usr/share/dbus-1/services/*.service
#
# Usage: build.sh [aarch64|x86_64|both]   (default: both)
set -euo pipefail
# macOS: pick an SDK whose libSystem the linker can read (see darwin-sdk.sh).
source "$(dirname "${BASH_SOURCE[0]}")/../../scripts/darwin-sdk.sh"

VERSION=0.5.0
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="$HERE/.work"
PKG="$HERE/../dbus/session-pkg"
# Images are staged in a tree of their own: scripts/m5-ship-dir.sh. Only a run by hand writes into the shared one.
SHIP="${LEANDROS_M5_SHIP:-$HOME/code/leandros-artifacts/m5-session-ship}"
SRC="$WORK/busd-$VERSION"

case "${1:-both}" in
  aarch64)  ARCHES=(aarch64) ;;
  x86_64)   ARCHES=(x86_64) ;;
  both|"")  ARCHES=(aarch64 x86_64) ;;
  *) echo "usage: $0 [aarch64|x86_64|both]" >&2; exit 2 ;;
esac

mkdir -p "$WORK"
if [ ! -f "$WORK/busd-$VERSION.crate" ]; then
  net_curl -sSL -o "$WORK/busd-$VERSION.crate" \
    "https://static.crates.io/crates/busd/busd-$VERSION.crate"
fi

# Re-extract and re-patch EVERY run. The previous version of this script only
# did this when $SRC was absent, which is precisely how the activation patch
# came to exist in the repo and not in the build: adding a new *.patch to this
# directory left the already-extracted tree untouched, the next run rebuilt the
# old sources, and the staged binary was byte-identical to the pre-patch one.
# Re-extraction costs a couple of seconds against a cached .crate; a silently
# unapplied patch cost a whole session.
# Idempotent and race-free: a concurrent busd build in the same checkout (or a
# seeded .work clone taken mid-patch) used to patch a half-patched tree and fail
# with rejected hunks. Serialise on a lock dir, always extract into a fresh
# private dir, patch there, and only then swap it into place.
LOCK="$WORK/.build.lock"
for _i in $(seq 1 600); do
  mkdir "$LOCK" 2>/dev/null && break
  # steal the lock when its owner is gone
  if [ -f "$LOCK/pid" ] && ! kill -0 "$(cat "$LOCK/pid")" 2>/dev/null; then rm -rf "$LOCK"; continue; fi
  sleep 1
done
[ -d "$LOCK" ] || { echo "busd: cannot take $LOCK" >&2; exit 1; }
echo $$ > "$LOCK/pid"
trap 'rm -rf "$LOCK" "$SRC.new"' EXIT
rm -rf "$SRC.new"
mkdir -p "$SRC.new"
tar -C "$SRC.new" -xzf "$WORK/busd-$VERSION.crate"
# Applied in name order, and the order is load-bearing:
# start-service-activation.patch extends the `send_msg` that
# service-unknown-reply.patch introduces, so "st" must sort after "se". It does,
# but a future patch name that lands between them would break silently — hence
# the explicit echo of what was applied.
for p in "$HERE"/*.patch; do
  echo "applying $(basename "$p")"
  patch -p1 --batch -d "$SRC.new/busd-$VERSION" < "$p" || { echo "busd: $(basename "$p") FAILED on a pristine tree" >&2; exit 1; }
done
NEW="$SRC.new/busd-$VERSION"
# ports/ lives inside the repo, and the repo root is a cargo workspace that
# does not list this tree as a member. Cargo refuses to build a package that
# "believes it's in a workspace when it's not" rather than ignoring the outer
# manifest, so the extracted crate is declared its own workspace root. (This
# is invisible on a host where the crate is unpacked outside the repo, which
# is why it only appeared when the build first ran on the Linux box.)
printf '\n[workspace]\n' >> "$NEW/Cargo.toml"

# The repo-root .cargo/config.toml sets link-self-contained=no for musl targets
# (clang/lld linker wrappers); config rustflags are concatenated, so without the explicit
# =yes here rust-lld cannot find -lunwind/-lc (box build failure 2026-11-11).
mkdir -p "$NEW/.cargo"
cat > "$NEW/.cargo/config.toml" <<'CFG'
[target.aarch64-unknown-linux-musl]
linker = "rust-lld"
rustflags = ["-C", "relocation-model=static", "-C", "link-self-contained=yes"]
[target.x86_64-unknown-linux-musl]
linker = "rust-lld"
rustflags = ["-C", "relocation-model=static", "-C", "link-self-contained=yes"]
CFG

# Swap the fresh tree in only when it differs from the one already there (file by file, content and mode). A
# re-extracted tree has new file times, and cargo rebuilds a path crate whose file times changed: about 60 s of
# busd compile on every run of an unchanged tree. A changed crate, patch or config differs here and is swapped in.
# (Files only in $SRC, such as the Cargo.lock cargo writes there, do not count as a difference.)
_busd_same() {
  [ -d "$SRC" ] || return 1
  [ -z "$(diff -rq "$NEW" "$SRC" 2>&1 | grep -v "^Only in $SRC")" ] || return 1
  [ "$(cd "$NEW" && find . -type f -perm -u+x | LC_ALL=C sort)" = "$(cd "$SRC" && find . -type f -perm -u+x | LC_ALL=C sort)" ]
}
if _busd_same; then
  echo "busd: sources unchanged"
else
  rm -rf "$SRC"
  mv "$NEW" "$SRC"
fi
rm -rf "$SRC.new"

# Cargo target dir shared by all worktrees (cargo locks it), not per checkout.
# One subdirectory per source content (version, patches, cargo config, this script): worktrees with different
# patches never share a cargo fingerprint, so one cannot get the binary built from another's sources.
BUSD_TARGET_BASE="${LEANDROS_PORTS_CACHE:-$( [ "$(uname -s)" = Darwin ] && echo "$HOME/Library/Caches" || echo "${XDG_CACHE_HOME:-$HOME/.cache}")/leandros-ports}/busd-target"
BUSD_KEY=$( { echo "$VERSION"; cat "$HERE"/*.patch "$HERE/build.sh"; } | sha256sum 2>/dev/null | cut -c1-12 || true )
[ -n "$BUSD_KEY" ] || BUSD_KEY=$( { echo "$VERSION"; cat "$HERE"/*.patch "$HERE/build.sh"; } | shasum -a 256 | cut -c1-12 )
BUSD_TARGET="$BUSD_TARGET_BASE/$BUSD_KEY"
mkdir -p "$BUSD_TARGET"
touch "$BUSD_TARGET"
# keep the newest few content dirs
ls -1dt "$BUSD_TARGET_BASE"/[0-9a-f]*/ 2>/dev/null | grep -E '/[0-9a-f]{12}/$' | tail -n +5 | while read -r _old; do
  [ "${_old%/}" = "$BUSD_TARGET" ] || rm -rf "$_old"
done

# The pinned nightly, not "+nightly": that is whatever the machine installed last, so two machines shipped
# binaries of two compilers (1.97 and 1.99) for the same commit.
PIN=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$(dirname "${BASH_SOURCE[0]}")/../../rust-toolchain.toml")
[ -n "$PIN" ] || { echo "no channel in rust-toolchain.toml" >&2; exit 1; }

for arch in "${ARCHES[@]}"; do
  target="${arch}-unknown-linux-musl"
  # --artifact-dir: cargo copies the binary while it holds the target dir's lock. $BUSD_TARGET/.../busd itself may
  # already be another worktree's build (other patches) by the time it is installed here.
  rm -rf "$WORK/out-$arch"
  ( cd "$SRC" && CARGO_TARGET_DIR="$BUSD_TARGET" cargo "+$PIN" build --release --target "$target" \
      -Z unstable-options --artifact-dir "$WORK/out-$arch" )
  install -d "$SHIP/$arch/usr/libexec" "$SHIP/$arch/usr/bin" \
             "$SHIP/$arch/usr/share/dbus-1" "$SHIP/$arch/usr/share/dbus-1/services"
  install -m 0755 "$WORK/out-$arch/busd" \
    "$SHIP/$arch/usr/libexec/busd"
  # Arch-independent, but staged per-arch because mkfs walks one arch root.
  install -m 0755 "$PKG/dbus-run-session" "$SHIP/$arch/usr/bin/dbus-run-session"
  install -m 0644 "$PKG/session.conf"     "$SHIP/$arch/usr/share/dbus-1/session.conf"
  # The servicedir session.conf points at. Staged rather than left empty
  # because busd scans it once at startup and never again: a .service file has
  # to be in the image before the session begins or it does not exist at all.
  rm -f "$SHIP/$arch/usr/share/dbus-1/services"/*.service
  install -m 0644 "$PKG/services"/*.service \
    "$SHIP/$arch/usr/share/dbus-1/services/"
  echo "staged $arch: busd + dbus-run-session + session.conf + $(ls -1 "$PKG/services" | wc -l) .service"
done
echo "done. Rebuild the f2fs images (scripts/mkfs-f2fs-populated.py) to pick up busd."
