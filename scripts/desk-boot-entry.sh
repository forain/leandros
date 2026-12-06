#!/usr/bin/env bash
# Add (or remove) LeandrOS's boot entry on a Linux desktop's shared ESP.
#
# Usage:
#   scripts/desk-boot-entry.sh check   [--esp DIR]
#   sudo scripts/desk-boot-entry.sh install --yes [--esp DIR] [--efi FILE] [--conf FILE]
#   sudo scripts/desk-boot-entry.sh remove  --yes [--esp DIR]
#
#   --esp DIR   the mounted ESP (default /efi). A directory that is not a
#               mount point is only accepted when given explicitly (tests).
#   --efi FILE  Limine BOOTX64.EFI to install (default: the newest
#               .limine-cache/limine-*-binary/BOOTX64.EFI of this checkout).
#   --conf FILE the limine.conf to install as /EFI/leandros/limine.conf.
#               Limine reads only the config of its OWN volume (tested in OVMF
#               with systemd-boot chaining it: a limine.conf on another
#               partition is NOT found), and its volume here is the ESP.
#               Required for a working boot entry.
#   --boot-guid UUID  PARTUUID of the LeandrOS boot partition holding the
#               kernel: every `boot():` in the config is rewritten to
#               `guid(UUID):` so Limine loads kernel and initrd from there.
#   --yes       required by install and remove.
#
# Follows docs/design/dualboot-methodology.md principle 8. The only paths this
# script ever writes or deletes on the ESP:
#   /EFI/leandros/BOOTX64.EFI        Limine (revision >= 6 boot protocol;
#                                    never use an older Limine)
#   /EFI/leandros/limine.conf        from --conf (two entries: current + previous)
#   /EFI/leandros/.leandros-owned    ownership marker
#   /loader/entries/leandros.conf    BLS entry, sort-key after Arch
# It never touches /EFI/BOOT, /EFI/systemd, loader.conf, NVRAM or any other
# partition, never calls efibootmgr/bootctl set-default, and Linux stays the
# default. `check` is read-only. install refuses without --yes, and refuses
# when /EFI/leandros exists without the marker (not ours). remove deletes only
# marked files. Arm a one-shot boot with scripts/desk-oneshot.sh.

set -euo pipefail

usage() { sed -n '2,/^set -e/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit "${1:-1}"; }
die() { echo "desk-boot-entry: $*" >&2; exit 1; }

MARK_NAME=".leandros-owned"
MARK_TEXT="leandros-desk-boot-entry v1"
BLS_MARK="# leandros-owned: desk-boot-entry v1"
SORT_KEY="zz-leandros"

CMD="${1:-}"; [[ $# -gt 0 ]] && shift
ESP=/efi; ESP_EXPLICIT=0; EFI_SRC=""; CONF_SRC=""; BOOT_GUID=""; YES=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --esp) [[ $# -ge 2 ]] || usage; ESP="$2"; ESP_EXPLICIT=1; shift 2 ;;
        --efi) [[ $# -ge 2 ]] || usage; EFI_SRC="$2"; shift 2 ;;
        --conf) [[ $# -ge 2 ]] || usage; CONF_SRC="$2"; shift 2 ;;
        --boot-guid) [[ $# -ge 2 ]] || usage; BOOT_GUID="$2"; shift 2 ;;
        --yes) YES=1; shift ;;
        -h|--help) usage 0 ;;
        *) echo "unknown option: $1" >&2; usage ;;
    esac
done
case "$CMD" in check|install|remove) ;; -h|--help) usage 0 ;; *) usage ;; esac

ESP="${ESP%/}"
DIR="$ESP/EFI/leandros"
MARK="$DIR/$MARK_NAME"
BLS_DIR="$ESP/loader/entries"
BLS="$BLS_DIR/leandros.conf"

# The complete list of files this script owns; every write/delete goes through
# own_path so nothing else can ever be touched.
OWNED=("$DIR/BOOTX64.EFI" "$DIR/limine.conf" "$MARK" "$BLS")
own_path() { local p; for p in "${OWNED[@]}"; do [[ "$1" == "$p" ]] && return 0; done; die "internal: refusing to touch $1"; }

have_marker() { [[ -f "$MARK" ]] && grep -qxF "$MARK_TEXT" "$MARK" 2>/dev/null; }
bls_marked() { [[ -f "$BLS" ]] && grep -qxF "$BLS_MARK" "$BLS" 2>/dev/null; }

esp_ok() {
    [[ -d "$ESP" ]] || die "$ESP is not a directory"
    if [[ $ESP_EXPLICIT -eq 0 ]]; then
        local fs; fs=$(findmnt -no FSTYPE --target "$ESP" 2>/dev/null || true)
        mountpoint -q "$ESP" || die "$ESP is not a mount point (is the ESP mounted?)"
        [[ "$fs" == vfat ]] || die "$ESP is not vfat (got '$fs')"
    fi
}

find_efi() {
    [[ -n "$EFI_SRC" ]] && { echo "$EFI_SRC"; return; }
    local root; root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
    ls -d "$root"/.limine-cache/limine-*-binary/BOOTX64.EFI 2>/dev/null | sort -V | tail -1
}

report() { # state table, read-only
    echo "ESP:            $ESP"
    echo "/EFI/leandros:  $([[ -d "$DIR" ]] && echo present || echo absent)"
    echo "marker:         $(have_marker && echo ours || echo "$([[ -e "$MARK" ]] && echo FOREIGN-CONTENT || echo absent)")"
    echo "BOOTX64.EFI:    $([[ -f "$DIR/BOOTX64.EFI" ]] && echo "present ($(stat -c %s "$DIR/BOOTX64.EFI") bytes)" || echo absent)"
    echo "limine.conf:    $([[ -f "$DIR/limine.conf" ]] && echo present || echo absent)"
    echo "BLS entry:      $([[ -f "$BLS" ]] && echo "present ($(bls_marked && echo ours || echo NOT-OURS))" || echo absent)"
    echo "loader/entries: $([[ -d "$BLS_DIR" ]] && echo present || echo MISSING)"
    echo "loader.conf:    $([[ -f "$ESP/loader/loader.conf" ]] && echo "present (not touched)" || echo absent)"
    local free; free=$(df -Pk "$ESP" 2>/dev/null | awk 'NR==2 {print $4}')
    echo "ESP free:       ${free:-?} KiB"
}

do_check() {
    [[ -d "$ESP" ]] || die "$ESP is not a directory"
    [[ -r "$ESP" && -x "$ESP" ]] || { echo "desk-boot-entry: $ESP is not readable by this user (try sudo for check)" >&2; exit 2; }
    report
    local rc=0
    if [[ -e "$DIR" ]] && ! have_marker; then echo "PROBLEM: /EFI/leandros exists without our marker; install would refuse"; rc=1; fi
    if [[ -e "$BLS" ]] && ! bls_marked; then echo "PROBLEM: leandros.conf exists and is not ours; install would refuse"; rc=1; fi
    local e; e=$(find_efi || true)
    echo "Limine source:  ${e:-NOT FOUND (pass --efi)}"
    exit $rc
}

atomic_write() { # <src-file> <dest> ; dest must be owned
    own_path "$2"
    local tmp="$2.tmp.$$"
    cp -- "$1" "$tmp"
    sync "$tmp" 2>/dev/null || true
    mv -f -- "$tmp" "$2"
}

do_install() {
    [[ $YES -eq 1 ]] || die "install changes the ESP; rerun with --yes after reading --help"
    esp_ok
    [[ $EUID -eq 0 || -w "$ESP" ]] || die "no write access to $ESP (run with sudo)"
    [[ -d "$ESP/loader" && -d "$BLS_DIR" ]] || die "$BLS_DIR missing: not a systemd-boot ESP, refusing to guess"
    if [[ -e "$DIR" ]] && ! have_marker; then die "$DIR exists but has no ownership marker: not ours, refusing"; fi
    if [[ -e "$BLS" ]] && ! bls_marked; then die "$BLS exists and is not ours, refusing"; fi
    local efi; efi=$(find_efi || true)
    [[ -n "$efi" && -f "$efi" ]] || die "no Limine BOOTX64.EFI (pass --efi FILE)"
    [[ -f "$CONF_SRC" ]] || die "--conf FILE is required (Limine reads the config from its own volume, the ESP)"
    if [[ -n "$BOOT_GUID" ]]; then
        [[ "$BOOT_GUID" =~ ^[0-9A-Fa-f-]{36}$ ]] || die "--boot-guid is not a PARTUUID"
    elif grep -q 'boot():' "$CONF_SRC"; then
        die "$CONF_SRC uses boot(): that would mean the ESP; pass --boot-guid PARTUUID of the LeandrOS boot partition"
    fi
    local need=$(( ($(stat -c %s "$efi") + 8191) / 1024 + 64 )) free
    free=$(df -Pk "$ESP" | awk 'NR==2 {print $4}')
    [[ "${free:-0}" -ge "$need" ]] || die "ESP has ${free:-0} KiB free, need $need KiB"
    mkdir -p "$DIR"
    echo "installing Limine ($(stat -c %s "$efi") bytes) from $efi"
    atomic_write "$efi" "$DIR/BOOTX64.EFI"
    local t; t=$(mktemp)
    if [[ -n "$BOOT_GUID" ]]; then sed "s/boot():/guid($BOOT_GUID):/g" "$CONF_SRC" > "$t"; else cp "$CONF_SRC" "$t"; fi
    # Second entry "LeandrOS (previous)": the same entry on kernel.good.elf /
    # initrd.good.gz (amdwindow.sh start copies the old kernel there before it
    # overwrites kernel.elf). A 3 s menu makes it selectable.
    python3 -I - "$t" <<'PY'
import re, sys
p = sys.argv[1]
s = open(p).read()
i = s.find("\n/")
if i < 0:
    sys.exit("limine.conf has no entry")
head, entry = s[:i + 1], s[i + 1:]
prev = entry.replace("kernel.elf", "kernel.good.elf").replace("initrd.gz", "initrd.good.gz")
prev = re.sub(r"^/.*$", "/LeandrOS (previous)", prev, count=1, flags=re.M)
head = re.sub(r"^timeout:.*$", "timeout: 3", head, flags=re.M)
open(p, "w").write(head + entry.rstrip("\n") + "\n\n" + prev)
PY
    atomic_write "$t" "$DIR/limine.conf"
    printf '%s\n' "$MARK_TEXT" > "$t"; atomic_write "$t" "$MARK"
    printf '%s\ntitle   LeandrOS (one-shot)\nsort-key %s\nefi     /EFI/leandros/BOOTX64.EFI\n' "$BLS_MARK" "$SORT_KEY" > "$t"
    atomic_write "$t" "$BLS"
    rm -f "$t"
    sync
    echo "installed. Linux stays the default; arm one boot with scripts/desk-oneshot.sh"
}

do_remove() {
    [[ $YES -eq 1 ]] || die "remove changes the ESP; rerun with --yes"
    esp_ok
    [[ $EUID -eq 0 || -w "$ESP" ]] || die "no write access to $ESP (run with sudo)"
    if bls_marked; then own_path "$BLS"; rm -f -- "$BLS"; echo "removed $BLS"; fi
    if [[ -d "$DIR" ]]; then
        if have_marker; then
            for f in "$DIR/BOOTX64.EFI" "$DIR/limine.conf"; do
                [[ -e "$f" ]] && { own_path "$f"; rm -f -- "$f"; echo "removed $f"; }
            done
            own_path "$MARK"; rm -f -- "$MARK"; echo "removed $MARK"
            rmdir -- "$DIR" 2>/dev/null && echo "removed $DIR" || echo "kept $DIR (holds files that are not ours)"
        else
            echo "$DIR has no ownership marker: left alone"
        fi
    fi
    sync
}

case "$CMD" in
    check) do_check ;;
    install) do_install ;;
    remove) do_remove ;;
esac
