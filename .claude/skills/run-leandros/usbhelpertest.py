#!/usr/bin/env python3
"""usbhelpertest - suite `usbhelper`: USB modules are asked from modprobe (kmod.helper=1).

Needs a kernel with USB_STORAGE=m (fleet run --kcfg usbfsmod or usbfsy). Boots a private copy of the image with
kmod.helper=1 and plugs a QEMU usb-storage stick into the running guest, with usbfs (the driver that takes anything)
present. Checked: `install` and `blacklist` lines count; the hot-plug scan does not wait for modprobe (another device is
there while an install line still sleeps) and the stick gets usb_storage afterwards, also when that takes longer than the
30 s of a request; an install line that does not end is started once however often the stick is plugged in, and is given up
after 180 s; the usbfs line of modules.alias takes interfaces of every class; without a modprobe program the
kernel loads by itself; with one that is there and cannot run it loads nothing.

Usage: LEANDROS_RUN_ID=<id> usbhelpertest.py [x86_64|aarch64]
"""
import json
import os
import re
import subprocess
import sys
import time

import imgclone

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
CONF = "/etc/modprobe.d/uh.conf"


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    rid = f"{caller}-usbhelper" if caller else "usbhelper"
    img = os.path.join(REPO, f"usbhelper-{rid}.img")
    boot = os.path.join(REPO, f"usbhelper-boot-{rid}.img")
    env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_DISK_IMAGE=boot)
    # A mouse is there from the start: a controller without any device at boot is another test.
    env["LEANDROS_QEMU_EXTRA"] = "-device qemu-xhci,id=xhs -device usb-mouse,bus=xhs.0,id=m0"
    fails = []

    def d(*a, timeout=200):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.returncode, p.stdout + p.stderr

    def sh(c, t=60):
        return d("run", c, str(t), timeout=t + 60)[1].replace("\r", "")

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)

    def num(expr):
        """The number that `expr` prints in the guest, or -1. The command's own echo does not match."""
        if expr in (seen, gone):
            return newest(expr)
        m = re.findall(r"NUM=(\d+)", sh(f"echo NUM=$({expr})"))
        return int(m[-1]) if m else -1

    def newest(expr):
        """The time in microseconds of the newest line that `expr` shows, or -1. Not a count: dmesg shows the last
        256 KiB, so old lines leave it while a new one is waited for. A line shown again keeps its old time."""
        what = "ID 46f4:0001[^\n]*connected on" if expr == seen else "disconnected from"
        m = re.findall(r"\[ *(\d+)\.(\d{6})\] \[USB\] Bus [^\n]*" + what, sh(expr))
        return max((int(a) * 1000000 + int(b) for a, b in m), default=-1)

    def until(expr, pred, secs=40):
        end = time.time() + secs
        while True:
            v = num(expr)
            if pred(v) or time.time() > end:
                return v
            time.sleep(1)

    seen = "dmesg | grep -a '[I]D 46f4:0001.*connected on' | tail -n 3"
    gone = "dmesg | grep -a '[d]isconnected from' | tail -n 3"
    loaded = "grep -c '^usb_storage ' /proc/modules"
    disks = "grep -c ' sd[a-z]$' /proc/partitions"

    def plug():
        n = num(seen)
        d("qmp", "device_add", json.dumps({"driver": "usb-storage", "bus": "xhs.0", "drive": "st", "id": "stick"}), timeout=60)
        return n

    def unplug():
        n = num(gone)
        d("qmp", "device_del", json.dumps({"id": "stick"}), timeout=60)
        check("the stick left", until(gone, lambda v: v > n) > n)
        o = sh("i=0; while grep -q '^usb_storage ' /proc/modules && [ $i -lt 100 ]; do modprobe -r -i usb_storage 2>/dev/null || sleep 0.1; i=$((i+1)); done")
        check("usb_storage is unloaded again", until(loaded, lambda v: v == 0, 10) == 0, o[-300:])

    with open(img, "wb") as f:
        f.truncate(16 << 20)
    try:
        d("stop", timeout=60)
        src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
        if os.path.exists(boot):
            os.unlink(boot)
        if subprocess.run([*imgclone.CPC, src, boot]).returncode != 0:
            import shutil
            shutil.copyfile(src, boot)
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot, "kmod.helper=1"], check=True, stdout=subprocess.DEVNULL)
        if d("start", arch, timeout=300)[0] or d("login", "root", "root", "240", timeout=400)[0]:
            print("FAIL usbhelper: boot or login")
            return 1
        d("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": "st", "file": {"driver": "file", "filename": img}}), timeout=60)

        # On a kernel with usb_storage built in no modprobe line can count: say that, not a failure for each of them.
        if num("ls /lib/modules/*/usb_storage.kmod /run/modules/*/usb_storage.kmod 2>/dev/null | grep -c .") < 1:
            check("usb_storage is a module (fleet run --kcfg usbfsmod)", False, "no usb_storage.kmod in the image")
            return 1

        # The boot list loads usb_storage (modules/BOOT): take it out, and have the catch-all there.
        # (With USB_DEVIO=y usbfs is built in and there is nothing to load.)
        o = sh("mkdir -p /root/uh /etc/modprobe.d; modprobe usbfs; echo FS_RC=$?; modprobe -r usb_storage; echo RM_RC=$?")
        there = num("grep -c '^usbfs ' /proc/modules") == 1 or num("ls /lib/modules/*/usbfs.kmod /run/modules/*/usbfs.kmod 2>/dev/null | grep -c .") == 0
        check("usbfs is there and usb_storage is not loaded", there and num(loaded) == 0, o[-300:])
        if fails:
            return 1

        sh(f"echo 'install usb_storage echo ran >> /root/uh/ran' > {CONF}")
        n = plug()
        check("an install line runs for a stick", until("grep -c ran /root/uh/ran", lambda v: v >= 1) >= 1)
        check("the stick is listed", until(seen, lambda v: v > n) > n)
        check("the install line was the answer: no module, no disk", num(loaded) == 0 and num(disks) == 0)
        unplug()

        sh(f"echo 'blacklist usb_storage' > {CONF}")
        n = plug()
        check("the stick is listed", until(seen, lambda v: v > n) > n)
        time.sleep(3)
        check("a blacklist line stops the module", num(loaded) == 0 and num(disks) == 0)
        unplug()

        # An install line that takes its time. The enumerator used to stand up to 10 s for it, so this one is shorter.
        sh("rm -f /root/uh/done; { echo 'sleep 9'; echo ': > /root/uh/done'; echo 'modprobe -i usb_storage'; } > /root/uh/slow.sh; "
           f"echo 'install usb_storage /bin/sh /root/uh/slow.sh' > {CONF}")
        n = plug()
        v = until(seen, lambda v: v > n)
        check("the stick is listed while its install line still runs", v > n and num("ls /root/uh | grep -c '^done$'") == 0)
        check("then the module is loaded", until(loaded, lambda v: v == 1) == 1)
        check("and gets the stick, not the catch-all driver", until(disks, lambda v: v == 1) == 1, sh("dmesg | grep -a -i 'usb\\|kmod' | tail -n 20")[-900:])
        unplug()

        # Longer than the 30 s that a request waits: the stick is kept, and needs no replug.
        sh("rm -f /root/uh/done; { echo 'sleep 36'; echo ': > /root/uh/done'; echo 'modprobe -i usb_storage'; } > /root/uh/slow.sh")
        n = plug()
        check("the stick is listed", until(seen, lambda v: v > n) > n)
        late = "dmesg | grep -a -c '[n]o answer from /usr/sbin/modprobe yet'"
        check("the request is late", until(late, lambda v: v >= 1, 60) >= 1 and num("ls /root/uh | grep -c '^done$'") == 0)
        check("a late helper loads the module", until(loaded, lambda v: v == 1) == 1)
        check("and the stick is bound without a replug", until(disks, lambda v: v == 1) == 1, sh("dmesg | grep -a -i 'usb\\|kmod' | tail -n 20")[-900:])
        unplug()

        # An install line that does not end (until the file `stop` is there).
        sh("{ echo 'echo hung >> /root/uh/hung'; echo 'while [ ! -e /root/uh/stop ]; do sleep 1; done'; echo ': > /root/uh/left'; } > /root/uh/hang.sh; "
           f": > /root/uh/hung; echo 'install usb_storage /bin/sh /root/uh/hang.sh' > {CONF}")
        hung = "grep -c hung /root/uh/hung"
        gaveup = "dmesg | grep -a -c '46f4:0001: [m]odprobe takes too long'"
        refused = "dmesg | grep -a -c '46f4:0001: [n]ot asked for: an earlier request still runs'"
        for i in range(3):
            n = plug()
            check(f"the stick is listed ({i + 1})", until(seen, lambda v: v > n) > n)
            check(f"one helper hangs ({i + 1})", until(hung, lambda v: v >= 1) == 1)
            if i < 2:
                unplug()
        check("the request is given up", until(gaveup, lambda v: v >= 1, 240) == 1)
        unplug()
        n = plug()
        check("a stick is listed after that", until(seen, lambda v: v > n) > n)
        check("and waits for no helper", until(refused, lambda v: v >= 1) == 1 and num(hung) == 1)
        unplug()
        sh(f"rm {CONF}; : > /root/uh/stop")
        # `left` is written before the shell and modprobe have ended, and the kernel only then forgets the request.
        check("the helper ends", until("ls /root/uh | grep -c '^left$'", lambda v: v == 1) == 1
              and until("cat /proc/[0-9]*/comm 2>/dev/null | grep -c '^modprobe$'", lambda v: v < 1) < 1)
        time.sleep(3)
        plug()
        check("then modprobe is asked again", until(disks, lambda v: v == 1) == 1, sh("dmesg | grep -a -i 'usb\\|kmod' | tail -n 20")[-900:])
        unplug()

        if num("ls /lib/modules/*/usbfs.kmod /run/modules/*/usbfs.kmod 2>/dev/null | grep -c .") > 0:
            alias = "usb:v1234p5678d0000dc00dsc00dp00ic%sisc%sip%sin00"
            check("the catch-all alias takes every class", num(f"modprobe -R {alias % ('DC', '01', 'FF')} | grep -c '^usbfs$'") == 1)
            o = sh(f"echo LAST=$(modprobe -R {alias % ('08', '06', '50')} | tail -n 1)")
            check("and comes after the specific module", "LAST=usbfs" in o and num(f"modprobe -R {alias % ('08', '06', '50')} | grep -c '^usb_storage$'") == 1, o[-300:])

        sh(f"echo 'blacklist usb_storage' > {CONF}; echo /usr/sbin/uh-no-modprobe > /proc/sys/kernel/modprobe")
        plug()
        check("no modprobe program: the kernel loads by itself", until(loaded, lambda v: v == 1) == 1 and until(disks, lambda v: v == 1) == 1)
        check("and says so", num("dmesg | grep -a -c '[u]h-no-modprobe cannot be executed'") >= 1)
        unplug()

        sh("echo x > /root/uh/noexec; chmod 644 /root/uh/noexec; echo /root/uh/noexec > /proc/sys/kernel/modprobe")
        plug()
        check("a program that cannot run is said", until("dmesg | grep -a -c '[u]h/noexec did not run (error 13'", lambda v: v >= 1) >= 1)
        time.sleep(2)
        check("and nothing is loaded past the blacklist line", num(loaded) == 0 and num(disks) == 0)

        o = sh(f"echo /usr/sbin/modprobe > /proc/sys/kernel/modprobe; rm -r /root/uh {CONF}; echo END_UH")
        check("guest alive", "END_UH" in o, o[-300:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"KERNEL PANIC|\bOops\b|[Dd]ata [Aa]bort", l)]
        check("no panic in the console log", not bad, str(bad[:3]))
    finally:
        d("stop", timeout=60)
        for f in (img, boot):
            if os.path.exists(f):
                os.unlink(f)
    print("usbhelper: " + ("FAIL " + ", ".join(fails) if fails else "PASS"))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
