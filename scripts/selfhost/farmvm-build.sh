#!/bin/bash
# farmvm-build.sh - build the kernel inside a running farmvm guest (scripts/farmvm.sh start) and time it.
#
#   scripts/selfhost/farmvm-build.sh setup [PKG...]    Alpine chroot at /farm/sk on the data disk (also after a new, empty disk)
#   scripts/selfhost/farmvm-build.sh kernel JOBS TAG   clean kernel build in the chroot; log, kernel and summary.txt in $OUT/TAG
#   scripts/selfhost/farmvm-build.sh full JOBS TAG     the whole of LeandrOS (guest-build-all.sh); adds its packages to the chroot
#
# Before `kernel`: scripts/selfhost/stage.sh x86_64 (before `full`: with LEANDROS_SELFHOST_FULL=1). The guest fetches the staged files from this machine (serve.py on
# 127.0.0.1 only; SLIRP shows it to the guest as 10.0.2.2) and sends the results back the same way.
# Environment: OUT (default ./selfhost-out), SELFHOST_PORT (8765), LEANDROS_SELFHOST_DIR (as stage.sh), FARMVM_SH.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FARMVM="${FARMVM_SH:-$ROOT/scripts/farmvm.sh}"
STAGE="${LEANDROS_SELFHOST_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/leandros/selfhost}/x86_64"
PORT="${SELFHOST_PORT:-8765}"; SK=/farm/sk
die() { echo "farmvm-build: $*" >&2; exit 1; }
FULL_PKGS="bash python3 git clang lld llvm make cmake mtools dosfstools f2fs-tools zstd e2fsprogs coreutils findutils flock cpio"
G() { "$FARMVM" run "$1"; }
# Without the mount everything would land on the small root file system.
need_farm() { G 'grep -q " /farm " /proc/mounts' || die "no guest, or /farm is not mounted (scripts/farmvm.sh start)"; }
case "${1:-}" in
setup)
    shift; need_farm
    G "/usr/sbin/alpine-sysroot $SK busybox curl tar xz gcc musl-dev ca-certificates $* && mkdir -p $SK/proc $SK/dev $SK/build" \
        || die "the chroot could not be made" ;;
kernel|full)
    MODE=$1; JOBS="${2:-}"; TAG="${3:-}"
    [[ "$JOBS" =~ ^[0-9]+$ && "$TAG" =~ ^[A-Za-z0-9_-]+$ ]] || die "usage: $MODE JOBS TAG"
    [ -f "$STAGE/SHA256SUMS" ] || die "nothing staged in $STAGE (scripts/selfhost/stage.sh x86_64)"
    RES="${OUT:-$PWD/selfhost-out}/$TAG"
    [ ! -e "$RES" ] || die "$RES exists, take another tag"
    need_farm
    G "test -x $SK/usr/bin/gcc" || die "no chroot in the guest (setup)"
    SCRIPT=guest-build-kernel.sh; BLOG=build-x86_64.log
    if [ "$MODE" = full ]; then
        SCRIPT=guest-build-all.sh; BLOG=full-x86_64.log
        compgen -G "$STAGE/sibling-*.tar.gz" >/dev/null || die "no sibling checkouts staged (LEANDROS_SELFHOST_FULL=1 scripts/selfhost/stage.sh x86_64)"
        G "/usr/sbin/alpine-sysroot $SK $FULL_PKGS" || die "the packages of the full build"
    fi
    # Mounts are gone after a restart of the guest.
    G "grep -q ' $SK/proc ' /proc/mounts || mount -t proc proc $SK/proc; grep -q ' $SK/dev ' /proc/mounts || mount --bind /dev $SK/dev" \
        || die "/proc and /dev of the chroot"
    mkdir -p "$RES"
    python3 "$ROOT/scripts/selfhost/serve.py" "$STAGE" "$RES" --port "$PORT" --bind 127.0.0.1 2> "$RES/serve.log" &
    SRV=$!; trap 'kill $SRV 2>/dev/null' EXIT
    for _ in $(seq 50); do grep -q '^serving' "$RES/serve.log" && break; kill -0 $SRV 2>/dev/null || break; sleep 0.1; done
    kill -0 $SRV 2>/dev/null || die "serve.py did not start: $(tail -1 "$RES/serve.log")"
    U="http://10.0.2.2:$PORT"
    # The target directory goes first: only a clean build can be compared.
    G "rm -rf $SK/build/target; chroot $SK /usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root /bin/sh -c 'curl -fsS -o /build/g.sh $U/$SCRIPT && sh /build/g.sh $U $JOBS'"
    RC=$?
    { echo "tag=$TAG jobs=$JOBS rc=$RC source=$(cat "$STAGE/leandros-src.rev")"
      G 'echo "guest cpus=$(nproc) $(grep MemTotal /proc/meminfo)"'
      grep -h -E 'cargo rc=|stage 1 \(|build-all rc=' "$RES/build-x86_64.log" "$RES/full-x86_64.log" 2>/dev/null; } | tee "$RES/summary.txt"
    [ "$RC" = 0 ] && [ -f "$RES/kernel-x86_64-guest" ] && [ -f "$RES/$BLOG" ] || die "the build failed, see $RES" ;;
*) sed -n 2,11p "$0"; exit 2 ;;
esac
