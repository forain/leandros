#!/bin/bash
# build.sh [x86_64|aarch64|all] -- cross-build the GPU test tools /bin/gpuprobe, /bin/es31test, /bin/vkprobe
# (formerly built by ports/mesa/build-gpu-stack-alpine.sh inside the Mesa stage) with the clang dynamic-musl wrapper (scripts/toolchain/dyn)
# (scripts/toolchain). Headers and linkable libEGL/libGLESv2/libgbm/libvulkan come from the pinned -dev packages
# (ports/alpine/devworld: mesa-leandros-dev, vulkan-headers, vulkan-loader-dev) staged together with their locked
# runtime packages into out/<arch>/dev by scripts/alpine-dev.py; nothing shared is modified.
# Output: ports/gputests/out/<arch>/{gpuprobe,es31test,vkprobe} and out/<arch>/dev (also used by
# ports/nvk-tests/build-i915gltest.sh). scripts/mkfs-f2fs-populated.py stages the binaries under /bin.
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
WHAT="${1:-all}"
build_one() {
  a=$1
  out="$HERE/out/$a"
  dev="$out/dev"
  rm -rf "$dev"; mkdir -p "$out"
  python3 "$ROOT/scripts/alpine-dev.py" stage "$a" "$dev" >/dev/null
  cc() { "$ROOT/scripts/toolchain/dyn/musl-dyn-cc.sh" "$a" c "$@"; }
  for t in gpuprobe es31test; do
    cc -O2 -std=gnu11 -Wall -Wno-unused-parameter -fno-stack-protector -D_FORTIFY_SOURCE=0 \
      -I"$dev/usr/include" -L"$dev/usr/lib" -Wl,--allow-shlib-undefined -s \
      -o "$out/$t.tmp" "$HERE/$t.c" -lEGL -lGLESv2 -lgbm
    mv "$out/$t.tmp" "$out/$t"
  done
  cc -O2 -std=gnu11 -Wall -Wno-unused-parameter -fno-stack-protector -D_FORTIFY_SOURCE=0 \
    -I"$dev/usr/include" -L"$dev/usr/lib" -Wl,--allow-shlib-undefined -s \
    -o "$out/vkprobe.tmp" "$HERE/vkprobe.c" -l:libvulkan.so.1
  mv "$out/vkprobe.tmp" "$out/vkprobe"
  cc -O2 -std=gnu11 -Wall -Wno-unused-parameter -fno-stack-protector -D_FORTIFY_SOURCE=0 \
    -I"$dev/usr/include" -L"$dev/usr/lib" -Wl,--allow-shlib-undefined -s \
    -o "$out/vkquery.tmp" "$HERE/vkquery.c" -l:libvulkan.so.1
  mv "$out/vkquery.tmp" "$out/vkquery"
  echo "built $out/{gpuprobe,es31test,vkprobe,vkquery}"
}
case "$WHAT" in
  all) build_one x86_64; build_one aarch64 ;;
  *) build_one "$WHAT" ;;
esac
