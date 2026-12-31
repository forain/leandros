#!/usr/bin/env bash
# ci-deps.sh [none] [qemu-x86_64] [qemu-aarch64] [shellcheck]: what a CI job needs on a GitHub-hosted Ubuntu runner
# (or a plain Ubuntu container with sudo).
#   - the build tools of docs/getting-started/prerequisites.md, with clang/lld/llvm 21 or newer: an installed one,
#     else the distribution's (Ubuntu 26.04), else LLVM 21 from apt.llvm.org (Ubuntu 24.04), its archive key
#     checked by fingerprint
#   - rustup, when the machine has none (the toolchain itself: rust-toolchain.sh)
#   - none: leave both out, only the packages named after it
#   - qemu-<arch>: QEMU and the UEFI firmware for that guest; /dev/kvm is opened for this user where udev runs
# Writes LLVM_BIN, LEANDROS_TOOLCHAIN and the PATH entries to $GITHUB_ENV / $GITHUB_PATH when they are set.
set -euo pipefail
LLVM_WANT=21
LLVM_KEY_FPR=6084F3CF814B57C1CF12EFD515CF4D18AF4F7421   # apt.llvm.org archive key
export DEBIAN_FRONTEND=noninteractive
SUDO=sudo; [[ "$(id -u)" != 0 ]] || SUDO=
apt_install() { $SUDO apt-get install -y -qq --no-install-recommends "$@" >/dev/null; }

build_tools=1; qemu=0; extra=()
for a in "$@"; do
    case "$a" in
        none) build_tools=0 ;;
        qemu-x86_64) qemu=1; extra+=(qemu-system-x86 ovmf) ;;
        qemu-aarch64) qemu=1; extra+=(qemu-system-arm qemu-efi-aarch64 ipxe-qemu) ;;
        shellcheck) extra+=(shellcheck) ;;
        *) echo "ci-deps: unknown argument $a" >&2; exit 1 ;;
    esac
done

# shellcheck disable=SC1091
. /etc/os-release
$SUDO apt-get update -qq
apt_install ca-certificates curl git python3 "${extra[@]}"

if [[ "$qemu" == 1 ]]; then
    if [[ -e /dev/kvm && ! -w /dev/kvm ]] && command -v udevadm >/dev/null 2>&1; then
        # hosted runners: the device is there, but not for the runner's user
        echo 'KERNEL=="kvm", GROUP="kvm", MODE="0666", OPTIONS+="static_node=kvm"' | $SUDO tee /etc/udev/rules.d/99-kvm4all.rules >/dev/null
        $SUDO udevadm control --reload-rules
        $SUDO udevadm trigger --name-match=kvm
        for _ in $(seq 20); do [[ -w /dev/kvm ]] && break; sleep 0.5; done
    fi
    if [[ -w /dev/kvm ]]; then echo "ci-deps: /dev/kvm can be used"; else echo "ci-deps: no usable /dev/kvm, QEMU will emulate"; fi
fi
[[ "$build_tools" == 1 ]] || exit 0

apt_install build-essential zstd xz-utils openssl gnupg dosfstools mtools

clang_major() { "$1" --version 2>/dev/null | sed -n 's/.*clang version \([0-9]*\)\..*/\1/p;q'; }
llvm_bin=""; best=0
for d in /usr/lib/llvm-*/bin; do   # the newest installed version that is new enough and complete
    [[ -x "$d/clang" && -x "$d/ld.lld" && -x "$d/llvm-ar" ]] || continue
    m="$(clang_major "$d/clang")"
    if [[ "${m:-0}" -ge "$LLVM_WANT" && "$m" -gt "$best" ]]; then llvm_bin="$d"; best="$m"; fi
done
if [[ -z "$llvm_bin" ]]; then
    candidate="$(apt-cache policy "clang-$LLVM_WANT" 2>/dev/null | sed -n 's/^ *Candidate: //p')"
    if [[ -n "$candidate" && "$candidate" != "(none)" ]]; then
        echo "ci-deps: LLVM $LLVM_WANT from $ID $VERSION_ID"
    else
        echo "ci-deps: LLVM $LLVM_WANT from apt.llvm.org ($VERSION_CODENAME)"
        tmp="$(mktemp -d)"
        curl -fsSL --retry 3 -o "$tmp/key.asc" https://apt.llvm.org/llvm-snapshot.gpg.key
        fpr="$(gpg --homedir "$tmp" --show-keys --with-colons "$tmp/key.asc" 2>/dev/null | awk -F: '$1=="fpr"{print $10; exit}')"
        [[ "$fpr" == "$LLVM_KEY_FPR" ]] || { echo "ci-deps: the apt.llvm.org key has the fingerprint $fpr, expected $LLVM_KEY_FPR" >&2; exit 1; }
        gpg --homedir "$tmp" --dearmor < "$tmp/key.asc" | $SUDO tee /usr/share/keyrings/apt-llvm-org.gpg >/dev/null
        echo "deb [signed-by=/usr/share/keyrings/apt-llvm-org.gpg] https://apt.llvm.org/$VERSION_CODENAME/ llvm-toolchain-$VERSION_CODENAME-$LLVM_WANT main" \
            | $SUDO tee /etc/apt/sources.list.d/apt-llvm-org.list >/dev/null
        rm -rf "$tmp"
        $SUDO apt-get update -qq
    fi
    apt_install "clang-$LLVM_WANT" "lld-$LLVM_WANT" "llvm-$LLVM_WANT"
    llvm_bin="/usr/lib/llvm-$LLVM_WANT/bin"
fi
"$llvm_bin/clang" --version | head -n 1

if ! command -v rustup >/dev/null 2>&1 && [[ ! -x "$HOME/.cargo/bin/rustup" ]]; then
    echo "ci-deps: installing rustup"
    curl -fsSL --retry 3 --proto '=https' --tlsv1.2 https://sh.rustup.rs | sh -s -- -y --default-toolchain none --profile minimal >/dev/null
fi

toolchain="${LEANDROS_TOOLCHAIN:-$HOME/.cache/leandros/llvm-musl}"
mkdir -p "$toolchain"
echo "ci-deps: LLVM_BIN=$llvm_bin LEANDROS_TOOLCHAIN=$toolchain"
if [[ -n "${GITHUB_ENV:-}" ]]; then
    { echo "LLVM_BIN=$llvm_bin"; echo "LEANDROS_TOOLCHAIN=$toolchain"; } >> "$GITHUB_ENV"
fi
if [[ -n "${GITHUB_PATH:-}" ]]; then
    { echo "$llvm_bin"; echo "$HOME/.cargo/bin"; } >> "$GITHUB_PATH"
fi
