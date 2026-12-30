#!/usr/bin/env bash
# deps-ubuntu.sh [--no-rust] [--no-usr-bin]  -- what an Ubuntu 24.04 machine needs before scripts/release/inputs.sh and
# scripts/build-all.sh can run. Made for a build machine that is thrown away afterwards (a CI runner, a container).
# Run it as the user who builds: it calls sudo for the system part when it is not root.
#
#   apt packages   the list APT_PKGS below
#   LLVM           clang, lld and the llvm tools, version $LLVM_VERSION (default 21, the oldest the tree accepts), from
#                  apt.llvm.org: Ubuntu 24.04 has LLVM 18. The tree looks for them in /usr/bin (scripts/toolchain/env.sh),
#                  so the names in LLVM_TOOLS become links there. --no-usr-bin leaves /usr/bin alone; then set
#                  LLVM_BIN=/usr/lib/llvm-$LLVM_VERSION/bin and put it first in PATH for every build command.
#   Rust           rustup, the toolchain rust-toolchain.toml pins (with rust-src, llvm-tools and the four targets), and
#                  a toolchain named `nightly` that is a link to the pinned one: some ports call `cargo +nightly`, and
#                  the newest nightly would be a compiler nobody tested. --no-rust skips this part.
#
# Prints what it installed, with versions, at the end.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
LLVM_VERSION="${LLVM_VERSION:-21}"
RUST=1 USRBIN=1
for a in "$@"; do
    case "$a" in
        --no-rust) RUST=0 ;;
        --no-usr-bin) USRBIN=0 ;;
        *) echo "usage: deps-ubuntu.sh [--no-rust] [--no-usr-bin]" >&2; exit 2 ;;
    esac
done

# build-essential: the host C compiler and linker of cargo build scripts, make.  python3: every packer and lock script.
# git curl ca-certificates xz-utils zstd openssl: downloads, package signatures, firmware packages.
# dosfstools mtools: the FAT boot partition.  pkg-config: host build scripts of crates.  cpio file: checks.
# podman: the PipeWire, GStreamer and libflatpak ports unpack inside an Alpine container (docker works as well).
# qemu-user-static binfmt-support: that container when the image is for the other CPU (aarch64 on an x86_64 host).
APT_PKGS=(build-essential python3 git curl ca-certificates xz-utils zstd openssl dosfstools mtools pkg-config cpio file
          podman uidmap slirp4netns fuse-overlayfs qemu-user-static binfmt-support gnupg)
LLVM_PKGS=("clang-$LLVM_VERSION" "lld-$LLVM_VERSION" "llvm-$LLVM_VERSION")
LLVM_TOOLS=(clang clang++ ld.lld lld llvm-ar llvm-ranlib llvm-strip llvm-nm llvm-readelf llvm-objcopy llvm-objdump)

SUDO=(); [[ "$(id -u)" == 0 ]] || SUDO=(sudo)
export DEBIAN_FRONTEND=noninteractive
"${SUDO[@]}" apt-get update -q
"${SUDO[@]}" apt-get install -y -q --no-install-recommends "${APT_PKGS[@]}"

# apt.llvm.org: the key by fingerprint, the repository for this Ubuntu release.
LLVM_KEY_FPR=6084F3CF814B57C1CF12EFD515CF4D18AF4F7421
if ! dpkg -s "clang-$LLVM_VERSION" >/dev/null 2>&1; then
    . /etc/os-release
    key="$(mktemp)"
    curl -fsSL https://apt.llvm.org/llvm-snapshot.gpg.key -o "$key"
    got="$(gpg --show-keys --with-colons "$key" | awk -F: '$1 == "fpr" { print $10; exit }')"
    [[ "$got" == "$LLVM_KEY_FPR" ]] || { echo "deps-ubuntu: apt.llvm.org key is $got, expected $LLVM_KEY_FPR" >&2; exit 1; }
    "${SUDO[@]}" install -D -m 0644 "$key" /etc/apt/keyrings/apt.llvm.org.asc; rm -f "$key"
    echo "deb [signed-by=/etc/apt/keyrings/apt.llvm.org.asc] https://apt.llvm.org/$VERSION_CODENAME/ llvm-toolchain-$VERSION_CODENAME-$LLVM_VERSION main" \
        | "${SUDO[@]}" tee /etc/apt/sources.list.d/llvm-$LLVM_VERSION.list >/dev/null
    "${SUDO[@]}" apt-get update -q
fi
"${SUDO[@]}" apt-get install -y -q --no-install-recommends "${LLVM_PKGS[@]}"
if [[ "$USRBIN" == 1 ]]; then
    for t in "${LLVM_TOOLS[@]}"; do
        [[ -x "/usr/lib/llvm-$LLVM_VERSION/bin/$t" ]] || { echo "deps-ubuntu: no /usr/lib/llvm-$LLVM_VERSION/bin/$t" >&2; exit 1; }
        "${SUDO[@]}" ln -sfn "/usr/lib/llvm-$LLVM_VERSION/bin/$t" "/usr/bin/$t"
    done
fi

if [[ "$RUST" == 1 ]]; then
    PIN="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$ROOT/rust-toolchain.toml" | head -1)"
    [[ -n "$PIN" ]] || { echo "deps-ubuntu: no channel in rust-toolchain.toml" >&2; exit 1; }
    export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
    if ! command -v rustup >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
    fi
    rustup toolchain install "$PIN" --profile minimal -c rust-src -c rustfmt -c clippy -c llvm-tools \
        -t aarch64-unknown-none -t x86_64-unknown-none -t aarch64-unknown-linux-musl -t x86_64-unknown-linux-musl
    host="$(rustc "+$PIN" -vV | sed -n 's/^host: //p')"
    # `nightly` is the pinned compiler under a second name (a real `nightly` that is installed already is left alone).
    if ! rustup toolchain list | grep -Eq '^nightly(-[a-z]|[[:space:]]|$)'; then
        rustup toolchain link nightly "$(rustup run "$PIN" rustc --print sysroot)"
    fi
    rustup default "$PIN" >/dev/null
    echo "rust: $(rustc "+$PIN" -V) host $host; nightly = $(rustc +nightly -V)"
fi

echo "llvm: $("/usr/lib/llvm-$LLVM_VERSION/bin/clang" --version | head -1); /usr/bin/clang -> $(readlink -f /usr/bin/clang 2>/dev/null || echo none)"
echo "apt:"; dpkg-query -W -f='  ${Package} ${Version}\n' "${APT_PKGS[@]}" "${LLVM_PKGS[@]}"
