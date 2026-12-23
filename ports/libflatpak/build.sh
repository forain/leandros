#!/bin/sh
# build.sh <x86_64|aarch64|all> -- libflatpak (Alpine 3.24 flatpak) + closure for
# cosmic-store's `flatpak` feature. build-in-alpine.sh (Alpine 3.24 container)
# stages out/<arch>.alpine/ (the image tree, overlaid by scripts/mkfs-f2fs-populated.py).
set -eu
WHAT="${1:?usage: $0 <x86_64|aarch64|all>}"
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="$HERE/out"
case "$WHAT" in
  all) ARCHS="aarch64 x86_64" ;;
  aarch64|x86_64) ARCHS="$WHAT" ;;
  *) echo "usage: $0 <x86_64|aarch64|all>"; exit 2 ;;
esac
mkdir -p "$OUT"
ART="${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}"
stage_alpine() {
  ARCH=$1
  . "$ROOT/scripts/container-lib.sh"
  leandros_pick_alpine || { echo "no Alpine backend: $ALPINE_WHY"; return 1; }
  PLAT="${LEANDROS_PW_PLATFORM:-$ARCH}"
  SNAP=$(mktemp -d "${TMPDIR:-/tmp}/libflatpak-port-src.XXXXXX")
  cp "$HERE/build-in-alpine.sh" "$SNAP/"
  # the locked packages: the container installs these files, without network (ports/alpine/portworld)
  # what a killed build left; a younger folder may belong to a build that runs beside this one
  find "$OUT" -maxdepth 1 -name ".pkgs-$ARCH.*" -mmin +1440 -exec rm -rf {} + 2>/dev/null || true
  PKGS=$(mktemp -d "$OUT/.pkgs-$ARCH.XXXXXX")
  leandros_port_pkgs "$ROOT" libflatpak "$ARCH" "$PLAT" "$PKGS" || { rm -rf "$SNAP" "$PKGS"; return 1; }
  MNT="-v $PKGS:/pkgs:ro"
  LIBC_DIR="$ART/musl-dynamic/sysroot/$ARCH/usr/lib"
  [ -f "$LIBC_DIR/libc.so" ] && MNT="$MNT -v $LIBC_DIR:/leandros-libc:ro"
  # leandros_alpine_stage retries container-start losses (shared podman storage,
  # mirrors) and keeps every failed attempt's log as $OUT/$ARCH.alpine.log.tryN.
  _rc=0
  # shellcheck disable=SC2086
  LEANDROS_CT_ARGS="--network=none ${LEANDROS_CT_ARGS:-}" \
  leandros_alpine_stage "$OUT/$ARCH.alpine.log" --arch "$PLAT" $MNT -v "$SNAP:/src:ro" -v "$OUT:/out" \
      -- sh /src/build-in-alpine.sh "$ARCH" || _rc=1
  rm -rf "$SNAP" "$PKGS"
  return $_rc
}

rc=0
for ARCH in $ARCHS; do
  LOG="$OUT/$ARCH.log"
  set +e      # not `( ) || true`: the shell ignores `set -e` in there
  (
    set -e
    stage_alpine "$ARCH" || { echo "Alpine staging failed (see $OUT/$ARCH.alpine.log)"; exit 1; }
    grep -E '^(package|unresolved strong)' "$OUT/$ARCH.alpine.log" || true
    T="$OUT/$ARCH"; rm -rf "$T.new" "$T.sysroot"; cp -a "$OUT/$ARCH.alpine" "$T.new"
    chmod -R a+rX "$T.new/usr"
    rm -rf "$T"; mv "$T.new" "$T"; touch "$T/.stamp"
    echo "staged $T ($(du -sh "$T" | cut -f1))"
  ) > "$LOG" 2>&1
  set -e
  tail -4 "$LOG"
  if tail -1 "$LOG" | grep -q '^staged '; then echo "=== rc=0 arch=$ARCH ===" | tee -a "$LOG"; else echo "=== rc=1 arch=$ARCH ===" | tee -a "$LOG"; rc=1; fi
done
exit $rc
