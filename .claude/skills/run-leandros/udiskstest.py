#!/usr/bin/env python3
"""udiskstest - suite `udisks`: a USB stick reaches the desktop's services, checked without a desktop.

udevd runs and has looked at the devices of the boot; programs can send uevents to each other (`uevtest user`). A stick with one FAT32
partition is plugged in: udevd knows its label, the permissions of the nodes in /dev are the kernel's, udisksctl lists it. The login user
mounts it below /run/media and reads a file, cannot mount a built-in disk, nor mount anything from outside a local session, and gio (what cosmic-files uses) shows the stick by its name.
Types and options other than the allowed ones are refused, as are an f2fs stick and one that /etc/fstab names, a user logged in over
ssh or on a virtual terminal that is not on the screen, an unmounted partition of a built-in disk, and formatting. Neither ejecting nor
switching off touches a stick that is mounted, and what one user mounted stays mounted when another one tries. Unmounted, the drive
obeys: a medium that is ejected is gone, and a stick that is switched off leaves /dev and /sys until it is plugged in again.
It is pulled while mounted: the mount, the nodes and the udisks objects go away; a second stick, which says that its medium
is not removable (as USB hard disks do), works. A stick with ext4, whose files keep their owners and modes, is mounted for the user as well:
a set-user-ID program and a device node on it have no effect. Then the guest starts again with a
udevd that fails at once: the login comes up as before, udisksctl answers, and no process waits for udevd.

The same suite is the test of the loadable usb-storage: build with CONFIG_MODULES=y and CONFIG_USB_STORAGE=m in .config.

Usage: LEANDROS_RUN_ID=<id> udiskstest.py [x86_64|aarch64]
"""
import json
import os
import re
import struct
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, HERE)
import fatimg  # noqa: E402
import sshsmoke  # noqa: E402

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
    # And a second built-in disk, with a partition that nobody mounts.
    inner = os.path.join(REPO, f"udisks-{rid}-inner.img")
    env["LEANDROS_QEMU_EXTRA"] = ("-device qemu-xhci,id=xhs -device usb-mouse,bus=xhs.0,id=m0 "
                                  f"-drive if=none,id=inner,format=raw,file={inner} -device virtio-blk-pci,drive=inner,disable-legacy=on")
    fails = []
    tmp = tempfile.mkdtemp(prefix="udiskstest-")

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

    def denied(o):
        return "Mounted" not in o and re.search(r"NotAuthorized|Not authorized", o) is not None

    def call(path, method, args='"{}"'):
        return user(f"gdbus call --system --timeout 30 --dest org.freedesktop.UDisks2 --object-path /org/freedesktop/UDisks2/{path} "
                    f"--method org.freedesktop.UDisks2.{method} {args}")

    def drive_of(node):
        m = re.search(r"Drive:\s+'/org/freedesktop/UDisks2/(drives/\w+)'", sh(f"udisksctl info -b /dev/{node}"))
        return m.group(1) if m else "drives/none"

    def vt_login():
        """Log in on VT 2 with the keyboard and leave /tmp/vt.sh running there."""
        names = {" ": "spc", "/": "slash", ".": "dot", "\n": "ret"}
        for line in ("leandro\n", "leandro\n", "sh /tmp/vt.sh\n"):
            for c in line:
                d("chord", names.get(c, c), timeout=30)
            time.sleep(4)

    def udev_state(why):
        """What udevd and its workers are doing, for the output of a failed run."""
        print(f"  ---- {why}: state of udevd", flush=True)
        for c in ("ls -l /dev/sd* /dev/disk/by-label /dev/disk/by-id /run/udev /run/udev/data /run/udev/watch /run/udev/links 2>&1; sv status /etc/service/udevd",
                  "for p in /proc/[0-9]*; do read -r n < $p/comm; case $n in udevd*) echo \"== $p\"; cat $p/stat $p/wchan $p/syscall; ls -l $p/fd;; esac; done 2>&1",
                  "sleep 2; for p in /proc/[0-9]*; do read -r n < $p/comm; case $n in udevd*) cat $p/stat;; esac; done 2>&1",
                  "udevadm settle --timeout=2; echo SETTLED=$?"):
            print("\n".join("  | " + x for x in sh(c, 30).splitlines() if "[FORK]" not in x), flush=True)

    def plug(n, volume=None, keep=False):
        """`volume`: what the partition holds instead of FAT; `keep`: the image stays as the guest left it."""
        if not keep:
            make_stick(img, f"STICK{n}")
        if volume:
            with open(img, "r+b") as f:
                f.seek(START * 512)
                f.write(volume)
        d("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": f"st{n}", "file": {"driver": "file", "filename": img}}), timeout=60)
        d("qmp", "device_add", json.dumps({"driver": "usb-storage", "bus": "xhs.0", "drive": f"st{n}", "id": f"stick{n}", "removable": n in (1, 4)}), timeout=60)
        o = until(f"readlink -f /dev/disk/by-label/STICK{n}", lambda o: re.search(r"^/dev/sd[a-z]+1$", o, re.M))
        m = re.search(r"^/dev/(sd[a-z]+1)$", o, re.M)
        if not m:
            udev_state(f"no link for STICK{n}")
        return m and m.group(1)

    def unplug(n):
        d("qmp", "device_del", json.dumps({"id": f"stick{n}"}), timeout=60)

    try:
        make_stick(inner, "INNER")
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

        part = plug(1)
        if not check("udevd makes the label link of the stick", part is not None, sh("ls -l /dev/disk/*; dmesg | tail -n 5")):
            return 1
        disk = part[:-1]
        o = sh(f"udevadm info /dev/{part}; udevadm info /dev/{disk}")
        check("udevd knows file system and bus", all(x in o for x in ("ID_FS_TYPE=vfat", "ID_FS_LABEL=STICK1", "ID_BUS=usb", "ID_SERIAL=")), o)
        o = sh(f"for l in /dev/disk/by-id/usb-*-part1; do echo LINK $(readlink -f $l) $(head -c 512 $l | wc -c); done")
        check("its link by serial number opens the partition", re.search(rf"^LINK /dev/{part} 512$", o, re.M) is not None, o)
        o = sh(perms)
        check("the stick's nodes have the kernel's owner and mode", f"P /dev/{part} " in o and not odd(o), str(odd(o)) or o)
        o = user("udisksctl status", 60)
        check("udisksctl lists the disk", re.search(rf"\b{disk}\b", o) is not None, o)
        o = user(f"udisksctl info -b /dev/{part}")
        check("the partition is a user's, not the system's", re.search(r"HintSystem:\s+false", o) is not None and re.search(r"IdLabel:\s+STICK1", o) is not None, o)
        o = user("mkdir -p /tmp/xr-udisks; XDG_RUNTIME_DIR=/tmp/xr-udisks dbus-run-session -- gio mount -l", 90)
        check("gio lists the volume by its label", "STICK1" in o, o)

        # The same user, but not from a login: a service started it.
        # (The scripts here do not say `RC=`: driver.py ends every answer with such a line.)
        sh("mkdir -p /etc/service/udtest && printf '#!/bin/sh\\nexec >/tmp/udtest.out 2>&1\\n/bin/su leandro -c \"udisksctl mount "
           f"--no-user-interaction -b /dev/{part}\"\\necho UTRC=$?\\nsv once .\\n' > /etc/service/udtest/run && chmod 755 /etc/service/udtest/run")
        o = until("cat /tmp/udtest.out", lambda o: re.search(r"^UTRC=\d", o, re.M), 60)
        sh("sv exit /etc/service/udtest; rm -rf /etc/service/udtest")
        check("without a local session the user is refused", "Mounted" not in o and re.search(r"NotAuthorized|Not authorized", o) is not None, o)
        for opt, what in (("-t xfs", "another file system type than the one on the stick"), ("-t f2fs", "f2fs for a FAT stick"),
                          ("-o suid", "the option suid"), ("-o dev", "the option dev")):
            o = user(f"udisksctl mount --no-user-interaction {opt} -b /dev/{part}")
            check(f"udisks refuses {what}", "Mounted" not in o and re.search(r"OptionNotPermitted|not allowed", o) is not None, o)
        o = sh(f"cp -p /etc/fstab /tmp/fstab.ud; echo 'LABEL=STICK1 /mnt vfat noauto 0 0' >> /etc/fstab; sleep 1; "
               f"su leandro -c 'udisksctl mount --no-user-interaction -b /dev/{part}' 2>&1; cat /tmp/fstab.ud > /etc/fstab; rm /tmp/fstab.ud; sleep 1")
        check("a volume that fstab names is the administrator's", "Mounted" not in o and re.search(r"NotAuthorized|Not authorized", o) is not None, o)
        o = call(f"block_devices/{part}", "Block.Format", 'vfat "{}"')
        check("a user cannot format the stick", denied(o), o)
        o = sh(f"udevadm info /dev/{part}")
        check("and it was not formatted", "ID_FS_LABEL=STICK1" in o, o)

        # Asks as the shell that runs it: may it use the fingerprint reader? (fprintd puts the same question.)
        sh("printf 'read -r l < /proc/$$/stat\\nset -- ${l##*) }\\nn=${20}\\nfor a in verify enroll setusername; do\\necho \"$a $(gdbus call --system --timeout 30 "
           "--dest org.freedesktop.PolicyKit1 --object-path /org/freedesktop/PolicyKit1/Authority --method org.freedesktop.PolicyKit1.Authority.CheckAuthorization "
           "\"(\\047unix-process\\047, {\\047pid\\047: <uint32 $$>, \\047start-time\\047: <uint64 $n>})\" net.reactivated.fprint.device.$a \"{}\" 0 \"\" 2>&1)\"\\ndone\\n' "
           "> /tmp/fp.sh; chmod 644 /tmp/fp.sh")

        def prints(o):
            return [bool(re.search(rf"^{a} \(\(true, false", o, re.M)) if re.search(rf"^{a} \(\((true|false), false", o, re.M) else None for a in ("verify", "enroll", "setusername")]
        o = sh("sh /tmp/fp.sh")
        check("the fingerprint actions are root's", prints(o) == [True, True, True], o)

        # Logged in over ssh: a session, but not one at the machine.
        host = re.search(r"^(\S+) (\d+)$", d("ssh-target")[1], re.M)
        if check("there is an ssh client and a target", shutil.which("ssh") is not None and host is not None):
            ssh = sshsmoke.Ssh(host.group(1), int(host.group(2)), tmp)

            def remote(c):
                try:
                    return "\n".join(ssh.run("leandro", c, password="leandro", timeout=90)[1:])
                except subprocess.TimeoutExpired:
                    return "timeout"
            o = remote("id -un; echo $SSH_CONNECTION")
            check("the user can log in over ssh", "leandro" in o and re.search(r"\d+ 22$", o, re.M) is not None, o)
            o = remote(f"udisksctl mount --no-user-interaction -b /dev/{part} 2>&1")
            check("over ssh the user cannot mount it", denied(o), o)
            o = remote(f"udisksctl power-off --no-user-interaction -b /dev/{disk} 2>&1")
            f = remote("sh /tmp/fp.sh")
            check("nor verify or enroll a finger", prints(f) == [False, False, False], f)
            check("nor switch it off", denied(o) and "NONODE" not in sh(f"test -e /dev/{disk} || echo NO''NODE"), o)

        # On a virtual terminal: only while it is on the screen.
        sh("rm -f /tmp/vt.*; printf 'echo $(tty) > /tmp/vt.id\\nid -un >> /tmp/vt.id\\nfor i in 1 2; do\\nuntil [ -e /tmp/vt.go$i ]; do sleep 1; done\\n"
           f"udisksctl mount --no-user-interaction -b /dev/{part} > /tmp/vt.o$i 2>&1\\necho VTRC=$? >> /tmp/vt.o$i\\ndone\\n"
           f"udisksctl unmount -b /dev/{part}\\nsh /tmp/fp.sh > /tmp/vt.fp 2>&1\\necho > /tmp/vt.done\\n' > /tmp/vt.sh; chmod 644 /tmp/vt.sh; vttest chvt 2")
        time.sleep(2)
        vt_login()
        o = until("cat /tmp/vt.id", lambda o: re.search(r"^leandro$", o, re.M), 20)
        if check("the user logs in on virtual terminal 2", re.search(r"^/dev/tty2$", o, re.M) is not None and re.search(r"^leandro$", o, re.M) is not None, o):
            o = sh("vttest chvt 3; echo RC''3=$?; touch /tmp/vt.go1")
            hidden = "RC3=0" in o
            o = until("cat /tmp/vt.o1", lambda o: re.search(r"^VTRC=\d", o, re.M), 60)
            check("hidden, its user cannot mount", hidden and denied(o) and re.search(r"^VTRC=\d", o, re.M) is not None, o)
            sh("vttest chvt 2; touch /tmp/vt.go2")
            o = until("cat /tmp/vt.o2", lambda o: re.search(r"^VTRC=\d", o, re.M), 60)
            check("on the screen, the same process can", "Mounted" in o, o)
            until("test -e /tmp/vt.done && echo DO''NE", lambda o: "DONE" in o, 30)
            o = sh("cat /tmp/vt.fp")
            check("and verify and enroll the user's own fingers", prints(o) == [True, True, False], o)
        sh("vttest chvt 1; rm -f /tmp/vt.* /tmp/fp.sh")

        o = user(f"udisksctl mount -b /dev/{part}")
        m = re.search(r"Mounted /dev/\S+ at (/run/media/leandro/STICK1)\b", o)
        if check("the login user mounts it", m is not None, o):
            o = user(f"cat {m.group(1)}/hello.txt; stat -c \"O %U\" {m.group(1)}/hello.txt")
            check("and reads a file as its owner", TEXT in o and "O leandro" in o, o)
            o = sh("grep STICK1 /proc/mounts")
            check("with nosuid and nodev", "nosuid" in o and "nodev" in o, o)
            for what, o in (("ejecting", call(drive_of(disk), "Drive.Eject")), ("switching off", call(drive_of(disk), "Drive.PowerOff"))):
                n = sh("grep -c STICK1 /proc/mounts")
                check(f"{what} is refused while it is mounted", re.search(r"DeviceBusy|in use", o) is not None and re.search(r"^1$", n, re.M) is not None, o + n)
            o = sh(f"/bin/busybox.static eject /dev/{disk}; echo EJ=$?; grep -c STICK1 /proc/mounts")
            check("nor does the kernel eject it", "busy" in o and re.search(r"^EJ=[1-9]", o, re.M) is not None and re.search(r"^1$", o, re.M) is not None, o)
            o = user(f"/bin/busybox.static eject /dev/{disk}; echo EJ=$?")
            check("a user has no access to the drive itself", "denied" in o and re.search(r"^EJ=[1-9]", o, re.M) is not None, o)
        builtin = sh("cat /proc/mounts")
        src = re.search(r"^/dev/(\S+) / ", builtin, re.M)
        if check("the root disk is known", src is not None, builtin):
            o = user(f"udisksctl mount --no-user-interaction -b /dev/{src.group(1)}")
            check("the root disk is refused", not re.search(r"^Mounted ", o, re.M) and re.search(r"NotAuthorized|AlreadyMounted|Not authorized|already mounted", o) is not None, o)

            o = sh(f"udevadm info /dev/{src.group(1)}; echo MA''RK; udevadm info /dev/{part}; cat /run/udev/rules.d/75-system-disk.rules")
            mine, _, stick = o.partition("MARK")
            check("the disk the system runs from is the system's, the stick is not", "UDISKS_SYSTEM=1" in mine and "E: UDISKS_SYSTEM" not in stick, o)

        # A built-in disk that is not the system's own: its partition is not mounted, so nothing but the rules is in the way.
        o = until("readlink -f /dev/disk/by-label/INNER", lambda o: re.search(r"^/dev/vd[a-z]+1$", o, re.M))
        m = re.search(r"^/dev/(vd[a-z]+1)$", o, re.M)
        if check("the second built-in disk is there", m is not None, o):
            node = m.group(1)
            o = sh("cat /proc/mounts")
            check("and not mounted", f"/dev/{node} " not in o, o)
            o = user(f"udisksctl mount --no-user-interaction -b /dev/{node}")
            check("a user cannot mount a built-in disk", denied(o) and "lready" not in o, o)
            o = sh(f"udisksctl mount -b /dev/{node}")
            check("root can", "Mounted" in o, o)
            sh(f"udisksctl unmount -b /dev/{node}")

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
        # Left mounted by somebody else (root here).
        o = sh(f"udisksctl mount -b /dev/{part}") if part else "no node"
        if check("another user mounts it", "/run/media/root/STICK2" in o, o):
            drive = drive_of(part[:-1])
            o = user(f"udisksctl unmount --no-user-interaction -b /dev/{part}")
            check("a user cannot unmount it", denied(o), o)
            for what, method in (("eject", "Drive.Eject"), ("switch off", "Drive.PowerOff")):
                o = call(drive, method)
                check(f"nor {what} it", re.search(r"DeviceBusy|in use|NotAuthorized|Not authorized", o) is not None, o)
            o = sh("grep STICK2 /proc/mounts")
            check("it is still mounted", "/run/media/root/STICK2" in o, o)
            sh(f"udisksctl unmount -b /dev/{part}")
            # Allowed now. This drive keeps its medium, as USB hard disks do.
            o = call(drive, "Drive.Eject")
            n = sh(f"sleep 2; test -b /dev/{part} && echo NODE")
            check("unmounted, a user may eject it, and the fixed medium stays", re.search(r"^\(\)", o, re.M) is not None and re.search(r"^NODE$", n, re.M) is not None, o + n)
            m = re.search(r"^(/sys/devices/\S+/usb\d+/[\d.-]+)/", sh(f"readlink -f /sys/class/block/{part[:-1]}"), re.M)
            usb = m.group(1) if m else "/none"
            others = sh("ls /sys/bus/usb/devices | grep -c .")
            o = sh(f"stat -c 'M %a %u' {usb}/remove") + user(f"echo 1 > {usb}/remove; echo RC=$?") + sh(f"test -b /dev/{part} && echo NODE")
            check("the file that switches it off is root's", "M 200 0" in o and "denied" in o and re.search(r"^NODE$", o, re.M) is not None, o)
            o = call(drive, "Drive.PowerOff")
            check("a user may switch it off", re.search(r"^\(\)", o, re.M) is not None, o)
            # Longer than the scan for new devices takes: it must not come back by itself.
            n = sh(f"sleep 4; test -e /dev/{part} || echo NO''NODE; test -e {usb} || echo NO''USB; udisksctl dump | grep -c STICK2; ls /sys/bus/usb/devices | grep -c .")
            a, b = (re.findall(r"^(\d+)$", x, re.M) for x in (others, n))
            check("it is gone, the other USB devices are not", "NONODE" in n and "NOUSB" in n and len(b) == 2 and b[0] == "0" and bool(a) and int(b[1]) == int(a[-1]) - 1, others + n)
        unplug(2)
        until("test -L /dev/disk/by-label/STICK2 || echo NO''LINK", lambda o: "NOLINK" in o)
        part = plug(4)
        if check("another stick is recognised after that", bool(part), "no node"):
            o = call(drive_of(part[:-1]), "Drive.Eject")
            check("a user may eject a removable medium", re.search(r"^\(\)", o, re.M) is not None, o)
            o = until(f"test -e /dev/{part} || echo NO''NODE; udisksctl dump | grep -c STICK4", lambda o: "NONODE" in o and re.search(r"^0$", o, re.M), 20)
            check("and it is gone", "NONODE" in o and re.search(r"^0$", o, re.M) is not None, o)
        unplug(4)
        part = plug(3, f2fs_volume())
        o = sh(f"udevadm info /dev/{part}") if part else "no node"
        check("an f2fs stick is recognised", "ID_FS_TYPE=f2fs" in o, o)
        for opt in ("", "-t vfat"):
            o = user(f"udisksctl mount --no-user-interaction {opt} -b /dev/{part}") if part else "no node"
            check(f"and not mounted for a user {opt}", "Mounted" not in o and re.search(r"NotAuthorized|Not authorized", o) is not None, o)
        unplug(3)

        # ext4: the guest makes the volume, because the host may have no mke2fs that copies files. Then the stick is plugged in again.
        part = plug(5)
        o = sh("rm -rf /tmp/e6; mkdir /tmp/e6; cd /tmp/e6; echo from ext4 > hello.txt; echo hidden > secret; chmod 600 secret; "
               "cp -L $(command -v id) id; chmod 4755 id; mknod null c 1 3; chmod 666 null; cd /; "
               f"mke2fs -q -F -t ext4 -b 4096 -J size=4 -L STICK6 -d /tmp/e6 /dev/{part}; echo MK=$?; sync; rm -rf /tmp/e6", 120) if part else "no node"
        made = check("the guest makes an ext4 volume on a stick", "MK=0" in o, o)
        unplug(5)
        until("test -L /dev/disk/by-label/STICK5 || echo NO''LINK", lambda o: "NOLINK" in o)
        part = plug(6, keep=True) if made else None
        o = sh(f"udevadm info /dev/{part}") if part else "no node"
        if check("an ext4 stick is recognised", "ID_FS_TYPE=ext4" in o, o):
            o = user(f"udisksctl mount --no-user-interaction -b /dev/{part}")
            check("the user mounts it", "/run/media/leandro/STICK6" in o, o)
            m = "/run/media/leandro/STICK6"
            o = sh("grep STICK6 /proc/mounts")
            check("as ext4 with nosuid and nodev", " ext4 " in o and "nosuid" in o and "nodev" in o, o)
            o = user(f"cat {m}/hello.txt; stat -c \"F %U %a\" {m}/secret; cat {m}/secret")
            check("files keep owner and mode", "from ext4" in o and "F root 600" in o and "denied" in o and "hidden" not in o, o)
            o = user(f"stat -c \"F %U %a\" {m}/id; echo EUID=$({m}/id -u)")
            check("a set-user-ID program runs as the user", "F root 4755" in o and re.search(r"^EUID=1\d{3}$", o, re.M) is not None, o)
            o = user(f"stat -c \"F %t:%T %a\" {m}/null; cat {m}/null && echo OPE''NED")
            check("a device node on it cannot be opened", "F 1:3 666" in o and "denied" in o and "OPENED" not in o, o)
            o = user(f"udisksctl unmount -b /dev/{part}") + sh("grep -c STICK6 /proc/mounts")
            check("the user unmounts it", "Unmounted" in o and re.search(r"^0$", o, re.M) is not None, o)
            o = user(f"udisksctl mount --no-user-interaction -t vfat -b /dev/{part}")
            check("another driver than the one found is refused", "Mounted" not in o and re.search(r"NotAuthorized|OptionNotPermitted|not allowed|Not authorized", o) is not None, o)
        unplug(6)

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
        for f in (img, img + ".part", inner, inner + ".part"):
            if os.path.exists(f):
                os.unlink(f)
        shutil.rmtree(tmp, ignore_errors=True)
    print(("FAIL udisks_" + arch + ": " + ", ".join(fails)) if fails else f"PASS udisks_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
