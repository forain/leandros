#!/bin/sh
# usage: start.sh SMP MEM   (ssh port 2242)
cd "${LOCKPROF_VM:-$(dirname "$0")/../../lockprof-vm}"
SMP=${1:-8}; MEM=${2:-20G}
T=$SMP; C=$((SMP/2)); [ $SMP -lt 2 ] && { C=1; T=1; } || T=2
exec qemu-system-x86_64 -machine q35 -cpu host -accel kvm -smp $SMP,sockets=1,cores=$C,threads=$T -m $MEM \
 -display none -serial unix:ser.sock,server,nowait -monitor unix:mon.sock,server,nowait \
 -drive if=pflash,unit=0,format=raw,readonly=on,file=OVMF_CODE.4m.fd -drive if=pflash,unit=1,format=raw,file=vars.fd \
 -drive if=none,id=d0,format=raw,file=leandros-limine-x86_64.img -device virtio-blk-pci,drive=d0,bootindex=0 \
 -drive if=none,id=d1,format=raw,file=f2fs-data0-x86_64.img -device virtio-blk-pci,drive=d1 \
 -drive if=none,id=d2,format=raw,file=f2fs-data1-x86_64.img -device virtio-blk-pci,drive=d2 \
 -drive if=none,id=d3,format=raw,file=big.img,cache=unsafe,aio=threads -device virtio-blk-pci,drive=d3 \
 -device virtio-vga -netdev user,id=n0,hostfwd=tcp:127.0.0.1:2242-:22 -device virtio-net-pci,netdev=n0 \
 -device virtio-rng-pci -device virtio-keyboard-pci
