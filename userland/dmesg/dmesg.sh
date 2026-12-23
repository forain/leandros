#!/bin/sh
# /bin/dmesg — the kernel's RAM log (the newest 256 KiB of the ring), read from
# /proc/klog. Works with no ESP (Raspberry Pi 5) and with no grep installed.
#   dmesg            the whole snapshot
#   dmesg <text>     only lines containing <text> (e.g. dmesg brcmf)
# With kernel.dmesg_restrict=1 only root (CAP_SYSLOG) may read it.
# POSIX sh (/bin/sh is brush).

if ! err=$(cat /proc/klog 2>&1 >/dev/null); then
    echo "dmesg: cannot read the kernel log: ${err#cat: }" >&2
    case "$err" in
        *ermi*) echo "dmesg: kernel.dmesg_restrict=1: run it as root" >&2 ;;
    esac
    exit 1
fi
if [ -z "$1" ]; then
    exec cat /proc/klog
fi
while IFS= read -r line; do
    case "$line" in
        *"$1"*) printf '%s\n' "$line" ;;
    esac
done < /proc/klog
