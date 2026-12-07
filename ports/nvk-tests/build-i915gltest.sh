#!/bin/sh
# build-i915gltest.sh [x86_64|aarch64|all] — build /bin/i915gltest (lane
# gpuctx: deterministic 3D on the real i915) with the dynamic clang musl wrapper (scripts/toolchain/dyn) against
# the locked Mesa APKs' libEGL/libGLESv2/libgbm and headers (the -dev tree ports/gputests/build.sh stages). No container.
# Output: ${LEANDROS_ARTIFACTS:-~/code/leandros-artifacts}/i915gltest/stage-<arch>/i915gltest
# (scripts/mkfs-f2fs-populated.py stages it as /bin/i915gltest).
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
ART="${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}"
WHAT="${1:-all}"
build_one() {
  a=$1
  st="$HERE/../gputests/out/$a/dev"
  [ -f "$st/usr/lib/libEGL.so" ] || "$HERE/../gputests/build.sh" "$a" >/dev/null
  out="$ART/i915gltest/stage-$a"
  mkdir -p "$out"
  "$HERE/../../scripts/toolchain/dyn/musl-dyn-cc.sh" "$a" c -O2 -std=gnu11 -Wall -Wextra -Wno-unused-parameter \
    -fno-stack-protector -D_FORTIFY_SOURCE=0 -I"$st/usr/include" -L"$st/usr/lib" \
    -Wl,--allow-shlib-undefined -s -o "$out/i915gltest.tmp" "$HERE/i915gltest.c" -lEGL -lGLESv2 -lgbm
  mv "$out/i915gltest.tmp" "$out/i915gltest"
  echo "built $out/i915gltest (stage $st)"
}
case "$WHAT" in
  all) build_one x86_64; build_one aarch64 ;;
  *) build_one "$WHAT" ;;
esac
