#!/usr/bin/env python3
"""usb-storage durability (lane blkfua): QEMU usb-storage reports DPOFUA, so the driver
must advertise FUA ("[USB-MSC] ... FUA" boot line). A 1 MiB pattern written to the stick
with `dd conv=fsync` (write + SYNCHRONIZE CACHE) must raise no I/O error and must be in
the host image file after the guest is stopped. The stick can discard (QEMU `discard=unmap`), but nobody asked for it:
BLKDISCARD is EOPNOTSUPP.

With `discard` the guest is started with usb-storage.discard=1 instead: BLKDISCARD works (`vfstest discard`), reaches the
stick, whose image file has a hole after it, and leaves what is beside it.

Usage: LEANDROS_RUN_ID=<lane> python3 usbflushtest.py [aarch64|x86_64] [discard]
"""
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MIB = 1024 * 1024
sys.path.insert(0, HERE)
import imgclone  # noqa: E402


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def discard(arch):
    """The guest is told to use UNMAP."""
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    img, boot = (os.path.join(REPO, f"usbdisc-{run_id}{x}.img") for x in ("", "-boot"))
    base = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    env = dict(os.environ, LEANDROS_DISK_IMAGE=boot, LEANDROS_QEMU_EXTRA="-device qemu-xhci,id=xhs "
               f"-drive if=none,id=st,format=raw,file={img},discard=unmap -device usb-storage,bus=xhs.0,drive=st,id=usbst")
    ok = False
    try:
        with open(img, "wb") as f:
            f.write(b"\x5a" * (32 * MIB))
        if subprocess.run([*imgclone.CPC, base, boot]).returncode != 0:
            shutil.copyfile(base, boot)
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot, "usb-storage.discard=1"], check=True, stdout=subprocess.DEVNULL)
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=400, env=env)
        if rc == 0:
            rc, out = drv("login", "root", "root", "240", timeout=400, env=env)
        if rc != 0:
            print("FAIL: boot or login\n" + out[-600:]); return 1
        _, out = drv("run", "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do [ -b /dev/sda ] && break; sleep 1; done; /bin/vfstest discard /dev/sda yes; echo DISCARD_RC=$?",
                     "120", timeout=200)
        print("\n".join(l for l in out.splitlines() if "discard" in l.lower()))
        ok = re.search(r"^DISCARD_RC=0\s*$", out, re.M) is not None
        # vfstest wrote over the first 4 MiB again. This one stays a hole.
        _, out = drv("run", "/bin/busybox.static blkdiscard -o 8388608 -l 8388608 /dev/sda; echo HOLE_RC=$?", "60", timeout=100)
        ok = ok and re.search(r"^HOLE_RC=0\s*$", out, re.M) is not None
        print(out.strip()[-200:])
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        try:
            with open(img, "rb") as f:
                f.seek(7 * MIB); got = [f.read(MIB) for _ in range(10)]
            want = b"\x5a" * MIB
            if got[0] != want or got[9] != want:
                print("FAIL: the discard changed what is beside its range"); ok = False
            if any(any(g) for g in got[1:9]):
                print("FAIL: the discarded range is not a hole in the stick's image"); ok = False
        except OSError as e:
            print(f"FAIL: {e}"); ok = False
        for p in (img, boot):
            try: os.unlink(p)
            except OSError: pass
    print("PASS usbdiscard" if ok else "FAIL usbdiscard")
    return 0 if ok else 1


def main():
    args = [a for a in sys.argv[1:] if a != "discard"]
    arch = args[0] if args else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    if len(args) < len(sys.argv) - 1:
        return discard(arch)
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    img = os.path.join(REPO, f"usbflush-{run_id}.img")
    with open(img, "wb") as f:
        f.write(bytes(32 * MIB))
    env = dict(os.environ)
    env["LEANDROS_QEMU_EXTRA"] = (
        "-device qemu-xhci,id=xhs "
        f"-drive if=none,id=st,format=raw,file={img},discard=unmap -device usb-storage,bus=xhs.0,drive=st,id=usbst")
    fails = []
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-600:]); return 1
        rc, out = drv("login", "root", "root", "240", timeout=400, env=env)
        if rc != 0:
            print("FAIL: login\n" + out[-600:]); return 1
        # Kernel log lines are interleaved on the console and can glue onto a bare "1" ("1[ 2.18] [FORK] ..."),
        # so print one tagged token in a single write and match it by regex; poll for the boot line.
        _, out = drv("run", "n=0; for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do "
                     "n=$(dmesg | grep 'USB-MSC' | grep -v 'command line' | grep -c 'byte sectors, FUA'); "
                     "[ \"$n\" != 0 ] && break; sleep 1; done; printf 'FUAN=%s\\n' \"$n\"", "60", timeout=90)
        m = re.search(r"FUAN=(\d+)", out)
        if not (m and int(m.group(1)) >= 1):
            fails.append("no FUA advertised: " + out.strip()[-120:])
        _, out = drv("run", "/bin/vfstest discard /dev/sda no; echo NODISCARD_RC=$?", "60", timeout=100)
        if not re.search(r"^NODISCARD_RC=0\s*$", out, re.M):
            fails.append("BLKDISCARD without usb-storage.discard=1 is not EOPNOTSUPP: " + out.strip()[-160:])
        _, out = drv("run", "yes A | head -c 1048576 | dd of=/dev/sda bs=64k seek=32 conv=fsync 2>&1; sync; echo DDDONE", "90", timeout=150)
        if "DDDONE" not in out:
            fails.append("dd conv=fsync failed: " + out.strip()[-160:])
        _, out = drv("run", "dmesg | grep -v 'command line' | grep -E 'USB-MSC.*(write|flush) failed' | head -3; echo SCANDONE", "30", timeout=60)
        if "failed" in out.replace("SCANDONE", ""):
            fails.append("driver reported I/O failure: " + out.strip()[-160:])
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
    try:
        with open(img, "rb") as f:
            f.seek(32 * 64 * 1024)
            got = f.read(MIB)
        if got != b"A\n" * (MIB // 2):
            fails.append("pattern not in the host image after stop")
    finally:
        try: os.unlink(img)
        except OSError: pass
    for m in fails:
        print("FAIL: " + m)
    print("PASS usbflush" if not fails else "FAIL usbflush")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
