#!/bin/bash
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/netretry.sh"
# LeandrOS Cross-Platform Build Script
# Builds userland, kernel, and generates disk images

set -e  # Exit on any error
# Make a failed build unmistakable. The script itself exits non-zero on a
# failed kernel compile (set -e), but callers that pipe it (`build-all.sh | tail`,
# `| tee`) see the pipe's last status; use `set -o pipefail` or PIPESTATUS there.
PHASE_CUR=""
kill_tree() { # <pid>: TERM a process and all its descendants (no process groups: timeout and Ctrl-C reach them too)
    local p="$1" c
    for c in $(pgrep -P "$p" 2>/dev/null || true); do kill_tree "$c"; done
    kill -TERM "$p" 2>/dev/null || true
}
PAR_PIDS=()
cleanup_par() { # stop background steps still running, remove their scratch dirs
    local p
    for p in ${PAR_PIDS[@]+"${PAR_PIDS[@]}"}; do kill_tree "$p"; done
    for p in ${PAR_PIDS[@]+"${PAR_PIDS[@]}"}; do wait "$p" 2>/dev/null || true; done
    PAR_PIDS=()
    rm -rf "${PAR_DIR:-/nonexistent}"
}
trap 'rc=$?; [[ $rc -ne 0 ]] && echo "BUILD FAILED: ${PHASE_CUR:-build-all.sh} (exit $rc)" >&2; cleanup_par' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# macOS: pick an SDK whose libSystem the linker can read (see darwin-sdk.sh).
source "$(dirname "${BASH_SOURCE[0]}")/darwin-sdk.sh"

# Default configuration
DEFAULT_ARCH="both"
DEFAULT_LIMINE_VERSION="11.4.1"
LIMINE_CACHE_DIR=".limine-cache"

# Parse command line arguments
ARCH="$DEFAULT_ARCH"
LIMINE_VERSION="$DEFAULT_LIMINE_VERSION"
RPI5="false"
RASPI4B="false"
NVIDIA="false"
# The /home volume (f2fs-data1-<arch>.img) holds user data and is created only
# when missing; --reset-home / LEANDROS_RESET_HOME=1 recreates it.
RESET_HOME="${LEANDROS_RESET_HOME:-}"
# --kconfig NAME (repeatable) / LEANDROS_KCONFIG="NAME ...": append configs/NAME.config fragments after
# the defconfig and .config (test variants, e.g. kvm; release builds never pass it).
KCONFIG_FRAGS="${LEANDROS_KCONFIG:-}"
[[ "$RESET_HOME" == 1 ]] || RESET_HOME=""

show_usage() {
    echo "Usage: $0 [OPTIONS]"
    echo "Options:"
    echo "  --arch ARCH          Build for specific architecture: aarch64, x86_64, or both (default: both)"
    echo "  --rpi5               Build with features for Raspberry Pi 5"
    echo "  --raspi4b            Build with features for QEMU -M raspi4b (sdhci driver test path)"
    echo "  --nvidia             x86_64 standard kernel with the OpenRM NVIDIA driver (feature nvidia):"
    echo "                       builds libnvrm.a (ports/openrm/build.sh) first; the GSP firmware in"
    echo "                       \$OPENRM_CACHE is staged into the root image either way when present"
    echo "  --kconfig NAME       Append configs/NAME.config to the kernel config (repeatable; e.g. kvm = CONFIG_KVM=y)"
    echo "  --reset-home         Recreate the persistent /home volume f2fs-data1-<arch>.img"
    echo "                       (also LEANDROS_RESET_HOME=1). Without it the volume is kept"
    echo "                       across builds and only created when missing."
    echo "  --help               Show this help message"
    echo "A compiler warning in our own code fails the build; CARGO_BUILD_WARNINGS=warn only prints it."
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --arch) ARCH="$2"; shift 2 ;;
        --rpi5) RPI5="true"; shift ;;
        --raspi4b) RASPI4B="true"; shift ;;
        --nvidia) NVIDIA="true"; shift ;;
        --reset-home) RESET_HOME=1; shift ;;
        --kconfig) KCONFIG_FRAGS="$KCONFIG_FRAGS $2"; shift 2 ;;
        --help) show_usage; exit 0 ;;
        *) echo "❌ Unknown option: $1"; show_usage; exit 1 ;;
    esac
done
for _f in $KCONFIG_FRAGS; do [[ -f "configs/$_f.config" ]] || { echo "❌ --kconfig $_f: no configs/$_f.config"; exit 1; }; done

echo "🚀 LeandrOS Build Process Started"
echo "🏗️  Architecture(s): $ARCH"

ROOT_DIR="$PWD"
# Alpine packages: compare the locks with Alpine's current indexes (a few requests). A pinned version Alpine no longer
# serves is followed (every lock moves to what Alpine serves now, the upgraded packages are listed) in a normal build;
# LEANDROS_APK_LOCKED=1 (farm, merge queue, speed tests) builds the committed locks exactly; offline: lock + cache.
python3 "$ROOT_DIR/scripts/alpine-pins.py" ensure || exit 1
# COSMIC from Alpine/leandros-apk packages (default); 1 = cross-build it from source (m6-session-bins, ../cosmic-epoch)
COSMIC_FROM_SOURCE="${LEANDROS_COSMIC_FROM_SOURCE:-0}"
export LEANDROS_COSMIC_FROM_SOURCE="$COSMIC_FROM_SOURCE"

# Per-worktree m5 ship tree (sysbus/busd outputs, fonts): concurrent worktree
# builds used to overwrite each other's ../leandros-artifacts/m5-session-ship
# ("STALE leandros-sysbus"). The main checkout keeps the shared path; any other
# worktree gets m5-session-ship-<dirname>, APFS-cloned from the shared tree on
# first use. An explicit LEANDROS_M5_SHIP wins. Remove the clone with the worktree.
if [[ -z "${LEANDROS_M5_SHIP:-}" ]]; then
    _m5_main="$HOME/code/leandros-artifacts/m5-session-ship"
    _gc="$(git -C "$ROOT_DIR" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || _gc=""
    if [[ -n "$_gc" && "$(cd "$ROOT_DIR" && pwd -P)" != "$(cd "$(dirname "$_gc")" && pwd -P)" && -d "$_m5_main" ]]; then
        _m5_wt="$_m5_main-$(basename "$ROOT_DIR")"
        [[ -d "$_m5_wt" ]] || { cp -cpR "$_m5_main" "$_m5_wt" 2>/dev/null || cp -a "$_m5_main" "$_m5_wt"; }
        export LEANDROS_M5_SHIP="$_m5_wt"
        echo "m5 ship tree (per-worktree): $LEANDROS_M5_SHIP"
    fi
fi

# sibling_dir NAME: the shared sibling checkout `../NAME`. A git worktree that
# lives elsewhere (e.g. under .claude/worktrees/) has no such sibling, so fall
# back to the sibling of the main checkout (parent of the common .git dir).
sibling_dir() {
    local name="$1" dir="$ROOT_DIR/../$1" common
    if [[ ! -d "$dir" ]]; then
        common="$(git -C "$ROOT_DIR" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || common=""
        if [[ -n "$common" && -d "$(dirname "$(dirname "$common")")/$name" ]]; then
            dir="$(dirname "$(dirname "$common")")/$name"
        fi
    fi
    echo "$dir"
}

# Toolchain wrappers (linker/cc/ar) are referenced from RUSTFLAGS and CC_*/AR_*
# env vars, which cargo fingerprints. Referencing them through $ROOT_DIR makes
# every worktree's flags differ, so the shared sibling target dirs (bottom,
# coreutils, brush) rebuild everything per worktree and pile up stale artifacts.
# Install them once at a fixed path beside the checkouts and use that instead.
TOOLS_DIR="$(cd "$ROOT_DIR/.." && pwd)/.leandros-tools"
mkdir -p "$TOOLS_DIR"
for _w in "$ROOT_DIR"/scripts/linker-*-musl.sh "$ROOT_DIR"/scripts/cc-*-musl.sh "$ROOT_DIR"/scripts/ar-musl.sh; do
    [[ -f "$_w" ]] || continue
    cmp -s "$_w" "$TOOLS_DIR/$(basename "$_w")" || { cp "$_w" "$TOOLS_DIR/.$$.tmp" && chmod +x "$TOOLS_DIR/.$$.tmp" && mv "$TOOLS_DIR/.$$.tmp" "$TOOLS_DIR/$(basename "$_w")"; }
done
# The installed wrappers exec scripts/toolchain/*, which is not beside them in
# $TOOLS_DIR. Point them at this worktree's toolchain through the environment:
# cargo fingerprints RUSTFLAGS (the wrapper path), not the environment.
export LEANDROS_TC_SRC="$ROOT_DIR/scripts/toolchain"

# The sibling repos (brush, coreutils, bottom) are built from their own
# directories, which rust-toolchain.toml does not reach — it only applies inside
# this tree. Without an explicit toolchain they fall back to the machine default,
# which on a fresh box is stable and has no musl std, so they fail with
# "can't find crate for `core`". Pass the pinned toolchain explicitly, read from
# the toolchain file so the pin stays in one place.
PINNED_TOOLCHAIN="+$(sed -n 's/^channel = "\(.*\)"/\1/p' "$ROOT_DIR/rust-toolchain.toml" | head -1)"
# No rustup (a plain toolchain tarball, e.g. the self-host guest): there is no "+toolchain" syntax.
command -v rustup >/dev/null 2>&1 || PINNED_TOOLCHAIN=""

# A compiler warning in our own code fails the build (see the file).
source "$ROOT_DIR/scripts/lib/deny-warnings.sh"

# Host-side sshd userauth unit tests (fails the build on a test failure).
"$ROOT_DIR/scripts/sshd-unit.sh" || { echo "sshd-unit tests failed"; exit 1; }

# virtio-gpu facade seam (modsplit-vg): callers go through drivers::vgpu.
"$ROOT_DIR/scripts/check-vgpu-seam.sh" >/dev/null || { "$ROOT_DIR/scripts/check-vgpu-seam.sh"; echo "vgpu seam check failed"; exit 1; }

# Pure kvm crate stays stateless (modsplit2 K1): no statics, it is built into the kernel and the kvm module.
"$ROOT_DIR/scripts/check-kvm-nostatics.sh" >/dev/null || { "$ROOT_DIR/scripts/check-kvm-nostatics.sh"; echo "kvm no-statics check failed"; exit 1; }

# KVM body reaches the kernel only through kvm::kenv (modsplit2 K2).
"$ROOT_DIR/scripts/check-kvm-seam.sh" >/dev/null || { "$ROOT_DIR/scripts/check-kvm-seam.sh"; echo "kvm seam check failed"; exit 1; }

# Emit `.stack_sizes` (exact per-function frame sizes, straight from the
# backend) into the linked kernel, and refuse to ship one whose frames threaten
# the kernel stack. A frame larger than the 128 KiB stack does not fault — the
# stack has no guard page — it overwrites the neighbouring buddy allocation, and
# the resulting corruption surfaces somewhere else entirely. That is how
# former work-tracker item 15 spent a day looking like a host-dependent boot failure.
# The section is non-alloc: ~10 KB of file, nothing at runtime.
# Every kernel function starts on a 64-byte line: where the hot code sits in cache lines and pages no longer depends on what is
# linked before it (lane nofail2: unrelated kernel changes moved the fork benchmark by 4-8 %). Text grows about 4 %.
# This variable is the single place for the kernel's codegen flags: normal, direct-boot and rpi5 builds all use it. Kernel modules
# (.kmod) are built with RUSTFLAGS= on purpose: they are relocatable objects placed by the loader, own their section alignment,
# and no kernel hot path runs through them, so they neither need nor take the flag. Userland never gets it.
STACK_SIZES_FLAG="-Z emit-stack-sizes -Z min-function-alignment=64"
# Ceiling for a single frame. The largest legitimate frame in the tree is
# ~34 KB (`vfs_close_all_for`, inflated by LTO inlining the VFS/net/epoll
# teardown into it), so this leaves real headroom while still catching the
# 72 KB and 156 KB frames that caused item 15.
STACK_FRAME_BUDGET=49152

check_stack_frames() {
    local kernel="$1" label="$2"
    echo "  🪜 Checking $label kernel stack frames..."
    python3 "$ROOT_DIR/scripts/check-stack-frames.py" "$kernel" --budget "$STACK_FRAME_BUDGET"
}

# Function to download and cache Limine
download_limine() {
    local version="$1"
    local cache_dir="$LIMINE_CACHE_DIR/limine-$version-binary"
    if [[ -d "$cache_dir" ]]; then return 0; fi
    mkdir -p "$LIMINE_CACHE_DIR"
    local major_version
    major_version=$(echo "$version" | cut -d'.' -f1)
    local url="https://github.com/limine-bootloader/limine/archive/refs/heads/v${major_version}.x-binary.tar.gz"
    
    (
        cd "$LIMINE_CACHE_DIR" || exit 1
        net_curl -fL -o "limine-$version-binary.tar.gz" "$url"
        tar -xzf "limine-$version-binary.tar.gz"
        mv "Limine-${major_version}.x-binary" "limine-$version-binary"
        rm "limine-$version-binary.tar.gz"
    )
}

# Function to build userland
build_userland() {
    local arch="$1"
    echo "📦 Building $arch userland..."
    if [[ "$arch" == "aarch64" ]]; then
        ./scripts/build-userland.sh --release
    else
        ./scripts/build-userland.sh --target amd64 --release
    fi
}

# Function to create initrd
create_initrd() {
    local arch="$1"
    local initrd_name="initrd-$arch.cpio"
    local target_arch
    target_arch=$([[ "$arch" == "aarch64" ]] && echo "aarch64-unknown-none" || echo "x86_64-unknown-none")
    local userland_dir="userland/target/$target_arch/release"

    local temp_dir="temp_initrd_$arch"
    rm -rf "$temp_dir"
    mkdir -p "$temp_dir/bin"

    cp "$userland_dir/init" "$temp_dir/bin/init"
    # Loadable kernel modules (KMOD_TEST=1: the assembly test module, staged by testblob.sh).
    if [[ -d "$ROOT_DIR/target/kmod/$arch/initrd" ]]; then
        cp -R "$ROOT_DIR/target/kmod/$arch/initrd/." "$temp_dir/"
    fi

    python3 "$ROOT_DIR/scripts/mkinitrd.py" "$temp_dir" "$ROOT_DIR/$initrd_name"
    cp "$ROOT_DIR/$initrd_name" "$ROOT_DIR/$initrd_name.gz"   # not compressed: the kernel's parser reads plain cpio only

    rm -rf "$temp_dir"
}

# Kconfig -> cargo features. Uses $ROOT_DIR/.config if present (edit it with
# scripts/menuconfig.sh), else the target's configs/*_defconfig. Prints the
# comma-separated kernel feature list (board features rpi5/raspi4b/nvidia
# included once declared by the config; build-all flags still apply too).
kconfig_features() {
    local arch="$1" def cfg
    if [[ "$arch" == "aarch64" && "$RPI5" == "true" ]]; then
        def="rpi5"
        [[ "${RPI5_USBROOT:-}" == "1" ]] && def="rpi5_usbroot"
    elif [[ "$arch" == "aarch64" && "${RASPI4B:-}" == "true" ]]; then def="raspi4b"
    elif [[ "$arch" == "x86_64" && "${INTEL:-}" == "1" ]]; then def="x86_64_laptop"
    else def="$arch"; fi
    mkdir -p "$ROOT_DIR/target/kconfig-$arch"
    cfg="$ROOT_DIR/target/kconfig-$arch/.config"
    local frags=() f
    for f in $KCONFIG_FRAGS; do frags+=("$ROOT_DIR/configs/$f.config"); done
    if [[ -f "$ROOT_DIR/.config" || ${#frags[@]} -gt 0 ]]; then
        # .config overrides the target's defconfig instead of replacing it: a
        # partial .config (say CONFIG_MODULES=y + one =m line) used to drop the
        # board options (BOARD_RPI5 -> no SDHCI, no root; INTEL=1 laptop set).
        # Kconfig takes the last assignment, so the defconfig goes first.
        # fragments (--kconfig) go last: an explicit variant request wins over a local .config.
        cat "$ROOT_DIR/configs/${def}_defconfig" $([[ -f "$ROOT_DIR/.config" ]] && echo "$ROOT_DIR/.config") "${frags[@]}" > "$cfg.in"
        python3 "$ROOT_DIR/scripts/kconfig/to-cargo.py" olddefconfig --arch "$arch" --config "$cfg.in" --out "$cfg" >&2
    else
        python3 "$ROOT_DIR/scripts/kconfig/to-cargo.py" defconfig --arch "$arch" --defconfig "$ROOT_DIR/configs/${def}_defconfig" --out "$cfg" >&2
    fi
    python3 "$ROOT_DIR/scripts/kconfig/to-cargo.py" features --arch "$arch" --config "$cfg" --kmod-list "$ROOT_DIR/target/kconfig-$arch/kmod-list"
}

# OpenRM (drivers/nvidia, modules/nvidia): libnvrm.a. build.sh is incremental (seconds when up to date)
# and fetches the pinned source + firmware on first use.
build_openrm() {
    ( source "$ROOT_DIR/ports/openrm/version.sh"; [[ -f "$OPENRM_FW_DIR/gsp_ga10x.bin" ]] ) \
        || "$ROOT_DIR/ports/openrm/fetch.sh"
    "$ROOT_DIR/ports/openrm/build.sh"
}

# Build identity for the boot banner and `uname -v`: revision, dirty flag, UTC build time. Set LEANDROS_KERNEL_TAG to
# label a test kernel, e.g. LEANDROS_KERNEL_TAG=try-irqfix ./scripts/build-all.sh. scripts/kernel-tag.py writes the tag
# into the linked kernel, so it is no compile input; a build that changes neither revision nor kernel keeps its tag.
KTAG_REV="$(git -C "$ROOT_DIR" rev-parse --short=10 HEAD 2>/dev/null || echo nogit)"
git -C "$ROOT_DIR" diff --quiet HEAD -- 2>/dev/null || KTAG_REV="$KTAG_REV-dirty"
KTAG_TIME="$(date -u +%Y%m%dT%H%MZ)"

# Cargo compares the content of the sources, not their times: a file put back with an old time (mv x.bak x, cp -p) would
# otherwise leave the old binary, and a checkout that only renews times would compile everything again. Every cargo call
# of the build takes this from the environment (scripts that are also run alone set it too). Files that a build script tracks are still compared by time: the kernel's
# linker scripts and libnvrm.a therefore go in as checksums (kernel_cargo).
export CARGO_UNSTABLE_CHECKSUM_FRESHNESS=true

# kernel_ld_sum <linker script> [second linker script]: checksum over what the kernel's links read beside the objects
kernel_ld_sum() { cat "$@" "$ROOT_DIR/scripts/kernel-link.sh" | cksum; }

# kernel_cargo <target dir> <features argument> <linker script> [second linker script]: one kernel compile and link in
# <target dir>. A second script gives a second kernel from the same objects (scripts/kernel-link.sh). Cargo decides what
# is stale: sources, features, flags, the target spec and the compiler it knows; kernel/build.rs adds the linker
# scripts and the wrapper by a checksum over their content, drivers/nvidia/build.rs libnvrm.a in the same way. Uses $arch, $target_spec.
kernel_cargo() {
    local sum nvrm=""
    [[ "$2" != *nvidia* ]] || nvrm="$("$ROOT_DIR/ports/openrm/libnvrm-paths.sh" "$arch" --sum)"
    sum="$(kernel_ld_sum "$3" ${4:+"$4"})"
    LEANDROS_KERNEL_LD="$3" LEANDROS_KERNEL_LD2="${4:-}" LEANDROS_KERNEL_LD_SUM="$sum" \
    LEANDROS_NVRM_SUM="$nvrm" \
    RUSTFLAGS="-C linker=$ROOT_DIR/scripts/kernel-link.sh -C link-arg=-T$3 -C link-arg=-z -C link-arg=max-page-size=0x1000 -C link-arg=-z -C link-arg=norelro -C link-arg=--build-id=sha1 $STACK_SIZES_FLAG" \
    cargo build -p kernel $2 --target "$target_spec" --target-dir "$1" --release -Z build-std=core,alloc -Zbuild-std-features=compiler-builtins-mem -Zjson-target-spec
}

# second_kernel <release dir> <checksum>: the kernel linked with the second script, beside the one cargo put at
# <release dir>/kernel. A tree has several (feature sets, a copy of a tree from another path): the right one belongs to
# this very kernel and was linked with scripts of this checksum (kernel-link.sh writes it to <output>.direct.sum).
second_kernel() {
    local f
    for f in "$1"/deps/kernel-*.direct; do
        [[ -f "$f" && "$(cat "$f.sum" 2>/dev/null)" == "$2" ]] && cmp -s "${f%.direct}" "$1/kernel" && { echo "$f"; return 0; }
    done
    return 1
}

# Function to build kernel
build_kernel() {
    local arch="$1"
    echo "🔧 Building $arch kernel..."
    local target_triple
    target_triple=$([[ "$arch" == "aarch64" ]] && echo "aarch64-unknown-kernel" || echo "x86_64-unknown-kernel")
    local target_spec="$ROOT_DIR/targets/$arch-unknown-kernel.json"
    
    local target_root_std="target/build-$arch-standard"
    mkdir -p "$target_root_std"
    rm -rf "target/build-$arch-direct"   # the separate direct-boot build of older trees
    local linker="$ROOT_DIR/linkers/$arch.ld"
    local features_arg=""
    if [[ "$arch" == "aarch64" && "$RPI5" == "true" ]]; then
        features_arg="--features rpi5"
    elif [[ "$arch" == "aarch64" && "$RASPI4B" == "true" ]]; then
        features_arg="--features raspi4b"
    elif [[ "$arch" == "x86_64" && "$NVIDIA" == "true" ]]; then
        build_openrm
        features_arg="--features nvidia"
    fi
    # Kconfig: .config (or the target's defconfig) -> extra cargo features.
    local kc_feats
    kc_feats="$(kconfig_features "$arch")"
    if [[ "$arch" == "x86_64" ]]; then
        local kml="$ROOT_DIR/target/kconfig-$arch/kmod-list"
        if [[ "$NVIDIA" == "true" ]]; then
            # --nvidia is NVIDIA=y: a .config's NVIDIA=m must not also stage the module.
            [[ -f "$kml" ]] && sed -i.bak '/^nvidia$/d' "$kml" && rm -f "$kml.bak"
            kc_feats="$(printf '%s' "$kc_feats" | tr ',' '\n' | grep -vx 'mod-nvidia' | paste -sd, -)"
        elif [[ ",$kc_feats," == *",nvidia,"* ]] || { [[ -f "$kml" ]] && grep -qx nvidia "$kml"; }; then
            # CONFIG_NVIDIA=y (kernel feature) or =m (nvidia.kmod): both link libnvrm.a.
            build_openrm
        fi
    fi
    if [[ -n "$kc_feats" ]]; then
        local have="${features_arg#--features }" f
        local -a all=()
        [[ -n "$have" ]] && all+=("$have")
        IFS=',' read -r -a kcf <<< "$kc_feats"
        for f in "${kcf[@]}"; do [[ ",$have," == *",$f,"* ]] || all+=("$f"); done
        if [[ ${#all[@]} -gt 0 ]]; then features_arg="--features $(IFS=,; echo "${all[*]}")"; fi
    fi
    mkdir -p "target/final-$arch"

    # The standard (Limine) and the direct-boot kernel: one compile and one fat LTO, linked with two linker scripts.
    local direct_linker="$ROOT_DIR/linkers/$arch-direct.ld"
    if [[ "$arch" == "aarch64" && "$RPI5" == "true" ]]; then
        # Derive the RPi5 direct-boot linker from the generic one so the two
        # cannot drift: KERNEL_PHYS is the only line that differs.
        #
        # The generic 0x40080000 is QEMU virt's RAM base, not a Pi address. On
        # real hardware the VideoCore does the file loading and reaches only low
        # memory, so a kernel_address up at 1GiB is refused before the file is
        # even read -- the firmware log shows the "Loading 'kernel.img' to ..."
        # line with no matching "Read kernel.img bytes ..." completion, and then
        # nothing at all. 0x200000 is where the firmware loads its own kernel.
        direct_linker="$ROOT_DIR/target/aarch64-direct-rpi5.ld"
        sed 's/^KERNEL_PHYS = .*/KERNEL_PHYS = 0x00200000;/' \
            "$ROOT_DIR/linkers/aarch64-direct.ld" > "$direct_linker.new"
        # an unchanged script keeps its time: cargo links again when it changes
        if cmp -s "$direct_linker.new" "$direct_linker"; then rm -f "$direct_linker.new"; else mv -f "$direct_linker.new" "$direct_linker"; fi
    fi
    echo "  Building standard + direct-boot kernel..."
    local rel="$target_root_std/$target_triple/release" direct ldsum
    ldsum="$(kernel_ld_sum "$linker" "$direct_linker")"
    kernel_cargo "$target_root_std" "$features_arg" "$linker" "$direct_linker"
    if ! direct="$(second_kernel "$rel" "$ldsum")"; then
        # cargo found its own output fresh, but the second kernel is gone (someone cleaned up): link again
        rm -f "$rel"/deps/kernel-* "$rel/kernel"
        kernel_cargo "$target_root_std" "$features_arg" "$linker" "$direct_linker"
        direct="$(second_kernel "$rel" "$ldsum")" || { echo "❌ $arch: no direct-boot kernel beside $rel/kernel" >&2; return 1; }
    fi

    local ktag="${LEANDROS_KERNEL_TAG:-}"
    if [[ -z "$ktag" ]]; then
        ktag="$(python3 "$ROOT_DIR/scripts/kernel-tag.py" pick "$rel/kernel" "$target_root_std/build-tag.json" "$KTAG_REV" "$KTAG_TIME")"
        [[ "$arch" == "aarch64" && "$RPI5" == "true" && "${RPI5_USBROOT:-}" == "1" ]] && ktag="$ktag-usbroot"
    fi
    echo "  build tag: $ktag"
    # Loadable modules: their sources go into the build-id, which names their directory (see kernel-tag.py).
    local mods=""
    if [[ -s "$ROOT_DIR/target/kconfig-$arch/kmod-list" || -n "${KMOD_EXTRA:-}" || "${KMOD_TEST:-}" == 1 ]]; then
        mods="$("$ROOT_DIR/scripts/kmod/digest.sh" "$arch")"
    fi
    echo "$mods" > "$ROOT_DIR/target/kconfig-$arch/module-digest"   # compared again after the modules are built
    python3 "$ROOT_DIR/scripts/kernel-tag.py" set "$rel/kernel" "target/final-$arch/kernel" "$ktag" "$mods"
    python3 "$ROOT_DIR/scripts/kernel-tag.py" set "$direct" "target/final-$arch/kernel-direct" "$ktag" "$mods"
    check_stack_frames "target/final-$arch/kernel" "$arch"   # the direct kernel has the same functions

    # Optional KVM sibling (BUILD_KVM_SIBLING=1, aarch64): the same direct
    # kernel plus the drv-kvm feature, left next to the default one as
    # kernel-direct-kvm. mkfs-f2fs-populated.py ships it as /boot/kexec-kvm so
    # kexecel2test.py can chain non-KVM <-> KVM kernels in one image.
    if [[ "$arch" == "aarch64" && "${BUILD_KVM_SIBLING:-0}" == "1" && ",$features_arg," != *drv-kvm* ]]; then
        echo "  Building KVM sibling direct-boot kernel..."
        local target_root_kvm="target/build-$arch-direct-kvm"
        local kvm_features_arg="--features drv-kvm"
        [[ -n "$features_arg" ]] && kvm_features_arg="$features_arg,drv-kvm"
        mkdir -p "$target_root_kvm"
        kernel_cargo "$target_root_kvm" "$kvm_features_arg" "$direct_linker"
        python3 "$ROOT_DIR/scripts/kernel-tag.py" set "$target_root_kvm/$target_triple/release/kernel" "target/final-$arch/kernel-direct-kvm" "$ktag" "$mods"
    else
        rm -f "target/final-$arch/kernel-direct-kvm"
    fi

    # Generate flat binary and 32-bit ELF for direct boot
    local sysroot
    sysroot=$(rustc --print sysroot)
    local host
    host=$(rustc -vV | grep host | cut -d' ' -f2)
    # The llvm-tools rustup component installs this binary under two different
    # names depending on the toolchain: `llvm-objcopy` on some, `rust-objcopy`
    # on others (aarch64-apple-darwin nightly ships only the latter). Probe for
    # both rather than assuming, then fall back to anything on PATH.
    local objcopy=""
    for cand in "$sysroot/lib/rustlib/$host/bin/llvm-objcopy" \
                "$sysroot/lib/rustlib/$host/bin/rust-objcopy" \
                "$(command -v llvm-objcopy 2>/dev/null)" \
                "$(command -v rust-objcopy 2>/dev/null)"; do
        if [[ -n "$cand" && -x "$cand" ]]; then objcopy="$cand"; break; fi
    done

    if [[ -n "$objcopy" ]]; then
        "$objcopy" -O binary "target/final-$arch/kernel-direct" "target/final-$arch/kernel-direct.bin"
        echo "  Flat binary generated: target/final-$arch/kernel-direct.bin"
        if [[ "$arch" == "x86_64" ]]; then
            "$objcopy" -O elf32-i386 "target/final-$arch/kernel-direct" "target/final-$arch/kernel-direct-32.elf"
            echo "  32-bit ELF generated: target/final-$arch/kernel-direct-32.elf"
        fi
    else
        # Delete rather than leave behind. A stale kernel-direct.bin is worse
        # than a missing one: scripts/prepare-rpi5-sdcard.sh and
        # scripts/deploy-rpi5.sh both only test that the file *exists*, so an
        # image left over from an earlier build would be flashed to hardware
        # without complaint while this warning scrolls past in the build log.
        rm -f "target/final-$arch/kernel-direct.bin" "target/final-$arch/kernel-direct-32.elf"
        echo "⚠️  No objcopy found (tried llvm-objcopy and rust-objcopy in $sysroot/lib/rustlib/$host/bin and on PATH)."
        echo "⚠️  Skipping flat binary generation; removed any stale target/final-$arch/kernel-direct.bin."
        echo "⚠️  Install it with: rustup component add llvm-tools"
    fi
}

# Function to convert raw image to VDI
convert_to_vdi() {
    local arch="$1"
    local raw_image="leandros-limine-$arch.img"
    local vdi_image="leandros-limine-$arch.vdi"
    if command -v VBoxManage &> /dev/null; then
        rm -f "$vdi_image"
        VBoxManage convertfromraw "$raw_image" "$vdi_image" --format VDI >/dev/null 2>&1
    fi
}

# Function to create disk image
create_disk_image() {
    local arch="$1"
    local limine_dir="$2"
    local image_name="leandros-limine-$arch.img"
    echo "💽 Creating $arch disk image..."
    rm -f "$image_name"
    truncate -s 512M "$image_name"   # sparse: zero space costs no disk blocks
    # GPT written in Python on every host: macOS sgdisk calls a system-wide sync(2)
    # that hangs when any other write on the host is stuck.
    python3 scripts/sparseimg.py gpt "$image_name"
    local temp_fat="temp_fat_$arch.img"
    rm -f "$temp_fat"
    mkfs.fat -C "$temp_fat" 491520 -F 32 -n LEANDROS >/dev/null 2>&1
    mmd -i "$temp_fat" ::/EFI ::/EFI/BOOT ::/boot ::/boot/limine
    
    local boot_efi
    boot_efi=$([[ "$arch" == "aarch64" ]] && echo "BOOTAA64.EFI" || echo "BOOTX64.EFI")
    mcopy -oi "$temp_fat" "$limine_dir/$boot_efi" ::/EFI/BOOT/"$boot_efi"
    mcopy -oi "$temp_fat" "$limine_dir/limine-bios.sys" ::/boot/limine/limine-bios.sys
    mcopy -oi "$temp_fat" "$limine_dir/limine-bios.sys" ::/limine-bios.sys
    mcopy -oi "$temp_fat" "target/final-$arch/kernel" ::/kernel.elf
    # Use uncompressed for now as our simple parser doesn't handle .gz
    mcopy -oi "$temp_fat" "initrd-$arch.cpio" ::/initrd.gz
    # The QEMU boot image names its root volume by label (the f2fs label
    # mkfs-f2fs-populated.py writes), so extra virtio disks a test adds
    # cannot reorder which disk becomes /dev/root. Only this image's copy:
    # write-usb.sh adds root=PARTUUID= to the stick's copy of the repo file.
    local qemu_conf="limine-qemu-$arch.conf"
    awk '{ print } /^[ \t]*path:.*kernel/ && !done { print "\tcmdline: root=LABEL=leandros-root"; done = 1 }' \
        limine/limine.conf > "$qemu_conf"
    grep -q "root=LABEL=leandros-root" "$qemu_conf" || { echo "limine.conf: no kernel path line" >&2; exit 1; }
    mcopy -oi "$temp_fat" "$qemu_conf" ::/limine.conf
    rm -f "$qemu_conf"
    # The remote-debug key (laptop-remote-debug skill): `espctl boot` imports
    # ::/leandros/authorized_keys as root's key, so ssh into a QEMU guest
    # works without copying it in by hand. LEANDROS_REMOTE_KEY overrides.
    local remote_pub="${LEANDROS_REMOTE_KEY:-$HOME/.ssh/leandros_remote}.pub"
    if [[ -f "$remote_pub" ]]; then
        mmd -i "$temp_fat" ::/leandros
        mcopy -oi "$temp_fat" "$remote_pub" ::/leandros/authorized_keys
    fi
    
    python3 scripts/sparseimg.py inject "$image_name" "$temp_fat" $((2048 * 512))
    rm -f "$temp_fat"
    
    if [[ "$arch" == "x86_64" ]]; then
        if [[ ! -x "$limine_dir/limine" ]]; then   # the binary release has its source only; step() sees the tool appear
            echo "  no $limine_dir/limine: $image_name boots with UEFI only"
        elif ! "$limine_dir/limine" bios-install "$image_name" >/dev/null 2>&1; then
            echo "⚠️  limine bios-install failed: $image_name boots with UEFI only"
            [[ -z "${STEP_NAME:-}" ]] || : > "$ROOT_DIR/target/steps/$STEP_NAME.failed"
        fi
    fi

    convert_to_vdi "$arch"
}

# Function to build doomgeneric
build_doom() {
    local arch="$1"
    echo "🎮 Building $arch doomgeneric..."
    local doom_dir="$(sibling_dir doomgeneric)"
    if [[ ! -d "$doom_dir" ]]; then
        echo "⚠️  doomgeneric source not found at $doom_dir, skipping"
        return 0
    fi

    # doomgeneric is a shared, non-git sibling checkout: `../doomgeneric`
    # resolves to the SAME physical directory from every worktree of this
    # repo on a machine. Vendor the OBJDIR/atomic-link Makefile.leandros
    # (scripts/vendor/doomgeneric/Makefile.leandros) into that shared
    # checkout whenever it differs, so every worktree — and every machine,
    # the next time it runs build-all.sh — picks up the collision fix instead
    # of only the one checkout someone hand-edited. Idempotent: skipped once
    # the sibling already matches, so it doesn't perturb mtimes/incremental
    # state on every build. See artifacts/notes/lane-buildobj-2026-09-24.md.
    # The same goes for the LeandrOS platform sources kept there (the SDL shim
    # and the Wayland client it includes): every file in the vendor directory
    # is the source of truth for its namesake in the sibling.
    local vendored
    for vendored in "$ROOT_DIR"/scripts/vendor/doomgeneric/*; do
        [[ -f "$vendored" ]] || continue
        local name; name="$(basename "$vendored")"
        if ! cmp -s "$vendored" "$doom_dir/$name" 2>/dev/null; then
            echo "  Updating $doom_dir/$name from vendored copy..."
            cp "$vendored" "$doom_dir/$name"
        fi
    done

    # Per-worktree, per-arch object directory, and no shared `make clean`:
    # two worktrees (or two arches) building concurrently against this one
    # shared sibling never read or clobber each other's .o files. The final
    # doom-$arch binary is still a shared, fixed path (mkfs-f2fs-populated.py
    # reads it by that name), but Makefile.leandros now links it atomically
    # (temp name + mv), so a concurrent reader never sees a torn file.
    # make does not see another compiler, so its version is part of the name.
    local cv objdir
    cv="$( (clang --version; ld.lld --version) 2>/dev/null | cksum | cut -d' ' -f1)"
    objdir="$doom_dir/.obj-$(basename "$ROOT_DIR")-$arch-$cv"
    (
        cd "$doom_dir" || exit 1
        make -f Makefile.leandros ARCH="$arch" LEANDROS_ROOT="$ROOT_DIR" OBJDIR="$objdir" \
            DOOM_BIN="$objdir/doom-$arch"
    ) || return 1
    # The image takes DOOM from this worktree (mkfs-f2fs-populated.py prefers
    # target/doom/), never from the shared ../doomgeneric/doom-$arch, which
    # whichever tree linked last owns. See Makefile.leandros on DOOM_BIN.
    mkdir -p "$ROOT_DIR/target/doom"
    if [[ "$arch" == "x86_64" ]]; then
        # C callers pass doubles in xmm0; every float-ABI symbol DOOM links
        # must read SSE registers, or DOOM's synth computes garbage and clips.
        python3 "$ROOT_DIR/scripts/check-c-float-abi.py" "$objdir/doom-$arch" || return 1
    fi
    cp -f "$objdir/doom-$arch" "$ROOT_DIR/target/doom/doom-$arch"
}

# Function to build floattest: a C program linked against libleandros_libc.a
# exactly like DOOM, which checks every float-taking libc entry point and
# compiler-rt float builtin plus printf("%f") (lane floatabi). FLOATTEST_LIBC
# overrides the archive (e.g. to show the soft-float one failing).
build_floattest() {
    local arch="$1"
    local libc
    if [[ "$arch" == "x86_64" ]]; then
        libc="$ROOT_DIR/userland/target/x86_64-unknown-leandros/release/libleandros_libc.a"
    else
        libc="$ROOT_DIR/userland/target/aarch64-unknown-none/release/libleandros_libc.a"
    fi
    libc="${FLOATTEST_LIBC:-$libc}"
    local out="$ROOT_DIR/target/floattest"
    mkdir -p "$out"
    local lld
    lld=$(find "$(rustc --print sysroot)" -name rust-lld | head -n 1)
    echo "🧮 Building $arch floattest..."
    DENIED_CC=clang cc_denied --target="$arch-unknown-none" -ffreestanding -nostdlib -fno-stack-protector -static -O2 \
        -c "$ROOT_DIR/userland/floattest-c/floattest.c" -o "$out/floattest-$arch.o" || return 1
    "$lld" -flavor gnu -static -nostdlib -o "$out/floattest-$arch" "$out/floattest-$arch.o" "$libc" || return 1
    if [[ "$arch" == "x86_64" && -z "${FLOATTEST_LIBC:-}" ]]; then
        python3 "$ROOT_DIR/scripts/check-c-float-abi.py" "$out/floattest-$arch" || return 1
    fi
}

# memcpybench: a C program linked against libleandros_libc.a like DOOM that
# times a 256000-byte frame copy into a MAP_SHARED memfd (lane shmslow).
build_memcpybench() {
    local arch="$1"
    local libc
    if [[ "$arch" == "x86_64" ]]; then
        libc="$ROOT_DIR/userland/target/x86_64-unknown-leandros/release/libleandros_libc.a"
    else
        libc="$ROOT_DIR/userland/target/aarch64-unknown-none/release/libleandros_libc.a"
    fi
    local out="$ROOT_DIR/target/memcpybench"
    mkdir -p "$out"
    local lld
    lld=$(find "$(rustc --print sysroot)" -name rust-lld | head -n 1)
    DENIED_CC=clang cc_denied --target="$arch-unknown-none" -ffreestanding -nostdlib -fno-stack-protector -static -O2 \
        -fno-builtin -c "$ROOT_DIR/userland/memcpybench-c/memcpybench.c" -o "$out/memcpybench-$arch.o" || return 1
    "$lld" -flavor gnu -static -nostdlib -o "$out/memcpybench-$arch" "$out/memcpybench-$arch.o" "$libc" || return 1
}

# A per-port build failure is fatal: exit non-zero naming the port. Ports that
# may legitimately fail on a given machine are listed explicitly in
# LEANDROS_OPTIONAL_PORTS (comma separated port names, e.g. "cosmic-apps");
# those only warn. Nothing is skipped silently.
port_failed() {
    local port="$1" arch="$2" why="$3"
    case ",${LEANDROS_OPTIONAL_PORTS:-}," in
        *",$port,"*)
            echo "⚠️  port $port FAILED for $arch ($why); allowed by LEANDROS_OPTIONAL_PORTS"
            [[ -z "${STEP_NAME:-}" ]] || : > "$ROOT_DIR/target/steps/$STEP_NAME.failed"   # step() records no success
            return 0 ;;
    esac
    echo "❌❌ build-all: port '$port' FAILED for $arch ($why)." >&2
    echo "     Fix it, or list it in LEANDROS_OPTIONAL_PORTS=$port to build without it." >&2
    exit 1
}

# Shared tail of the container-staged ports (Firefox, the portal, PipeWire):
# run ports/<name>/build.sh when a container tool ANSWERS (a bounded probe,
# scripts/container-lib.sh: podman first, `info` must reply within
# LEANDROS_CT_TIMEOUT=20 s, probed once per build-all run). When none does, or
# the staging run fails, reuse a previously packaged tree: the worktree's own
# out/<arch>, else the main checkout's, else $LEANDROS_ARTIFACTS/<name>-out/.
# With none of those, stop the build loudly -- an image silently missing its
# audio stack or portal is worse than a clear error -- unless
# LEANDROS_SKIP_<VAR>=1 says to build without it.
# shellcheck source=container-lib.sh
source "$ROOT_DIR/scripts/container-lib.sh"
stage_container_port() {
    local port="$1" arch="$2" name="$3" label="$4" var="$5"
    if leandros_pick_alpine; then
        echo "  Alpine backend: $ALPINE_BACKEND ($ALPINE_TOOL)"
        if "$port/build.sh" "$arch"; then
            leandros_port_record "$port" "$arch"
            return 0
        fi
        echo "⚠️  $label $arch staging failed"
    else
        echo "⚠️  no usable Alpine backend for $label: $ALPINE_WHY"
    fi
    if leandros_port_reuse "$port" "$arch" "$name"; then
        # Reuse only a PROVABLY current tree (stamp newer than every source and
        # patch of the port). A stale one is what shipped an old PipeWire sink.
        local rv="LEANDROS_${var}_REBUILD"
        if [[ "${!rv:-0}" != 1 ]] && leandros_port_fresh "$port" "$arch"; then
            echo "  $label $arch: previously packaged tree $port/out/$arch is up to date"
            return 0
        fi
        if [[ "${LEANDROS_ALLOW_STALE_PORTS:-0}" == 1 ]]; then
            echo "⚠️  $label $arch: reusing a STALE tree $port/out/$arch (LEANDROS_ALLOW_STALE_PORTS=1)"
            return 0
        fi
        echo "❌❌ $label $arch needs a container build but $port/out/$arch is OLDER than"
        echo "     the port sources/patches, and no working podman/docker could rebuild it."
        echo "     Start the container tool, or set LEANDROS_ALLOW_STALE_PORTS=1 to ship the"
        echo "     stale tree knowingly, or LEANDROS_SKIP_$var=1 to build without $label."
        return 1
    fi
    echo "❌❌ $label $arch cannot be staged: no working podman/docker and no"
    echo "     previously packaged tree (looked in $port/out/$arch, the main"
    echo "     checkout's ports/$name/out/$arch and"
    echo "     ${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}/$name-out/$arch)."
    echo "     Fix the container tool, copy a packaged tree there, or rerun with"
    echo "     LEANDROS_SKIP_$var=1 to build an image without $label."
    return 1
}

# Function to stage the desktop portal (org.freedesktop.portal.Desktop)
#
# ports/portal/build.sh: Alpine 3.24's prebuilt xdg-desktop-portal frontend and
# permission store (container, like Firefox) plus xdg-desktop-portal-cosmic
# cross-built on the host from the pinned ../cosmic-epoch checkout (needs the
# m6-session-bins toolchain; LEANDROS_PORTAL_BACKEND=<file> supplies a prebuilt
# one on machines without it). mkfs overlays ports/portal/out/<arch>/ when it
# exists. A failure falls back to a previously packaged tree (see
# stage_container_port). Skipped while out/<arch>/.stamp is newer than
# the port sources; LEANDROS_PORTAL_REBUILD=1 forces it, LEANDROS_SKIP_PORTAL=1
# skips it.
build_portal() {
    local arch="$1"
    if [[ "$COSMIC_FROM_SOURCE" != 1 ]]; then
        echo "🚪 xdg-desktop-portal(-cosmic) come from the Alpine lock (xdg-desktop-portal-leandros, cosmic-leandros); skipping ports/portal"
        # nothing of ports/portal ships in this mode: drop any staged/old tree (mkfs overlays ports/portal/out/<arch>) and
        # leave a fresh empty stamp so the farm's portstage check does not read the skipped port as a stale tree
        rm -rf "$ROOT_DIR/ports/portal/out/$arch"
        mkdir -p "$ROOT_DIR/ports/portal/out/$arch" && touch "$ROOT_DIR/ports/portal/out/$arch/.stamp"
        return 0
    fi
    echo "🚪 Staging $arch xdg-desktop-portal..."
    if [[ "${LEANDROS_SKIP_PORTAL:-0}" == 1 ]]; then
        echo "⚠️  LEANDROS_SKIP_PORTAL=1, skipping"
        return 0
    fi
    local port="$ROOT_DIR/ports/portal"
    local stamp="$port/out/$arch/.stamp"
    if [[ "${LEANDROS_PORTAL_REBUILD:-0}" != 1 && -f "$stamp" ]] \
       && leandros_port_fresh "$port" "$arch"; then
        echo "  up to date ($port/out/$arch)"
        return 0
    fi
    CARGO_BUILD_WARNINGS=allow stage_container_port "$port" "$arch" portal "the portal" PORTAL   # other people's code
}

# Function to stage GStreamer (ports/gstreamer): Alpine 3.24 gstreamer (Alpine release of the image lock) +
# plugins + gst-libav + PipeWire plugin for cosmic-player. Same rules as PipeWire;
# LEANDROS_GSTREAMER_REBUILD=1 forces it, LEANDROS_SKIP_GSTREAMER=1 skips it.
build_gstreamer() {
    local arch="$1"
    echo "🎞  Staging $arch GStreamer..."
    if [[ "${LEANDROS_SKIP_GSTREAMER:-0}" == 1 ]]; then
        echo "⚠️  LEANDROS_SKIP_GSTREAMER=1, skipping"
        return 0
    fi
    local port="$ROOT_DIR/ports/gstreamer"
    local stamp="$port/out/$arch/.stamp"
    if [[ "${LEANDROS_GSTREAMER_REBUILD:-0}" != 1 && -f "$stamp" ]] \
       && leandros_port_fresh "$port" "$arch"; then
        echo "  up to date ($port/out/$arch)"
        # ports/gstreamer/build.sh merges its -dev tree into the m3 cross sysroot only on a
        # rebuild; an out/ seeded from another checkout, or a fresh artifacts dir, would leave
        # cosmic-player without glib-2.0.pc. Same no-clobber merge, here on the fresh path.
        local sys="${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}/m3-gl-stack/sysroot-$arch"
        if [[ -d "$port/out/$arch.sysroot" && -d "$sys" && ! -f "$sys/usr/lib/pkgconfig/gstreamer-1.0.pc" ]]; then
            leandros_sysroot_merge "$port/out/$arch.sysroot" "$sys" && echo "  sysroot merged into $sys"
        fi
        return 0
    fi
    stage_container_port "$port" "$arch" gstreamer GStreamer GSTREAMER
}

# Function to stage libflatpak (ports/libflatpak): Alpine 3.24 flatpak's libflatpak.so.0
# + closure for cosmic-store's `flatpak` feature, plus its -dev tree merged into the
# cross sysroot. Same rules as GStreamer; LEANDROS_LIBFLATPAK_REBUILD=1 forces it,
# LEANDROS_SKIP_LIBFLATPAK=1 skips it (cosmic-store then needs the feature removed).
build_libflatpak() {
    local arch="$1"
    echo "📦 Staging $arch libflatpak..."
    if [[ "${LEANDROS_SKIP_LIBFLATPAK:-0}" == 1 ]]; then
        echo "⚠️  LEANDROS_SKIP_LIBFLATPAK=1, skipping"
        return 0
    fi
    local port="$ROOT_DIR/ports/libflatpak"
    local stamp="$port/out/$arch/.stamp"
    if [[ "${LEANDROS_LIBFLATPAK_REBUILD:-0}" != 1 && -f "$stamp" ]] \
       && leandros_port_fresh "$port" "$arch"; then
        echo "  up to date ($port/out/$arch)"
        local sys="${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}/m3-gl-stack/sysroot-$arch"
        if [[ -d "$port/out/$arch.sysroot" && -d "$sys" && ! -f "$sys/usr/lib/pkgconfig/flatpak.pc" ]]; then
            leandros_sysroot_merge "$port/out/$arch.sysroot" "$sys" && echo "  sysroot merged into $sys"
        fi
        return 0
    fi
    stage_container_port "$port" "$arch" libflatpak libflatpak LIBFLATPAK
}

# Function to stage PipeWire + WirePlumber (ports/pipewire)
#
# Alpine 3.24's prebuilt pipewire + wireplumber (container, like the
# portal), plus leandros-snd-sink (the virtio-sound Audio/Sink) compiled in the
# same container. mkfs overlays ports/pipewire/out/<arch>/ when it exists, and
# its real libpipewire then replaces the inert stub. A failure falls back to a
# previously packaged tree (see stage_container_port). Skipped while out/<arch>/.stamp is newer than the port sources;
# LEANDROS_PIPEWIRE_REBUILD=1 forces it, LEANDROS_SKIP_PIPEWIRE=1 skips it.
build_pipewire() {
    local arch="$1"
    echo "🔊 Staging $arch PipeWire..."
    if [[ "${LEANDROS_SKIP_PIPEWIRE:-0}" == 1 ]]; then
        echo "⚠️  LEANDROS_SKIP_PIPEWIRE=1, skipping"
        return 0
    fi
    local port="$ROOT_DIR/ports/pipewire"
    local stamp="$port/out/$arch/.stamp"
    if [[ "${LEANDROS_PIPEWIRE_REBUILD:-0}" != 1 && -f "$stamp" ]] \
       && leandros_port_fresh "$port" "$arch"; then
        echo "  up to date ($port/out/$arch)"
        return 0
    fi
    stage_container_port "$port" "$arch" pipewire PipeWire PIPEWIRE
}

# Function to fetch the vanilla Alpine packages (ports/alpine/<arch>.lock):
# firefox, git, ripgrep, dosfstools, xfsprogs, musl, apk-tools, ... Offline
# when the cache (~/.cache/leandros/apk) is warm; mkfs requires it.
build_alpine_pkgs() {
    local arch="$1"
    echo "📦 Fetching $arch Alpine packages (lock)..."
    python3 "$ROOT_DIR/scripts/alpine-lock.py" fetch "$arch" || exit 1
    # Device firmware blobs (iwlwifi, Intel BT, i915, r8169, CYW43455) from Alpine's linux-firmware-* packages.
    python3 "$ROOT_DIR/scripts/alpine_firmware.py" fetch "$arch" || exit 1
}

# GPU test tools (/bin/gpuprobe, es31test, vkprobe), cross-built against the locked mesa-leandros -dev tree.
build_gputests() {
    local arch="$1"
    ./ports/gputests/build.sh "$arch" || exit 1
}

# Function to stage apk-tools (ports/apk)
#
# Alpine 3.24's statically linked apk.static, the alpine-sysroot wrapper, the
# Alpine keys/repositories and a CA bundle, fetched once into
# ~/.cache/leandros/apk (LEANDROS_APK_CACHE) and unpacked with tar -- no
# container. They let a build running INSIDE LeandrOS stage an Alpine root
# where the host build uses podman/docker (scripts/container-lib.sh, local
# backend). Skipped while out/<arch>/.stamp is newer than the port sources;
# LEANDROS_SKIP_APK=1 skips it. A fetch failure (offline) is a warning: the
# image just ships without apk.static.
build_apk() {
    local arch="$1"
    echo "📦 Staging $arch apk-tools..."
    if [[ "${LEANDROS_SKIP_APK:-0}" == 1 ]]; then
        echo "⚠️  LEANDROS_SKIP_APK=1, skipping"
        return 0
    fi
    local port="$ROOT_DIR/ports/apk"
    local stamp="$port/out/$arch/.stamp"
    if [[ -f "$stamp" ]] \
       && leandros_port_fresh "$port" "$arch"; then
        echo "  up to date ($port/out/$arch)"
    else
        "$port/build.sh" "$arch" || port_failed apk "$arch" "apk-tools staging; the image would ship without apk.static"
    fi
    # The image's libc is the locked Alpine musl .apk; fail the build if its
    # exported ABI drifted from the golden list.
    "$ROOT_DIR/scripts/musl/alpine-parity.sh" "$arch" || exit 1
}

# Extra rustflag for the musl programs built in SHARED sibling checkouts (../coreutils, ../bottom-leandros, ../brush,
# ../disks-rs). Cargo does not see a changed libc.a/crt*.o/linker, and sysroot_guard.py cannot wipe a target dir other
# trees are building in. Rustflags are part of cargo's fingerprint, so naming the sysroot there relinks them when it changes.
sysroot_cfg() { # <arch>
    local h; h="$(python3 -I "$ROOT_DIR/scripts/toolchain/sysroot_guard.py" hash "$1")" || return 1
    echo "--cfg leandros_sysroot=\"$h\""
}

# Function to build bottom
# keep_sibling_program <arch> <program>: copy a program just linked in a sibling checkout to target/sibling/<arch>/.
# Every worktree builds in the siblings' one target directory, and cargo puts its own copy back at release/<program>
# on every build: the image took whatever another worktree had linked last.
keep_sibling_program() {
    local arch="$1" from="$2" out="$ROOT_DIR/target/sibling/$1"
    mkdir -p "$out" && cp -f "$from" "$out/.new-$(basename "$from")" && mv -f "$out/.new-$(basename "$from")" "$out/$(basename "$from")"
}

build_bottom() {
    local arch="$1"
    echo "📊 Building $arch bottom..."
    local bottom_dir="$(sibling_dir bottom-leandros)"
    if [[ ! -d "$bottom_dir" ]]; then
        echo "⚠️  bottom source not found at $bottom_dir, skipping"
        return 0
    fi
    local target_triple
    if [[ "$arch" == "aarch64" ]]; then
        target_triple="aarch64-unknown-linux-musl"
    else
        target_triple="x86_64-unknown-linux-musl"
    fi
    (
        cd "$bottom_dir" || exit 1
        RUSTFLAGS="-C linker=$TOOLS_DIR/linker-$arch-musl.sh -C link-self-contained=no $(sysroot_cfg "$arch")" \
        CARGO_BUILD_WARNINGS=allow cargo $PINNED_TOOLCHAIN build --target "$target_triple" --release &&
        keep_sibling_program "$arch" "target/$target_triple/release/btm"
    )

}

# Function to build uutils/coreutils (cat, ls, cp, mv, rm, ...)
build_coreutils() {
    local arch="$1"
    echo "🧰 Building $arch coreutils..."
    local coreutils_dir="$(sibling_dir coreutils)"
    if [[ ! -d "$coreutils_dir" ]]; then
        echo "⚠️  coreutils source not found at $coreutils_dir, skipping"
        return 0
    fi
    local target_triple
    if [[ "$arch" == "aarch64" ]]; then
        target_triple="aarch64-unknown-linux-musl"
    else
        target_triple="x86_64-unknown-linux-musl"
    fi
    local cc_var="CC_${target_triple//-/_}"
    local ar_var="AR_${target_triple//-/_}"
    (
        cd "$coreutils_dir" || exit 1
        # feat_os_unix_musl rather than the usual `unix`: it is upstream's own
        # musl set, which drops stdbuf (that util needs a cdylib, and a static
        # musl target cannot produce one).
        #
        # CC_<triple> points at the cc wrapper, not the linker wrapper, because
        # blake3 and oniguruma compile C/.S sources through cc-rs, and cc-rs
        # appends a --target spelling.
        #
        # AR_<triple> matters just as much: cc-rs otherwise defaults to the host
        # macOS ar, whose Mach-O-format archives ld.lld cannot read — the C
        # objects compile correctly and then every symbol in them comes back
        # undefined at link time.
        env "$cc_var=$TOOLS_DIR/cc-$arch-musl.sh" \
            "$ar_var=$TOOLS_DIR/ar-musl.sh" \
        RUSTFLAGS="-C linker=$TOOLS_DIR/linker-$arch-musl.sh -C link-self-contained=no $(sysroot_cfg "$arch")" \
        CARGO_BUILD_WARNINGS=allow cargo $PINNED_TOOLCHAIN build --target "$target_triple" --release \
            --no-default-features --features feat_os_unix_musl &&
        keep_sibling_program "$arch" "target/$target_triple/release/coreutils"
    )
}

# Function to build brush (bash-compatible shell)
build_brush() {
    local arch="$1"
    echo "🐚 Building $arch brush..."
    local brush_dir="${LEANDROS_BRUSH_DIR:-$(sibling_dir brush)}"
    if [[ ! -d "$brush_dir" ]]; then
        echo "⚠️  brush source not found at $brush_dir, skipping"
        return 0
    fi
    # brush's [patch.crates-io] points at the sibling ../crossterm fork; fail
    # here with the reason instead of deep inside cargo's resolver.
    if [[ ! -d "$(sibling_dir crossterm)" ]]; then
        echo "❌ sibling crossterm checkout not found at $(sibling_dir crossterm) (brush needs the CPR fork; see ports/brush/README.md)"
        return 1
    fi
    # The checkout must be the pinned brush (ports/brush/README.md): upstream
    # e46b4ae + ports/brush/patches. A Mac checkout that never got patch 0003
    # shipped a /bin/sh whose `cmd &` was still an unstarted in-process task
    # when the next command ran, so `daemon & exec session` dropped the daemon
    # (PipeWire missing from the session, aarch64 only because only the Mac
    # tree lagged). Check once per build; LEANDROS_BRUSH_UNCHECKED=1 builds an
    # off-pin tree anyway (local brush development).
    if [[ "${LEANDROS_BRUSH_UNCHECKED:-0}" != "1" && -z "${BRUSH_PIN_CHECKED:-}" ]]; then
        if ! "$ROOT_DIR/ports/brush/sync.sh" check "$brush_dir"; then
            echo "❌ $brush_dir is not the pinned brush. Run: ports/brush/sync.sh apply $brush_dir"
            echo "   (or set LEANDROS_BRUSH_UNCHECKED=1 to build it as it is)"
            return 1
        fi
        BRUSH_PIN_CHECKED=1
    fi
    local target_triple
    if [[ "$arch" == "aarch64" ]]; then
        target_triple="aarch64-unknown-linux-musl"
    else
        target_triple="x86_64-unknown-linux-musl"
    fi
    (
        cd "$brush_dir" || exit 1
        RUSTFLAGS="-C linker=$TOOLS_DIR/linker-$arch-musl.sh -C link-self-contained=no $(sysroot_cfg "$arch")" \
        CARGO_BUILD_WARNINGS=allow cargo $PINNED_TOOLCHAIN build -p brush-shell --target "$target_triple" --release &&
        keep_sibling_program "$arch" "target/$target_triple/release/brush"
    )
}

# Function to build spawnwedge — the musl thread/fork lock-handoff regression
# test (userland/spawnwedge). It cannot live in the userland workspace: that
# builds musl-linked no_std binaries, and this test must run musl's own
# pthread_create/fork/pthread_exit protocol, so it is a std/musl crate with
# its own build.sh, in the mold of ports/mkfs-fat. In-tree Rust, so a failure
# is fatal.
build_spawnwedge() {
    local arch="$1"
    echo "🧵 Building $arch spawnwedge..."
    if [[ ! -x "$ROOT_DIR/userland/spawnwedge/build.sh" ]]; then
        echo "⚠️  userland/spawnwedge not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/spawnwedge/build.sh" "$arch"
}

# Function to build killmt — kill -9 of a multithreaded process (userland/
# killmt). Same shape as spawnwedge: a std/musl crate with its own build.sh,
# because it needs musl's pthreads, fork() and waitpid(). In-tree Rust, so a
# failure is fatal.
build_killmt() {
    local arch="$1"
    echo "🔪 Building $arch killmt..."
    if [[ ! -x "$ROOT_DIR/userland/killmt/build.sh" ]]; then
        echo "⚠️  userland/killmt not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/killmt/build.sh" "$arch"
}

# Function to build mmapfixrace -- MAP_FIXED/MREMAP_FIXED over a big range must
# not expose a hole to a sibling thread's mmap (userland/mmapfixrace). Same shape
# as killmt.
build_mmapfixrace() {
    local arch="$1"
    echo "🧱 Building $arch mmapfixrace..."
    if [[ ! -x "$ROOT_DIR/userland/mmapfixrace/build.sh" ]]; then
        echo "⚠️  userland/mmapfixrace not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/mmapfixrace/build.sh" "$arch"
}

# Function to build nfstest -- the kernel's NFS client against a server of its own over loopback (userland/nfstest).
# Same shape as killmt.
build_nfstest() {
    local arch="$1"
    echo "🧱 Building $arch nfstest..."
    "$ROOT_DIR/userland/nfstest/build.sh" "$arch"
}

# Function to build tlbreuse -- adversarial use-after-unmap test for deferred TLB
# shootdown (userland/tlbreuse, plain C).
build_tlbreuse() {
    local arch="$1"
    echo "🧱 Building $arch tlbreuse..."
    "$ROOT_DIR/userland/tlbreuse/build.sh" "$arch"
}

# Function to build futextest -- futex keying, robust lists, PI hand-off,
# CLOCK_REALTIME restarts (userland/futextest, lane futex). Same shape as
# killmt: it needs musl's robust/pshared/PI mutexes.
build_futextest() {
    local arch="$1"
    echo "🔒 Building $arch futextest..."
    if [[ ! -x "$ROOT_DIR/userland/futextest/build.sh" ]]; then
        echo "⚠️  userland/futextest not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/futextest/build.sh" "$arch"
}

# Function to build pkttest -- AF_PACKET sockets (userland/pkttest). Same shape
# as futextest.
build_pkttest() {
    local arch="$1"
    echo "📦 Building $arch pkttest..."
    "$ROOT_DIR/userland/pkttest/build.sh" "$arch"
}

# Function to build schedstress -- scheduler stress test (userland/
# schedstress, lane percpu). Same shape as killmt.
build_schedstress() {
    local arch="$1"
    echo "🌀 Building $arch schedstress..."
    if [[ ! -x "$ROOT_DIR/userland/schedstress/build.sh" ]]; then
        echo "⚠️  userland/schedstress not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/schedstress/build.sh" "$arch"
}

# Function to build procmax — the process/task limits at the wall
# (userland/procmax). Same shape as killmt: a std/musl crate with its own
# build.sh. In-tree Rust, so a failure is fatal.
build_procmax() {
    local arch="$1"
    echo "🧮 Building $arch procmax..."
    if [[ ! -x "$ROOT_DIR/userland/procmax/build.sh" ]]; then
        echo "⚠️  userland/procmax not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/procmax/build.sh" "$arch"
}

# Function to build taskmaxtest -- kernel limits past the old desktop sizes
# (userland/taskmaxtest). Same shape as procmax.
build_taskmaxtest() {
    local arch="$1"
    echo "Building $arch taskmaxtest..."
    "$ROOT_DIR/userland/taskmaxtest/build.sh" "$arch"
}

# Function to build pidwraptest -- kernel.pid_max wrap (userland/pidwraptest).
build_pidwraptest() {
    local arch="$1"
    echo "Building $arch pidwraptest..."
    "$ROOT_DIR/userland/pidwraptest/build.sh" "$arch"
}

# Function to build oomtest -- memory exhaustion must not panic the kernel
# (userland/oomtest). Same shape as taskmaxtest.
build_oomtest() {
    local arch="$1"
    echo "Building $arch oomtest..."
    "$ROOT_DIR/userland/oomtest/build.sh" "$arch"
}

# Function to build fpostest -- the file position shared by threads and processes
# (userland/fpostest). Same shape as oomtest.
build_fpostest() {
    local arch="$1"
    echo "Building $arch fpostest..."
    "$ROOT_DIR/userland/fpostest/build.sh" "$arch"
}

# Function to build sockrace -- a socket closed while another thread uses it
# (userland/sockrace). Same shape as oomtest.
build_sockrace() {
    local arch="$1"
    echo "Building $arch sockrace..."
    "$ROOT_DIR/userland/sockrace/build.sh" "$arch"
}

# Function to build greetd-login -- start a desktop session from a root
# shell over greetd IPC (userland/greetdlogin). Same shape as procmax.
build_greetdlogin() {
    local arch="$1"
    echo "🔑 Building $arch greetd-login..."
    if [[ ! -x "$ROOT_DIR/userland/greetdlogin/build.sh" ]]; then
        echo "⚠️  userland/greetdlogin not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/greetdlogin/build.sh" "$arch"
}

# Function to build blanktest — Wayland frame callbacks while the outputs are
# powered off (userland/blanktest). Same shape as procmax.
build_blanktest() {
    local arch="$1"
    echo "🌑 Building $arch blanktest..."
    if [[ ! -x "$ROOT_DIR/userland/blanktest/build.sh" ]]; then
        echo "⚠️  userland/blanktest not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/blanktest/build.sh" "$arch"
}

# Function to build mintest -- COSMIC toplevel probe (list / minimize / restore) for
# the minimize session suite (userland/mintest). Same shape as blanktest.
build_mintest() {
    local arch="$1"
    echo "Building $arch mintest..."
    if [[ ! -x "$ROOT_DIR/userland/mintest/build.sh" ]]; then
        echo "userland/mintest not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/mintest/build.sh" "$arch"
}

# Function to build nmtest -- the NetworkManager client test (userland/nmtest,
# nmrs 3.4.0 + tokio) that drives leandros-sysbus networkmanager the way the
# COSMIC network applet does. Same shape as killmt.
build_nmtest() {
    local arch="$1"
    echo "📶 Building $arch nmtest..."
    if [[ ! -x "$ROOT_DIR/userland/nmtest/build.sh" ]]; then
        echo "⚠️  userland/nmtest not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/nmtest/build.sh" "$arch"
}

# Function to build claude-run — /bin/claude, the set-user-ID root launcher of
# the Claude Code CLI (userland/claude-run). Same shape as killmt.
build_claude_run() {
    local arch="$1"
    echo "🤖 Building $arch claude-run..."
    if [[ ! -x "$ROOT_DIR/userland/claude-run/build.sh" ]]; then
        echo "⚠️  userland/claude-run not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/claude-run/build.sh" "$arch"
}

# Function to build su and sudo -- sudo-rs (ports/sudo-rs), installed set-user-ID
# root as /bin/su and /bin/sudo. Same shape as claude-run; the build.sh fetches
# the pinned upstream into ports/sudo-rs/.work once and applies the patches.
build_sudo_rs() {
    local arch="$1"
    echo "🛡️  Building $arch sudo-rs (su, sudo)..."
    if [[ ! -x "$ROOT_DIR/ports/sudo-rs/build.sh" ]]; then
        echo "⚠️  ports/sudo-rs not found, skipping"
        return 0
    fi
    CARGO_BUILD_WARNINGS=allow "$ROOT_DIR/ports/sudo-rs/build.sh" "$arch"
    # pam_rundir.so: the XDG_RUNTIME_DIR session module su/sudo's pam.d names.
    ARCHES="$arch" "$ROOT_DIR/ports/pam-rundir/build.sh"
}

# Function to build mountopt -- mount(8) options, fstab and the flags in mountinfo (userland/mountopt).
# Same shape as killmt.
build_mountopt() {
    local arch="$1"
    echo "🧱 Building $arch mountopt..."
    "$ROOT_DIR/userland/mountopt/build.sh" "$arch"
}

# Function to build sudotest -- the su/sudo regression test (userland/sudotest).
# Same shape as killmt.
build_sudotest() {
    local arch="$1"
    echo "🧪 Building $arch sudotest..."
    if [[ ! -x "$ROOT_DIR/userland/sudotest/build.sh" ]]; then
        echo "⚠️  userland/sudotest not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/sudotest/build.sh" "$arch"
}

# Function to build sshd -- the SSH server (userland/sshd, russh + tokio),
# installed as /usr/sbin/sshd and started by init. Same shape as killmt.
build_sshd() {
    local arch="$1"
    echo "🔑 Building $arch sshd..."
    if [[ ! -x "$ROOT_DIR/userland/sshd/build.sh" ]]; then
        echo "⚠️  userland/sshd not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/sshd/build.sh" "$arch"
}

# Function to build espctl -- the ESP / kernel-slot tool (userland/espctl,
# fatfs), installed as /usr/sbin/espctl; init runs `espctl boot` once per boot
# and scripts/remote.py drives it over ssh. Same shape as sshd.
build_espctl() {
    local arch="$1"
    echo "🥾 Building $arch espctl..."
    if [[ ! -x "$ROOT_DIR/userland/espctl/build.sh" ]]; then
        echo "⚠️  userland/espctl not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/espctl/build.sh" "$arch"
}

# shadowfix -- pads short /etc/shadow records to nine fields (userland/shadowfix),
# installed as /usr/sbin/shadowfix; init runs it once per boot. Same shape as espctl.
build_shadowfix() {
    local arch="$1"
    echo "🛡️  Building $arch shadowfix..."
    if [[ ! -x "$ROOT_DIR/userland/shadowfix/build.sh" ]]; then
        echo "⚠️  userland/shadowfix not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/shadowfix/build.sh" "$arch"
}

# leandros-install -- the installer backend (userland/leandros-install),
# installed as /usr/sbin/leandros-install. Same shape as espctl.
build_leandros_install() {
    local arch="$1"
    echo "💿 Building $arch leandros-install..."
    if [[ ! -x "$ROOT_DIR/userland/leandros-install/build.sh" ]]; then
        echo "⚠️  userland/leandros-install not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/leandros-install/build.sh" "$arch"
}

# Function to build disktester — AerynOS's disks-rs end-to-end provisioning
# driver, which is what actually exercises the block layer: sparse file, loop
# device, GPT write, BLKPG partition sync, then mkfs.fat/mkfs.xfs on the
# resulting partition nodes. The checkout is a sibling repo and stays
# UNMODIFIED, so it is built exactly like brush: same pinned nightly, same musl
# linker wrapper, and skipped with a warning when it is not present.
build_disktester() {
    local arch="$1"
    echo "🧪 Building $arch disktester (disks-rs)..."
    local disks_dir="$(sibling_dir disks-rs)"
    if [[ ! -d "$disks_dir" ]]; then
        echo "⚠️  disks-rs source not found at $disks_dir, skipping"
        return 0
    fi
    local target_triple
    if [[ "$arch" == "aarch64" ]]; then
        target_triple="aarch64-unknown-linux-musl"
    else
        target_triple="x86_64-unknown-linux-musl"
    fi
    (
        cd "$disks_dir" || exit 1
        RUSTFLAGS="-C linker=$TOOLS_DIR/linker-$arch-musl.sh -C link-self-contained=no $(sysroot_cfg "$arch")" \
        CARGO_BUILD_WARNINGS=allow cargo $PINNED_TOOLCHAIN build -p disktester --target "$target_triple" --release --locked &&
        keep_sibling_program "$arch" "target/$target_triple/release/disktester"
    )
}

# grep/egrep/fgrep: userland/grep, a POSIX grep front end that runs /bin/rg.
build_grep() {
    local arch="$1"
    echo "🔎 Building $arch grep..."
    if [[ ! -x "$ROOT_DIR/userland/grep/build.sh" ]]; then
        echo "⚠️  userland/grep not found, skipping"
        return 0
    fi
    "$ROOT_DIR/userland/grep/build.sh" "$arch"
}

# Function to build the input-stack ABI shims (libseat, libudev). These are
# tracked C source (ports/input-stack/shims) that the image previously packed
# as a prebuilt blob from ~/code/leandros-artifacts/m4-input-ship because
# nothing in build-all.sh ever invoked the build script; wiring it in here
# closes that drift hole. Builds both arches in one call; degrades to a
# warning (not a failure) if the musl toolchain is unavailable, matching the other
# out-of-repo build dependencies below.
build_input_stack_shims() {
    echo "🔌 Building input-stack shims (libseat, libudev)..."
    # the arches whose musl toolchain this run set up (a stale sysroot of the other arch must not skip the step);
    # required: falling back to the old m4-input-ship libudev blob loses input hotplug
    LEANDROS_SHIMS_REQUIRED=1 ./ports/input-stack/build-shims.sh $_tc_arches
}


# Function to build + stage the D-Bus session package (busd, dbus-run-session,
# session.conf).
#
# Same job as build_input_stack_shims above and for the same reason: the image
# is packed from ~/code/leandros-artifacts/m5-session-ship/<arch>/, which is
# hand-synced and gitignored, so anything not regenerated from tracked source
# every build drifts away from the repo without saying so. It did — commit
# 84ec91a's .service activation sat in the repo and in no image for two days,
# and a boot test that only asked "does the desktop come up" called it green.
#
# A failure here stops the build (port_failed; LEANDROS_OPTIONAL_PORTS=busd,...
# opts a port out explicitly). There is also a hard gate downstream — mkfs-f2fs-populated.py's verify_dbus_staging() refuses to build
# an image whose staged payload is older than its source. Warn here, refuse
# there; never silent in either place.
stage_dbus_session() {
    local arch="$1"
    # One job per port (BUILD_JOBS>1 runs them concurrently; they are independent builds with their own
    # target dirs). busd then sysbus stay in one job: sysbus's .service files land in the busd package dir.
    echo "🚌 Building + staging D-Bus session package ($arch)..."
    local ship="${LEANDROS_M5_SHIP:-$HOME/code/leandros-artifacts/m5-session-ship}/$arch/usr"
    par_run port_busd_sysbus step "dbus-$arch" --own ports/sysbus/target --own ports/busd/.work/busd-0.5.0 --in ports/busd --in ports/dbus --crate ports/sysbus \
        --depinfo "ports/sysbus/target/$arch-unknown-linux-musl/release/*.d" \
        --out "$ship/libexec/busd" --out "$ship/bin/dbus-run-session" --out "$ship/share/dbus-1" \
        --out "$ship/libexec/leandros-sysbus" --out "$ship/libexec/leandros-pk-helper" --out "$ship/bin/busctl" --out "$ship/bin/pkcon" \
        -- _dbus_ports "$arch"
    # Alpine appstream snapshot for cosmic-store's PackageKit backend (kept when fresh or offline).
    par_run port_appstream _port_step appstream-alpine "$arch" "cosmic-store would list no Alpine apps"
    # COSMIC itself comes from Alpine/leandros-apk packages (ports/alpine/world: cosmic-leandros). The per-component
    # cross-builds below run only for LEANDROS_COSMIC_FROM_SOURCE=1 (the old m6-session-bins path, unchanged).
    if [[ "$COSMIC_FROM_SOURCE" == 1 ]]; then
        # The panel's Network applet (talks to `leandros-sysbus networkmanager`); needs the m6 cross toolchain.
        par_run port_applet_network _port_step cosmic-applet-network "$arch" "no Network applet"
        # The panel's Bluetooth applet (bluer -> libdbus-1 -> `leandros-sysbus bluez`).
        par_run port_applet_bluetooth _port_step cosmic-applet-bluetooth "$arch" "no Bluetooth applet"
        par_run port_applet_power _port_step cosmic-applet-power "$arch" "no Power applet"
        par_run port_cosmic_apps _port_step cosmic-apps "$arch" "no Files/Edit/Screenshot apps"
        par_run port_applets_panel _port_step cosmic-applets-panel "$arch" "no Time/Battery/Notifications/... applets"
    fi
    par_run port_installer _port_step leandros-installer "$arch" "no installer GUI"
    # (the kernel build runs since the start of this architecture's build, see the loop below)
    par_wait || exit 1
}
_port_step() { # <port> <arch> <what is lost on failure>
    local other=()   # other people's code: no word about its warnings
    case "$1" in
        sysbus|leandros-installer) ;;   # ours
        # the key of the COSMIC binary cache holds every CARGO_* variable: a new one would rebuild all of them
        cosmic-*) other=(env -u CARGO_UNSTABLE_WARNINGS -u CARGO_BUILD_WARNINGS) ;;
        *) other=(env CARGO_BUILD_WARNINGS=allow) ;;
    esac
    ${other[@]+"${other[@]}"} "./ports/$1/build.sh" "$2" || port_failed "$1" "$2" "$3"
}
_dbus_ports() {
    _port_step busd "$1" "the staged busd would be stale"
    _port_step sysbus "$1" "a .service file would name a binary that is not there"
}

# Main
download_limine "$LIMINE_VERSION"
LIMINE_DIR="$LIMINE_CACHE_DIR/limine-$LIMINE_VERSION-binary"

# The clang/lld musl toolchain (scripts/toolchain) backs the linker-*/cc-*/ar-musl
# wrappers every Rust port uses. mk-sysroot.sh is idempotent ("up to date" when
# the stamp matches), so a fresh host (the regress box) bootstraps itself here.
_tc_arches="aarch64 x86_64"; [[ "$ARCH" == "both" ]] || _tc_arches="$ARCH"
for _tc_arch in $_tc_arches; do
    ./scripts/toolchain/mk-sysroot.sh "$_tc_arch" || { echo "❌ musl toolchain setup failed for $_tc_arch" >&2; exit 1; }
done
# Cargo does not fingerprint libc.a/crt*.o/the linker wrappers: a changed sysroot leaves old musl
# binaries "Fresh". Drop the target/<triple> dirs whose stamp differs (scripts/toolchain/sysroot_guard.py).
for _tc_arch in aarch64 x86_64; do
    python3 -I ./scripts/toolchain/sysroot_guard.py wipe "$_tc_arch" "$ROOT_DIR" || { echo "❌ sysroot guard failed for $_tc_arch" >&2; exit 1; }
done

# The compilers and the sysroot are inputs of every step below and do not change from here on: looked at once.
unset LEANDROS_STEP_TOOLCHAIN   # not one from outside
LEANDROS_STEP_TOOLCHAIN="$(python3 "$ROOT_DIR/scripts/stepcache.py" toolchain)"
export LEANDROS_STEP_TOOLCHAIN

# --- per-phase timing; BUILD_JOBS>1 runs the independent per-arch builds concurrently (see par_run) ---
BUILD_T0=$SECONDS
rm -f "$ROOT_DIR/target/steps/audit-failed"
# Independent steps (the kernel, the ports of stage_dbus_session) run side by side: 2 jobs by default on a machine
# with at least 4 CPUs; BUILD_JOBS=1 restores the one-after-another order of the steps.
if [[ -z "${BUILD_JOBS:-}" ]]; then
    BUILD_JOBS=1
    [[ "$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)" -ge 4 ]] && BUILD_JOBS=2
fi
phase() { # <name> <cmd...>: run it, print its wall time (the status is the command's)
    local n=$1 t=$SECONDS; shift
    PHASE_CUR=$n
    # No `|| rc=$?` here: that context turns errexit OFF inside the whole function body, which
    # swallowed a failed cargo build (the rest of the function ran on and returned success).
    # With errexit live the first failing command aborts the build; the EXIT trap names $PHASE_CUR.
    "$@"
    echo "⏱ phase $n: $((SECONDS - t))s (rc=0, build total $((SECONDS - BUILD_T0))s)"
}
# step <name> <options> -- <cmd...>: run <cmd> unless its inputs and outputs are those of its last good run
# (scripts/stepcache.py has the options and the rules).
# --own DIR (repeatable) names a build directory only this step uses.
# LEANDROS_STEP_AUDIT=1 (Linux, suite stepaudit) empties the --own directories, runs every step under strace and fails
# the build at its end when a step read a file it does not declare: such a file could change without the step running again.
step() {
    local STEP_NAME="$1" opts=() own=(); shift
    while [[ "$1" != "--" ]]; do
        if [[ "$1" == --own ]]; then own+=("$2"); else opts+=("$1" "$2"); fi
        shift 2
    done
    shift
    if [[ "${LEANDROS_STEP_AUDIT:-}" == 1 ]]; then
        step_audit "$@"
        return
    fi
    if python3 "$ROOT_DIR/scripts/stepcache.py" check "$STEP_NAME" "${opts[@]}" -- "$@"; then return 0; fi
    LEANDROS_STEP_TRACE="$ROOT_DIR/target/steps/$STEP_NAME.trace" "$@"
    step_record
}
step_record() { # a failure the build goes on after (an optional port, limine bios-install) is no good run: try again next time
    if [[ -f "$ROOT_DIR/target/steps/$STEP_NAME.failed" ]]; then
        rm -f "$ROOT_DIR/target/steps/$STEP_NAME.failed"
        echo "  $STEP_NAME: not recorded, a part that may fail did"
    else
        python3 "$ROOT_DIR/scripts/stepcache.py" record "$STEP_NAME"
    fi
}
step_audit() {
    local d log="$ROOT_DIR/target/steps/$STEP_NAME.strace"
    for d in ${own[@]+"${own[@]}"}; do rm -rf "${ROOT_DIR:?}/$d"; done
    local LEANDROS_PORTS_CACHE="$ROOT_DIR/target/steps/ports-cache-$STEP_NAME"   # the shared build directories start empty too
    export LEANDROS_PORTS_CACHE
    rm -rf "$LEANDROS_PORTS_CACHE"
    LEANDROS_STEP_CACHE=0 python3 "$ROOT_DIR/scripts/stepcache.py" check "$STEP_NAME" "${opts[@]}" -- "$@" || true
    # the step is a function of this script: a new shell under strace gets the functions and variables of this one
    { declare -p | grep -vE '^declare -[-a-zA-Z]*r|^declare -[-a-zA-Z]* (BASH|FUNCNAME|DIRSTACK|GROUPS|PIPESTATUS|EPOCH|SECONDS|RANDOM|SRANDOM|LINENO|_=)'
      declare -f; echo 'set -eo pipefail; "$@"'; } > "$log.sh"
    LEANDROS_STEP_TRACE="$ROOT_DIR/target/steps/$STEP_NAME.trace" \
        strace -f --seccomp-bpf -qq -y -s 4096 -e signal=none -e trace=chdir,fchdir,clone,clone3,fork,vfork,open,openat,creat,execve,rename,renameat,renameat2,link,linkat,symlink,symlinkat,mkdir,mkdirat,stat,lstat,newfstatat,statx,access,faccessat,faccessat2,readlink,readlinkat \
        -o "$log" bash "$log.sh" "$@"
    step_record
    python3 "$ROOT_DIR/scripts/stepcache.py" audit "$STEP_NAME" "$log" || echo "$STEP_NAME" >> "$ROOT_DIR/target/steps/audit-failed"
    rm -f "$log" "$log.sh"
}
# crate_step <dir> <cmd...>: step for a musl program with a package and a target directory of its own
crate_step() {
    local t="$1/target/$arch-unknown-linux-musl/release"
    step "$(basename "$1")-$arch" --crate "$1" --depinfo "$t/*.d" --out "$t/*" --own "$1/target" -- "${@:2}"
}
PAR_DIR="${TMPDIR:-/tmp}/build-all-par.$$"; PAR_NAMES=()
par_run() { # <name> <cmd...>: like phase, but in the background when BUILD_JOBS > 1 (log shown by par_wait)
    local n=$1; shift
    if [[ "${BUILD_JOBS:-1}" -le 1 ]]; then phase "$n" "$@"; return; fi
    mkdir -p "$PAR_DIR"
    while (( $(jobs -rp | wc -l) >= BUILD_JOBS )); do sleep 1; done
    ( phase "$n" "$@" ) > "$PAR_DIR/$n.log" 2>&1 &
    PAR_PIDS+=($!); PAR_NAMES+=("$n")
}
par_wait() { # wait for every par_run job, print their logs in start order, fail when any failed
    local i bad=0
    for i in "${!PAR_PIDS[@]}"; do
        wait "${PAR_PIDS[$i]}" || { bad=1; echo "BUILD FAILED: ${PAR_NAMES[$i]} (parallel step)" >&2; PHASE_CUR="${PAR_NAMES[$i]}"; }
        [[ -f "$PAR_DIR/${PAR_NAMES[$i]}.log" ]] && cat "$PAR_DIR/${PAR_NAMES[$i]}.log"
    done
    PAR_PIDS=(); PAR_NAMES=(); rm -rf "$PAR_DIR"
    return $bad
}

phase input_stack_shims build_input_stack_shims

# Build-time Alpine -dev packages (dbus, xkbcommon, libinput, libevdev, mtdev, pixman, libdisplay-info) for
# the cross sysroot (ports/alpine/devworld); the same package versions the image ships, pinned in <arch>.devlock.
stage_alpine_dev_sysroot() {
    local arch="$1" sys="${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}/m3-gl-stack/sysroot-$1"
    echo "📚 Merging Alpine -dev packages into the $arch cross sysroot..."
    [[ -d "$sys" ]] || { echo "  no sysroot $sys; skipped"; return 0; }
    python3 "$ROOT_DIR/scripts/alpine-dev.py" merge "$arch" "$sys"
}
for arch in aarch64 x86_64; do
    [[ "$ARCH" == both || "$ARCH" == "$arch" ]] && phase "alpine_dev_$arch" stage_alpine_dev_sysroot "$arch"
done

# Doom's General MIDI music uses the same pinned SoundFont on both CPUs.
if [[ -d "$(sibling_dir doomgeneric)" ]]; then
    phase soundfont python3 "$ROOT_DIR/scripts/soundfont.py"
fi

# Determine architectures to build
if [[ "$ARCH" == "both" ]]; then
    ARCHS=("aarch64" "x86_64")
else
    ARCHS=("$ARCH")
fi

# KMOD_ONLY=1 (kmodsuite test, run in a reflink copy of an already built tree): rebuild the kernel, the modules, the
# initrd and the boot image only; the userland, the ports and the populated f2fs volumes of the copy are reused.
for arch in "${ARCHS[@]}"; do
  if [[ "${KMOD_ONLY:-}" == "1" ]]; then
    phase build_kernel build_kernel "$arch"  # no `|| ...`: that context turns errexit off inside build_kernel (a failed cargo build then shipped the stale kernel with rc 0)
  else
    # The kernel reads no userland or port output (create_initrd, later, does): it builds in the background from
    # the start, and par_wait (end of stage_dbus_session) collects it. It is the longest single step.
    par_run kernel build_kernel "$arch"
    # packages under userland/ with a build.sh of their own are no members of the userland workspace
    ul_opts=(); for f in userland/*/build.sh; do ul_opts+=(--except "$(dirname "$f")"); done
    [[ "$arch" == x86_64 ]] && ul_opts+=(--out "userland/target/x86_64-unknown-leandros/release/*")
    phase build_userland step "userland-$arch" --crate userland "${ul_opts[@]}" --in scripts/ec2bench --in targets --own userland/target \
        --depinfo "userland/target/$arch-unknown-none/release/*.d" --depinfo "userland/target/$arch-unknown-linux-musl/release/*.d" \
        --out "userland/target/$arch-unknown-none/release/*" -- build_userland "$arch"
    phase build_doom build_doom "$arch"
    phase build_floattest build_floattest "$arch"
    phase build_memcpybench build_memcpybench "$arch"
    phase build_portal build_portal "$arch"
    phase build_pipewire build_pipewire "$arch"
    phase build_gstreamer build_gstreamer "$arch"
    phase build_libflatpak build_libflatpak "$arch"
    phase build_alpine_pkgs build_alpine_pkgs "$arch"
    phase build_gputests build_gputests "$arch"
    phase build_apk build_apk "$arch"
    phase build_bottom build_bottom "$arch"
    phase build_brush build_brush "$arch"
    phase build_coreutils build_coreutils "$arch"
    phase build_spawnwedge crate_step userland/spawnwedge build_spawnwedge "$arch"
    phase build_killmt crate_step userland/killmt build_killmt "$arch"
    phase build_mountopt crate_step userland/mountopt build_mountopt "$arch"
    phase build_futextest crate_step userland/futextest build_futextest "$arch"
    phase build_pkttest crate_step userland/pkttest build_pkttest "$arch"
    phase build_mmapfixrace crate_step userland/mmapfixrace build_mmapfixrace "$arch"
    # Only an image whose kernel has the NFS client gets its test.
    if [[ -n "$(for f in "$ROOT_DIR/.config" $(printf "$ROOT_DIR/configs/%s.config " $KCONFIG_FRAGS); do [[ -f "$f" ]] && grep '^CONFIG_NFS_FS=y' "$f"; done || true)" ]]; then
        export LEANDROS_NFSTEST=1
        phase build_nfstest crate_step userland/nfstest build_nfstest "$arch"
    fi
    phase build_tlbreuse crate_step userland/tlbreuse build_tlbreuse "$arch"
    phase build_schedstress crate_step userland/schedstress build_schedstress "$arch"
    phase build_nmtest crate_step userland/nmtest build_nmtest "$arch"
    phase build_procmax crate_step userland/procmax build_procmax "$arch"
    phase build_taskmaxtest crate_step userland/taskmaxtest build_taskmaxtest "$arch"
    phase build_pidwraptest crate_step userland/pidwraptest build_pidwraptest "$arch"
    phase build_oomtest crate_step userland/oomtest build_oomtest "$arch"
    phase build_fpostest crate_step userland/fpostest build_fpostest "$arch"
    phase build_sockrace crate_step userland/sockrace build_sockrace "$arch"
    phase build_blanktest crate_step userland/blanktest build_blanktest "$arch"
    phase build_mintest crate_step userland/mintest build_mintest "$arch"
    phase build_greetdlogin crate_step userland/greetdlogin build_greetdlogin "$arch"
    phase build_claude_run crate_step userland/claude-run build_claude_run "$arch"
    phase build_sudo_rs build_sudo_rs "$arch"
    phase build_sudotest build_sudotest "$arch"
    phase build_sshd crate_step userland/sshd build_sshd "$arch"
    phase build_espctl crate_step userland/espctl build_espctl "$arch"
    phase build_shadowfix crate_step userland/shadowfix build_shadowfix "$arch"
    phase build_leandros_install crate_step userland/leandros-install build_leandros_install "$arch"
    phase build_disktester build_disktester "$arch"
    phase build_grep crate_step userland/grep build_grep "$arch"
    phase stage_dbus_session stage_dbus_session "$arch"
  fi
    # The initrd is built after the kernel: module blobs are linked against the
    # kernel's exported symbols and keyed by its build-id.
    rm -rf "$ROOT_DIR/target/kmod/$arch"
    if [[ "${KMOD_TEST:-}" == "1" ]]; then
        "$ROOT_DIR/scripts/kmod/testblob.sh" "$arch"
    fi
    # Rust modules (CONFIG_X=m, $KMOD_EXTRA); a no-op when there is nothing to build.
    KMOD_BOARD="${KMOD_BOARD:-$([[ "$arch" == "aarch64" && "$RPI5" == "true" ]] && echo rpi5 || { [[ "$arch" == "aarch64" && "${RASPI4B:-}" == "true" ]] && echo raspi4b; } || true)}" \
        phase kmod_build "$ROOT_DIR/scripts/kmod/kmod-build.sh" "$arch"
    # The build-id holds the digest of the module sources from before their compile: they must still be the same.
    mods="$(cat "$ROOT_DIR/target/kconfig-$arch/module-digest")"
    if [[ -n "$mods" && "$mods" != "$("$ROOT_DIR/scripts/kmod/digest.sh" "$arch")" ]]; then
        PHASE_CUR="kmod_build: a source of the $arch modules changed during the build, build again"; exit 1
    fi
    phase create_initrd create_initrd "$arch"
    # Fail the build when a shipped kernel variant has no lib/modules/<its build-id> (any =m set).
    python3 "$ROOT_DIR/scripts/kmod/bidcheck.py" build "$arch"
    disk_out=(--out "leandros-limine-$arch.img"); command -v VBoxManage >/dev/null 2>&1 && disk_out+=(--out "leandros-limine-$arch.vdi")
    phase create_disk_image step "disk-$arch" --in "target/final-$arch/kernel" --in "initrd-$arch.cpio" --in limine/limine.conf \
        --in scripts/sparseimg.py --in "$LIMINE_DIR" --in "${LEANDROS_REMOTE_KEY:-$HOME/.ssh/leandros_remote}.pub" \
        "${disk_out[@]}" -- create_disk_image "$arch" "$LIMINE_DIR"
    [[ "${KMOD_ONLY:-}" == "1" ]] && continue
    echo "💾 Creating populated F2FS images for $arch..."
    # target dirs created by this build carry no stamp yet: they were linked with the current sysroot
    python3 -I ./scripts/toolchain/sysroot_guard.py stamp "$arch" "$ROOT_DIR" || exit 1
    # COSMIC set version-match rule: stops the build when the lock mixes versions of the set, warns when Alpine is newer
    if [[ "$COSMIC_FROM_SOURCE" != 1 ]]; then
        python3 scripts/alpine-lock.py match "$arch" || { PHASE_CUR="alpine-lock match $arch"; echo "BUILD FAILED: $PHASE_CUR" >&2; exit 1; }
    fi
    # The packer reports what it read. The image also names the revision (aarch64 /boot/pi/*/info).
    root_out=(--out "f2fs-data0-$arch.img" --out "f2fs-data0-$arch.img.gpu")
    [[ "${LEANDROS_IMAGE_STRICT:-0}" == 0 ]] || root_out+=(--out "f2fs-data0-$arch.img.files")
    LEANDROS_BUILD_REV="$KTAG_REV" phase mkfs_f2fs_populated step "root-$arch" --trace yes --in "target/final-$arch" --in scripts/f2fslx \
        "${root_out[@]}" -- \
        python3 scripts/mkfs-f2fs-populated.py "f2fs-data0-$arch.img" "$arch"
    # The persistent /home volume (vdc): user data, so never rewritten by a
    # build. Created when missing (8 GiB sparse), replaced once when it is an
    # old /data root clone, recreated only on --reset-home.
    python3 scripts/mkfs-f2fs-home.py ensure "f2fs-data1-$arch.img" ${RESET_HOME:+--reset}
done

# Every required final artifact must exist (an earlier step that "succeeded" without producing one is a failed build).
for arch in "${ARCHS[@]}"; do
    for f in "target/final-$arch/kernel" "target/final-$arch/kernel-direct" "initrd-$arch.cpio"; do
        [[ -s "$ROOT_DIR/$f" ]] || { PHASE_CUR="missing final artifact $f"; echo "BUILD FAILED: $PHASE_CUR" >&2; exit 1; }
    done
done

if [[ -s "$ROOT_DIR/target/steps/audit-failed" ]]; then
    PHASE_CUR="undeclared inputs of $(tr '\n' ' ' < "$ROOT_DIR/target/steps/audit-failed")"; exit 1
fi

echo "🎉 Build Complete!"
