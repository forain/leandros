#!/bin/sh
# build.sh <x86_64|aarch64|all> -- GStreamer (Alpine release of the image lock; + FFmpeg plugin, PipeWire plugin) for LeandrOS.
# build-in-alpine.sh (Alpine 3.24 container) stages out/<arch>.alpine/ (the image
# tree, which scripts/mkfs-f2fs-populated.py overlays).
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
  # Bounded probe (scripts/container-lib.sh): never hangs on a dead daemon.
  . "$ROOT/scripts/container-lib.sh"
  leandros_pick_alpine || { echo "no Alpine backend: $ALPINE_WHY"; return 1; }
  PLAT=$ARCH
  # LEANDROS_PW_PLATFORM=linux/amd64 builds aarch64 on an x86_64 box with no
  # binfmt emulation (build-in-alpine.sh then installs into a foreign root).
  PLAT="${LEANDROS_PW_PLATFORM:-$PLAT}"
  SNAP=$(mktemp -d "${TMPDIR:-/tmp}/gstreamer-port-src.XXXXXX")
  cp "$HERE/build-in-alpine.sh" "$ROOT/ports/mesa/ssp_guard.c" "$SNAP/"
  mkdir -p "$SNAP/data" && cp -R "$HERE"/data/gst-pipewire-* "$SNAP/data/"
  # the locked packages: the container installs these files, without network (ports/alpine/portworld)
  # what a killed build left; a younger folder may belong to a build that runs beside this one
  find "$OUT" -maxdepth 1 -name ".pkgs-$ARCH.*" -mmin +1440 -exec rm -rf {} + 2>/dev/null || true
  PKGS=$(mktemp -d "$OUT/.pkgs-$ARCH.XXXXXX")
  leandros_port_pkgs "$ROOT" gstreamer "$ARCH" "$PLAT" "$PKGS" || { rm -rf "$SNAP" "$PKGS"; return 1; }
  MNT="-v $PKGS:/pkgs:ro"
  LIBC_DIR="$ART/musl-dynamic/sysroot/$ARCH/usr/lib"
  [ -f "$LIBC_DIR/libc.so" ] && MNT="$MNT -v $LIBC_DIR:/leandros-libc:ro"
  # shellcheck disable=SC2086
  _rc=0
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
    grep -E '^(package|unresolved strong|plugin not)' "$OUT/$ARCH.alpine.log" || true
    T="$OUT/$ARCH"; rm -rf "$T.new" "$T.sysroot"; cp -a "$OUT/$ARCH.alpine" "$T.new"
    # the clip is arch-independent: keep one copy under data/ so a foreign-arch build has it.
    # The tracked copy wins (re-encoding is not byte-stable, so writing it back dirties the tree).
    if [ -f "$HERE/data/clip-mpeg4-vorbis.mkv" ]; then
      mkdir -p "$T.new/usr/share/sounds/leandros"; cp "$HERE/data/clip-mpeg4-vorbis.mkv" "$T.new/usr/share/sounds/leandros/"
    elif [ -f "$T.new/usr/share/sounds/leandros/clip-mpeg4-vorbis.mkv" ]; then
      mkdir -p "$HERE/data"; cp "$T.new/usr/share/sounds/leandros/clip-mpeg4-vorbis.mkv" "$HERE/data/"
    fi
    chmod -R a+rX "$T.new/usr"
    rm -rf "$T"; mv "$T.new" "$T"; touch "$T/.stamp"
    echo "staged $T ($(du -sh "$T" | cut -f1))"
  ) > "$LOG" 2>&1
  set -e
  tail -4 "$LOG"
  if tail -1 "$LOG" | grep -q '^staged '; then echo "=== rc=0 arch=$ARCH ===" | tee -a "$LOG"; else echo "=== rc=1 arch=$ARCH ===" | tee -a "$LOG"; rc=1; fi
done
exit $rc
