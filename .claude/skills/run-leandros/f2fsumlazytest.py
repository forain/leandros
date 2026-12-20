#!/usr/bin/env python3
"""f2fsumlazytest.py [aarch64|x86_64]

Lazy umount (MNT_DETACH) of an f2fs volume with holders (lane umountlazy). Boots with a scratch 64 MiB f2fs volume on
/mnt/ud and runs `f2fstest umlazy /mnt/ud`: an open-fd holder and a mapping holder each keep the detached volume alive
(reads/writes keep working, path free, device fenced), the last release tears it down, data written through the holder is
on disk after the remount; then a host fsck.f2fs of the image (when installed). Exit 0 iff all pass.
"""
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fsumlazy" if caller else "f2fsumlazy"
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
import driver  # noqa: E402
import linuxtool  # noqa: E402
linuxtool.install_infra_hook()
import f2fscrashtest as cr  # noqa: E402  (relabel, LABEL)


def main(argv):
    arch = os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    i = 0
    while i < len(argv):
        if argv[i] in ("aarch64", "x86_64"): arch = argv[i]
        else: sys.exit(__doc__)
        i += 1
    out = f"/tmp/f2fsumlazy-{arch}"
    os.makedirs(out, exist_ok=True)
    img = os.path.join(out, "ud.img")
    if os.path.exists(img): os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                   check=True, stdout=subprocess.DEVNULL)
    cr.relabel(img)
    pci = "virtio-blk-pci,drive=uddisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = f" -drive if=none,id=uddisk,format=raw,file={img} -device {pci}".strip()
    sc = driver.wait_scale(arch)
    fails = []
    synced = False

    def run(c, t=120):
        return driver.serial_run(c, timeout=int(t * sc), arch=arch)["output"]

    def check(name, ok, detail=""):
        print(f"  {name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)
        if not ok: fails.append(name)

    def mount():
        return "MOUNT_OK" in run(f"mkdir -p /mnt/ud && mount -t f2fs LABEL={cr.LABEL} /mnt/ud && echo MOUNT_OK", 120)

    try:
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * sc))
        if not mount():
            check("mount", False)
        else:
            o = run("/bin/f2fstest umlazy /mnt/ud; echo UL_RC=$?", 240)
            check("umlazy", "PASS umlazy" in o and "UL_RC=0" in o, "" if "PASS umlazy" in o else o[-400:])
            check("clean-umount", "UM_OK" in run("sync; umount /mnt/ud && echo UM_OK", 120))
            # Deadlock path: detached volume with an mmap holder while a tmpfs mapping is munmapped.
            if mount():
                o = run("/bin/f2fstest umlazydl /mnt/ud; echo DL_RC=$?", 240)
                check("umlazydl", "PASS umlazydl" in o and "DL_RC=0" in o, "" if "PASS umlazydl" in o else o[-400:])
                check("clean-umount-2", "UM_OK" in run("sync; umount /mnt/ud && echo UM_OK", 120))
            # sync(2) while detached: marker must be on the image after the VM is killed.
            if mount():
                run("(/bin/f2fstest umlazysync /mnt/ud > /tmp/sy.log 2>&1 &) ; echo BG", 30)
                ok = False
                for _ in range(40):
                    if "SYNCED" in run("cat /tmp/sy.log", 20): ok = True; break
                    run("sleep 1", 10)
                check("umlazysync-started", ok)
                synced = ok
    finally:
        driver.cmd_stop()
        if os.path.exists(img) and synced:
            with open(img, "rb") as fh: data = fh.read()
            check("sync-marker-on-disk", b"LAZYSYNCMARKER-0123456789abcdef-" in data)
        # Offline fsck of the volume the lazy teardown wrote (after QEMU is gone, so the image is quiescent).
        if not os.path.exists(img):
            check("fsck", False, "image missing")
        else:
            r = linuxtool.run(["fsck.f2fs", "-f", img], [img], writable=True)
            check("fsck", r.rc == 0, (r.stdout + r.stderr)[-300:])
        shutil.rmtree(out, ignore_errors=True)
    print("f2fsumlazytest:", "PASS" if not fails else "FAIL " + ", ".join(fails))
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
