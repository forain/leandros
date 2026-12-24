#!/usr/bin/env python3
"""f2fsnesttest.py [aarch64|x86_64]

f2fs in a file on f2fs (`mount -o loop`): every f2fs volume has a lock of its own, so the I/O of the inner volume, which ends in
the outer one, never waits for a lock its own caller holds. Boots with two scratch volumes, copies the second one into a file on
the first one and mounts that. Then:
  load     files are written, synced and removed on both at the same time, with `sync` and drops of the caches beside it; the
           checksums are right after both were unmounted and mounted again;
  busy     the inner volume is unmounted and mounted again and again while the outer one is written;
  off      poweroff with both mounted and unsynced files on them: after the next boot both are complete, and the outer one
           passes fsck-f2fs.py with the mark of a clean unmount.
Nothing may hang: every step has a time limit. No knob needed. Exit 0 iff all pass.
"""
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fsnest" if caller else "f2fsnest"
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
import driver  # noqa: E402
import f2fscrashtest as cr  # noqa: E402  (relabel, fsck)

OUTER, INNER = "f2fsnest-out", "f2fsnest-in"


def main(argv):
    arch = os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    for a in argv:
        if a in ("aarch64", "x86_64"): arch = a
        else: sys.exit(__doc__)
    out = f"/tmp/f2fsnest-{arch}"
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    extra = []
    for name, label, size in (("o", OUTER, "256M"), ("i", INNER, "64M")):
        img = os.path.join(out, name + ".img")
        subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", size],
                       check=True, stdout=subprocess.DEVNULL)
        cr.LABEL = label
        cr.relabel(img)
        pci = f"virtio-blk-pci,drive=nest{name}" + (",disable-legacy=on" if arch == "aarch64" else "")
        extra.append(f"-drive if=none,id=nest{name},format=raw,file={img} -device {pci}")
    os.environ["LEANDROS_QEMU_EXTRA"] = " ".join(extra)
    sc = driver.wait_scale(arch)
    fails = []

    def run(c, t=120):
        return driver.serial_run(c, timeout=int(t * sc), arch=arch)["output"].replace("\r", "")

    def check(name, ok, detail=""):
        print(f"  {name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)
        if not ok: fails.append(name)
        return ok

    def boot():
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * sc))

    up = f"mkdir -p /mnt/o /mnt/i; mount -t f2fs LABEL={OUTER} /mnt/o && mount -t f2fs -o loop /mnt/o/b.img /mnt/i && echo UP_$((40+2))"
    down = "umount /mnt/i && umount /mnt/o && echo DOWN_$((40+2))"
    # Files with known sums in <dir>: some stay, some go.
    fill = ("fill() { for n in $(seq 1 $2); do head -c $((n * 7001)) /dev/urandom > $1/f$n; [ $((n % 4)) = 0 ] && sync $1/f$n; "
            "[ $((n % 5)) = 0 ] && rm $1/f$((n - 1)); done; (cd $1 && sha256sum f* > sums); }")

    def sums(name):
        o = run("for d in /mnt/o/d /mnt/i/d; do (cd $d && sha256sum -c sums > /tmp/s 2>&1; echo RC_$?; grep -c OK /tmp/s); done", 180)
        m = re.findall(r"RC_(\d+)\n(\d+)", o)
        check(name, len(m) == 2 and all(rc == "0" and int(n) > 20 for rc, n in m), str(m))

    def load():
        boot()
        o = run(f"mkdir -p /mnt/o /mnt/i; mount -t f2fs LABEL={INNER} /mnt/i && D=$(grep ' /mnt/i ' /proc/mounts | cut -d' ' -f1); umount /mnt/i; "
                f"mount -t f2fs LABEL={OUTER} /mnt/o && dd if=$D of=/mnt/o/b.img bs=1M status=none && umount /mnt/o && echo COPIED_$((40+2))", 240)
        if not check("the volume copied into a file", "COPIED_42" in o, "" if "COPIED_42" in o else o[-300:]): return False
        o = run(up)
        if not check("mount in a file on f2fs", "UP_42" in o, "" if "UP_42" in o else o[-300:]): return False
        o = run(fill + "; mkdir -p /mnt/o/d /mnt/i/d; fill /mnt/o/d 60 & A=$!; fill /mnt/i/d 60 & B=$!; "
                "for n in 1 2 3 4 5 6; do sync; echo 3 > /proc/sys/vm/drop_caches; sleep 1; done; wait $A $B; echo LOADED_$((40+2))", 400)
        if not check("load on both", "LOADED_42" in o, "" if "LOADED_42" in o else o[-300:]): return False
        o = run(f"{down} && {up}", 240)
        if not check("unmounted and mounted again", "DOWN_42" in o and "UP_42" in o): return False
        sums("sums after the load")
        o = run("rm -f /tmp/stop; (for n in $(seq 1 400); do head -c 40000 /dev/urandom > /mnt/o/w; sync /mnt/o/w; [ -e /tmp/stop ] && break; done) & W=$!; R=0; "
                "for n in $(seq 1 15); do umount /mnt/i && mount -t f2fs -o loop /mnt/o/b.img /mnt/i && echo $n > /mnt/i/n || R=1; done; "
                "touch /tmp/stop; wait $W; rm -f /tmp/stop; echo BUSY_${R}_$(cat /mnt/i/n)_", 400)
        if not check("the inner one comes and goes", "BUSY_0_15_" in o, "" if "BUSY_0_15_" in o else o[-300:]): return False
        o = run(fill + "; rm -rf /mnt/o/d /mnt/i/d; mkdir /mnt/o/d /mnt/i/d; fill /mnt/o/d 40; fill /mnt/i/d 40; echo LAST_$((40+2))", 240)
        if not check("files before poweroff", "LAST_42" in o): return False
        ser = driver._Serial()
        try:
            ser.pump(0.2)
            start = len(ser.buf)
            driver._type_line(ser, "poweroff", 10.0 * sc)
            ser.pump(120 * sc, until=lambda b: b"f2fs volume(s) committed" in bytes(b[start:]))
            return check("poweroff with both mounted", b"f2fs volume(s) committed" in bytes(ser.buf[start:]))
        finally:
            ser.close()

    try:
        try:
            ok = load()
        finally:
            driver.hard_kill()
        if ok:
            good, detail = cr.fsck(os.path.join(out, "o.img"), False)
            check("fsck of the outer one, clean", good and "(clean)" in detail, detail)
            try:
                boot()
                if check("mount after the boot", "UP_42" in run(up)):
                    sums("sums after the boot")
                    check("unmount", "DOWN_42" in run(down))
            finally:
                driver.cmd_stop()
    finally:
        shutil.rmtree(out, ignore_errors=True)
    print("f2fsnesttest:", "PASS" if not fails else "FAIL " + ", ".join(fails))
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
