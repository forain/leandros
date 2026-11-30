#!/usr/bin/env python3
"""kvmqemutest.py -- unmodified QEMU runs a guest with `-accel kvm` INSIDE LeandrOS (kvm-plan step 7a).

aarch64 under TCG with virtualization=on (LEANDROS_VIRT=1), kernel built with CONFIG_KVM=y.
In the guest: `apk add qemu-system-aarch64 busybox-static tar cpio gzip` (needs the slirp network the
other apk suites use), the Alpine linux-virt kernel (`apk fetch`, the EFI zboot image is unpacked to
a plain arm64 Image), a tiny busybox initramfs that prints a marker and powers off, then

  qemu-system-aarch64 -accel kvm -M virt,gic-version=3,its=off -cpu host -nographic -kernel Image -initrd ...

PASS = the nested guest's Linux boot log reaches the initramfs marker line and QEMU exits through
PSCI SYSTEM_OFF. Opt-in (not in the default regress); SKIPs when the accelerator is not TCG.
A second run then boots the default machine (`-M virt,gic-version=3`, ITS on) with `-smp 2`, a virtio-blk
disk and virtio-net (slirp): the guest must see two CPUs, read and write a disk sector and ping the gateway.
Usage: LEANDROS_RUN_ID=<lane> python3 kvmqemutest.py
"""
import re
import base64, os, shutil, subprocess, sys, tempfile, time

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
apk add qemu-system-aarch64 busybox-static tar cpio gzip findutils 2>&1 | tail -n 1
apk fetch --stdout linux-virt > lv.apk 2>/dev/null
tar -xzf lv.apk boot/vmlinuz-virt
tar -xzf lv.apk --wildcards 'lib/modules/*/kernel/drivers/virtio/*' 'lib/modules/*/kernel/drivers/block/virtio_blk*' \
    'lib/modules/*/kernel/drivers/net/virtio_net*' 'lib/modules/*/kernel/drivers/net/net_failover*' \
    'lib/modules/*/kernel/net/core/failover*' 'lib/modules/*/kernel/net/packet/*' 'lib/modules/*/modules.*' 2>/dev/null || true
f=boot/vmlinuz-virt
off=$(od -An -tu4 -j8 -N4 $f | tr -d ' '); sz=$(od -An -tu4 -j12 -N4 $f | tr -d ' ')
tail -c +$((off+1)) $f | head -c $sz | gunzip > Image
APPLETS="sh mount echo uname cat poweroff sleep"
APPLETS2="$APPLETS grep dd head sync modprobe insmod ip ifconfig route ping udhcpc true ls"
mk() { # $1 = dir, $2 = applets
  rm -rf $1; mkdir -p $1/bin $1/proc $1/sys $1/dev
  cp /bin/busybox.static $1/bin/busybox
  for a in $2; do ln -sf busybox $1/bin/$a; done
}
mk rf "$APPLETS"
cat > rf/init <<'EOT'
#!/bin/busybox sh
/bin/busybox mount -t proc proc /proc
echo "NESTED-GUEST: init started on $(uname -m) kernel $(uname -r)"
/bin/busybox poweroff -f
EOT
chmod +x rf/init
(cd rf && find . | cpio -o -H newc 2>/dev/null | gzip > ../initrd.gz)
# second guest: default machine (ITS), -smp 2, virtio-blk + virtio-net
mk rf2 "$APPLETS2"
ls -d lib/modules/* >/dev/null 2>&1 && { mkdir -p rf2/lib; cp -a lib/modules rf2/lib/; }
cat > rf2/init <<'EOT'
#!/bin/busybox sh
B=/bin/busybox
$B mount -t proc proc /proc; $B mount -t sysfs sys /sys; $B mount -t devtmpfs dev /dev
echo "NESTED-GUEST: init started on $($B uname -m) kernel $($B uname -r)"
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
$B ping -c 50 -w 150 -q 10.0.2.2 2>&1 | $B grep -i 'received' | while read l; do echo "NESTED-PING50: $l"; done
echo "NESTED-MSICOUNT: $($B grep 'ITS' /proc/interrupts | $B awk '{t+=$2+$3} END{print t+0}')"
$B grep -i 'msi\|its' /proc/interrupts | $B head -n 6 | while read l; do echo "NESTED-IRQ: $l"; done
$B poweroff -f
EOT
chmod +x rf2/init
(cd rf2 && find . | cpio -o -H newc 2>/dev/null | gzip > ../initrd2.gz)
dd if=/dev/zero of=disk.img bs=512 count=16384 2>/dev/null
printf 'KVMITS-BLOCK-1' | dd of=disk.img bs=512 seek=7 conv=notrunc 2>/dev/null
ls -la Image initrd.gz initrd2.gz disk.img
gzip -t initrd.gz && echo INITRD1_GZ_OK; gzip -dc initrd.gz | cpio -t 2>&1 | head -n 4
echo SETUP_DONE
'''

COMMON = "timeout 600 qemu-system-aarch64 -accel kvm -cpu host -m 256 -nographic -no-reboot -kernel Image "
GREP = ("grep -a 'Booting Linux\\|Linux version\\|NESTED-\\|GICv3\\|ITS\\|arch_timer\\|rror\\|nable\\|SMP:\\|CPU1\\|nitramfs\\|nitrd\\|panic' q.log | tail -n 30")

# Case 1: no ITS, one CPU, no devices.
RUNQ = ("cd /root/n; " + COMMON + "-M virt,gic-version=3,its=off -smp 1 -initrd initrd.gz "
        "-append 'console=ttyAMA0 rdinit=/init ignore_loglevel panic=1' > q.log 2>&1; "
        "echo QEMU_RC=$?; grep -a -c . q.log; " + GREP)

# Case 2: the default machine (ITS on), -smp 2, virtio-blk + virtio-net over PCI (MSI-X through the ITS).
RUNQ2 = ("cd /root/n; " + COMMON + "-M virt,gic-version=3 -smp 2 -initrd initrd2.gz "
         "-drive file=disk.img,if=none,format=raw,id=d0 -device virtio-blk-pci,drive=d0 "
         "-netdev user,id=n0 -device virtio-net-pci,netdev=n0 "
         "-append 'console=ttyAMA0 rdinit=/init ignore_loglevel panic=1' > q2.log 2>&1; "
         "echo QEMU_RC=$?; grep -a -c . q2.log; head -n 4 q2.log | cut -c1-200; "
         "grep -a 'Booting Linux\\|NESTED-\\|GICv3\\|ITS\\|SMP:\\|CPU1\\|virtio\\|rror\\|nitramfs\\|panic' q2.log | tail -n 60; "
         "echo DISK_AFTER=$(dd if=disk.img bs=512 skip=9 count=1 2>/dev/null | head -c 14); "
         "echo MSI_ERRS=$(grep -ac 'Error sending MSI' q2.log)")


# GICv2 case (LEANDROS_GIC=2: the outer LeandrOS runs on a gic-version=2 virtualization=on machine, the Pi 5 shape):
# unmodified QEMU `-M virt,gic-version=2` with the in-kernel GICv2 vGIC (GICH/GICV, GICV mapped at the CPU interface).
RUNQV2 = ("cd /root/n; " + COMMON + "-M virt,gic-version=2 -smp 1 -initrd initrd.gz "
          "-append 'console=ttyAMA0 rdinit=/init ignore_loglevel panic=1' > qv2.log 2>&1; "
          "echo QEMU_RC=$?; grep -a -c . qv2.log; "
          "grep -a 'Booting Linux\\|Linux version\\|NESTED-\\|GIC\\|arch_timer\\|rror\\|SMP:\\|nitramfs\\|panic' qv2.log | tail -n 30")


def drv(*args, timeout=300, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    os.environ["LEANDROS_VIRT"] = "1"
    if not driver._virt_on(driver._accel_flags("aarch64", "uefi")):
        print("kvmqemutest: SKIP (accelerated host: no nested EL2)")
        return 0
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    tmp = tempfile.mkdtemp(prefix="kvmqemu-")
    env = dict(os.environ, LEANDROS_VIRT="1", LEANDROS_RUN_ID=f"{caller}-kvmqemu" if caller else "kvmqemu")
    img, root = os.path.join(tmp, "boot.img"), os.path.join(tmp, "root.img")
    for src, dst in ((os.path.join(REPO, "leandros-limine-aarch64.img"), img),
                     (os.path.join(REPO, "f2fs-data0-aarch64.img"), root)):
        if subprocess.run([*imgclone.CPC, src, dst], capture_output=True).returncode != 0:
            imgclone.clone_file(src, dst)
    env.update(LEANDROS_DISK_IMAGE=img, LEANDROS_ROOT_IMAGE=root)
    fails = []

    def check(name, cond, detail=""):
        print(f"[{'PASS' if cond else 'FAIL'}] {name}" + (f" ({detail})" if detail and not cond else ""))
        if not cond:
            fails.append(name)

    try:
        rc, out = drv("start", "aarch64", "uefi", env=env)
        check("guest boots with virtualization=on", rc == 0, out[-300:])
        if rc == 0:
            time.sleep(20)
            drv("login", "root", "root", timeout=90, env=env)
            b = base64.b64encode(SETUP.encode()).decode()
            rc, out = drv("run", f"echo {b} | base64 -d > /root/kvmqemu-setup.sh; sh /root/kvmqemu-setup.sh 2>&1 | tail -n 14", "1500", "aarch64", timeout=1700, env=env)
            print(out[-1200:])
            check("qemu + Alpine kernel + initramfs staged in the guest", "SETUP_DONE" in out, out[-500:])
            if "SETUP_DONE" in out and os.environ.get("LEANDROS_GIC") == "2":
                rc, out = drv("run", RUNQV2, "900", "aarch64", timeout=1000, env=env)
                print(out[-1800:])
                check("GICv2: QEMU -accel kvm -M virt,gic-version=2 starts", "KVM_" not in out and "Unexpected error" not in out, out[-400:])
                check("GICv2: nested guest Linux boots", "Linux version" in out or "Booting Linux" in out, "no kernel banner in qv2.log")
                check("GICv2: nested guest drives a GICv2 (not v3)", "GICv3" not in out and "GIC" in out, "GIC line")
                check("GICv2: nested guest reaches the initramfs", "NESTED-GUEST: init started on aarch64" in out, "marker missing")
                check("GICv2: QEMU exits via PSCI SYSTEM_OFF", "QEMU_RC=0" in out, "rc != 0")
            elif "SETUP_DONE" in out:
                rc, out = drv("run", RUNQ, "900", "aarch64", timeout=1000, env=env)
                print(out[-1800:])
                check("QEMU -accel kvm starts (no KVM ioctl failure)", "KVM_" not in out and "Unexpected error" not in out, out[-400:])
                check("nested guest Linux boots", "Linux version" in out or "Booting Linux" in out, "no kernel banner in q.log")
                check("nested guest reaches the initramfs", "NESTED-GUEST: init started on aarch64" in out, "marker missing")
                check("QEMU exits via PSCI SYSTEM_OFF", "QEMU_RC=0" in out, "rc != 0")
                rc, out = drv("run", RUNQ2, "900", "aarch64", timeout=1000, env=env)
                print(out[-3200:])
                check("default machine (ITS on) -smp 2: QEMU starts", "KVM_" not in out and "Unexpected error" not in out and "QEMU_RC=0" in out, out[-400:])
                check("guest kernel uses the ITS", "ITS" in out, "no ITS line in the nested boot log")
                check("guest brings up 2 CPUs", "NESTED-CPUS: 2" in out, "SMP")
                check("guest reads a virtio-blk sector", "NESTED-BLK: KVMITS-BLOCK-1" in out, "virtio-blk")
                check("guest writes a virtio-blk sector", "DISK_AFTER=guest-wrote-ok" in out, "virtio-blk write")
                check("virtio-net link is up", "NESTED-LINK: up" in out or "NESTED-LINK: unknown" in out, "link")
                check("guest reaches the slirp gateway", "NESTED-PING: ok" in out, "ping")
                check("guest reads 8 MiB from virtio-blk (ITS MSI-X)", "NESTED-READ8M:" in out and "8388608" in out, "read 8M")
                check("ping -c 50: no loss over virtio-net", "50 packets received" in out or "50 received" in out, "ping 50")
                m = re.search(r"NESTED-MSICOUNT: (\d+)", out)
                check("guest ITS-MSI interrupt counts in /proc/interrupts rose", bool(m) and int(m.group(1)) >= 50, "msi count")
                check("QEMU stderr has no 'Error sending MSI'", "MSI_ERRS=0" in out, "KVM_SIGNAL_MSI failures")
                check("guest gets a DHCP lease (udhcpc over virtio-net)", "obtained" in out, "no lease")
    finally:
        try: drv("stop", timeout=60, env=env)
        except Exception: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"kvmqemutest: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
