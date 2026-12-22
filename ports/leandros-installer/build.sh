#!/usr/bin/env bash
# Build leandros-installer (libcosmic) with the m6 recipe, sharing cosmic-files' cargo target dir.
# Usage: build.sh [aarch64|x86_64|both]
# Output: m6-session-bins/out/leandros-installer-<arch>
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/../../scripts/stage-lib.sh"
. "$(dirname "${BASH_SOURCE[0]}")/../../scripts/lib/m6out.sh"
. "$(dirname "${BASH_SOURCE[0]}")/../../scripts/lib/cosmic-cache.sh"
M6="$HOME/code/leandros-artifacts/m6-session-bins"
HERE="$(cd "$(dirname "$0")" && pwd)"
case "${1:-both}" in
  aarch64) ARCHES=(aarch64) ;;
  x86_64)  ARCHES=(x86_64) ;;
  both|"") ARCHES=(aarch64 x86_64) ;;
  *) echo "usage: $0 [aarch64|x86_64|both]" >&2; exit 2 ;;
esac
[[ -x "$M6/build-rust.sh" ]] || { echo "leandros-installer: no m6 toolchain at $M6" >&2; exit 1; }
[[ -e "$HERE/target" ]] || ln -s "$M6/src/cosmic-files/target" "$HERE/target"
sh "$M6/gen-cargo-config.sh" "$HERE" > /dev/null
. "$HERE/../../scripts/lib/deny-warnings.sh"
# The pinned nightly, not the "+nightly" of build-rust.sh: that is whatever the machine installed last, with lints of its own.
PIN=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$HERE/../../rust-toolchain.toml")
[[ -n "$PIN" ]] || { echo "leandros-installer: no channel in rust-toolchain.toml" >&2; exit 1; }
export LEANDROS_CARGO_PIN="$PIN"
for arch in "${ARCHES[@]}"; do
  # Our own code: a warning fails the build (scripts/lib/deny-warnings.sh). build-rust.sh does not always pass cargo's
  # status on, and cargo leaves a program behind when it denies a warning: this build's own log says what happened.
  log="$(dirname "$M6_OUT")/leandros-installer-build-$arch.log"   # not below $HERE: the cache key covers all of that
  cosmic_cache_build leandros-installer "$arch" "$HERE" "--no-default-features --features wgpu,wayland +$PIN" "" \
    "$HERE/target/$arch-unknown-linux-musl/release/leandros-installer|leandros-installer-$arch" -- \
    sh -c 'log=$1; shift; "$@" > "$log" 2>&1 && ! grep -q "^error: " "$log"' sh "$log" "$M6/build-rust.sh" "$HERE" "$arch" --no-default-features --features wgpu,wayland || {
    grep -E '^error' -A8 "$log" 2>/dev/null | head -n 60 >&2
    echo "leandros-installer: build failed for $arch (log: $log)" >&2
    exit 1
  }
  echo "leandros-installer: $arch -> $M6_OUT/leandros-installer-$arch"
done
