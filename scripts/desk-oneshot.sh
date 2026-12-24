#!/usr/bin/env bash
# Arm ONE boot of LeandrOS on the Linux desktop (systemd-boot one-shot), then
# reboot into it.
#
# Usage:
#   scripts/desk-oneshot.sh            print the commands, run nothing
#   scripts/desk-oneshot.sh --yes      run them (reboots this machine!)
#   scripts/desk-oneshot.sh --no-reboot --yes   arm the one-shot, do not reboot
#
# The commands are
#   sudo bootctl set-oneshot leandros.conf
#   sudo systemctl reboot
# set-oneshot writes the LoaderEntryOneShot EFI variable, which systemd-boot
# consumes and clears on the next boot, so any reset (reboot, watchdog, power
# cycle) from LeandrOS returns to Linux. This script never runs
# `bootctl set-default` or `bootctl set-timeout`, and never edits loader.conf.
# It refuses when the entry is not installed (see desk-boot-entry.sh check).
# A bare-metal window stops this machine's share of the farm: drain it first (fleet drain).

set -euo pipefail

usage() { sed -n '2,/^set -e/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit "${1:-1}"; }

YES=0; REBOOT=1
for a in "$@"; do
    case "$a" in
        --yes) YES=1 ;;
        --no-reboot) REBOOT=0 ;;
        -h|--help) usage 0 ;;
        *) echo "unknown option: $a" >&2; usage ;;
    esac
done

CMDS=("sudo bootctl set-oneshot leandros.conf")
[[ $REBOOT -eq 1 ]] && CMDS+=("sudo systemctl reboot")

echo "commands:"
printf '  %s\n' "${CMDS[@]}"
if [[ $YES -ne 1 ]]; then
    echo "(dry run: nothing executed; add --yes to run them)"
    exit 0
fi

bootctl list 2>/dev/null | grep -q 'leandros.conf' || sudo bootctl list 2>/dev/null | grep -q 'leandros.conf' \
    || { echo "desk-oneshot: leandros.conf is not a known boot entry; run scripts/desk-boot-entry.sh check" >&2; exit 1; }
sync
sudo bootctl set-oneshot leandros.conf
if [[ $REBOOT -eq 1 ]]; then
    sync
    sudo systemctl reboot
fi
