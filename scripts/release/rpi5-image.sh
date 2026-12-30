#!/usr/bin/env bash
# Build one Raspberry Pi 5 release image and its .sha256.
#
# Usage: scripts/release/rpi5-image.sh --variant WHICH --version V --out DIR [--skip-build] [--keep-raw] [--work DIR]
#
#   --variant sd-desktop   DIR/leandros-V-rpi5-sdcard-desktop.img.xz: the installed system with the desktop
#             sd-text      DIR/leandros-V-rpi5-sdcard-text.img.xz: the installed system without anything graphical
#             usb          DIR/leandros-V-rpi5-usb-installer.img.xz: the live session with the installer, for a USB stick
#   --version V    release version, part of the file name (letters, digits, . _ -)
#   --out DIR      where the two files go (created when missing)
#   --skip-build   take the kernel, initrd and root image that are in the tree already
#                  (a finished `build-all.sh --arch aarch64 --rpi5` of this commit): one build serves all variants
#   --keep-raw     leave the uncompressed image beside the .xz
#   --work DIR     scratch folder (default: DIR/.rpi5-work-WHICH, removed at the end)
#
# The image is written with Raspberry Pi Imager ("Use custom") or dd. What the images are, what they cannot do
# and how a person tries them on a board: scripts/release/rpi5/README.md.
#
# Steps: 1. scripts/release/inputs.sh aarch64 when that script exists (what a public checkout lacks)
#        2. scripts/build-all.sh --arch aarch64 --rpi5 with the committed package locks and strict image inputs
#           (an absent input stops the build, except the ones scripts/release/rpi5/absent-ok.txt leaves out on purpose)
#           sd-text and usb then write their own root from the same build (a second run of the image builder)
#        3. the pinned boot files (scripts/release/rpi5/boot-files.lock)
#        4. scripts/release/rpi5/mkimage.py, then scripts/release/rpi5/check-image.py
#        5. xz, the 2 GiB limit of a release asset, sha256
# Every input is printed with its sha256. Nothing is published.
#
# Environment: LEANDROS_BUILD_WRAP="cmd args" is put in front of the build command (a load limiter);
#              SOURCE_DATE_EPOCH (default: the commit time) is the time stamp of the files on the boot partition;
#              RPI5_IMAGE_XZ (default "-6") is the xz preset.
#              RPI5_IMAGE_TRIM_PATHS=0 builds without cargo's trim-paths, RPI5_IMAGE_PATHS=warn then lets the
#              image pass with the builder's paths in it (a trial build, not a release).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
R5="$HERE/rpi5"
LIMIT=$((2 * 1024 * 1024 * 1024))

die() { echo "rpi5-image: $*" >&2; exit 1; }
say() { echo "[rpi5-image] $*"; }
sha() { sha256sum "$1" | cut -d' ' -f1; }

VARIANT="" VERSION="" OUT="" WORK="" SKIP_BUILD=0 KEEP_RAW=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --variant) VARIANT="${2:-}"; shift 2 ;;
        --version) VERSION="${2:-}"; shift 2 ;;
        --out) OUT="${2:-}"; shift 2 ;;
        --work) WORK="${2:-}"; shift 2 ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        --keep-raw) KEEP_RAW=1; shift ;;
        -h|--help) sed -n '2,33p' "${BASH_SOURCE[0]}"; exit 0 ;;
        *) die "unknown argument: $1 (see --help)" ;;
    esac
done
[[ "$VERSION" =~ ^[0-9A-Za-z][0-9A-Za-z._-]*$ ]] || die "--version V is required (letters, digits, . _ -)"
case "$VARIANT" in
    sd-desktop) SUFFIX=sdcard-desktop ;;
    sd-text) SUFFIX=sdcard-text ;;
    usb) SUFFIX=usb-installer ;;
    *) die "--variant usb|sd-text|sd-desktop is required" ;;
esac
[[ -n "$OUT" ]] || die "--out DIR is required"

# Nothing of one person or one machine may reach the image. These variables make the image builder stage
# such things (Wi-Fi credentials, ssh keys, a saved state of a board, extra programs), and a .config or a
# profile variable changes the kernel away from configs/rpi5_defconfig.
for v in LEANDROS_WIFI_CONF LEANDROS_AUTHORIZED_KEYS LEANDROS_OVERLAY LEANDROS_EXTRA_BIN LEANDROS_IMAGE_ARCHIVE LEANDROS_KCONFIG LEANDROS_IMAGE_PROFILE LEANDROS_IMAGE_REMOVE LEANDROS_ACCOUNTS_LOCKED \
         RPI5_WIFI_PSK RPI5_WIFI_SSID RPI5_AUTHORIZED_KEYS RPI5_USBROOT KMOD_EXTRA KMOD_TEST LEANDROS_ALLOW_PARTIAL_IMAGE; do
    [[ -z "${!v:-}" ]] || die "$v is set: a release image is built without it"
done
[[ ! -e "$ROOT/.config" ]] || die "$ROOT/.config exists: a release image is built from configs/rpi5_defconfig alone"

for t in python3 curl sha256sum xz mkfs.vfat mcopy mmd mdir mtype fsck.f2fs git; do
    command -v "$t" >/dev/null || die "$t not found (packages: dosfstools mtools f2fs-tools xz curl git python3)"
done

mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
WORK_GIVEN="$WORK"
WORK="${WORK:-$OUT/.rpi5-work-$VARIANT}"
rm -rf "$WORK"
mkdir -p "$WORK"
WORK="$(cd "$WORK" && pwd)"
cleanup() { [[ -n "$WORK_GIVEN" ]] || rm -rf "$WORK"; }
trap cleanup EXIT

cd "$ROOT"
REV="$(git rev-parse HEAD 2>/dev/null || echo unknown)"
export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || echo 0)}"
NAME="leandros-$VERSION-rpi5-$SUFFIX.img"
T0=$(date +%s)

# 1 + 2: build
if [[ $SKIP_BUILD -eq 0 ]]; then
    if [[ -x "$HERE/inputs.sh" ]]; then
        say "inputs: scripts/release/inputs.sh aarch64"
        "$HERE/inputs.sh" aarch64
    else
        say "scripts/release/inputs.sh is not there: the build takes what this machine has"
    fi
    # Rust programs carry the paths of their sources (panic locations): the checkout, the cargo registry and the
    # toolchain below the builder's home folder. cargo's trim-paths replaces them (checked by check-image.py --forbid).
    # RPI5_IMAGE_TRIM_PATHS=0 builds without it.
    if [[ "${RPI5_IMAGE_TRIM_PATHS:-1}" != 0 ]]; then
        export CARGO_UNSTABLE_TRIM_PATHS=true CARGO_PROFILE_RELEASE_TRIM_PATHS=all
    fi
    say "build: scripts/build-all.sh --arch aarch64 --rpi5"
    # shellcheck disable=SC2086
    LEANDROS_APK_LOCKED=1 LEANDROS_IMAGE_STRICT=1 LEANDROS_IMAGE_ABSENT_OK="$R5/absent-ok.txt" ${LEANDROS_BUILD_WRAP:-} ./scripts/build-all.sh --arch aarch64 --rpi5
fi
TB=$(date +%s)

KERNEL="$ROOT/target/final-aarch64/kernel-direct.bin"
INITRD="$ROOT/initrd-aarch64.cpio"
ROOTIMG="$ROOT/f2fs-data0-aarch64.img"
MANIFEST="$ROOTIMG.files"
for f in "$KERNEL" "$INITRD" "$ROOTIMG" "$MANIFEST"; do
    [[ -s "$f" ]] || die "$f is missing (build with LEANDROS_IMAGE_STRICT=1, or leave out --skip-build)"
done
# The kernel must be the SD profile with every driver built in (configs/rpi5_defconfig).
KCFG="$ROOT/target/kconfig-aarch64/.config"
[[ -s "$KCFG" ]] || die "$KCFG is missing: cannot tell which kernel configuration was built"
grep -q '^CONFIG_BOARD_RPI5=y$' "$KCFG" || die "the built kernel is not the Raspberry Pi 5 one (run build-all.sh --arch aarch64 --rpi5)"
grep -q '^CONFIG_SDHCI=y$' "$KCFG" || die "the built kernel has no built-in SD driver (the USB-root profile?)"
if grep -q '=m$' "$KCFG"; then die "the built kernel has modules: $(grep '=m$' "$KCFG" | tr '\n' ' ')"; fi
[[ ! -s "$ROOT/target/kconfig-aarch64/kmod-list" ]] || die "the build has a module list: on this board every driver is built in"
if [[ "$VARIANT" == usb ]]; then
    # drivers/src/blkdev_sdhci.rs is the block layer that knows the SD card and nothing else.
    if [[ -e "$ROOT/drivers/src/blkdev_sdhci.rs" ]]; then
        die "the usb variant needs a kernel with the SD card and USB disks together; this tree's SD kernel has no USB disks"
    fi
    grep -q '^CONFIG_USB_STORAGE=y$' "$KCFG" || die "the built kernel has no USB storage driver"
fi

# The root of sd-desktop is the build's own. The others are written from the same build by the same packer.
ROOT_FROM="f2fs-data0-aarch64.img"
CMDFILE="$R5/cmdline.txt"
if [[ "$VARIANT" != sd-desktop ]]; then
    ROOTIMG="$WORK/root.img"
    MANIFEST="$ROOTIMG.files"
    ROOT_FROM="scripts/mkfs-f2fs-populated.py"
    LEANDROS_M5_SHIP="$("$ROOT/scripts/m5-ship-dir.sh" --create "$ROOT")"
    PACK=(LEANDROS_BOARD=rpi5 LEANDROS_IMAGE_STRICT=1 LEANDROS_IMAGE_ABSENT_OK="$R5/absent-ok.txt" LEANDROS_M5_SHIP="$LEANDROS_M5_SHIP"
          LEANDROS_COSMIC_FROM_SOURCE=0 LEANDROS_BUILD_REV="$REV")
    if [[ "$VARIANT" == sd-text ]]; then
        ROOT_FROM+=" with scripts/release/text-profile.txt"
        PACK+=(LEANDROS_IMAGE_PROFILE=text)
    else
        CMDFILE="$R5/cmdline-usb.txt"
        ROOT_FROM+=" with scripts/release/iso/trim.txt and live-setup, accounts locked"
        python3 - "$WORK/overlay.json" "$HERE/iso/live-setup" <<'PY'
import json, sys
json.dump({"dirs": [{"path": "/usr/lib/leandros", "mode": 0o040755, "uid": 0, "gid": 0}],
           "files": [{"path": "/usr/lib/leandros/live-setup", "mode": 0o100755, "uid": 0, "gid": 0, "src": sys.argv[2]}]},
          open(sys.argv[1], "w"))
PY
        PACK+=(LEANDROS_IMAGE_REMOVE="$HERE/iso/trim.txt" LEANDROS_ACCOUNTS_LOCKED=1 LEANDROS_OVERLAY="$WORK/overlay.json")
    fi
    say "root: $ROOT_FROM"
    env "${PACK[@]}" python3 "$ROOT/scripts/mkfs-f2fs-populated.py" "$ROOTIMG" aarch64 > "$WORK/root.log" 2>&1 \
        || { tail -20 "$WORK/root.log" >&2; die "the root image was not built"; }
    grep -E "text profile:|removed \(LEANDROS_IMAGE_REMOVE\)|^Created lx" "$WORK/root.log" | sed "s|$WORK/||; s/^ */    /"
    python3 "$ROOT/scripts/fsck-f2fs.py" "$ROOTIMG" > "$WORK/fsck.log" 2>&1 || { tail -8 "$WORK/fsck.log" >&2; die "fsck-f2fs.py on the root image"; }
fi
T1=$(date +%s)

# 3: boot partition content
BOOT="$WORK/boot"
mkdir -p "$BOOT"
say "boot files (pinned, scripts/release/rpi5/boot-files.lock):"
"$R5/fetch-boot-files.sh" "$BOOT" | sed 's/^/    /'
cp "$R5/config.txt" "$BOOT/config.txt"
cp "$HERE/THIRD-PARTY.md" "$BOOT/THIRD-PARTY.md"
# A line that starts with [variant ...] is for these variants only.
python3 - "$R5/boot-readme.txt" "$VARIANT" "$VERSION" "$REV" > "$BOOT/README.txt" <<'PY'
import re, sys
path, variant, version, rev = sys.argv[1:]
for line in open(path):
    m = re.match(r"\[([a-z -]+)\] ?(.*\n)", line)
    if m and variant not in m.group(1).split():
        continue
    sys.stdout.write((m.group(2) if m else line).replace("@VERSION@", version).replace("@REV@", rev))
PY
CMDLINE="$(grep -v '^#' "$CMDFILE" | tr '\n' ' ' | sed 's/  */ /g; s/ $//')"

say "inputs (sha256):"
{
    echo "$(sha "$KERNEL")  kernel.img <- target/final-aarch64/kernel-direct.bin"
    echo "$(sha "$INITRD")  initrd.cpio <- initrd-aarch64.cpio"
    echo "$(sha "$ROOTIMG")  root <- $ROOT_FROM ($(wc -l < "$MANIFEST") files)"
    echo "$(sha "$MANIFEST")  list of the files of the root"
    for f in scripts/release/rpi5/config.txt "${CMDFILE#"$ROOT/"}" scripts/release/rpi5/boot-files.lock scripts/release/THIRD-PARTY.md \
             scripts/release/text-profile.txt scripts/release/iso/trim.txt scripts/release/iso/live-setup scripts/release/rpi5/absent-ok.txt \
             configs/rpi5_defconfig rust-toolchain.toml Cargo.lock userland/Cargo.lock ports/alpine/*.lock; do
        [[ -f "$f" ]] && echo "$(sha "$f")  $f"
    done
    echo "source revision $REV, SOURCE_DATE_EPOCH $SOURCE_DATE_EPOCH"
    echo "kernel command line: $CMDLINE"
} | sed 's/^/    /'

# 4: assemble and check
RAW="$WORK/$NAME"
python3 "$R5/mkimage.py" --variant "$VARIANT" --out "$RAW" --version "$VERSION" --kernel "$KERNEL" --initrd "$INITRD" --root "$ROOTIMG" \
    --boot-dir "$BOOT" --cmdline "$CMDLINE" --epoch "$SOURCE_DATE_EPOCH"
T2=$(date +%s)
say "check:"
# The builder's own folders and names must not be in the image (rpi5/README.md, "Build paths").
# RPI5_IMAGE_PATHS=warn shows them without failing, for a trial build on a developer's machine.
FORBID=()
OPT=--forbid
if [[ "${RPI5_IMAGE_PATHS:-fail}" == warn ]]; then OPT=--forbid-warn; fi
for t in "$HOME" "$ROOT" "$(hostname 2>/dev/null || true)"; do
    if [[ ${#t} -ge 4 ]]; then FORBID+=("$OPT" "$t"); fi
done
python3 "$R5/check-image.py" "$RAW" --variant "$VARIANT" --lock "$R5/boot-files.lock" --kernel "$KERNEL" --initrd "$INITRD" --root "$ROOTIMG" \
    --manifest "$MANIFEST" "${FORBID[@]}" | sed 's/^/    /'
T3=$(date +%s)

# 5: compress. Threaded mode also on one processor, so the blocks, and with them the file, are the same on every machine.
N="$(nproc 2>/dev/null || echo 1)"
[[ "$N" -gt 1 ]] && THREADS="$N" || THREADS="+1"
say "xz ${RPI5_IMAGE_XZ:--6} -T$THREADS ..."
# shellcheck disable=SC2086
xz ${RPI5_IMAGE_XZ:--6} -T"$THREADS" -c "$RAW" > "$OUT/$NAME.xz.part"
mv "$OUT/$NAME.xz.part" "$OUT/$NAME.xz"
T4=$(date +%s)
RAW_BYTES=$(stat -c %s "$RAW")
XZ_BYTES=$(stat -c %s "$OUT/$NAME.xz")
[[ "$XZ_BYTES" -lt "$LIMIT" ]] || die "$NAME.xz is $XZ_BYTES bytes: a release asset may be at most 2 GiB ($LIMIT)"
( cd "$OUT" && sha256sum "$NAME.xz" > "$NAME.xz.sha256" )
[[ $KEEP_RAW -eq 0 ]] || mv "$RAW" "$OUT/$NAME"

say "done: $OUT/$NAME.xz"
echo "    raw image    $RAW_BYTES bytes ($((RAW_BYTES / 1048576)) MiB; the card or stick must be at least this large)"
echo "    compressed   $XZ_BYTES bytes ($((XZ_BYTES / 1048576)) MiB, limit $((LIMIT / 1048576)) MiB)"
echo "    sha256       $(cut -d' ' -f1 "$OUT/$NAME.xz.sha256")"
echo "    time         build $((TB - T0)) s, own root $((T1 - TB)) s, assemble $((T2 - T1)) s, check $((T3 - T2)) s, xz $((T4 - T3)) s"
