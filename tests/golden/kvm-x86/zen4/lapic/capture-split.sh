#!/bin/bash
S=${S:-/tmp/svmgold}
cd $S; rm -f mon.sock ioctl.log
LD_PRELOAD=$S/shim.so KVMSHIM_OUT=$S/ioctl.log qemu-system-x86_64 -machine q35 -smp 4,sockets=1,cores=2,threads=2 -cpu host -accel kvm,kernel-irqchip=split -m 1G \
 -drive if=pflash,unit=0,format=raw,readonly=on,file=/usr/share/edk2/x64/OVMF_CODE.4m.fd -drive if=pflash,unit=1,format=raw,file=$S/vars.fd \
 -display none -serial file:$S/serial.log -monitor unix:$S/mon.sock,server,nowait &
P=$!
sleep 12
printf 'stop\ninfo registers\n' | socat - UNIX-CONNECT:$S/mon.sock >/dev/null; sleep 1
printf 'quit\n' | socat - UNIX-CONNECT:$S/mon.sock >/dev/null
wait $P
