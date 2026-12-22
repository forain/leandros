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
apk add qemu-system-aarch64 busybox-static tar cpio gzip findutils socat e2fsprogs 2>&1 | tail -n 1
apk fetch --stdout linux-virt > lv.apk 2>/dev/null
tar -xzf lv.apk boot/vmlinuz-virt
tar -xzf lv.apk --wildcards 'lib/modules/*/kernel/drivers/virtio/*' 'lib/modules/*/kernel/drivers/block/virtio_blk*' \
    'lib/modules/*/kernel/drivers/net/virtio_net*' 'lib/modules/*/kernel/drivers/net/net_failover*' \
    'lib/modules/*/kernel/net/core/failover*' 'lib/modules/*/kernel/net/packet/*' 'lib/modules/*/modules.*' \
    'lib/modules/*/kernel/fs/ext4/*' 'lib/modules/*/kernel/fs/jbd2/*' 'lib/modules/*/kernel/fs/mbcache*' \
    'lib/modules/*/kernel/lib/crc*' 'lib/modules/*/kernel/lib/libcrc32c*' 'lib/modules/*/kernel/crypto/crc*' 2>/dev/null || true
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
# third guest (save/restore): initramfs loads virtio + ext4, mounts /dev/vda (ext4) and switches to it; the
# ext4 root runs a loop that prints a TICK line per second (uptime, ping over virtio-net, virtio-blk read, ext4 write)
APPLETS3="$APPLETS2 awk cut tail mkdir switch_root sync date"
mk rf3 "$APPLETS3"
ls -d lib/modules/* >/dev/null 2>&1 && { mkdir -p rf3/lib; cp -a lib/modules rf3/lib/; }
mkdir -p rf3/newroot
cat > rf3/init <<'EOT'
#!/bin/busybox sh
B=/bin/busybox
$B mount -t proc proc /proc; $B mount -t sysfs sys /sys; $B mount -t devtmpfs dev /dev
echo "NESTED-GUEST: init started on $($B uname -m) kernel $($B uname -r)"
for m in virtio_pci virtio_blk virtio_net crc16 mbcache jbd2 ext4; do $B modprobe $m 2>&1 | $B head -n 2; done
$B sleep 2
$B mount -t ext4 /dev/vda /newroot 2>&1 | $B head -n 3
$B grep -q ' /newroot ext4' /proc/mounts && echo "NESTED-ROOT: ext4 mounted" || echo "NESTED-ROOT: mount failed"
exec $B switch_root /newroot /init
EOT
chmod +x rf3/init
(cd rf3 && find . | cpio -o -H newc 2>/dev/null | gzip > ../initrd3.gz)
rm -rf er; mkdir -p er/bin er/proc er/sys er/dev er/tmp
cp /bin/busybox.static er/bin/busybox
for a in $APPLETS3 poweroff; do ln -sf busybox er/bin/$a; done
cat > er/init <<'EOT'
#!/bin/busybox sh
B=/bin/busybox
$B mount -t proc proc /proc; $B mount -t sysfs sys /sys; $B mount -t devtmpfs dev /dev
$B mount -o remount,rw / 2>&1 | $B head -n 2
echo "NESTED-EXT4ROOT: $($B grep ' / ' /proc/mounts | $B head -n 1)"
$B ip link set lo up; $B ip link set eth0 up
$B ifconfig eth0 10.0.2.15 netmask 255.255.255.0 up; $B route add default gw 10.0.2.2
n=0
while :; do
  n=$((n+1))
  up=$($B cut -d' ' -f1 /proc/uptime)
  if $B ping -c 1 -W 3 10.0.2.2 >/dev/null 2>&1; then p=ok; else p=fail; fi
  if $B dd if=/dev/vda of=/dev/null bs=64k count=8 skip=$n 2>/dev/null; then b=ok; else b=fail; fi
  echo $n >> /cnt; $B sync
  if [ "$($B tail -n 1 /cnt)" = "$n" ]; then w=ok; else w=fail; fi
  echo "TICK $n up=$up ping=$p blk=$b wr=$w its=$($B awk '/ITS/{t+=$2+$3}END{print t+0}' /proc/interrupts)"
  $B sleep 1
done
EOT
chmod +x er/init
rm -f ext4.img; mke2fs -q -t ext4 -d er ext4.img 64M && echo EXT4_IMG_OK
dd if=/dev/zero of=disk.img bs=512 count=16384 2>/dev/null
printf 'KVMITS-BLOCK-1' | dd of=disk.img bs=512 seek=7 conv=notrunc 2>/dev/null
ls -la Image initrd.gz initrd2.gz initrd3.gz disk.img ext4.img
gzip -t initrd.gz && echo INITRD1_GZ_OK; gzip -dc initrd.gz | cpio -t 2>&1 | head -n 4
echo SETUP_DONE
'''

COMMON = "timeout 600 qemu-system-aarch64 -accel kvm -cpu host -m 256 -nographic -no-reboot -kernel Image "
GREP = ("grep -a 'Booting Linux\\|Linux version\\|NESTED-\\|GICv3\\|ITS\\|arch_timer\\|rror\\|nable\\|SMP:\\|CPU1\\|nitramfs\\|nitrd\\|panic' q.log | tail -n 30")

# Case 1: no ITS, one CPU, no devices.
RUNQ = ("cd /root/n; " + COMMON + "-M virt,gic-version=3,its=off -smp 1 -initrd initrd.gz "
        "-append 'console=ttyAMA0 rdinit=/init ignore_loglevel panic=1 watchdog_thresh=60' > q.log 2>&1; "
        "echo QEMU_RC=$?; grep -a -c . q.log; " + GREP)

# Case 2: the default machine (ITS on), -smp 2, virtio-blk + virtio-net over PCI (MSI-X through the ITS).
RUNQ2 = ("cd /root/n; " + COMMON + "-M virt,gic-version=3 -smp 2 -initrd initrd2.gz "
         "-drive file=disk.img,if=none,format=raw,id=d0 -device virtio-blk-pci,drive=d0 "
         "-netdev user,id=n0 -device virtio-net-pci,netdev=n0 "
         "-append 'console=ttyAMA0 rdinit=/init ignore_loglevel panic=1 watchdog_thresh=60' > q2.log 2>&1; "
         "echo QEMU_RC=$?; grep -a -c . q2.log; head -n 4 q2.log | cut -c1-200; "
         "grep -a 'Booting Linux\\|NESTED-\\|GICv3\\|ITS\\|SMP:\\|CPU1\\|virtio\\|rror\\|nitramfs\\|panic' q2.log | tail -n 60; "
         "echo DISK_AFTER=$(dd if=disk.img bs=512 skip=9 count=1 2>/dev/null | head -c 14); "
         "echo MSI_ERRS=$(grep -ac 'Error sending MSI' q2.log)")


# GICv2 case (LEANDROS_GIC=2: the outer LeandrOS runs on a gic-version=2 virtualization=on machine, the Pi 5 shape):
# unmodified QEMU `-M virt,gic-version=2` with the in-kernel GICv2 vGIC (GICH/GICV, GICV mapped at the CPU interface).
RUNQV2 = ("cd /root/n; " + COMMON + "-M virt,gic-version=2 -smp 1 -initrd initrd.gz "
          "-append 'console=ttyAMA0 rdinit=/init ignore_loglevel panic=1 watchdog_thresh=60' > qv2.log 2>&1; "
          "echo QEMU_RC=$?; grep -a -c . qv2.log; "
          "grep -a 'Booting Linux\\|Linux version\\|NESTED-\\|GIC\\|arch_timer\\|rror\\|SMP:\\|nitramfs\\|panic' qv2.log | tail -n 30")

# Case 3: save/restore. The guest runs on an ext4 root over virtio-blk (ITS MSI-X) with virtio-net; QEMU migrates it
# to a file (`migrate "exec:cat > f"`, which saves the in-kernel vGIC/ITS: KVM_DEV_ARM_ITS_SAVE_TABLES, the GICR
# pending tables, GRP_* attrs), a fresh QEMU `-incoming` restores it; the guest must keep ticking (timer),
# pinging (virtio-net MSI), reading and writing the ext4 root (virtio-blk MSI) after the restore. Two rounds
# (the second saves a restored VM).
# Faults, MSI errors, RCU stalls and panics always fail. A soft lockup is excused (with the Call trace that starts within 1 s
# of kernel time after it, its own report) only when it falls BEFORE the uptime of the tick the first migration started at
# (arg 2; 0 = excuse nothing, used for every restored log): a nested guest under TCG load can lose 20+ s of vCPU time while it
# boots, and the soft-lockup detector measures wall time (watchdog_thresh=60 on the nested command lines too). A Call trace that
# does not follow an excused lockup still fails.
KMSG_SH = r"""
kmsg_up0() { grep -a '^TICK [0-9]* up=' "$1" | awk -v n="$2" '$2==n' | head -n 1 | sed 's/.* up=\([0-9.]*\).*/\1/'; }
kmsg_hits() { awk -v up="${2:-0}" '
BEGIN { until = -1 }
{ t = -1; if (match($0, /^\[ *[0-9.]+\]/)) { x = substr($0, RSTART + 1, RLENGTH - 2); gsub(/ /, "", x); t = x + 0 } }
/soft lockup/ { if (t >= 0 && t < up + 0) { until = t + 1; next } print; next }
/Oops|BUG:|Call trace|ext4.*error|blk_update_request|Error sending MSI|rcu.*stall|Kernel panic/ { if (/Call trace/ && t >= 0 && t <= until) next; print }
' "$1"; }
"""

MIGSH = r"""
@KMSG_SH@
ITS=$1; SMP=$2; ROUNDS=$3; ACC=$4
cd /root/n
runq() { log=$1; shift; timeout 900 qemu-system-aarch64 -accel kvm$ACC -cpu host -m 256 -smp $SMP -M virt,gic-version=3,its=$ITS \
  -display none -no-reboot -kernel Image -initrd initrd3.gz \
  -append 'console=ttyAMA0 rdinit=/init ignore_loglevel panic=1 watchdog_thresh=60' \
  -drive file=ext4.img,if=none,format=raw,id=d0 -device virtio-blk-pci,drive=d0 \
  -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
  -serial file:$log -monitor unix:mon.sock,server,nowait "$@" 2>$log.err; }
mon() { (echo "$1"; sleep 2) | socat - UNIX-CONNECT:mon.sock 2>&1 | tr -d '\r'; }
lastn() { grep -a '^TICK [0-9]* up=.* its=[0-9]*[[:space:]]*$' $1 2>/dev/null | tail -n 1 | cut -d' ' -f2; }  # whole lines only: a half-written tail line must not read as a tick
waitn() { # $1 log, $2 min tick, $3 timeout s
  i=0; while [ $i -lt $3 ]; do n=$(lastn $1); [ -n "$n" ] && [ "$n" -ge $2 ] && return 0; sleep 2; i=$((i+2)); done; return 1; }
rm -f mon.sock mig*.bin s*.log*
runq s0.log & P=$!
waitn s0.log 4 500 || echo MIG_BOOT_TIMEOUT
grep -a 'NESTED-' s0.log | head -n 8
grep -a '^TICK' s0.log | tail -n 1
prev=s0.log; r=1; MIGBASE=
while [ $r -le $ROUNDS ]; do
  base=$(lastn $prev); [ -z "$MIGBASE" ] && MIGBASE=$base
  echo "ROUND $r: migrating at tick $base"
  mon "migrate \"exec:cat > mig$r.bin\"" >/dev/null
  i=0; st=; while [ $i -lt 600 ]; do st=$(mon "info migrate" | grep -a -i 'status' | head -n 1); case "$st" in *completed*|*failed*|*cancel*) break;; esac; i=$((i+4)); done
  echo "ROUND $r: Migration status: $st"
  ls -la mig$r.bin | cut -c1-60
  mon quit >/dev/null; wait
  rm -f mon.sock
  echo "ROUND $r: devkvm: $(ls -l /dev/kvm 2>&1 | cut -c1-120) | open: $( (exec 3</dev/kvm) 2>&1 | cut -c1-120 ) | ls: $(ls /dev | tr '\n' ' ' | cut -c1-200)"
  dmesg 2>/dev/null | grep -a 'KVM' | tail -n 4 | cut -c1-200 | while read l; do echo "ROUND $r: kmsg: $l"; done
  runq s$r.log -incoming "exec:cat mig$r.bin" & P=$!
  waitn s$r.log $((base+6)) 400 || { echo "ROUND $r: NO PROGRESS after restore"; ls -la s$r.log* mon.sock 2>&1 | cut -c1-120 | while read l; do echo "ROUND $r: ls: $l"; done; ps | grep -a '[q]emu-system' | cut -c1-110 | while read l; do echo "ROUND $r: ps: $l"; done; }
  # PC/PSTATE and the next two instructions of every vCPU, four times: a WFI that never wakes shows the same
  # PC every time (timer/IRQ not delivered after the restore), a busy vCPU shows moving PCs.
  for k in 1 2 3 4; do for c in $(seq 0 $((SMP-1))); do mon "cpu $c" >/dev/null
    echo "ROUND $r: pc$k cpu$c: $(mon 'info registers' | grep -a -i 'PC=\|PSTATE' | head -n 2 | tr '\n' ' ' | cut -c1-200)"
    pcv=$(mon 'info registers' | grep -a -o 'PC=[0-9a-f]*' | head -n 1 | cut -d= -f2)
    echo "ROUND $r: pc$k cpu$c insn: $(mon "x/2i 0x$pcv" | grep -a '^0x\|^ *0x\|=>' | tr '\n' '|' | cut -c1-160)"; done; sleep 2; done
  # L1 kernel's own view (kernel/src/kvm/run.rs dump_state, every 20 s per vCPU): vtimer ctl/cval/cntvoff, PPI 27/30 vGIC state, LRs, exit counts
  dmesg 2>/dev/null | grep -a 'KVM\] dump' | tail -n 6 | cut -c1-420 | while read l; do echo "ROUND $r: l1: $l"; done
  echo "ROUND $r: vm: $(mon 'info status' | grep -a -i 'VM status' | head -n 1)"
  tail -n 6 s$r.log | cut -c1-200 | while read l; do echo "ROUND $r: serial: $l"; done
  grep -a -m1 -A12 'blocked for more than' s$r.log | cut -c1-150 | while read l; do echo "ROUND $r: hung: $l"; done
  head -n 4 s$r.log.err | cut -c1-200 | while read l; do echo "ROUND $r: stderr: $l"; done
  t1=$(lastn s$r.log); sleep 25; t2=$(lastn s$r.log)
  echo "ROUND $r: before=$base after=$t2"
  echo "ROUND $r: WINDOW t1=${t1:-0} t2=${t2:-0} gain=$(( ${t2:-0} - ${t1:-0} ))"
  echo "ROUND $r: OKTICKS: $(grep -a '^TICK' s$r.log | grep -a -c 'ping=ok blk=ok wr=ok')"
  grep -a '^TICK' s$r.log | tail -n 3
  echo "ROUND_PINGFAIL: $(grep -a -c 'ping=fail' s$r.log)"
  echo "ROUND_BLKFAIL: $(grep -a -c 'blk=fail' s$r.log)"
  echo "ROUND_WRFAIL: $(grep -a -c 'wr=fail' s$r.log)"
  prev=s$r.log; r=$((r+1))
done
mon quit >/dev/null; wait
echo "ERRS: $(cat s*.log.err | grep -a -i 'error\|fail' | head -n 5 | tr '\n' '|')"
# kmsg verdict: kmsg_hits (defined above) lists the bad lines of one log.
UP0=$(kmsg_up0 s0.log $MIGBASE)
{ kmsg_hits s0.log "${UP0:-0}"; for f in s[1-9]*.log; do [ -f "$f" ] && kmsg_hits $f 0; done; } > kmsg.hits
grep -a 'soft lockup' s*.log | head -n 2 | cut -c1-160 | while read l; do echo "SOFTLOCKUP-SEEN: $l"; done
head -n 3 kmsg.hits | cut -c1-160 | while read l; do echo "KMSG: $l"; done
echo "KMSG_N: $(grep -a -c . kmsg.hits)"
echo MIG_DONE
"""

MIGSH = MIGSH.replace("@KMSG_SH@", KMSG_SH)


def drv(*args, timeout=300, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def run_boot_cases(check, env):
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


def run_mig_case(check, env):
    b = base64.b64encode(MIGSH.encode()).decode()
    drv("run", f"echo {b} | base64 -d > /root/n/mig.sh", "60", "aarch64", timeout=100, env=env)
    # (its, smp, rounds, accel options): without the ITS (INTx through GICv3 SPIs) and with it (MSI-X through LPIs),
    # 1 and 2 vCPUs; the last variant migrates with KVM_CAP_DIRTY_LOG_RING (QEMU `-accel kvm,dirty-ring-size=4096`)
    variants = (("off", 1, 1, ""), ("on", 1, 1, ""), ("off", 2, 1, ""), ("on", 2, 2, ""), ("on", 2, 1, ",dirty-ring-size=4096"))
    # LEANDROS_KVMQEMU_VARIANTS=0,3 runs only those variants (soak of the flaky ones)
    sel = os.environ.get("LEANDROS_KVMQEMU_VARIANTS")
    if sel:
        variants = tuple(variants[int(i)] for i in sel.split(","))
    for its, smp, rounds, acc in variants:
        tag = f"migrate its={its}" + (" dirty-ring" if acc else "")
        rc, out = drv("run", f"sh /root/n/mig.sh {its} {smp} {rounds} {acc} 2>&1 | grep -a -v '^rg:' | tail -n 160", "2400", "aarch64", timeout=2500, env=env)
        print(out[-3500:])
        check(f"{tag}: nested guest boots from an ext4 root", "NESTED-ROOT: ext4 mounted" in out and "NESTED-EXT4ROOT:" in out, "ext4 root")
        check(f"{tag}: guest ticks before the save", "MIG_BOOT_TIMEOUT" not in out, "boot")
        for r in range(1, rounds + 1):
            check(f"{tag} round {r}: migration to a file completes", re.search(rf"ROUND {r}: Migration status: .*completed", out) is not None, "status")
            # reopen-after-close: the previous QEMU (and its /dev/kvm fd) is gone; the node must still exist and open
            check(f"{tag} round {r}: /dev/kvm reopens after the previous QEMU exited",
                  re.search(rf"ROUND {r}: devkvm: crw\S* .*/dev/kvm \| open: *\|", out) is not None, "/dev/kvm gone after close")
            check(f"{tag} round {r}: restored guest keeps running (timer, ping, blk, ext4 write)",
                  f"ROUND {r}: NO PROGRESS" not in out and f"ROUND {r}: before=" in out, "no progress after restore")

        for r in range(1, rounds + 1):
            m = re.search(rf"ROUND {r}: WINDOW t1=\d+ t2=\d+ gain=(-?\d+)", out)
            # sustained progress over a 25 s window (about one tick per 1-3 s), not a partial hang
            check(f"{tag} round {r}: restored guest ticks on across a 25 s window", m is not None and int(m.group(1)) >= 8, "sustained progress")
            m = re.search(rf"ROUND {r}: OKTICKS: (\d+)", out)
            check(f"{tag} round {r}: restored guest completed ping+blk+ext4 write ticks", m is not None and int(m.group(1)) >= 8, "ok ticks after restore")

        def worst(t):
            v = [int(x) for x in re.findall(t + r": (\d+)", out)]
            return max(v) if v else 99
        # one probe may be in flight across the save (slirp does not migrate): allow a single miss per round
        check(f"{tag}: restored guest pings the gateway", worst("ROUND_PINGFAIL") <= 1, "ping")
        check(f"{tag}: restored guest reads virtio-blk", worst("ROUND_BLKFAIL") == 0, "blk")
        check(f"{tag}: restored guest writes the ext4 root", worst("ROUND_WRFAIL") == 0, "write")
        check(f"{tag}: no kernel fault / MSI error in the nested guest log", "KMSG_N: 0" in out, "kmsg")



def selftest_kmsg():
    """Offline check of the kmsg filter (sh/awk, no VM)."""
    lock = ["[   24.444606] watchdog: BUG: soft lockup - CPU#0 stuck for 22s! [pr/ttyAMA0:26]",
            "[   24.463571] Call trace:", "[   24.464000]  console_flush_all+0x1c/0x40"]
    tick = ["TICK 4 up=55.70 ping=ok blk=ok wr=ok its=3", "TICK 5 up=56.72 ping=ok blk=ok wr=ok its=3"]
    late = [l.replace("[   24.4", "[   60.4") for l in lock]
    cases = [("boot lockup before the migration", lock, 0),
             ("lockup after the migration start", late, 2),
             ("unrelated Oops", lock + ["[   30.000000] Oops: Internal error: Oops: 96000005"], 1),
             ("Call trace without an excused lockup", lock + ["[   40.000000] Call trace:"], 1),
             ("Call trace long after the lockup report", lock + ["[   27.000000] Call trace:"], 1)]
    bad = 0
    for name, lines, want in cases:
        with tempfile.TemporaryDirectory() as d:
            open(d + "/s0.log", "w").write("\n".join(tick + lines) + "\n")
            sh = KMSG_SH + 'u=$(kmsg_up0 s0.log 5); echo "up0=$u"; kmsg_hits s0.log "$u"'
            out = subprocess.run(["sh", "-c", sh], cwd=d, capture_output=True, text=True, errors="replace").stdout.splitlines()
            n = len([l for l in out if not l.startswith("up0=")])
            ok = n == want and out and out[0] == "up0=56.72"
            bad += not ok
            print(("PASS" if ok else "FAIL"), name, "hits", n, "want", want)
    return 1 if bad else 0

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
                mig_only = os.environ.get("LEANDROS_KVMQEMU_CASE") == "mig"
                if not mig_only:
                    run_boot_cases(check, env)
                run_mig_case(check, env)
    finally:
        try: drv("stop", timeout=60, env=env)
        except Exception: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"kvmqemutest: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    if "--selftest-kmsg" in sys.argv:
        sys.exit(selftest_kmsg())
    sys.exit(main())
