#!/bin/sh
# Write .cargo/config.toml into <src-dir> wiring the dynamic-musl-PIE link recipe (raw ld.lld against the sysroot of this
# tree's locks, sysroot.sh). Usage: gen-cargo-config.sh <src-dir> [arch]     (no arch: both; a build names its own, so it
# needs no packages of the other one. DYN_TC overrides the toolchain dir; default = the $ART m6-session-bins one)
set -e
src="$1"
[ -n "$src" ] || { echo "usage: gen-cargo-config.sh <src-dir> [aarch64|x86_64]"; exit 2; }
TC=${DYN_TC:-$HOME/code/leandros-artifacts/m6-session-bins/toolchain}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$src/.cargo"
t="$src/.cargo/config.toml.$$"
trap 'rm -f "$t"' EXIT
cat > "$t" <<EOT
# Dynamic musl link config for LeandrOS (scripts/toolchain/dyn/gen-cargo-config.sh): raw ld.lld against the
# sysroot; -crt-static + -pie => ET_DYN + PT_INTERP.
EOT
for arch in ${2:-x86_64 aarch64}; do
  case "$arch" in
    x86_64)  elfm=elf_x86_64 ;;
    aarch64) elfm=aarch64linux ;;
    *) echo "gen-cargo-config.sh: unknown arch $arch" >&2; exit 2 ;;
  esac
  S3=$(sh "$here/sysroot.sh" "$arch")
  S=$S3/sysroot-$arch
  cat >> "$t" <<EOT
[target.$arch-unknown-linux-musl]
linker = "$TC/ld.lld"
rustflags = [
  "-C", "linker-flavor=ld",
  "-C", "target-feature=-crt-static",
  "-C", "relocation-model=pic",
  "-C", "link-self-contained=no",
  "-C", "link-args=--sysroot=$S --entry _start --build-id=none --eh-frame-hdr -znow -m $elfm --dynamic-linker /lib/ld-musl-$arch.so.1 -pie -L$S/usr/lib $S/usr/lib/Scrt1.o $S/usr/lib/crti.o $S/usr/lib/crtn.o -lc",
]

EOT
done
mv "$t" "$src/.cargo/config.toml"
echo "wrote $src/.cargo/config.toml"
