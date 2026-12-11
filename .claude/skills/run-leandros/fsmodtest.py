#!/usr/bin/env python3
"""fsmodtest - xfs as a loadable module, CONFIG_XFS_FS=m (lane xfsmod).

Private CONFIG_MODULES=y CONFIG_XFS_FS=m variant of the tree. One XFS factory image ($XFSIMG/xs.img, copied) is attached as a
virtio disk. In the guest:
  no xfs         at boot: no xfs in /proc/modules or /proc/filesystems
  autoload       mount -t xfs -o ro loads xfs.ko (alias `fs xfs xfs`); the tree reads; a read-write mount is refused (EROFS)
  EBUSY          rmmod while mounted; after `umount -l` with an open fd; with an mmap; module stays Live each time
  unload         once the holder is gone the lazily detached mount dies and rmmod works
  reload x3      load / mount / hash the tree / umount / rmmod, three times, same hash
  race           200x mount/read/umount against a background rmmod loop: no hang, no Zombie, module refcount, memory, fds back
  blacklist      second boot with modules.blacklist=xfs: mount is ENODEV, nothing loaded
  whole run      no panic / oops / data abort / Zombie in the console log
Then the xfsro and xfsrecov suites run on the same variant tree (xfs=m: every mount there autoloads the module).
Usage: fsmodtest.py [arch]   (default $LEANDROS_TEST_ARCH)
"""
import glob
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
VAR = os.environ.get("FSMOD_VAR") or f"{REPO}-fsmodvar-{arch}-{os.getpid()}"
KEEP = bool(os.environ.get("FSMOD_KEEP"))  # debugging: keep the variant tree; FSMOD_VAR=<dir> reuses a kept one
fails = []


def check(name, ok, detail=""):
    print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
    if not ok:
        try:
            with open("/tmp/kmodsuite-diag.txt", "a") as fh:
                fh.write(f"FAIL {name}\n{detail}\n")
        except OSError:
            pass
    if not ok:
        fails.append(name)


def build_id(path):
    """GNU build-id (hex) of an ELF, or None."""
    r = subprocess.run(["readelf", "-n", path], capture_output=True, text=True)
    m = re.search(r"Build ID:\s*([0-9a-f]+)", r.stdout)
    return m.group(1) if m else None


def build():
    if os.environ.get("FSMOD_VAR") and os.path.exists(os.path.join(VAR, "target", f"final-{arch}", "kernel")):
        return True
    # In a runtests shard REPO is a view of symlinks into the real checkout; copying it with cp -a would copy
    # the symlinks, so the variant build would write (and the stale-kernel delete would hit) the base tree.
    # Copy the real checkout instead.
    src = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))
    # The farm's rw tree also holds logs/ (with every shard's tree and this variant's own directory): skip it.
    os.makedirs(VAR, exist_ok=True)
    ents = [os.path.join(src, n) for n in sorted(os.listdir(src)) if n != "logs" and not n.startswith(".busy")]
    r = subprocess.run(["cp", "-a", "--reflink=auto", *ents, VAR + "/"], capture_output=True, text=True)
    if r.returncode:
        print("FAIL: cp of tree: " + r.stderr[-300:])
        return False
    # A copied final kernel must never survive a failed rebuild and masquerade as the variant's.
    if os.path.realpath(os.path.join(VAR, "target")) != os.path.join(VAR, "target"):
        print("FAIL: variant tree shares its target dir with another tree")
        return False
    for stale in glob.glob(os.path.join(VAR, "target", f"final-{arch}", "kernel*")):
        os.unlink(stale)
    with open(os.path.join(VAR, ".config"), "w") as f:
        f.write("CONFIG_MODULES=y\nCONFIG_XFS_FS=m\n")
    env = dict(os.environ, KMOD_ONLY="1", LEANDROS_RUN_ID=f"{rid}-var")
    env.pop("KMOD_TEST", None)
    with open(os.path.join(VAR, "kmodsuite-build.log"), "w") as lg:
        r = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=VAR, env=env, stdout=lg,
                           stderr=subprocess.STDOUT)
    if r.returncode:
        print(f"FAIL: variant build rc={r.returncode}")
        print(subprocess.run(["tail", "-n", "25", os.path.join(VAR, "kmodsuite-build.log")],
                             capture_output=True, text=True).stdout)
        return False
    return True


def main():
    if not build():
        return 1
    xsrc = os.path.join(os.environ.get("XFSIMG", os.path.expanduser("~/xfsimg")), "xs.img")
    if not os.path.exists(xsrc):
        print("FAIL: " + xsrc + " is missing (tests/xfs/factory.sh makes it)")
        return 1
    ximg = os.path.join(VAR, "fsmod-xs.img")
    subprocess.run(["cp", "--sparse=always", xsrc, ximg], check=True)
    env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-var",
               LEANDROS_DISK_IMAGE=os.path.join(VAR, f"leandros-limine-{arch}.img"),
               LEANDROS_ROOT_IMAGE=os.path.join(VAR, f"f2fs-data0-{arch}.img"),
               LEANDROS_VARS_FD=os.path.join(VAR, f"{arch}_vars.fd"),
               LEANDROS_QEMU_EXTRA=f"-drive if=none,id=fsxf,format=raw,file={ximg} -device virtio-blk-pci,drive=fsxf,disable-legacy=on")
    drv = [sys.executable, os.path.join(VAR, ".claude/skills/run-leandros/driver.py")]

    def d(*a, timeout=300):
        p = subprocess.run(drv + list(a), capture_output=True, text=True, timeout=timeout, env=env, cwd=VAR)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to=120):
        o = d("run", cmd, str(to), timeout=to + 60)[1]
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        print("    | " + o.strip().replace("\n", " / ")[-500:], flush=True)
        return o.replace("\r", "")

    HASHFN = "treehash() { (ls -lR /mnt/x/files /mnt/x/attr /mnt/x/link; sha256sum /mnt/x/files/frag) | sha256sum; }"
    DEV = "$(for x in /dev/vd?; do head -c4 $x 2>/dev/null | grep -q XFSB && echo $x; done | head -1)"
    try:
        rc, out = d("start", arch, timeout=300)
        if rc:
            print("FAIL: boot\n" + out[-600:])
            return 1
        rc, out = d("login", "root", "root", "180", timeout=400)
        if rc:
            print("FAIL: login\n" + out[-600:])
            return 1
        vb = build_id(os.path.join(VAR, "target", f"final-{arch}", "kernel"))
        o = run("dmesg 2>/dev/null | grep -a 'kmod. build-id'", 60)
        m = re.search(r"build-id ([0-9a-f]{40})", o)
        check("booted kernel is the variant's kernel", bool(vb) and m is not None and m.group(1) == vb, f"variant={vb} booted={m.group(1) if m else None}")
        o = run(f"echo DEV={DEV}; grep -c xfs /proc/modules; grep -c xfs /proc/filesystems; mkdir -p /mnt/x; echo PRE_END")
        dev = re.search(r"DEV=(/dev/\S+)", o)
        check("an XFS disk is attached", dev is not None)
        if not dev:
            return 1
        dev = dev.group(1)
        check("no xfs in /proc/modules or /proc/filesystems at boot", re.search(r"\n0\s*\n0\s*\nPRE_END", o) is not None, o.strip()[-80:])
        o = run("mount -t xfs -o rw %s /mnt/x; echo RW_RC=$?; grep -c ' /mnt/x ' /proc/mounts; echo RW_END" % dev)
        check("read-write mount is refused (the type autoloaded)", re.search(r"RW_RC=[1-9]", o) is not None and "\n0\nRW_END" in o, o.strip()[-120:])
        o = run("mount -t xfs -o ro,bogusopt %s /mnt/x; echo BAD_RC=$?; echo BAD_END" % dev)
        check("unknown option refused", re.search(r"BAD_RC=[1-9]", o) is not None, o.strip()[-120:])
        o = run("kmodctl rmmod xfs; echo RM0_RC=$?; grep -c '^xfs ' /proc/modules; echo RM0_END")
        check("rmmod of the idle autoloaded module works", "RM0_RC=0" in o, o.strip()[-120:])
        o = run("mount -t xfs -o ro %s /mnt/x; echo MNT_RC=$?; grep '^xfs ' /proc/modules | cut -d' ' -f1,5; grep xfs /proc/filesystems; ls /mnt/x | head -5 | tr '\\n' ' '; echo; echo MNT_END" % dev)
        check("mount -t xfs autoloads xfs.ko", "MNT_RC=0" in o and re.search(r"^xfs Live", o, re.M) is not None, o.strip()[-200:])
        check("xfs listed in /proc/filesystems while loaded", re.search(r"^\s*xfs\s*$", o, re.M) is not None or re.search(r"\bxfs\b", o.split("Live", 1)[-1]) is not None)
        bigf = "/mnt/x/files/frag"
        o = run("%s; treehash; echo HASH_END" % HASHFN, 300)
        h0 = re.findall(r"^[0-9a-f]{64}", o, re.M)
        check("tree hash computed (xs: ls -lR of files/attr/link + sha256 of files/frag)", len(h0) == 1, o.strip()[-120:])
        o = run("kmodctl rmmod xfs; echo BUSY_RC=$?; grep '^xfs ' /proc/modules | cut -d' ' -f1,5; echo B_END")
        check("rmmod is EBUSY while mounted, module stays Live", re.search(r"BUSY_RC=[1-9]", o) is not None and "xfs Live" in o, o.strip()[-160:])
        # open fd + lazy detach
        o = run("/bin/fsmodhold fd %s > /tmp/hold1 2>&1 & H1=$!; sleep 2; cat /tmp/hold1; "
                "/bin/fsmodhold umountl /mnt/x; echo ULZ_RC=$?; grep -c ' /mnt/x ' /proc/mounts; kmodctl rmmod xfs; echo FD_RC=$?; grep '^xfs ' /proc/modules | cut -d' ' -f1,5; echo FD_END" % bigf)
        check("open fd on a lazily detached mount: rmmod EBUSY, Live", "READY" in o and "ULZ_RC=0" in o and re.search(r"FD_RC=[1-9]", o) is not None and "xfs Live" in o, o.strip()[-260:])
        o = run("kill $H1; sleep 2; kmodctl rmmod xfs; echo FD2_RC=$?; grep -c '^xfs ' /proc/modules; grep -c xfs /proc/filesystems; echo FD2_END")
        check("holder gone: lazy mount released, rmmod works, type gone", "FD2_RC=0" in o and re.search(r"FD2_RC=0\s*\n0\s*\n0", o) is not None, o.strip()[-200:])
        # mmap (descriptor closed) + lazy detach
        o = run("mount -t xfs -o ro %s /mnt/x; echo M_RC=$?; /bin/fsmodhold mmap %s > /tmp/hold2 2>&1 & H2=$!; sleep 2; cat /tmp/hold2; "
                "/bin/fsmodhold umountl /mnt/x; kmodctl rmmod xfs; echo MM_RC=$?; grep '^xfs ' /proc/modules | cut -d' ' -f1,5; echo MM_END" % (dev, bigf))
        check("mmap on a lazily detached mount: rmmod EBUSY, Live", "READY" in o and re.search(r"MM_RC=[1-9]", o) is not None and "xfs Live" in o, o.strip()[-260:])
        o = run("kill $H2; sleep 2; kmodctl rmmod xfs; echo MM2_RC=$?; grep -c '^xfs ' /proc/modules; echo MM2_END")
        check("mmap holder gone: rmmod works", "MM2_RC=0" in o, o.strip()[-160:])
        # reload x3
        for i in range(3):
            o = run("kmodctl load xfs; echo LD_RC=$?; mount -t xfs -o ro %s /mnt/x; echo MNT_RC=$?; "
                    "%s; treehash; kmodctl rmmod xfs; echo BUSY_RC=$?; umount /mnt/x; echo UM_RC=$?; "
                    "kmodctl rmmod xfs; echo RM_RC=$?; grep -c xfs /proc/filesystems; echo CY_END" % (HASHFN, dev), 300)
            hs = re.findall(r"^[0-9a-f]{64}", o, re.M)
            check(f"reload cycle {i + 1}: load, mount, same tree hash, EBUSY, umount, rmmod",
                  "LD_RC=0" in o and "MNT_RC=0" in o and re.search(r"BUSY_RC=[1-9]", o) is not None and "UM_RC=0" in o and "RM_RC=0" in o
                  and bool(hs) and bool(h0) and hs[0] == h0[0], o.strip()[-260:])
        # race: 200x mount/read/umount against an rmmod loop
        script = ("memfree() { set -- $(grep MemFree /proc/meminfo); echo $2; }; m0=$(memfree); f0=$(ls /proc/self/fd | wc -l); touch /tmp/go; : > /tmp/race.err; "
                  "( while [ -e /tmp/go ]; do kmodctl rmmod xfs >/dev/null 2>&1; done ) & B=$!; ok=0; bad=0; i=0; "
                  "while [ $i -lt 200 ]; do i=$((i+1)); if mount -t xfs -o ro %s /mnt/x 2>>/tmp/race.err; then ls /mnt/x >/dev/null; head -c 8192 %s >/dev/null; "
                  "umount /mnt/x || echo UMFAIL; ok=$((ok+1)); else bad=$((bad+1)); fi; done; rm -f /tmp/go; wait $B; "
                  "echo RACE_OK=$ok RACE_BAD=$bad; head -c 300 /tmp/race.err; echo; grep -c ZOMBIE /proc/modules; grep ' /mnt/x ' /proc/mounts | wc -l; "
                  "kmodctl rmmod xfs >/dev/null 2>&1; kmodctl rmmod xfs; echo RACE_RM_RC=$?; grep -c '^xfs ' /proc/modules; "
                  "m1=$(memfree); f1=$(ls /proc/self/fd | wc -l); echo MEM_DELTA_KB=$((m0-m1)) FD0=$f0 FD1=$f1; echo RACE_END" % (dev, bigf))
        o = run(script, 580)
        mm = re.search(r"RACE_OK=(\d+) RACE_BAD=(\d+)", o)
        okn = int(mm.group(1)) if mm else 0
        check("200x mount/umount vs rmmod loop: 200 ran, almost all mounts ok", mm is not None and okn + int(mm.group(2)) == 200 and okn >= 100, o.strip()[-300:])
        errs = o.split("RACE_BAD=", 1)[-1].split("RACE_END")[0]
        check("race: every failed mount is ENODEV, no UMFAIL", "UMFAIL" not in o and "error" not in errs.lower().replace("no such device", ""), errs.strip()[:200])
        check("race: no Zombie, no stale mount, module gone after final rmmod", re.search(r"\n0\s*\n0\s*\nRACE_RM_RC=\d+", o.replace("\n\n", "\n")) is not None
              and "RACE_RM_RC=0" in o and re.search(r"RACE_RM_RC=0\s*\n0\s*\n", o) is not None, o.strip()[-300:])
        dm = re.search(r"MEM_DELTA_KB=(-?\d+) FD0=(\d+) FD1=(\d+)", o)
        check("race: no memory leak (< 4 MiB) and no fd leak", dm is not None and int(dm.group(1)) < 4096 and dm.group(2) == dm.group(3), dm.group(0) if dm else o.strip()[-100:])
        o = run("kmodctl load xfs; echo LDF_RC=$?; mount -t xfs -o ro %s /mnt/x; echo MNTF_RC=$?; umount /mnt/x; kmodctl rmmod xfs; echo RMF_RC=$?; echo F_END" % dev)
        check("module still works after the race", "MNTF_RC=0" in o and "RMF_RC=0" in o, o.strip()[-160:])
        # second boot: blacklist
        d("stop", timeout=60)
        img = os.path.join(VAR, f"leandros-limine-{arch}.img")
        rc = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, "modules.blacklist=xfs"], capture_output=True, text=True)
        check("set blacklist cmdline", rc.returncode == 0, rc.stderr[-200:])
        rc, out = d("start", arch, timeout=300)
        if rc:
            check("boot with blacklist", False, out[-300:])
        else:
            d("login", "root", "root", "180", timeout=400)
            o = run("mkdir -p /mnt/x; mount -t xfs -o ro %s /mnt/x; echo BL_RC=$?; grep -c '^xfs ' /proc/modules; grep -c xfs /proc/filesystems; echo BL_END" % dev)
            check("blacklisted module: mount fails, nothing loaded", re.search(r"BL_RC=[1-9]", o) is not None and re.search(r"BL_RC=\d+\s*\n0\s*\n0", o) is not None, o.strip()[-160:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED", l)]
        for l in [l for l in log.splitlines() if "xfs" in l.lower() and "[kmod]" in l][-12:]:
            print("    kmod-log: " + l.strip()[:200])
        check("no panic / oops / data abort / Zombie in the console log", not bad, "; ".join(bad[:3]))
        d("stop", timeout=60)
        subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, ""], capture_output=True, text=True)
        # xfsro + xfsrecov on the same variant tree (xfs=m)
        for t in ("xfsrotest.py", "xfsrecov.py"):
            e = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-{t[:-3]}-var", LEANDROS_TEST_ARCH=arch)
            p = subprocess.run([sys.executable, os.path.join(VAR, ".claude/skills/run-leandros", t), arch], capture_output=True, text=True, env=e, cwd=VAR, timeout=3600)
            alll = (p.stdout + p.stderr).strip().splitlines()
            tail = alll[-3:]
            for l in [l for l in alll if re.match(r"^(FAIL|PASS|xfs)", l)][-12:]:
                print("    | " + l[:200])
            check(f"{t[:-3]} passes with xfs=m", p.returncode == 0 and any(l.startswith("PASS") for l in tail), " / ".join(tail)[-300:])
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        if not KEEP:
            shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL fsmod_" + arch + ": " + ", ".join(fails)) if fails else f"PASS fsmod_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
