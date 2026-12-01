#!/bin/sh
# build.sh <aarch64> -- FFmpeg 8.1 with the V4L2 Request API HEVC hwaccel (+ SAND/NV12_COL128), as Raspberry Pi OS ships it.
# Source: jc-kynesim/rpi-ffmpeg branch dev/8.1/hwdev_fmt_2 at the pinned commit below (FFmpeg 8.1 + the Raspberry Pi
# patch set: v4l2_request_hevc, SAND pixel formats, hwcontext_drm V4L2 formats). Upstream FFmpeg has no v4l2_request
# (Kwiboo's series, FFmpeg PR 20847, is still pending), and Alpine's ffmpeg8/ffmpeg 9.1 do not carry it.
# Soname set is FFmpeg 8.1's: libavcodec.so.62 libavutil.so.60 libswresample.so.6 (+ libavformat.so.62 libavfilter.so.11
# libavdevice.so.62 libswscale.so.9), so Firefox (dlopens libavcodec.so.<=62) finds it; plus /usr/bin/ffmpeg + ffprobe.
# build-in-alpine.sh builds natively inside an Alpine aarch64 container; stages out/aarch64/ (overlaid by
# scripts/mkfs-f2fs-populated.py). aarch64 only: x86_64 keeps Alpine's ffmpeg8-libavcodec (.62).
set -eu
WHAT="${1:?usage: $0 <aarch64>}"
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="$HERE/out"
COMMIT=548d15091c86e375327ffd4c0e676d0cafdeb067
SHA256=52a5c706203d34429b2ef77cb4f0854f63e308134125516faa3791eea8eb4b5d
case "$WHAT" in
  aarch64) ARCH=aarch64 ;;
  x86_64) echo "ports/ffmpeg62 is aarch64 only (x86_64 ships Alpine's ffmpeg8 .62 libs); nothing to do"; exit 0 ;;
  *) echo "usage: $0 <aarch64>"; exit 2 ;;
esac
mkdir -p "$OUT/src"
TAR="$OUT/src/rpi-ffmpeg-$COMMIT.tar.gz"
if [ ! -f "$TAR" ] || [ "$(sha256sum "$TAR" | cut -d' ' -f1)" != "$SHA256" ]; then
  rm -f "$TAR.part"
  curl -fL --retry 3 -o "$TAR.part" "https://codeload.github.com/jc-kynesim/rpi-ffmpeg/tar.gz/$COMMIT"
  [ "$(sha256sum "$TAR.part" | cut -d' ' -f1)" = "$SHA256" ] || { echo "sha256 mismatch for rpi-ffmpeg $COMMIT"; rm -f "$TAR.part"; exit 1; }
  mv "$TAR.part" "$TAR"
fi
. "$ROOT/scripts/container-lib.sh"
leandros_pick_alpine || { echo "no Alpine backend: $ALPINE_WHY"; exit 1; }
SNAP=$(mktemp -d "${TMPDIR:-/tmp}/ffmpeg62-port-src.XXXXXX")
cp "$HERE/build-in-alpine.sh" "$SNAP/"
LOG="$OUT/$ARCH.alpine.log"
_rc=0
leandros_alpine_stage "$LOG" --arch "${LEANDROS_FF_PLATFORM:-$ARCH}" -v "$SNAP:/src:ro" -v "$OUT:/out" -v "$OUT/src:/tarball:ro" \
    -- sh /src/build-in-alpine.sh "$ARCH" "rpi-ffmpeg-$COMMIT.tar.gz" || _rc=1
rm -rf "$SNAP"
grep -E '^(package|configure|NEEDED|hwaccels|staged)' "$LOG" || true
[ "$_rc" = 0 ] || { echo "=== rc=1 arch=$ARCH ==="; exit 1; }
T="$OUT/$ARCH"; rm -rf "$T.new"; cp -a "$OUT/$ARCH.alpine" "$T.new"
chmod -R a+rX "$T.new/usr"
rm -rf "$T"; mv "$T.new" "$T"; touch "$T/.stamp"
echo "staged $T ($(du -sh "$T" | cut -f1))"
echo "=== rc=0 arch=$ARCH ==="
