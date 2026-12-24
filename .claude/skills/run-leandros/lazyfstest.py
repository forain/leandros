"""Lazy unmount (MNT_DETACH) of f2fs and overlay mounts (lane xfsmodgap, 2026-12-18; xfs/Serve types: fsmodtest.py).

Boots with one extra f2fs disk. For f2fs and for an overlay (tmpfs layers) it holds a file open (fd) and mapped (mmap),
runs `umount -l`, and checks: the mount is gone from /proc/mounts and the path is empty; the holder still reads / touches
the file; the volume stays alive until the holder is gone; after the holder exits the volume is torn down, the data is intact and a fresh mount works.

Usage: LEANDROS_RUN_ID=<lane> python3 lazyfstest.py [aarch64|x86_64]
"""
import imgclone
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MKFS = os.path.join(REPO, "scripts", "mkfs-f2fs-home.py")
BASE_DISKS = 3


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    tmp = os.path.join(REPO, f"lazyfs-{rid}")
    os.makedirs(tmp, exist_ok=True)
    img = os.path.join(tmp, "d0.img")
    subprocess.run([sys.executable, MKFS, "create", img, "--size", "64M"], check=True, capture_output=True, cwd=REPO)
    legacy = "" if arch == "x86_64" else ",disable-legacy=on"
    env = dict(os.environ)
    env["LEANDROS_QEMU_EXTRA"] = f"-drive if=none,id=lz0,format=raw,file={img} -device virtio-blk-pci,drive=lz0{legacy}"
    dev = "vd" + chr(ord("a") + BASE_DISKS)
    # The last holder ends; then the unmount writes for as long as the host's disk needs (40 s once).
    GONE = f"kill $HK; /bin/fsmodhold free /dev/{dev}"
    fails = []

    def check(name, cond, detail=""):
        print(f"{'ok  ' if cond else 'FAIL'} {name} {detail}".rstrip())
        if not cond: fails.append(name)

    def run(cmd, to=120):
        o = drv("run", cmd, str(to), timeout=to + 60, env=env)[1]
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l)).replace("\r", "")
        print("    | " + o.strip().replace("\n", " / ")[-400:], flush=True)
        return o

    try:
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-800:]); return 1
        rc, out = drv("login", "root", "root", "180", timeout=400, env=env)
        if rc != 0:
            print("FAIL: login\n" + out[-800:]); return 1
        run("dmesg -n 1; echo QUIET")  # the periodic [fslock] console lines garble the captured output
        # --- f2fs ---
        run(f"mkdir -p /mnt/lz; mount -t f2fs /dev/{dev} /mnt/lz && head -c 2097152 /dev/zero > /mnt/lz/big; "
            "echo data > /mnt/lz/small; sync; umount /mnt/lz; echo PREP_DONE")
        for kind in ("fd", "mmap"):
            o = run(f"mount -t f2fs /dev/{dev} /mnt/lz; echo M_RC=$?; rm -f /tmp/h-{kind}; /bin/fsmodhold {kind} /mnt/lz/big > /tmp/h-{kind} 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/h-{kind}; cat /tmp/h-{kind}; "
                    f"/bin/fsmodhold umountl /mnt/lz; echo UL_RC=$?; grep -c ' /mnt/lz ' /proc/mounts; ls /mnt/lz | wc -l; echo UL_END")
            check(f"f2fs {kind}: umount -l succeeds, gone from /proc/mounts, path empty",
                  "M_RC=0" in o and "READY" in o and re.search(r"UL_RC=0\s*\n0\s*\n0\s*\nUL_END", o) is not None, o.strip()[-200:])
            o = run(f"kill -USR1 $HK; sleep 2; cat /tmp/h-{kind}; echo LZ_END")
            check(f"f2fs {kind}: holder still reads / touches after umount -l", "READ n=64 errno=0" in o or "TOUCH ok" in o, o.strip()[-260:])
            o = run(f"{GONE}; mkdir -p /mnt/lz; mount -t f2fs /dev/{dev} /mnt/lz; echo RM_RC=$?; cat /mnt/lz/small; umount /mnt/lz; echo RM_UM=$?; echo RM_END", 360)
            check(f"f2fs {kind} holder gone: the volume was torn down, remount works, data intact, plain umount works",
                  "FREE after" in o and "RM_RC=0" in o and "data" in o and "RM_UM=0" in o, o.strip()[-300:])
        # --- one device, one instance (Linux get_tree_bdev): a second mount of a mounted device shares it; a lazily detached one is EBUSY ---
        o = run(f"mount -t f2fs /dev/{dev} /mnt/lz; echo A_RC=$?; mkdir -p /mnt/lz2; echo viaA > /mnt/lz/dbl; "
                f"mount -t f2fs /dev/{dev} /mnt/lz2; echo B_RC=$?; grep -c ' /mnt/lz2 ' /proc/mounts; cat /mnt/lz2/dbl; echo DB_END")
        check("f2fs: a second mount of a mounted device shares the instance (same data, no second instance)",
              "A_RC=0" in o and re.search(r"B_RC=0\s*\n1\s*\nviaA\s*\nDB_END", o) is not None, o.strip()[-200:])
        run("umount /mnt/lz2; umount /mnt/lz; echo DU_END")
        o = run(f"mount -t f2fs /dev/{dev} /mnt/lz; rm -f /tmp/h-db; /bin/fsmodhold fd /mnt/lz/big > /tmp/h-db 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/h-db; /bin/fsmodhold umountl /mnt/lz; echo UL_RC=$?; "
                f"mount -t f2fs /dev/{dev} /mnt/lz2; echo C_RC=$?; grep -c ' /mnt/lz2 ' /proc/mounts; echo DD_END")
        check("f2fs: a new mount of the device is EBUSY while the lazily detached volume is alive",
              re.search(r"UL_RC=0[\s\S]*C_RC=[1-9]\d*\s*\n0\s*\nDD_END", o) is not None, o.strip()[-200:])
        o = run(f"{GONE}; mount -t f2fs /dev/{dev} /mnt/lz; echo D_RC=$?; cat /mnt/lz/dbl; sync; umount /mnt/lz; echo D_UM=$?; echo DE_END", 360)
        check("f2fs: after the holder is gone the device mounts again, data written before is intact", "FREE after" in o and "D_RC=0" in o and "viaA" in o and "D_UM=0" in o, o.strip()[-300:])
        # --- race: umount -l (file kept busy) against repeated mounts of the same device, 2 rounds of ~5 s ---
        for rnd in (1, 2):
            o = run(f"mount -t f2fs /dev/{dev} /mnt/lz; echo R_M=$?; echo race{rnd} > /mnt/lz/race{rnd}; rm -f /tmp/race.end; "
                    "rm -f /tmp/h-race; /bin/fsmodhold fd /mnt/lz/big > /tmp/h-race 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/h-race; "
                    f"( E=$(( $(date +%s) + 5 )); while [ $(date +%s) -lt $E ]; do mount -t f2fs /dev/{dev} /mnt/lz2 2>/tmp/mnt.err; R=$?; "
                    "if [ $R -eq 0 ]; then echo RACE_OK; umount -l /mnt/lz2; else echo RACE_FAIL $(cat /tmp/mnt.err); fi; done > /tmp/race.out 2>&1; "
                    "echo LOOP_RC=$? at $(date +%s) until $E > /tmp/race.end ) & ML=$!; "
                    "sleep 2; /bin/fsmodhold umountl /mnt/lz; echo R_UL=$?; sleep 6; "
                    "echo OKS=$(grep -c RACE_OK /tmp/race.out); echo FAILS=$(grep -c RACE_FAIL /tmp/race.out); "
                    "LO=$(grep -n RACE_OK /tmp/race.out | tail -n 1 | cut -d: -f1); FF=$(grep -n RACE_FAIL /tmp/race.out | head -n 1 | cut -d: -f1); if [ ${LO:-0} -gt ${FF:-999999} ]; then echo BADS=1; else echo BADS=0; fi; "
                    # Why the loop ended, if it did so before its time: what is neither of its two answers.
                    "grep -v -e RACE_OK -e RACE_FAIL /tmp/race.out | head -n 5; cat /tmp/race.end; echo RACE_DONE")
            m = re.search(r"R_M=0[\s\S]*R_UL=0[\s\S]*OKS=(\d+)\s*\nFAILS=(\d+)\s*\nBADS=(\d+)[\s\S]*RACE_DONE", o)
            check(f"f2fs race {rnd}: umount -l vs repeated mounts: mounts succeed (shared) until the detach, then all fail (EBUSY)",
                  m is not None and int(m.group(3)) == 0 and int(m.group(1)) > 0 and int(m.group(2)) > 0, o.strip()[-600:])
            o = run(f"umount -l /mnt/lz2 2>/dev/null; {GONE}; mount -t f2fs /dev/{dev} /mnt/lz; echo RM_RC=$?; cat /mnt/lz/race{rnd}; "
                    "ls /mnt/lz | wc -l; umount /mnt/lz; echo RM_UM=$?; echo RM_END", 360)
            check(f"f2fs race {rnd}: detached instance finalized after the file closed; device mounts cleanly, data intact, plain umount works",
                  "FREE after" in o and "RM_RC=0" in o and f"race{rnd}" in o and "RM_UM=0" in o, o.strip()[-300:])
        # --- overlay on tmpfs layers ---
        setup = ("mkdir -p /tmp/ov/l /tmp/ov/u /tmp/ov/w /tmp/ov/m; head -c 2097152 /dev/zero > /tmp/ov/l/big; "
                 "echo lower > /tmp/ov/l/small; ")
        run(setup + "echo OV_PREP")
        mnt = "mount -t overlay overlay -o lowerdir=/tmp/ov/l,upperdir=/tmp/ov/u,workdir=/tmp/ov/w /tmp/ov/m"
        for kind in ("fd", "mmap"):
            o = run(f"{mnt}; echo M_RC=$?; rm -f /tmp/oh-{kind}; /bin/fsmodhold {kind} /tmp/ov/m/big > /tmp/oh-{kind} 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/oh-{kind}; cat /tmp/oh-{kind}; "
                    "/bin/fsmodhold umountl /tmp/ov/m; echo UL_RC=$?; grep -c ' /tmp/ov/m ' /proc/mounts; ls /tmp/ov/m | wc -l; echo UL_END")
            check(f"overlay {kind}: umount -l succeeds, gone from /proc/mounts, path empty",
                  "M_RC=0" in o and "READY" in o and re.search(r"UL_RC=0\s*\n0\s*\n0\s*\nUL_END", o) is not None, o.strip()[-200:])
            o = run(f"kill -USR1 $HK; sleep 2; cat /tmp/oh-{kind}; echo LZ_END")
            check(f"overlay {kind}: holder still reads / touches after umount -l", "READ n=64 errno=0" in o or "TOUCH ok" in o, o.strip()[-200:])
            o = run(f"kill $HK; sleep 2; {mnt}; echo RM_RC=$?; cat /tmp/ov/m/small; umount /tmp/ov/m; echo RM_UM=$?; echo RM_END")
            check(f"overlay {kind} holder gone: a fresh overlay mounts and unmounts", "RM_RC=0" in o and "lower" in o and "RM_UM=0" in o, o.strip()[-200:])
        if fails: print("failures:", fails)
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        if os.path.exists(img):
            r = subprocess.run([sys.executable, os.path.join(REPO, "scripts", "fsck-f2fs.py"), img, "--strict-leaks", "--strict-links"], capture_output=True, text=True, errors="replace")
            check("fsck-f2fs.py --strict finds the volume consistent after all the lazy / double mounts", r.returncode == 0, (r.stdout + r.stderr)[-200:])
        shutil.rmtree(tmp, ignore_errors=True)
    print("PASS lazyfs" if not fails else f"FAIL lazyfs {fails}")
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(main())
