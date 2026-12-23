#!/bin/bash
# step 1: backups from LeandrOS (p4 unmounted)
set -e
L="$(cd "$(dirname "$0")" && pwd)/l.sh"
D="${PI_LINUX_DIR:-/data/pi5-linux}/pigrow"; mkdir -p $D; chmod 700 $D; cd $D; umask 077
$L 'dd if=/dev/mmcblk0 bs=512 count=2048 2>/dev/null' > mbr-1MiB.bin
$L 'mbrtool print /dev/mmcblk0' > mbr-print-before.txt
for p in 1 3; do
  $L "dd if=/dev/mmcblk0p$p bs=4M 2>/dev/null" | tee p$p.img | sha256sum | cut -d' ' -f1 > p$p.img.sha256
  $L "dd if=/dev/mmcblk0p$p bs=4M 2>/dev/null | sha256sum" | cut -d' ' -f1 > p$p.remote.sha256
done
sha256sum mbr-1MiB.bin | cut -d' ' -f1 > mbr-1MiB.sha256
echo P1DONE
$L 'dd if=/dev/mmcblk0p4 bs=4M 2>/dev/null' | tee p4-before.img | sha256sum | cut -d' ' -f1 > p4-before.img.sha256
echo P4DONE
