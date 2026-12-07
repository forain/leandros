#!/usr/bin/env bash
# Print the LeandrOS kernel log from a disk the desktop has just booted
# LeandrOS from, read back from Linux afterwards.
#
# Usage:
#   scripts/read-desk-log.sh <blockdev|image> [--all] [-o FILE]
#
#   <blockdev>  the whole disk that holds the LeandrOS klog partition, e.g.
#               /dev/sda. Never the Linux disks by accident: only the GPT
#               (first 64 KiB) and the klog partition are read.
#   --all       every boot slot, oldest first (default: the latest boot).
#   -o FILE     also save the filtered log to FILE.
#
# Read-only: a `sudo dd` of the first 64 KiB (the GPT) and of the klog
# partition only (GPT type 3EC8FA02-816A-4D04-8718-64C3771C5187, or the older
# 042B7470-1302-4E61-9347-A0130B276754), into a private temp file; then the
# parser of read-usb-log.sh. Nothing is mounted or written to the device.
# Lines that echo the kernel command line (it can carry secrets) are dropped
# from the output.

set -euo pipefail

usage() { sed -n '2,/^set -e/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit "${1:-1}"; }

DEV=""; ALLARG=(); OUT=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --all) ALLARG=(--all); shift ;;
        -o) [[ $# -ge 2 ]] || usage; OUT="$2"; shift 2 ;;
        -h|--help) usage 0 ;;
        -*) echo "unknown option: $1" >&2; usage ;;
        *) [[ -z "$DEV" ]] || usage; DEV="$1"; shift ;;
    esac
done
[[ -n "$DEV" ]] || usage
[[ -e "$DEV" ]] || { echo "no such device or image: $DEV" >&2; exit 1; }

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SUDO=()
[[ -r "$DEV" ]] || SUDO=(sudo)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

"${SUDO[@]}" dd if="$DEV" of="$TMP/gpt" bs=4096 count=16 status=none
EXTENT=$(python3 -I - "$TMP/gpt" <<'PY'
import struct, sys, uuid
d = open(sys.argv[1], "rb").read()
want = {uuid.UUID("3EC8FA02-816A-4D04-8718-64C3771C5187").bytes_le,
        uuid.UUID("042B7470-1302-4E61-9347-A0130B276754").bytes_le}
for ss in (512, 4096):
    h = d[ss:ss + 92]
    if h[:8] != b"EFI PART":
        continue
    eslba, n, esz = struct.unpack("<QII", h[72:88])
    t = d[eslba * ss: eslba * ss + n * esz]
    if len(t) < n * esz:
        sys.exit("GPT entry table beyond the 64 KiB read")
    for i in range(n):
        e = t[i * esz:(i + 1) * esz]
        if e[:16] in want:
            f, l = struct.unpack("<QQ", e[32:48])
            print(f * ss, (l - f + 1) * ss)
            sys.exit(0)
    sys.exit("no LeandrOS klog partition in the GPT")
sys.exit("no GPT on this device")
PY
) || exit 1
read -r START LEN <<<"$EXTENT"
[[ "$LEN" -le $((1 << 30)) ]] || { echo "klog partition suspiciously large ($LEN bytes), refusing" >&2; exit 1; }
echo "read-desk-log: klog partition at byte $START, $LEN bytes" >&2
"${SUDO[@]}" dd if="$DEV" of="$TMP/klog.part" bs=1M iflag=skip_bytes,count_bytes skip="$START" count="$LEN" status=none

FILTER='cmdline|command line|psk|wifi\.key'
if [[ -n "$OUT" ]]; then
    "$HERE/read-usb-log.sh" "$TMP/klog.part" --partition "${ALLARG[@]}" | { grep -viE "$FILTER" || true; } | tee "$OUT"
else
    "$HERE/read-usb-log.sh" "$TMP/klog.part" --partition "${ALLARG[@]}" | { grep -viE "$FILTER" || true; }
fi
