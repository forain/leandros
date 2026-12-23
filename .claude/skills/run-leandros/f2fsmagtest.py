#!/usr/bin/env python3
"""f2fsmagtest.py [aarch64|x86_64] [--secs N]

Open-slot magazine (lane f2fsmag, knob `f2fs.fastopen=3`). Boots with the knob and a scratch 64 MiB f2fs volume on
/mnt/mg, then:
  1. `f2fstest mag`: 8 processes hold read-only fds (shared files, unlink-while-open) beside writable opens;
  2. `f2fstest magfd`: 700 read-only fds in one process (past the magazine and a table chunk), shuffled closes;
  2b. `f2fstest magmax`: 24 processes fill the 16384-slot table with writable opens; parked slots must be converted, not ENFILE;
  3. unmount while three processes loop open/close on the volume: umount must return (no hang), the processes end;
  4. remount (the next mount reuses the per-index tables): magchk, mag again, unmount, remount, magchk.
The kernel prints `[F2FS] slotmag: claims N ... bad M` at every unmount: bad must be 0 and claims > 0.
Exit 0 iff all pass.
"""
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fsmag" if caller else "f2fsmag"
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
import driver  # noqa: E402
import f2fscrashtest as cr  # noqa: E402  (relabel, LABEL)


def main(argv):
    arch = os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    secs = 20
    i = 0
    while i < len(argv):
        if argv[i] in ("aarch64", "x86_64"): arch = argv[i]
        elif argv[i] == "--secs": secs = int(argv[i + 1]); i += 1
        else: sys.exit(__doc__)
        i += 1
    out = f"/tmp/f2fsmag-{arch}"
    os.makedirs(out, exist_ok=True)
    img = os.path.join(out, "mag.img")
    boot = os.path.join(out, f"boot-{arch}.img")
    if os.path.exists(img): os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                   check=True, stdout=subprocess.DEVNULL)
    cr.relabel(img)
    pci = "virtio-blk-pci,drive=magdisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = f" -drive if=none,id=magdisk,format=raw,file={img} -device {pci}".strip()
    shutil.copyfile(os.path.join(REPO, f"leandros-limine-{arch}.img"), boot)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot, "f2fs.fastopen=3"],
                   check=True, stdout=subprocess.DEVNULL)
    os.environ["LEANDROS_DISK_IMAGE"] = boot
    sc = driver.wait_scale(arch)
    fails = []

    def run(c, t=120):
        return driver.serial_run(c, timeout=int(t * sc), arch=arch)["output"]

    def check(name, ok, detail=""):
        print(f"  {name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)
        if not ok: fails.append(name)

    def mount():
        return "MOUNT_OK" in run(f"mkdir -p /mnt/mg && mount -t f2fs LABEL={cr.LABEL} /mnt/mg && echo MOUNT_OK", 120)

    try:
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * sc))
        check("mount", mount())
        check("mag", "mag: PASS" in run(f"/bin/f2fstest mag /mnt/mg {secs} 8", secs + 200))
        check("magfd", "magfd: PASS" in run("/bin/f2fstest magfd /mnt/mg", 200))
        check("magmax", "magmax: PASS" in run("/bin/f2fstest magmax /mnt/mg", 400), "(table full: parked slots are handed out before ENFILE)")
        # Linux: a plain umount(2) of a mount with an open file is EBUSY (f2fsbusy), whatever else is going on.
        o = run("exec 9</mnt/mg; umount /mnt/mg; echo PLAIN_RC=$?; exec 9<&-; grep -c ' /mnt/mg ' /proc/mounts", 120)
        p = re.search(r"PLAIN_RC=(\d+)", o)
        check("plain-umount-busy", bool(p) and p.group(1) != "0", f"rc={p.group(1) if p else '?'}")
        # MNT_FORCE changes nothing for a local file system.
        o = run("exec 9</mnt/mg; umount -f /mnt/mg; echo FORCE_RC=$?; exec 9<&-; grep -c ' /mnt/mg ' /proc/mounts", 120)
        p = re.search(r"FORCE_RC=(\d+)", o)
        check("forced-umount-busy", bool(p) and p.group(1) != "0", f"rc={p.group(1) if p else '?'}")
        # Teardown with opens in flight is MNT_DETACH (umount -l); the mount must be gone and the spinners must end.
        o = run("for i in 1 2 3; do /bin/f2fstest magspin /mnt/mg 40 > /tmp/spin$i.log 2>&1 & done; sleep 3; "
                "umount -l /mnt/mg; echo UMOUNT_RC=$?; wait; cat /tmp/spin1.log /tmp/spin2.log /tmp/spin3.log", 300)
        m = re.search(r"UMOUNT_RC=(\d+)", o)
        check("umount-in-flight", bool(m) and m.group(1) == "0", f"rc={m.group(1) if m else '?'}")
        check("spinners-ended", len(re.findall(r"magspin: done", o)) == 3)
        for r in (1, 2):
            check(f"remount{r}", mount())
            check(f"magchk{r}", "magchk: PASS" in run("/bin/f2fstest magchk /mnt/mg", 120))
            check(f"mag-after-remount{r}", "mag: PASS" in run("/bin/f2fstest mag /mnt/mg 8 8", 240))
            check(f"umount{r}", "UMOUNT_RC=0" in run("umount /mnt/mg; echo UMOUNT_RC=$?", 120))
        log = ""
        try:
            log = open(driver.SERIAL_FULL_LOG, errors="replace").read()
        except OSError:
            pass
        lines = re.findall(r"slotmag: claims (\d+) converts (\d+) refills (\d+) closes (\d+) busy-at-unmount (\d+) bad (\d+)", log)
        print("  slotmag lines:", lines[-3:], flush=True)
        check("slotmag-lines", len(lines) >= 3)
        check("slotmag-bad-0", bool(lines) and all(l[5] == "0" for l in lines))
        check("slotmag-claims", bool(lines) and int(lines[-1][0]) > 1000 and int(lines[-1][3]) > 1000)
        check("slotmag-converts", bool(lines) and int(lines[-1][1]) > 0, "(the table-full path ran)")
    finally:
        driver.cmd_stop()
        shutil.rmtree(out, ignore_errors=True)
    print("f2fsmagtest:", "PASS" if not fails else "FAIL " + ", ".join(fails))
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
