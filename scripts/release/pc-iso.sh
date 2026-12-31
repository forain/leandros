#!/usr/bin/env bash
# Build the PC release image: one file that is an installation and live medium for x86_64 PCs.
#
#   scripts/release/pc-iso.sh --version V --out DIR [options]
#
#   DIR/leandros-V-pc-x86_64.iso          the image (about twice its content: the root volume ships half free)
#   DIR/leandros-V-pc-x86_64.iso.xz       the same, compressed: the file a release carries (GitHub takes 2 GiB at most)
#   DIR/leandros-V-pc-x86_64.iso.sha256, .iso.xz.sha256, .inputs.txt (the hash of every input)
#
# Options:
#   --config NAME   kernel configuration configs/NAME_defconfig (default x86_64_pc: disk drivers as modules in the
#                   initrd, the others on the root volume). While that file does not exist, x86_64 is built instead
#                   and the script says so.
#   --no-build      take target/final-x86_64/kernel, initrd-x86_64.cpio and the staged userland as they are
#                   (a tree that scripts/build-all.sh --arch x86_64 has built); only the release root volume and
#                   the image are made
#   --no-xz         do not write the .iso.xz
#   --no-bios       UEFI only: no El Torito BIOS entry, no BIOS boot code
#   --allow-findings  keep an image that scripts/release/iso/check-content.py objects to (private data, build paths,
#                   files without a listed licence). For tests: such an image is not for release.
#   --keep-work     keep target/release-pc-iso (the release root volume, the ESP image, the ISO tree)
#
# How a user puts it back together and uses it:
#   xz -d leandros-V-pc-x86_64.iso.xz                              (or let the imaging tool read the .xz itself)
#   sudo dd if=leandros-V-pc-x86_64.iso of=/dev/sdX bs=4M conv=fsync   USB stick, 512-byte sectors
#   attach the .iso to a virtual machine as a USB disk, a virtio or NVMe disk, or a USB CD drive
#
# What the file is (scripts/release/iso/mkhybrid.py writes the tables):
#   * an ISO 9660 file system with El Torito entries for UEFI (and BIOS): Limine, its configuration, the kernel and
#     the initrd; boot/efi.img inside it is a FAT ESP with the same files;
#   * a GPT for 512-byte sectors in the ISO's system area: p1 = that ESP, p2 = the root volume (f2fs, appended after
#     the ISO file system), p3 = 1 MiB for Limine's BIOS stage;
#   * the kernel gets root=PARTUUID=<p2> leandros.live=1: init mounts p2 read-only and puts a tmpfs over it
#     (userland/init, mount_live_root), so the medium is never written and the installer copies p2 as it was built.
#   On an optical drive (2048-byte sectors) the kernel reads the same GPT (drivers/src/partscan.rs, gpt_512_on).
#
# Identity: the root volume has no host key, no machine id, no saved network, no ssh key and no password: root and
# the user are locked. The live session logs its user in without a password (scripts/release/iso/live-setup); the
# installer creates the account of the installed system.
#
# Size: the root volume leaves out what scripts/release/iso/trim.txt lists (test programs, MAME, DOOM's SoundFont,
# NVIDIA's firmware).
#
# Reproducible: SOURCE_DATE_EPOCH (default: the time of HEAD) is every time stamp, and the GUIDs come from the
# version and the hashes of the kernel, the initrd and the root volume.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$ROOT"
ISO_DIR="$SCRIPT_DIR/iso"
ARCH=x86_64

die() { echo "pc-iso: ERROR: $*" >&2; exit 1; }
say() { echo "pc-iso: $*"; }
usage() { sed -n '2,/^# What the file is/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit "${1:-1}"; }

VERSION="" OUT="" CONFIG=x86_64_pc BUILD=1 XZ=1 BIOS=1 KEEP=0 ALLOW=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --version) VERSION="${2:?--version needs a value}"; shift 2 ;;
        --out) OUT="${2:?--out needs a directory}"; shift 2 ;;
        --config) CONFIG="${2:?--config needs a name}"; shift 2 ;;
        --no-build) BUILD=0; shift ;;
        --no-xz) XZ=0; shift ;;
        --no-bios) BIOS=0; shift ;;
        --allow-findings) ALLOW=1; shift ;;
        --keep-work) KEEP=1; shift ;;
        -h|--help) usage 0 ;;
        *) die "unknown option: $1 (--help)" ;;
    esac
done
[[ -n "$VERSION" && -n "$OUT" ]] || usage
[[ "$VERSION" =~ ^[0-9A-Za-z][0-9A-Za-z._-]{0,40}$ ]] || die "--version: letters, digits, '.', '_' and '-' only"
[[ "$CONFIG" =~ ^[0-9A-Za-z_]+$ ]] || die "--config: not a configuration name: $CONFIG"
for t in xorriso mkfs.fat mmd mcopy python3 sha256sum cc; do
    command -v "$t" >/dev/null || die "'$t' not found (xorriso, dosfstools, mtools, python3, coreutils, a C compiler)"
done
(( ! XZ )) || command -v xz >/dev/null || die "'xz' not found (or pass --no-xz)"

mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
NAME="leandros-$VERSION-pc-$ARCH"
ISO="$OUT/$NAME.iso"
WORK="$ROOT/target/release-pc-iso"
T0=$SECONDS
STEP_T=$SECONDS
step() { say "── $* (+$((SECONDS - STEP_T)) s)"; STEP_T=$SECONDS; }

trap '(( KEEP )) || rm -rf "$WORK"' EXIT

export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "$ROOT" log -1 --format=%ct 2>/dev/null || date +%s)}"
REV="$(git -C "$ROOT" rev-parse --short=10 HEAD 2>/dev/null || echo nogit)"
git -C "$ROOT" diff --quiet HEAD -- 2>/dev/null || REV="$REV-dirty"
# Nothing of the machine that builds may get into the image.
unset LEANDROS_WIFI_CONF LEANDROS_AUTHORIZED_KEYS LEANDROS_OVERLAY LEANDROS_KCONFIG LEANDROS_EXTRA_BIN \
      LEANDROS_F2FS_MAX_MIB LEANDROS_F2FS_SIZE_MIB LEANDROS_USB_EXTRA_CMDLINE

# ── Inputs a public checkout lacks ───────────────────────────────────────────
if (( BUILD )) && [[ -x "$SCRIPT_DIR/inputs.sh" ]]; then
    step "inputs (scripts/release/inputs.sh $ARCH)"
    "$SCRIPT_DIR/inputs.sh" "$ARCH"
fi

# ── Kernel configuration ─────────────────────────────────────────────────────
if [[ ! -f "configs/${CONFIG}_defconfig" ]]; then
    [[ "$CONFIG" == x86_64_pc ]] || die "no configs/${CONFIG}_defconfig"
    say "WARNING: configs/x86_64_pc_defconfig does not exist yet: building configs/x86_64_defconfig (no driver is a module)"
    CONFIG=x86_64
fi

# ── Build ────────────────────────────────────────────────────────────────────
if (( BUILD )); then
    step "build (scripts/build-all.sh --arch $ARCH, configuration $CONFIG)"
    [[ ! -f .config ]] || die "./.config is in the way: a release is built from configs/${CONFIG}_defconfig alone"
    KCONFIG_ARGS=()
    [[ "$CONFIG" == x86_64 ]] || KCONFIG_ARGS=(--kconfig "$CONFIG")
    # The live root is an overlay that init mounts before the root's own modules can be reached.
    if grep -q '^CONFIG_OVERLAY_FS=m' "configs/${CONFIG}_defconfig"; then
        KCONFIG_ARGS+=(--kconfig liveroot)
    fi
    # Rust programs carry the paths of their sources (panic locations), below the builder's home folder: cargo's
    # trim-paths takes them out.
    export CARGO_UNSTABLE_TRIM_PATHS=true CARGO_PROFILE_RELEASE_TRIM_PATHS=all
    # build-all.sh places its results by itself: a target directory from the environment breaks its copies.
    env -u CARGO_TARGET_DIR LEANDROS_APK_LOCKED=1 ./scripts/build-all.sh --arch "$ARCH" "${KCONFIG_ARGS[@]}"
fi
KERNEL="target/final-$ARCH/kernel"
INITRD="initrd-$ARCH.cpio"
LIMINE_VERSION="$(sed -n 's/^DEFAULT_LIMINE_VERSION="\(.*\)"/\1/p' scripts/build-all.sh)"
LIMINE_DIR=".limine-cache/limine-$LIMINE_VERSION-binary"
for f in "$KERNEL" "$INITRD" limine/limine.conf "$LIMINE_DIR/BOOTX64.EFI" "$LIMINE_DIR/limine-bios.sys" \
         "$LIMINE_DIR/limine-bios-cd.bin" "$LIMINE_DIR/limine.c" "$LIMINE_DIR/LICENSE"; do
    [[ -f "$f" ]] || die "missing $f: run without --no-build, or ./scripts/build-all.sh --arch $ARCH first"
done
# Limine comes as a tarball from its release tag; these are the files of it that go into the image.
( cd "$LIMINE_DIR" && sha256sum -c --quiet "$ISO_DIR/limine-$LIMINE_VERSION.sha256" ) \
    || die "$LIMINE_DIR does not hold Limine $LIMINE_VERSION as pinned in scripts/release/iso/limine-$LIMINE_VERSION.sha256"

rm -rf "$WORK"
mkdir -p "$WORK/iso/boot" "$WORK/iso/EFI/BOOT" "$WORK/iso/licenses"

# ── The release root volume ──────────────────────────────────────────────────
step "root volume (scripts/mkfs-f2fs-populated.py, without scripts/release/iso/trim.txt, accounts locked)"
ROOT_IMG="$WORK/root.img"
python3 - "$WORK/overlay.json" "$ISO_DIR/live-setup" <<'PY'
import json, sys
out, live = sys.argv[1:]
json.dump({
    "dirs": [{"path": "/usr/lib/leandros", "mode": 0o040755, "uid": 0, "gid": 0}],
    "files": [{"path": "/usr/lib/leandros/live-setup", "mode": 0o100755, "uid": 0, "gid": 0, "src": live}],
}, open(out, "w"))
PY
LEANDROS_M5_SHIP="$("$ROOT/scripts/m5-ship-dir.sh" --create "$ROOT")"
export LEANDROS_M5_SHIP
LEANDROS_IMAGE_REMOVE="$ISO_DIR/trim.txt" LEANDROS_ACCOUNTS_LOCKED=1 LEANDROS_IMAGE_LIST=1 LEANDROS_OVERLAY="$WORK/overlay.json" \
    LEANDROS_BUILD_REV="$REV" LEANDROS_COSMIC_FROM_SOURCE="${LEANDROS_COSMIC_FROM_SOURCE:-0}" \
    python3 scripts/mkfs-f2fs-populated.py "$ROOT_IMG" "$ARCH" > "$WORK/root.log" 2>&1 \
    || { tail -20 "$WORK/root.log" >&2; die "the root volume was not built ($WORK/root.log)"; }
grep -E "removed \(LEANDROS_IMAGE_REMOVE\)|^Sizing F2FS|^Created lx" "$WORK/root.log" | sed 's/^ */pc-iso:   /'
python3 scripts/fsck-f2fs.py "$ROOT_IMG" > "$WORK/fsck.log" 2>&1 || { tail -8 "$WORK/fsck.log" >&2; die "fsck-f2fs.py on the root volume"; }

# ── Names, hashes, GUIDs ─────────────────────────────────────────────────────
step "hashes"
INPUTS="$OUT/$NAME.inputs.txt"
{
    echo "# $NAME: inputs (sha256)"
    echo "version           $VERSION"
    echo "revision          $REV"
    echo "source_date_epoch $SOURCE_DATE_EPOCH"
    echo "kernel_config     $CONFIG"
    echo "limine            $LIMINE_VERSION"
    for f in "configs/${CONFIG}_defconfig" "$KERNEL" "$INITRD" "$ROOT_IMG" limine/limine.conf \
             "$LIMINE_DIR/BOOTX64.EFI" "$LIMINE_DIR/limine-bios.sys" "$LIMINE_DIR/limine-bios-cd.bin" "$LIMINE_DIR/limine.c" \
             "ports/alpine/$ARCH.lock" ports/alpine/firmware.lock ports/alpine/toolchain.lock rust-toolchain.toml Cargo.lock \
             "$ISO_DIR/trim.txt" "$ISO_DIR/live-setup"; do
        [[ -f "$f" ]] || continue
        n="${f#"$WORK"/}"
        printf '%s  %s\n' "$(sha256sum < "$f" | cut -d' ' -f1)" "${n#"$ROOT"/}"
    done
} > "$INPUTS"
cat "$INPUTS"
SEED="$VERSION $(grep -E "  ($KERNEL|$INITRD|root.img)\$" "$INPUTS" | cut -d' ' -f1 | tr '\n' ' ')"
eval "$(python3 "$ISO_DIR/mkhybrid.py" guids --seed "$SEED" | tr ' ' '\n' | sed 's/^/GUID_/')"
[[ -n "${GUID_root:-}" ]] || die "no GUIDs"

# ── Boot configuration ───────────────────────────────────────────────────────
CMDLINE="root=PARTUUID=$GUID_root leandros.live=1"
# An image with the Intel GPU set needs the same switches a stick gets (scripts/write-usb.sh).
if [[ "$(cat "$ROOT_IMG.gpu" 2>/dev/null)" == intel ]]; then
    CMDLINE="iwlwifi.start=1 i915.uapi=1 i915.exec=1 i915.kms=1 iwlwifi.mgr=1 $CMDLINE"
fi
python3 - limine/limine.conf "$WORK/limine.conf" "$CMDLINE" <<'PY'
import re, sys
src, dst, arg = sys.argv[1:]
out, done = [], False
for line in open(src).read().splitlines():
    if re.match(r"\s*(kernel_)?cmdline:", line):
        continue
    out.append(line)
    m = re.match(r"(\s*)path:", line)
    if m and not done:
        out.append(f"{m.group(1)}cmdline: {arg}")
        done = True
if not done:
    sys.exit("limine/limine.conf has no `path:` line to attach the cmdline to")
open(dst, "w").write("\n".join(out) + "\n")
PY
say "  cmdline: $CMDLINE"

# ── ESP image and ISO tree: the same boot files in both ──────────────────────
step "ESP and ISO 9660"
cp "$LIMINE_DIR/LICENSE" "$WORK/iso/licenses/limine.txt"
cp LICENSE "$WORK/iso/licenses/leandros.txt"
cp "$ISO_DIR/THIRD-PARTY-pc.md" "$WORK/iso/licenses/THIRD-PARTY.md"
cat > "$WORK/iso/README.txt" <<EOF
LeandrOS $VERSION for x86_64 PCs: installation and live medium.

Write this image to a USB stick (dd, or any imaging tool) and boot it with UEFI,
or attach it to a virtual machine as a USB disk, a disk, or a USB CD drive.
The live session keeps nothing: every change lives in memory. Install with
"Install LeandrOS" on the desktop, or on a console:  sudo leandros-install list

The system itself is in the second partition of this image, not in this file
system. Licences: /licenses here, /lib/firmware/LICEN* and /usr/share/licenses there.
EOF
cp "$LIMINE_DIR/BOOTX64.EFI" "$WORK/iso/EFI/BOOT/BOOTX64.EFI"
cp "$WORK/limine.conf" "$WORK/iso/limine.conf"
cp "$KERNEL" "$WORK/iso/kernel.elf"
cp "$INITRD" "$WORK/iso/initrd.gz"
if (( BIOS )); then
    cp "$LIMINE_DIR/limine-bios.sys" "$WORK/iso/limine-bios.sys"
    cp "$LIMINE_DIR/limine-bios-cd.bin" "$WORK/iso/boot/limine-bios-cd.bin"
fi

ESP="$WORK/iso/boot/efi.img"
ESP_FILES_KIB=$(( ($(cat "$KERNEL" "$INITRD" "$LIMINE_DIR/BOOTX64.EFI" "$LIMINE_DIR/limine-bios.sys" | wc -c) + 1023) / 1024 ))
ESP_MIB=$(( (ESP_FILES_KIB * 5 / 4 + 8 * 1024 + 1023) / 1024 ))
(( ESP_MIB >= 64 )) || ESP_MIB=64                        # FAT32 needs 65525 clusters at least
mkfs.fat -C "$ESP" $((ESP_MIB * 1024)) -F 32 -s 1 -n LEANDROS -i "$(printf '%s' "$GUID_esp" | tr -d - | cut -c1-8)" --invariant >/dev/null
# mtools takes its time stamps from SOURCE_DATE_EPOCH. /limine and /leandros/k are espctl's directories.
export MTOOLS_SKIP_CHECK=1
mmd   -i "$ESP" ::/EFI ::/EFI/BOOT ::/boot ::/boot/limine ::/limine ::/leandros ::/leandros/k
mcopy -i "$ESP" "$LIMINE_DIR/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI
mcopy -i "$ESP" "$WORK/limine.conf" ::/limine.conf
mcopy -i "$ESP" "$KERNEL" ::/kernel.elf
mcopy -i "$ESP" "$INITRD" ::/initrd.gz
if (( BIOS )); then
    mcopy -i "$ESP" "$LIMINE_DIR/limine-bios.sys" ::/limine-bios.sys
    mcopy -i "$ESP" "$LIMINE_DIR/limine-bios.sys" ::/boot/limine/limine-bios.sys
fi

find "$WORK/iso" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +
VOLID="$(printf 'LEANDROS_%s' "$VERSION" | tr 'a-z.-' 'A-Z__' | cut -c1-32)"
BIOS_ARGS=()
(( BIOS )) && BIOS_ARGS=(-b boot/limine-bios-cd.bin -no-emul-boot -boot-load-size 4 -boot-info-table)
rm -f "$ISO"
xorriso -as mkisofs -quiet -o "$ISO" -V "$VOLID" -iso-level 3 -R -r \
    "${BIOS_ARGS[@]}" \
    -eltorito-alt-boot -e boot/efi.img -no-emul-boot \
    "$WORK/iso" 2> "$WORK/xorriso.log" || { cat "$WORK/xorriso.log" >&2; die "xorriso"; }

# ── Root volume, GPT, BIOS stage ─────────────────────────────────────────────
step "hybrid image"
MK_ARGS=()
(( BIOS )) && MK_ARGS=(--bios-boot)
python3 "$ISO_DIR/mkhybrid.py" make "$ISO" --esp "$ESP" --root "$ROOT_IMG" --seed "$SEED" "${MK_ARGS[@]}" | sed 's/^/pc-iso:   /'
if (( BIOS )); then
    cc -O2 -std=c99 -o "$WORK/limine" "$LIMINE_DIR/limine.c" 2> "$WORK/limine-cc.log" || { cat "$WORK/limine-cc.log" >&2; die "could not build the limine host tool"; }
    # The GPT stays: Limine would turn the table of a hybrid ISO into an MBR, and with it the PARTUUID of the root.
    "$WORK/limine" bios-install --no-gpt-to-mbr-isohybrid-conversion --quiet "$ISO" > "$WORK/limine-install.log" 2>&1 \
        || { cat "$WORK/limine-install.log" >&2; die "limine bios-install"; }
fi
python3 "$ISO_DIR/mkhybrid.py" check "$ISO" > "$WORK/check.log" || { cat "$WORK/check.log" >&2; die "the image's tables do not read back"; }
grep -q "uuid=$GUID_root " "$WORK/check.log" || die "the root partition does not carry the GUID of the boot configuration"
sed 's/^/pc-iso:   /' "$WORK/check.log"

# ── Content ──────────────────────────────────────────────────────────────────
step "content (scripts/release/iso/check-content.py)"
if ! python3 "$ISO_DIR/check-content.py" "$ISO" --files "$ROOT_IMG.files" --third-party "$ISO_DIR/THIRD-PARTY-pc.md" \
        --forbid "$HOME" --forbid "$ROOT" > "$WORK/content.log"; then
    sed 's/^/pc-iso:   /' "$WORK/content.log"
    (( ALLOW )) || { rm -f "$ISO"; die "the image may not be released as it is"; }
    say "WARNING: --allow-findings: this image is NOT for release"
else
    sed 's/^/pc-iso:   /' "$WORK/content.log"
fi

# ── Hashes, compression ──────────────────────────────────────────────────────
step "sha256"
( cd "$OUT" && sha256sum "$NAME.iso" > "$NAME.iso.sha256" )
ISO_BYTES="$(stat -c %s "$ISO")"
ASSET="$ISO"
if (( XZ )); then
    step "xz"
    # --block-size makes the output the same for any number of threads above one.
    xz -T0 -6 --block-size=64MiB -c "$ISO" > "$ISO.xz.tmp"
    mv "$ISO.xz.tmp" "$ISO.xz"
    ( cd "$OUT" && sha256sum "$NAME.iso.xz" > "$NAME.iso.xz.sha256" )
    ASSET="$ISO.xz"
fi
step "done"
ASSET_BYTES="$(stat -c %s "$ASSET")"
LIMIT=$((2 * 1024 * 1024 * 1024))
say "$NAME.iso: $((ISO_BYTES >> 20)) MiB, sha256 $(cut -d' ' -f1 "$ISO.sha256")"
(( XZ )) && say "$NAME.iso.xz: $((ASSET_BYTES >> 20)) MiB, sha256 $(cut -d' ' -f1 "$ISO.xz.sha256")"
if (( XZ )); then
    say "release asset: $ASSET ($((ASSET_BYTES >> 20)) MiB of 2048 MiB allowed), built in $((SECONDS - T0)) s"
    (( ASSET_BYTES < LIMIT )) || die "$ASSET is $ASSET_BYTES bytes: over the 2 GiB a release asset may have (trim more: scripts/release/iso/trim.txt)"
else
    say "built in $((SECONDS - T0)) s; not compressed (--no-xz): a release carries the .iso.xz"
fi
