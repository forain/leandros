#!/usr/bin/env bash
# Cross-build a Rust program for the dynamic musl world (<arch>-unknown-linux-musl) against the sysroot of this tree's
# locks (sysroot.sh). pkg-config sees only that sysroot; C code of build scripts goes through the wrappers in $DYN_TC.
# Usage: build-rust.sh <manifest-dir> <arch> [cargo args...]   LEANDROS_CARGO_PIN names the toolchain (default: nightly)
# The caller writes <manifest-dir>/.cargo/config.toml with gen-cargo-config.sh <manifest-dir> <arch> first.
set -euo pipefail
[[ $# -ge 2 ]] || { echo "usage: build-rust.sh <manifest-dir> <arch> [cargo args...]" >&2; exit 2; }
mani="$1" arch="$2"; shift 2
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TC="${DYN_TC:-$here}"
DYN_S3="$(sh "$here/sysroot.sh" "$arch")"; export DYN_S3
S="$DYN_S3/sysroot-$arch"
export DYN_SYSROOT="$S"   # for the C wrappers: $DYN_TC may be the ones of another checkout
triple="$arch-unknown-linux-musl" tus="${arch}_unknown_linux_musl"
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_SYSROOT_DIR="$S" PKG_CONFIG_LIBDIR="$S/usr/lib/pkgconfig:$S/usr/share/pkgconfig" PKG_CONFIG_PATH=""
export "CC_$tus=$TC/$arch-linux-musl-cc" "CXX_$tus=$TC/$arch-linux-musl-c++" "AR_$tus=$TC/$arch-linux-musl-ar"
export "CFLAGS_$tus=-fno-sanitize=all"
cd "$mani"
exec cargo "+${LEANDROS_CARGO_PIN:-nightly}" build --release --target "$triple" "$@"
