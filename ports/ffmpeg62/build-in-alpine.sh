#!/bin/sh
# build-in-alpine.sh <aarch64> <tarball> -- build rpi-ffmpeg (FFmpeg 8.1 + V4L2 Request HEVC hwaccel + SAND) natively in
# an Alpine container. Mounts: /src (this dir), /out, /tarball (the pinned source tarball dir).
# Output: /out/<arch>.alpine/usr/{bin,lib}.
ARCH="$1"; TARBALL="$2"
[ "$ARCH" = aarch64 ] || { echo "aarch64 only"; echo "=== rc=2 arch=$ARCH ==="; exit 2; }
(
  set -e
  [ -f /netretry/netretry.sh ] && { . /netretry/netretry.sh; net_shim; }
  [ "$(uname -m)" = "$ARCH" ] || { echo "container is $(uname -m), want $ARCH (binfmt)"; exit 3; }
  apk add --no-cache build-base nasm pkgconf binutils file coreutils linux-headers \
    libdrm-dev eudev-dev libva-dev dav1d-dev libvpx-dev opus-dev libvorbis-dev lame-dev x264-dev x265-dev \
    libwebp-dev libtheora-dev soxr-dev freetype-dev fontconfig-dev openssl-dev zlib-dev bzip2-dev >/dev/null
  echo "package: alpine $(cat /etc/alpine-release) gcc $(gcc -dumpversion)"
  B=/tmp/ffbuild; rm -rf "$B"; mkdir -p "$B"; cd "$B"
  tar xzf "/tarball/$TARBALL"; cd rpi-ffmpeg-*
  # libavcodec calls libavutil's ff_hwcontext_drm_v4l2_4cc_test; with shared libs the version script (libavutil.v: global av*;
  # local *) hides it and ffmpeg fails to link. Rename to avpriv_ (exported) in the three files that use it.
  FILES="libavutil/hwcontext_drm.c libavutil/hwcontext_drm_internal.h libavcodec/v4l2_request_hevc.c"
  [ "$(grep -c ff_hwcontext_drm_v4l2_4cc_test $FILES | awk -F: '{n+=$2} END {print n}')" -ge 3 ] || { echo "ff_hwcontext_drm_v4l2_4cc_test not found: pinned source changed"; exit 7; }
  sed -i 's/ff_hwcontext_drm_v4l2_4cc_test/avpriv_hwcontext_drm_v4l2_4cc_test/g' $FILES
  echo "package: ffmpeg $(cat RELEASE) $(sed -n 's/.*VERSION_MAJOR *//p' libavcodec/version_major.h | head -1)"
  ./configure --prefix=/usr --enable-shared --disable-static --disable-doc --disable-debug --disable-stripping \
    --enable-gpl --enable-version3 --enable-pic --enable-pthreads --enable-openssl \
    --enable-libdrm --enable-v4l2-request --enable-sand --enable-vaapi \
    --enable-libdav1d --enable-libvpx --enable-libopus --enable-libvorbis --enable-libmp3lame \
    --enable-libx264 --enable-libx265 --enable-libwebp --enable-libtheora --enable-libsoxr \
    --enable-libfreetype --enable-libfontconfig \
    --disable-ffplay --disable-vdpau --disable-xlib --disable-libxcb --disable-sdl2 --disable-alsa --disable-sndio \
    --disable-lzma --disable-vulkan --optflags=-O2 > /tmp/configure.log 2>&1 || { tail -30 /tmp/configure.log; exit 4; }
  grep -E '^(libavcodec|libavutil|libswresample) ' /tmp/configure.log | head -0
  grep -E 'v4l2.request|sand|libdrm|libudev' /tmp/configure.log | head -5 | sed 's/^/configure: /'
  make -j"${JOBS:-12}" > /tmp/make.log 2>&1 || { tail -30 /tmp/make.log; exit 5; }
  S=/tmp/ffstage; rm -rf "$S"
  make DESTDIR="$S" install > /tmp/install.log 2>&1 || { tail -20 /tmp/install.log; exit 6; }
  rm -rf "$S/usr/include" "$S/usr/lib/pkgconfig" "$S/usr/share"
  find "$S/usr/lib" -name '*.so*' -type f -exec strip --strip-unneeded {} +
  strip --strip-unneeded "$S/usr/bin/ffmpeg" "$S/usr/bin/ffprobe"
  ls "$S/usr/lib" | tr '\n' ' '; echo
  echo "hwaccels: $(LD_LIBRARY_PATH="$S/usr/lib" "$S/usr/bin/ffmpeg" -hide_banner -hwaccels 2>&1 | tr '\n' ' ')"
  echo "NEEDED: $(for f in "$S"/usr/lib/*.so.* "$S"/usr/bin/ffmpeg "$S"/usr/bin/ffprobe; do [ -L "$f" ] || readelf -d "$f" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p'; done | sort -u | tr '\n' ' ')"
  rm -rf /out/$ARCH.alpine; mkdir -p /out/$ARCH.alpine; cp -a "$S/usr" /out/$ARCH.alpine/usr
  echo "staged /out/$ARCH.alpine"
) && echo "=== rc=0 arch=$ARCH ===" || echo "=== rc=1 arch=$ARCH ==="
