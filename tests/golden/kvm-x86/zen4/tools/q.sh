#!/bin/bash
# usage: q.sh <name> <accel-string> [machine-extra] [cpu-extra]
S=${GOLD_WORK:-/tmp/svmgold}; R=${REPO:-.}
n=$1; accel=$2; mach=${3:-q35}; cpu=${4:-host}
cp $R/x86_64_vars.fd $S/vars-$n.fd
exec env LD_PRELOAD=$S/shim.so KVMSHIM_OUT=$S/ioctl-$n.log timeout -s INT ${DUR:-30} qemu-system-x86_64 -machine $mach -smp 4,sockets=1,cores=2,threads=2 -cpu $cpu -accel $accel -m 4G \
 -boot menu=on,splash-time=0 -drive if=pflash,unit=0,format=raw,readonly=on,file=/usr/share/edk2/x64/OVMF_CODE.4m.fd \
 -drive if=pflash,unit=1,format=raw,file=$S/vars-$n.fd \
 -drive if=none,id=drive0,format=raw,file=$R/leandros-limine-x86_64.img -device virtio-blk-pci,drive=drive0,bootindex=0 \
 -drive if=none,id=data0,format=raw,file=$R/f2fs-data0-x86_64.img -device virtio-blk-pci,drive=data0 \
 -drive if=none,id=data1,format=raw,file=$R/f2fs-data1-x86_64.run-default.img -device virtio-blk-pci,drive=data1 \
 -snapshot -vga none -device virtio-vga -device virtio-keyboard-pci -device virtio-tablet-pci -audiodev none,id=snd0 \
 -device virtio-sound-pci,audiodev=snd0,streams=1,disable-legacy=on -device virtio-net-pci,netdev=net0,mac=52:54:00:00:00:01 \
 -device virtio-rng-pci,disable-legacy=on -netdev user,id=net0 -parallel none -display none \
 -chardev file,id=serial0,path=$S/serial-$n.log -serial chardev:serial0 -monitor unix:$S/mon-$n.sock,server,nowait
