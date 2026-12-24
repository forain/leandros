#!/usr/bin/env python3
"""f2fsumdltest.py [aarch64|x86_64] [--loops N] [--secs S]

Unmount while opens are in flight (lane f2fsumdl). Unmount used to leave the fscore registry (SERVES.write) under
F2FS_MOUNTS while an open in flight held SERVES.read and waited for F2FS_MOUNTS: an ABBA deadlock. Boots with a scratch
64 MiB f2fs volume on /mnt/ud, then N times: mount, three `f2fstest umspin` processes loop open/close, umount retried until it wins a gap between two opens (a plain umount is EBUSY while an open is live since lane f2fsbusy; must
return rc 0 within the timeout), the spinners end. Then N times the same with three `f2fstest umdirty` processes that store
through shared mappings: after a remount the last round each of them closed must be on the volume (the unmount flushes again
what was dirtied during its first flush). Last a remount + a file round trip. No knob needed.
Exit 0 iff all pass.
"""
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fsumdl" if caller else "f2fsumdl"
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
import driver  # noqa: E402
import f2fscrashtest as cr  # noqa: E402  (relabel, LABEL)


def main(argv):
    arch = os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    loops, secs = 3, 40
    i = 0
    while i < len(argv):
        if argv[i] in ("aarch64", "x86_64"): arch = argv[i]
        elif argv[i] == "--loops": loops = int(argv[i + 1]); i += 1
        elif argv[i] == "--secs": secs = int(argv[i + 1]); i += 1
        else: sys.exit(__doc__)
        i += 1
    out = f"/tmp/f2fsumdl-{arch}"
    os.makedirs(out, exist_ok=True)
    img = os.path.join(out, "ud.img")
    if os.path.exists(img): os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                   check=True, stdout=subprocess.DEVNULL)
    cr.relabel(img)
    pci = "virtio-blk-pci,drive=uddisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = f" -drive if=none,id=uddisk,format=raw,file={img} -device {pci}".strip()
    sc = driver.wait_scale(arch)
    # Every try is one look for a moment without an open file. With KVM a try takes 0.3 ms, emulated 6 to 8 ms: 3000 were over in
    # a second there. Not longer than the programs run.
    tries = 30000 if arch == "x86_64" else 4000
    fails = []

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
        for n in range(1, loops + 1):
            if not mount():
                check(f"mount{n}", False); break
            o = run("for i in 1 2 3; do /bin/f2fstest umspin /mnt/ud %d > /tmp/spin$i.log 2>&1 & done; sleep 3; "
                    f"UM=1; for t in $(seq 1 {tries}); do umount /mnt/ud 2>/dev/null && {{ UM=0; break; }}; done; echo UMOUNT_RC=$UM; wait; cat /tmp/spin1.log /tmp/spin2.log /tmp/spin3.log" % secs, 300)
            m = re.search(r"UMOUNT_RC=(\d+)", o)
            ok = bool(m) and m.group(1) == "0"
            check(f"umount-in-flight{n}", ok, f"rc={m.group(1) if m else 'HANG'}")
            if not ok: break
            check(f"spinners-ended{n}", len(re.findall(r"umspin: done opens \d+ fails 300", o)) == 3)
        else:
            # Pages dirtied through a mapping behind the unmount's first flush: whatever was closed when the unmount
            # succeeded must be on the volume.
            for n in range(1, loops + 1):
                if not mount():
                    check(f"dirty-mount{n}", False); break
                o = run("for i in 1 2 3; do /bin/f2fstest umdirty /mnt/ud $i %d > /tmp/dirt$i.log 2>&1 & done; sleep 2; "
                        f"UM=1; for t in $(seq 1 {tries}); do umount /mnt/ud 2>/dev/null && {{ UM=0; break; }}; done; echo UMOUNT_RC=$UM; wait; cat /tmp/dirt1.log /tmp/dirt2.log /tmp/dirt3.log" % secs, 300)
                last = dict(re.findall(r"umdirty: file (\d) last (\d+)", o))
                ok = "UMOUNT_RC=0" in o and len(last) == 3 and all(int(v) > 0 for v in last.values())
                check(f"umount-while-dirtied{n}", ok, str(last))
                if not ok: break
                if not mount():
                    check(f"dirty-remount{n}", False); break
                o = run("; ".join(f"/bin/f2fstest umcheck /mnt/ud {k} {v}" for k, v in sorted(last.items())) + "; umount /mnt/ud", 120)
                check(f"dirty-pages-on-disk{n}", len(re.findall(r"umcheck: PASS", o)) == 3, " ".join(re.findall(r"umcheck: page .*", o)))
            check("remount", mount())
            check("roundtrip", "RT_OK" in run("echo hi > /mnt/ud/rt && cat /mnt/ud/rt && echo RT_OK && umount /mnt/ud", 120))
    finally:
        driver.cmd_stop()
        shutil.rmtree(out, ignore_errors=True)
    print("f2fsumdltest:", "PASS" if not fails else "FAIL " + ", ".join(fails))
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
