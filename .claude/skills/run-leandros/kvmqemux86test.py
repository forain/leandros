#!/usr/bin/env python3
"""kvmqemux86test.py -- unmodified QEMU runs a guest with `-accel kvm,kernel-irqchip=split` INSIDE LeandrOS x86_64
(svm.md lane 13 / M2).

x86_64 outer guest with nested SVM (`-cpu host,+svm`, LEANDROS_X86_SVM=1) on an AMD KVM host, kernel built with
CONFIG_KVM=y. In the guest: `apk add qemu-system-x86_64 busybox-static tar cpio gzip`, the Alpine linux-virt kernel
(a bzImage, passed to `-kernel` as is) and tiny busybox initramfs images, then (no `off` cases: QEMU 11 refuses a
userspace APIC)

  split1  : -machine q35 -accel kvm,kernel-irqchip=split -cpu host -smp 1, init prints a marker and powers off
  split4  : same with -smp 4, the guest must see 4 CPUs (INIT/SIPI through the in-kernel LAPIC)
  on2     : (kernel option kvm.irqchip=on) kernel-irqchip=on (QEMU's default) with -smp 2: IOAPIC, PIC and PIT in the kernel, the guest's timer check must
            pass, and the serial port and the disk controller work through IOAPIC pins
  virtio  : -smp 2, virtio-blk + virtio-net (slirp): read and write a sector, DHCP/ping the gateway

The outer guest boots with LEANDROS_KVMQEMU_CMDLINE (default "kvm.irqchip=on"); without that option in it on2 is left out.
PASS = the nested guest reaches its initramfs marker and QEMU exits 0. Opt-in (not in the default regress).
Usage: LEANDROS_RUN_ID=<lane> python3 kvmqemux86test.py
"""
import base64, os, re, shutil, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402
import imgclone  # noqa: E402
REPO = driver.REPO_ROOT
DRV = [sys.executable, os.path.join(HERE, "driver.py")]

SETUP = r'''
set -e
mkdir -p /root/n; cd /root/n
apk update >/dev/null 2>&1 || true
apk add qemu-system-x86_64 busybox-static tar cpio gzip findutils e2fsprogs 2>&1 | tail -n 1
apk fetch --stdout linux-virt > lv.apk 2>/dev/null
tar -xzf lv.apk boot/vmlinuz-virt
tar -xzf lv.apk --wildcards 'lib/modules/*/kernel/drivers/virtio/*' 'lib/modules/*/kernel/drivers/block/virtio_blk*' \
    'lib/modules/*/kernel/drivers/net/virtio_net*' 'lib/modules/*/kernel/drivers/net/net_failover*' \
    'lib/modules/*/kernel/net/core/failover*' 'lib/modules/*/kernel/net/packet/*' 'lib/modules/*/modules.*' 2>/dev/null || true
APPLETS="sh mount echo uname cat poweroff reboot sleep"
APPLETS2="$APPLETS grep dd head sync modprobe insmod ip ifconfig route ping udhcpc true ls awk"
mk() { # $1 = dir, $2 = applets
  rm -rf $1; mkdir -p $1/bin $1/proc $1/sys $1/dev
  cp /bin/busybox.static $1/bin/busybox
  for a in $2; do ln -sf busybox $1/bin/$a; done
}
mk rf "$APPLETS grep"
cat > rf/init <<'EOT'
#!/bin/busybox sh
B=/bin/busybox
$B mount -t proc proc /proc
$B sleep 1; echo; echo "NESTED-GUEST: init started on $($B uname -m) kernel $($B uname -r)"
echo "NESTED-CPUS: $($B grep -c ^processor /proc/cpuinfo)"
$B poweroff -f
$B sleep 5
$B reboot -f
EOT
chmod +x rf/init
(cd rf && find . | cpio -o -H newc 2>/dev/null | gzip > ../initrd.gz)
mk rf2 "$APPLETS2"
ls -d lib/modules/* >/dev/null 2>&1 && { mkdir -p rf2/lib; cp -a lib/modules rf2/lib/; }
cat > rf2/init <<'EOT'
#!/bin/busybox sh
B=/bin/busybox
$B mount -t proc proc /proc; $B mount -t sysfs sys /sys; $B mount -t devtmpfs dev /dev
$B sleep 1; echo; echo "NESTED-GUEST: init started on $($B uname -m) kernel $($B uname -r)"
echo "NESTED-CPUS: $($B grep -c ^processor /proc/cpuinfo)"
for m in virtio_pci virtio_blk virtio_net af_packet; do $B modprobe $m 2>&1 | $B head -n 2; done
$B sleep 2
if [ -b /dev/vda ]; then
  echo "NESTED-BLK: $($B dd if=/dev/vda bs=512 skip=7 count=1 2>/dev/null | $B head -c 14)"
  printf 'guest-wrote-ok' | $B dd of=/dev/vda bs=512 seek=9 conv=notrunc 2>/dev/null; $B sync
else
  echo "NESTED-BLK: no /dev/vda"
fi
$B ip link set lo up; $B ip link set eth0 up 2>&1
echo "NESTED-LINK: $($B cat /sys/class/net/eth0/operstate 2>&1)"
$B udhcpc -i eth0 -n -q -s /bin/true 2>&1 | $B head -n 4 | while read l; do echo "NESTED-DHCP: $l"; done
$B ifconfig eth0 10.0.2.15 netmask 255.255.255.0 up; $B route add default gw 10.0.2.2
if $B ping -c 2 -W 3 10.0.2.2 >/dev/null 2>&1; then echo "NESTED-PING: ok"; else echo "NESTED-PING: failed"; fi
$B dd if=/dev/vda of=/dev/null bs=64k count=128 2>&1 | $B tail -n 1 | while read l; do echo "NESTED-READ8M: $l"; done
$B ping -c 20 -w 100 -q 10.0.2.2 2>&1 | $B grep -i 'received' | while read l; do echo "NESTED-PING20: $l"; done
echo "NESTED-MSICOUNT: $($B awk '/virtio|PCI-MSI|IO-APIC/{t+=$2+$3} END{print t+0}' /proc/interrupts)"
$B grep -i 'virtio\|msi' /proc/interrupts | $B head -n 6 | while read l; do echo "NESTED-IRQ: $l"; done
$B poweroff -f
$B sleep 5
$B reboot -f
EOT
chmod +x rf2/init
(cd rf2 && find . | cpio -o -H newc 2>/dev/null | gzip > ../initrd2.gz)
dd if=/dev/zero of=disk.img bs=512 count=16384 2>/dev/null
printf 'KVMITS-BLOCK-1' | dd of=disk.img bs=512 seek=7 conv=notrunc 2>/dev/null
ls -la boot/vmlinuz-virt initrd.gz initrd2.gz disk.img
gzip -t initrd.gz && echo INITRD1_GZ_OK
echo SETUP_DONE
'''

ACC = "-machine q35 -accel kvm,kernel-irqchip=split -cpu host -m 256 -nographic -no-reboot -chardev file,id=dbgc,path=seabios.log -device isa-debugcon,iobase=0x402,chardev=dbgc -kernel boot/vmlinuz-virt "
APP = "-append 'console=ttyS0 earlyprintk=serial,ttyS0,115200 rdinit=/init loglevel=3 panic=1' "
GREP = ("grep -a 'NESTED-' {log}; grep -a 'Linux version\\|rror\\|SMP:\\|CPU1\\|nitramfs\\|panic\\|KVM\\|kvm-clock\\|x2apic\\|APIC' {log} | tail -n 20; echo ---TAIL; tail -n 25 seabios.log | cut -c1-160;  echo ---Q; grep -a -v 'FORK\\|SYSCALL\\|MMAP' {log} | tail -n 12 | cut -c1-200")


TMO = os.environ.get("LEANDROS_KVMQEMU_TMO", "900")


def run_case(smp, log, extra="", initrd="initrd.gz", chip="split"):
    acc = ACC.replace("kernel-irqchip=split", "kernel-irqchip=" + chip)
    return (f"cd /root/n; timeout {TMO} qemu-system-x86_64 {acc}-smp {smp} -initrd {initrd} {extra}{APP}> {log} 2>&1; "
            f"echo QEMU_RC=$?; grep -a -c . {log}; " + GREP.format(log=log))


RUN1 = run_case(1, "q1.log")
RUN4 = run_case(4, "q4.log")
RUNO = run_case(2, "qo.log", chip="on") + "; grep -a -i 'timer.*not connected\\|MP-BIOS bug' qo.log | sed 's/^/TIMER-CHECK: /'"
RUNV = run_case(2, "qv.log", extra="-drive file=disk.img,if=none,format=raw,id=d0 -device virtio-blk-pci,drive=d0 "
                "-netdev user,id=n0 -device virtio-net-pci,netdev=n0 ", initrd="initrd2.gz") + \
    "; echo DISK_AFTER=$(dd if=disk.img bs=512 skip=9 count=1 2>/dev/null | head -c 14)"


def drv(*args, timeout=300, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    os.environ["LEANDROS_X86_SVM"] = "1"
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    tmp = tempfile.mkdtemp(prefix="kvmqemux86-", dir=os.environ.get("FFSESSION_OUT") or None)
    env = dict(os.environ, LEANDROS_X86_SVM="1", LEANDROS_RUN_ID=f"{caller}-kvmqemux86" if caller else "kvmqemux86")
    img, root = os.path.join(tmp, "boot.img"), os.path.join(tmp, "root.img")
    for src, dst in ((os.path.join(REPO, "leandros-limine-x86_64.img"), img),
                     (os.path.join(REPO, "f2fs-data0-x86_64.img"), root)):
        if subprocess.run([*imgclone.CPC, src, dst], capture_output=True).returncode != 0:
            imgclone.clone_file(src, dst)
    cmdline = os.environ.get("LEANDROS_KVMQEMU_CMDLINE", "kvm.irqchip=on")
    if cmdline:
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, cmdline], check=True, stdout=subprocess.DEVNULL)
    env.update(LEANDROS_DISK_IMAGE=img, LEANDROS_ROOT_IMAGE=root)
    fails = []

    def check(name, cond, detail=""):
        print(f"[{'PASS' if cond else 'FAIL'}] {name}" + (f" ({detail})" if detail and not cond else ""))
        if not cond:
            fails.append(name)

    def qok(out):
        return "KVM_" not in out and "Unexpected error" not in out and "KVM does not support" not in out

    try:
        rc, out = drv("start", "x86_64", "uefi", env=env)
        check("guest boots (nested SVM)", rc == 0, out[-300:])
        if rc == 0:
            time.sleep(20)
            drv("login", "root", "root", timeout=90, env=env)
            b = base64.b64encode(SETUP.encode()).decode()
            rc, out = drv("run", f"echo {b} | base64 -d > /root/kvmqemu-setup.sh; sh /root/kvmqemu-setup.sh 2>&1 | tail -n 14", "1500", "x86_64", timeout=1700, env=env)
            print(out[-1200:])
            check("qemu + Alpine kernel + initramfs staged in the guest", "SETUP_DONE" in out, out[-500:])
            if "SETUP_DONE" in out:
                only = os.environ.get("LEANDROS_KVMQEMU_CASES", "split1,split4,on2,virtio").split(",")
                if "split1" in only:
                    rc, out = drv("run", RUN1, "1000", "x86_64", timeout=1100, env=env)
                    print(out[-2200:])
                    check("split1: QEMU -accel kvm,kernel-irqchip=split starts", qok(out), out[-400:])
                    check("split1: nested guest Linux boots", re.search(r"NESTED-GUEST: init started on x86_64 kernel \d", out) is not None, "no kernel")
                    check("split1: nested guest reaches the initramfs", "NESTED-GUEST: init started on x86_64" in out, "marker")
                    check("split1: QEMU exits 0 (ACPI poweroff)", "QEMU_RC=0" in out, "rc")
                if "split4" in only:
                    rc, out = drv("run", RUN4, "1000", "x86_64", timeout=1100, env=env)
                    print(out[-2200:])
                    check("split4: QEMU starts", qok(out), out[-400:])
                    check("split4: nested guest reaches the initramfs", "NESTED-GUEST: init started on x86_64" in out, "marker")
                    check("split4: guest sees 4 CPUs (INIT/SIPI)", "NESTED-CPUS: 4" in out, "smp")
                    check("split4: QEMU exits 0", "QEMU_RC=0" in out, "rc")
                if "on2" in only and "kvm.irqchip=on" not in cmdline.split():
                    print("[SKIP] on2: the kernel command line has no kvm.irqchip=on")
                elif "on2" in only:
                    rc, out = drv("run", RUNO, "1000", "x86_64", timeout=1100, env=env)
                    print(out[-2200:])
                    check("on2: QEMU with kernel-irqchip=on starts", qok(out), out[-400:])
                    check("on2: nested guest reaches the initramfs", "NESTED-GUEST: init started on x86_64" in out, "marker")
                    check("on2: guest sees 2 CPUs", "NESTED-CPUS: 2" in out, "smp")
                    check("on2: the guest's timer check passes", "TIMER-CHECK:" not in out, "timer")
                    check("on2: QEMU exits 0", "QEMU_RC=0" in out, "rc")
                if "virtio" in only:
                    rc, out = drv("run", RUNV, "1200", "x86_64", timeout=1300, env=env)
                    print(out[-3200:])
                    check("virtio: QEMU starts and exits 0", qok(out) and "QEMU_RC=0" in out, out[-400:])
                    check("virtio: guest brings up 2 CPUs", "NESTED-CPUS: 2" in out, "smp")
                    check("virtio: guest reads a virtio-blk sector", "NESTED-BLK: KVMITS-BLOCK-1" in out, "blk read")
                    check("virtio: guest writes a virtio-blk sector", "DISK_AFTER=guest-wrote-ok" in out, "blk write")
                    check("virtio: link up", "NESTED-LINK: up" in out or "NESTED-LINK: unknown" in out, "link")
                    check("virtio: guest reaches the slirp gateway", "NESTED-PING: ok" in out, "ping")
                    check("virtio: guest reads 8 MiB", "NESTED-READ8M:" in out and "8388608" in out, "read 8M")
                    check("virtio: ping -c 20 no loss", "20 packets received" in out or "20 received" in out, "ping20")
    finally:
        try: drv("stop", timeout=60, env=env)
        except Exception: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"kvmqemux86test: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
