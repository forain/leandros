#!/usr/bin/env bash
# rust-toolchain.sh: the toolchain rust-toolchain.toml pins, with llvm-tools (objcopy for the direct-boot kernel).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
channel="$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml | head -n 1)"
[[ -n "$channel" ]] || { echo "rust-toolchain: no channel in rust-toolchain.toml" >&2; exit 1; }
rustup toolchain install "$channel" --profile minimal --no-self-update \
    --component rust-src,rustfmt,clippy,llvm-tools \
    --target aarch64-unknown-none,x86_64-unknown-none,aarch64-unknown-linux-musl,x86_64-unknown-linux-musl
rustup show active-toolchain
rustc -vV
cargo -V
