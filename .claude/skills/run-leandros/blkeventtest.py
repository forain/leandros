#!/usr/bin/env python3
"""blkeventtest - suite `blkevent`: what udev and udisks need to notice a USB stick.

A stick with one partition is plugged into a running guest and pulled again. Checked: add and remove events of the disk and the partition
(DEVNAME, DEVTYPE, MAJOR, MINOR, PARTN), DEVPATH is a directory in /sys below the USB device, the links in /sys/class/block,
/sys/dev/block and /sys/bus/usb/devices lead there, `uevent` and `subsystem` files, and writing `add` into `uevent` sends the event again.

Usage: LEANDROS_RUN_ID=<id> blkeventtest.py [x86_64|aarch64]
"""
import json
import os
import re
import struct
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    rid = f"{caller}-blkevent" if caller else "x"
    img = os.path.join(REPO, f"blkevent-{rid}.img")
    env = dict(os.environ, LEANDROS_RUN_ID=rid)
    # A mouse is there from the start: a controller without any device at boot is another test.
    env["LEANDROS_QEMU_EXTRA"] = "-device qemu-xhci,id=xhs -device usb-mouse,bus=xhs.0,id=m0"
    fails = []

    def d(*a, timeout=200):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.returncode, p.stdout + p.stderr

    def sh(c, t=30):
        return d("run", c, str(t), timeout=t + 60)[1].replace("\r", "")

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)

    def events():
        return [dict(kv.split("=", 1) for kv in l.split("|") if "=" in kv) for l in re.findall(r"^UEV (.*)$", sh("cat /tmp/uev.log"), re.M)]

    def wait(pred, secs=40):
        end = time.time() + secs
        while True:
            hit = [e for e in events() if pred(e)]
            if hit or time.time() > end:
                return hit
            time.sleep(1)

    with open(img, "wb") as f:
        f.truncate(16 << 20)
        f.seek(446)
        f.write(struct.pack("<8sII", bytes([0, 0, 0, 0, 0x0C, 0, 0, 0]), 2048, 20480))
        f.seek(510)
        f.write(b"\x55\xaa")
    try:
        d("stop", timeout=60)
        if d("start", arch, timeout=300)[0] or d("login", "root", "root", "240", timeout=400)[0]:
            print("FAIL blkevent: boot or login")
            return 1
        # udevd looks at the devices of the boot (`udevadm trigger`) on its own time, which can be after the login. A stick plugged in
        # before that gets an `add` of this look too, with the SYNTH_UUID of an event written into `uevent`.
        end = time.time() + 120
        while True:
            o = sh("ls /run/udev/ready.$(cat /proc/sys/kernel/random/boot_id) && echo REA''DY")
            if "READY" in o or time.time() > end:
                break
            time.sleep(1)
        check("udevd has looked at the devices of the boot", "READY" in o, o[-300:])
        if fails:
            return 1
        sh("rm -f /tmp/uev.log; (uevtest log 600 >/tmp/uev.log 2>&1 &); sleep 1; cat /tmp/uev.log")
        d("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": "st", "file": {"driver": "file", "filename": img}}), timeout=60)
        d("qmp", "device_add", json.dumps({"driver": "usb-storage", "bus": "xhs.0", "drive": "st", "id": "stick"}), timeout=60)

        def blk(act, typ):
            # Not the events that udevd asked for (SYNTH_UUID): it looks at the disks that were there at boot.
            return lambda e: "SYNTH_UUID" not in e and e.get("SUBSYSTEM") == "block" and e.get("ACTION") == act and e.get("DEVTYPE") == typ
        part, disk = wait(blk("add", "partition")), wait(blk("add", "disk"), 5)
        check("add events for the disk and its partition", len(part) == 1 and len(disk) == 1, str(events())[-400:])
        if fails:
            return 1
        part, disk = part[0], disk[0]
        dn, pn = disk["DEVNAME"], part["DEVNAME"]
        check("the event names device, numbers and partition", part.get("PARTN") == "1" and pn == dn + "1"
              and sh(f"stat -c 'NUM %Hr:%Lr' /dev/{pn}").find(f"NUM {part['MAJOR']}:{part['MINOR']}") >= 0, str(part))
        dp, pp = disk["DEVPATH"], part["DEVPATH"]
        check("the device path goes through the USB interface", re.fullmatch(r"/devices/platform/usb\d+/([\d.-]+)/\1:1\.\d+/block/" + dn, dp) is not None, dp)
        check("the partition is below its disk", pp == f"{dp}/{pn}", pp)
        port = dp.split("/")[4]
        o = sh(f"echo A=$(readlink -f /sys/class/block/{pn}); echo B=$(readlink -f /sys/dev/block/{part['MAJOR']}:{part['MINOR']}); "
               f"echo C=$(readlink -f /sys/bus/usb/devices/{port}); echo D=$(readlink -f /sys{pp}/subsystem); echo E=$(readlink -f /sys{dp}/../../subsystem); "
               f"echo F=$(cat /sys{dp}/../../bInterfaceClass) $(cat /sys{dp}/size) $(cat /sys{pp}/partition) $(cat /sys{pp}/start) G=$(ls /sys{dp} | grep -c {pn}); "
               f"cat /sys{pp}/uevent")
        for n, want in (("A", "/sys" + pp), ("B", "/sys" + pp), ("C", "/sys" + dp.rsplit("/", 3)[0]), ("D", "/sys/class/block"), ("E", "/sys/bus/usb"),
                        ("F", "08 32768 1 2048 G=1")):
            check(f"/sys: {n} is {want}", re.search(rf"^{n}={re.escape(want)}$", o, re.M) is not None, o[-500:])
        check("the uevent file has the lines of the event", all(f"{k}={part[k]}" in o for k in ("MAJOR", "MINOR", "DEVNAME", "DEVTYPE", "PARTN")), o[-300:])
        sh(f"echo change > /sys{pp}/uevent; echo plug > /sys{pp}/uevent")
        again = wait(lambda e: e.get("DEVPATH") == pp and e.get("SYNTH_UUID") == "0", 10)
        check("an action written to uevent sends one event, nonsense none", len(again) == 1 and again[0]["ACTION"] == "change", str(again))
        d("qmp", "device_del", json.dumps({"id": "stick"}), timeout=60)
        gone = wait(blk("remove", "disk")) + wait(blk("remove", "partition"), 5)
        check("remove events with the same paths", sorted(e["DEVPATH"] for e in gone) == [dp, pp], str(gone))
        order = [(e["ACTION"], e["DEVTYPE"]) for e in events() if e.get("SUBSYSTEM") == "block" and "SYNTH_UUID" not in e]
        check("disk first when added, partition first when removed", order == [("add", "disk"), ("add", "partition"), ("remove", "partition"), ("remove", "disk")], str(order))
        check("the directories are gone", "GONE" in sh(f"test -e /sys/class/block/{dn} || test -e /sys{dp} || echo GO''NE"))
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        if os.path.exists(img):
            os.unlink(img)
    print(("FAIL blkevent_" + arch + ": " + ", ".join(fails)) if fails else f"PASS blkevent_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
