#!/usr/bin/env python3
"""udiskstest - suite `udisks`: a USB stick reaches the desktop's services, checked without a desktop.

udevd runs and has looked at the devices of the boot; programs can send uevents to each other (`uevtest user`). A stick with one FAT32
partition is plugged in: udevd knows its label, the permissions of the nodes in /dev are the kernel's, udisksctl lists it. The login user
mounts it below /run/media and reads a file, cannot mount a built-in disk, nor mount anything from outside a local session, and gio (what cosmic-files uses) shows the stick by its name.
Types and options other than the allowed ones are refused, as are an f2fs stick and one that /etc/fstab names.
It is pulled while mounted: the mount, the nodes and the udisks objects go away; a second stick, which says that its medium
is not removable (as USB hard disks do), works. Then the guest starts again with a
udevd that fails at once: the login comes up as before, udisksctl answers, and no process waits for udevd.

The same suite is the test of the loadable usb-storage: build with CONFIG_MODULES=y and CONFIG_USB_STORAGE=m in .config.

Usage: LEANDROS_RUN_ID=<id> udiskstest.py [x86_64|aarch64]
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
sys.path.insert(0, HERE)
import fatimg  # noqa: E402

DRV = [sys.executable, os.path.join(HERE, "driver.py")]
START = 2048  # first sector of the partition
TEXT = "hello from the stick"


def make_stick(path, label):
    part = path + ".part"
    fatimg.build_fat(part, {"hello.txt": fatimg.File(TEXT.encode() + b"\n")}, ftype=32, size_mb=40, label=label.encode().ljust(11))
    data = open(part, "rb").read()
    os.unlink(part)
    with open(path, "wb") as f:
        f.truncate(START * 512 + len(data))
        f.seek(440)
        f.write(struct.pack("<IH8sII", 0x1EAD0001, 0, bytes([0, 0, 0, 0, 0x0C, 0, 0, 0]), START, len(data) // 512))
        f.seek(510)
        f.write(b"\x55\xaa")
        f.seek(START * 512)
        f.write(data)


def f2fs_volume():
    """The first MiB of a volume that is recognised as f2fs; not one that can be mounted."""
    b = bytearray(1 << 20)
    struct.pack_into("<IHHIII", b, 1024, 0xF2F52010, 1, 16, 9, 3, 12)
    b[1024 + 108:1024 + 124] = bytes(range(1, 17))
    b[1024 + 124:1024 + 136] = "STICK3".encode("utf-16-le")
    return bytes(b)


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    rid = f"{caller}-udisks" if caller else "x"
    img = os.path.join(REPO, f"udisks-{rid}.img")
    env = dict(os.environ, LEANDROS_RUN_ID=rid)
    # A mouse is there from the start: a controller without any device at boot is another test.
    env["LEANDROS_QEMU_EXTRA"] = "-device qemu-xhci,id=xhs -device usb-mouse,bus=xhs.0,id=m0"
    fails = []

    def d(*a, timeout=200):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.returncode, p.stdout + p.stderr

    def sh(c, t=40):
        return d("run", c, str(t), timeout=t + 60)[1].replace("\r", "")

    def user(c, t=60):
        return sh(f"su leandro -c '{c}' 2>&1", t)

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail[-600:] if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)
        return ok

    def until(cmd, pred, secs=40):
        end = time.time() + secs
        while True:
            o = sh(cmd)
            if pred(o) or time.time() > end:
                return o
            time.sleep(1)

    def plug(n, volume=None):
        make_stick(img, f"STICK{n}")
        if volume:
            with open(img, "r+b") as f:
                f.seek(START * 512)
                f.write(volume)
        d("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": f"st{n}", "file": {"driver": "file", "filename": img}}), timeout=60)
        d("qmp", "device_add", json.dumps({"driver": "usb-storage", "bus": "xhs.0", "drive": f"st{n}", "id": f"stick{n}", "removable": n == 1}), timeout=60)
        o = until(f"readlink -f /dev/disk/by-label/STICK{n}", lambda o: re.search(r"^/dev/sd[a-z]+1$", o, re.M))
        m = re.search(r"^/dev/(sd[a-z]+1)$", o, re.M)
        return m and m.group(1)

    def unplug(n):
        d("qmp", "device_del", json.dumps({"id": f"stick{n}"}), timeout=60)

    try:
        d("stop", timeout=60)
        if d("start", arch, timeout=300)[0] or d("login", "root", "root", "240", timeout=400)[0]:
            print("FAIL udisks: boot or login")
            return 1
        ready = "ls /run/udev/ready.$(cat /proc/sys/kernel/random/boot_id) && echo REA''DY; sv status /etc/service/udevd"
        o = until(ready, lambda o: "READY" in o, 60)
        if not check("udevd runs and has looked at the devices of the boot", "READY" in o and "run: /etc/service/udevd" in o, o):
            return 1
        o = sh("uevtest user")
        check("programs can send uevents to each other", "uevtest user: PASS" in o, o)
        perms = "for f in /dev/sd* /dev/vd* /dev/nvme*n* /dev/bus/usb/*/*; do [ -e $f ] && stat -c 'P %n %a %u:%g' $f; done"

        def odd(o):
            return [x for x in re.findall(r"^P (\S+) (\S+) (\S+)$", o, re.M) if x[1:] != (("600", "0:0") if "/bus/" in x[0] else ("660", "0:6"))]
        o = sh(perms)
        check("the nodes keep the kernel's owner and mode", "P /dev/" in o and not odd(o), str(odd(o)) or o)
        builtin = sh("cat /proc/mounts")

        part = plug(1)
        if not check("udevd makes the label link of the stick", part is not None, sh("ls -l /dev/disk/*; dmesg | tail -n 5")):
            return 1
        disk = part[:-1]
        o = sh(f"udevadm info /dev/{part}; udevadm info /dev/{disk}")
        check("udevd knows file system and bus", all(x in o for x in ("ID_FS_TYPE=vfat", "ID_FS_LABEL=STICK1", "ID_BUS=usb", "ID_SERIAL=")), o)
        o = sh(perms)
        check("the stick's nodes have the kernel's owner and mode", f"P /dev/{part} " in o and not odd(o), str(odd(o)) or o)
        o = user("udisksctl status", 60)
        check("udisksctl lists the disk", re.search(rf"\b{disk}\b", o) is not None, o)
        o = user(f"udisksctl info -b /dev/{part}")
        check("the partition is a user's, not the system's", re.search(r"HintSystem:\s+false", o) is not None and re.search(r"IdLabel:\s+STICK1", o) is not None, o)
        o = user("mkdir -p /tmp/xr-udisks; XDG_RUNTIME_DIR=/tmp/xr-udisks dbus-run-session -- gio mount -l", 90)
        check("gio lists the volume by its label", "STICK1" in o, o)

        # The same user, but not from a login: a service started it.
        sh("mkdir -p /etc/service/udtest && printf '#!/bin/sh\\nexec >/tmp/udtest.out 2>&1\\n/bin/su leandro -c \"udisksctl mount "
           f"--no-user-interaction -b /dev/{part}\"\\necho RC=$?\\nsv once .\\n' > /etc/service/udtest/run && chmod 755 /etc/service/udtest/run")
        o = until("cat /tmp/udtest.out", lambda o: "RC=" in o and "cat:" not in o, 60)
        sh("sv exit /etc/service/udtest; rm -rf /etc/service/udtest")
        check("without a local session the user is refused", "Mounted" not in o and re.search(r"NotAuthorized|Not authorized", o) is not None, o)
        for opt, what in (("-t xfs", "another file system type than the one on the stick"), ("-t f2fs", "f2fs for a FAT stick"),
                          ("-o suid", "the option suid"), ("-o dev", "the option dev")):
            o = user(f"udisksctl mount --no-user-interaction {opt} -b /dev/{part}")
            check(f"udisks refuses {what}", "Mounted" not in o and re.search(r"OptionNotPermitted|not allowed", o) is not None, o)
        o = sh(f"cp -p /etc/fstab /tmp/fstab.ud; echo 'LABEL=STICK1 /mnt vfat noauto 0 0' >> /etc/fstab; sleep 1; "
               f"su leandro -c 'udisksctl mount --no-user-interaction -b /dev/{part}' 2>&1; cat /tmp/fstab.ud > /etc/fstab; rm /tmp/fstab.ud; sleep 1")
        check("a volume that fstab names is the administrator's", "Mounted" not in o and re.search(r"NotAuthorized|Not authorized", o) is not None, o)
        o = user(f"udisksctl mount -b /dev/{part}")
        m = re.search(r"Mounted /dev/\S+ at (/run/media/leandro/STICK1)\b", o)
        if check("the login user mounts it", m is not None, o):
            o = user(f"cat {m.group(1)}/hello.txt; stat -c \"O %U\" {m.group(1)}/hello.txt")
            check("and reads a file as its owner", TEXT in o and "O leandro" in o, o)
            o = sh("grep STICK1 /proc/mounts")
            check("with nosuid and nodev", "nosuid" in o and "nodev" in o, o)
        src = re.search(r"^/dev/(\S+) / ", builtin, re.M)
        if check("the root disk is known", src is not None, builtin):
            o = user(f"udisksctl mount --no-user-interaction -b /dev/{src.group(1)}")
            check("a built-in disk is refused", "Mounted" not in o and re.search(r"NotAuthorized|AlreadyMounted|Not authorized|already mounted", o) is not None, o)

            o = sh(f"udevadm info /dev/{src.group(1)}; echo MA''RK; udevadm info /dev/{part}; cat /run/udev/rules.d/75-system-disk.rules")
            mine, _, stick = o.partition("MARK")
            check("the disk the system runs from is the system's, the stick is not", "UDISKS_SYSTEM=1" in mine and "E: UDISKS_SYSTEM" not in stick, o)

        unplug(1)
        o = until(f"grep -c STICK1 /proc/mounts; test -e /dev/{disk} || echo NO''DE; test -L /dev/disk/by-label/STICK1 || echo NO''LINK",
                  lambda o: re.search(r"^0$", o, re.M) and "NODE" in o and "NOLINK" in o)
        check("pulled while mounted: mount, node and link are gone", re.search(r"^0$", o, re.M) is not None and "NODE" in o and "NOLINK" in o, o)
        o = until("udisksctl dump | grep -c STICK1; test -e /run/media/leandro/STICK1 || echo NO''DIR", lambda o: re.search(r"^0$", o, re.M) and "NODIR" in o, 20)
        check("udisks forgot it and removed the mount point", re.search(r"^0$", o, re.M) is not None and "NODIR" in o, o)
        part = plug(2)
        o = user(f"udisksctl mount -b /dev/{part}") if part else "no node"
        check("a second stick, not marked removable, is mounted", "/run/media/leandro/STICK2" in o, o)
        user(f"udisksctl unmount -b /dev/{part}")
        unplug(2)
        until("test -L /dev/disk/by-label/STICK2 || echo NO''LINK", lambda o: "NOLINK" in o)
        part = plug(3, f2fs_volume())
        o = sh(f"udevadm info /dev/{part}") if part else "no node"
        check("an f2fs stick is recognised", "ID_FS_TYPE=f2fs" in o, o)
        for opt in ("", "-t vfat"):
            o = user(f"udisksctl mount --no-user-interaction {opt} -b /dev/{part}") if part else "no node"
            check(f"and not mounted for a user {opt}", "Mounted" not in o and re.search(r"NotAuthorized|Not authorized", o) is not None, o)
        unplug(3)

        # A udevd that fails at once, from the next start on.
        old = sh("cat /proc/sys/kernel/random/boot_id")
        sh("mv /sbin/udevd /sbin/udevd.real && printf '#!/bin/sh\\nexit 1\\n' > /sbin/udevd && chmod 755 /sbin/udevd && sync && echo SA''VED")
        d("run", "reboot", "5", timeout=60)
        time.sleep(5)
        up = d("login", "root", "root", "240", timeout=400)[0] == 0
        o = sh("cat /proc/sys/kernel/random/boot_id; test -S /run/udev/control || echo NO''UDEVD") if up else ""
        check("the system starts with a failing udevd", up and "NOUDEVD" in o and not set(re.findall(r"[0-9a-f-]{36}", old)) & set(re.findall(r"[0-9a-f-]{36}", o)), o)
        o = sh("sv status /etc/service/sshd; s=$(date +%s); udisksctl status > /tmp/ud.out 2>&1; echo RC=$? SECS=$(($(date +%s) - s))", 60)
        m = re.search(r"RC=(\d+) SECS=(\d+)", o)
        check("services run and udisksctl answers soon", "run: /etc/service/sshd" in o and m is not None and m.group(1) == "0" and int(m.group(2)) <= 20, o)
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        for f in (img, img + ".part"):
            if os.path.exists(f):
                os.unlink(f)
    print(("FAIL udisks_" + arch + ": " + ", ".join(fails)) if fails else f"PASS udisks_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
