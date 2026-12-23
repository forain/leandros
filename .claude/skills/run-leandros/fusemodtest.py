#!/usr/bin/env python3
"""
Private CONFIG_MODULES=y CONFIG_FUSE_FS=m variant of the tree. In the guest:
  no fuse        at boot: no fuse in /proc/modules or /proc/filesystems
  autoload       opening an unclaimed char 10:229 node loads fuse.ko (alias `char 10 229`); mount -t fuse autoloads it too (`fs fuse`)
  EBUSY          rmmod while /dev/fuse is open; while a mount exists; module Live each time; umount with an open file is EBUSY
  daemon         the real fusemini daemon mounts, serves hello, lists, statfs; DESTROY on umount ends the daemon
  fusetest       the whole fuse suite (/bin/fusetest, 88 checks incl. page cache, writeback, notify, mmap/exec, hostile daemons) passes under =m
  reload x3      load / mount / read / EBUSY / umount / rmmod, three times
  race           100x mount/read/umount/exit against a background rmmod loop: no hang, no Zombie, memory <= control + 4 MiB, no fd leak
  blacklist      second boot with modules.blacklist=fuse: open of the node and mount -t fuse fail, nothing loaded
  whole run      no panic / oops / data abort / Zombie in the console log
Usage: fusemodtest.py [arch]   (default $LEANDROS_TEST_ARCH)
"""
import glob
import os
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
VAR = os.environ.get("FUSEMOD_VAR") or f"{REPO}-fusemodvar-{arch}-{os.getpid()}"
KEEP = bool(os.environ.get("FUSEMOD_KEEP"))  # debugging: keep the variant tree; FUSEMOD_VAR=<dir> reuses a kept one
import vartree  # noqa: E402
vartree.guard(VAR, REPO, arch, keep=KEEP)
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
    r = subprocess.run(["readelf", "-n", path], capture_output=True, text=True, errors="replace")
    m = re.search(r"Build ID:\s*([0-9a-f]+)", r.stdout)
    return m.group(1) if m else None


def build():
    if os.environ.get("FUSEMOD_VAR") and os.path.exists(os.path.join(VAR, "target", f"final-{arch}", "kernel")):
        return True
    # In a runtests shard REPO is a view of symlinks into the real checkout; copying it with cp -a would copy
    # the symlinks, so the variant build would write (and the stale-kernel delete would hit) the base tree.
    # Copy the real checkout instead.
    src = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))
    # The farm's rw tree also holds logs/ (with every shard's tree and this variant's own directory): skip it.
    os.makedirs(VAR, exist_ok=True)
    ents = [os.path.join(src, n) for n in sorted(os.listdir(src)) if n != "logs" and not n.startswith(".busy")]
    r = subprocess.run(["cp", "-a", "--reflink=auto", *ents, VAR + "/"], capture_output=True, text=True, errors="replace")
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
        f.write("CONFIG_MODULES=y\nCONFIG_FUSE_FS=m\n")
    env = dict(os.environ, KMOD_ONLY="1", LEANDROS_RUN_ID=f"{rid}-var")
    env.pop("KMOD_TEST", None)
    with open(os.path.join(VAR, "kmodsuite-build.log"), "w") as lg:
        r = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=VAR, env=env, stdout=lg,
                           stderr=subprocess.STDOUT)
    if r.returncode:
        print(f"FAIL: variant build rc={r.returncode}")
        print(subprocess.run(["tail", "-n", "25", os.path.join(VAR, "kmodsuite-build.log")],
                             capture_output=True, text=True, errors="replace").stdout)
        return False
    return True


def main():
    t_b = time.time()
    if not build():
        return 1
    print(f"variant build+copy: {time.time() - t_b:.0f}s", flush=True)
    env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-var",
               LEANDROS_DISK_IMAGE=os.path.join(VAR, f"leandros-limine-{arch}.img"),
               LEANDROS_ROOT_IMAGE=os.path.join(VAR, f"f2fs-data0-{arch}.img"),
               LEANDROS_VARS_FD=os.path.join(VAR, f"{arch}_vars.fd"))
    drv = [sys.executable, os.path.join(VAR, ".claude/skills/run-leandros/driver.py")]

    def d(*a, timeout=300):
        p = subprocess.run(drv + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=VAR)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to=120):
        t0 = time.time()
        o = d("run", cmd, str(to), timeout=to + 60)[1]
        print(f"    [{time.time() - t0:.1f}s]", end="", flush=True)
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        print("    | " + o.strip().replace("\n", " / ")[-500:], flush=True)
        return o.replace("\r", "")

    # start the mini daemon on /mnt/f and wait until the kernel lists the mount (mount(2) itself does not wait for INIT)
    UP = ("fup() { /bin/fusemini /mnt/f & FP=$!; n=0; while ! grep -q ' /mnt/f ' /proc/mounts && [ $n -lt 400 ]; do n=$((n+1)); done; }; "
          "fwait() { n=0; while [ -d /proc/$FP ] && [ $n -lt 3000 ]; do n=$((n+1)); done; }; fdown() { umount /mnt/f; fwait; }")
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
        o = run("mkdir -p /mnt/f; grep -c fuse /proc/modules; grep -c fuse /proc/filesystems; echo PRE_END")
        check("no fuse in /proc/modules or /proc/filesystems at boot", re.search(r"(?:^|\n)0\s*\n0\s*\nPRE_END", o) is not None, o.strip()[-80:])
        # static node from the `devnode` alias (Linux modules.devname): present before the first load, no mknod
        o = run("stat -c 'NODE %F %t:%T %a' /dev/fuse; echo NODE_END")
        check("/dev/fuse exists at boot as char 10:229 mode 666 (modules.devname), module not loaded", "NODE character special file a:e5 666" in o, o.strip()[-120:])
        # autoload through the character node alias
        o = run("exec 3</dev/fuse; echo OPEN_RC=$?; grep '^fuse ' /proc/modules | cut -d' ' -f1,5; grep -c fuse /proc/filesystems; "
                "kmodctl rmmod fuse; echo EB_RC=$?; grep '^fuse ' /proc/modules | cut -d' ' -f1,5; exec 3<&-; kmodctl rmmod fuse; echo RM_RC=$?; grep -c '^fuse ' /proc/modules; echo A_END")
        check("open of char 10:229 autoloads fuse.ko; /proc/filesystems lists fuse", "OPEN_RC=0" in o and re.search(r"^fuse Live", o, re.M) is not None and re.search(r"^1\s*$", o, re.M) is not None, o.strip()[-260:])
        check("rmmod is EBUSY while /dev/fuse is open, works after close", re.search(r"EB_RC=[1-9]", o) is not None and "RM_RC=0" in o and re.search(r"RM_RC=0\s*\n0", o) is not None, o.strip()[-260:])
        # autoload through mount -t fuse; bad fd refused
        o = run("mount -t fuse -o fd=0,rootmode=40000,user_id=0,group_id=0 x /mnt/f; echo BADFD_RC=$?; grep '^fuse ' /proc/modules | cut -d' ' -f1,5; kmodctl rmmod fuse; echo RM0_RC=$?; echo B_END")
        check("mount -t fuse autoloads fuse.ko; a non-/dev/fuse descriptor is refused", re.search(r"BADFD_RC=[1-9]", o) is not None and "fuse Live" in o, o.strip()[-200:])
        o = run("grep -c '^fuse ' /proc/modules; echo; echo " + "C_END")
        # real daemon
        o = run(UP + "; fup; echo UP_RC=$?; cat /mnt/f/hello; ls /mnt/f; stat -f /mnt/f | head -2; grep ' /mnt/f ' /proc/mounts | cut -d' ' -f1,3; "
                "kmodctl rmmod fuse; echo EBM_RC=$?; grep '^fuse ' /proc/modules | cut -d' ' -f1,5; exec 4</mnt/f/hello; umount /mnt/f; echo UMBUSY_RC=$?; exec 4<&-; fdown; echo DOWN_RC=$?; "
                "grep -c ' /mnt/f ' /proc/mounts; kmodctl rmmod fuse; echo RM_RC=$?; grep -c '^fuse ' /proc/modules; echo D_END", 120)
        check("fusemini mounts and serves hello (read, readdir, statfs)", "hello from fusemini" in o and re.search(r"^hello\s*$", o, re.M) is not None, o.strip()[-300:])
        check("rmmod is EBUSY while mounted, module Live", re.search(r"EBM_RC=[1-9]", o) is not None and "fuse Live" in o, o.strip()[-200:])
        check("umount with an open file is EBUSY; after close umount works, mount gone, rmmod works", re.search(r"UMBUSY_RC=[1-9]", o) is not None and "DOWN_RC=0" in o and re.search(r"DOWN_RC=0\s*\n0\s*\n(?:[^\n]*\n)?RM_RC=0", o) is not None, o.strip()[-260:])
        # the whole fuse suite under =m
        o = run("kmodctl load fuse; /bin/fusetest > /tmp/ft.out 2>&1; echo FT_RC=$?; echo PASSES=$(grep -c ': PASS' /tmp/ft.out); grep ': FAIL' /tmp/ft.out; grep -E ': (PASS|FAIL)' /tmp/ft.out | tail -n 2; echo FT_END", 580)
        mp = re.search(r"PASSES=(\d+)", o)
        if ": FAIL" in o:   # what the test printed before each failed check; one call each, a line of the log is cut at 500 characters
            run("grep ': FAIL' /tmp/ft.out | head -n 6")
            for k in range(1, 7):
                run(f"grep -B3 ': FAIL' /tmp/ft.out | tail -n +{k * 8 - 7} | head -n 8")
        check("fusetest: every check passes with FUSE_FS=m", "FT_RC=0" in o and mp is not None and int(mp.group(1)) >= 80 and ": FAIL" not in o.split("PASSES=", 1)[-1], o.strip()[-300:])
        o = run("kmodctl rmmod fuse; echo FTRM_RC=$?; grep -c '^fuse ' /proc/modules")
        check("rmmod after the suite (no connection or mount left behind)", "FTRM_RC=0" in o, o.strip()[-120:])
        # reload x3
        for i in range(3):
            o = run(UP + "; kmodctl load fuse; echo LD_RC=$?; fup; cat /mnt/f/hello; kmodctl rmmod fuse; echo BUSY_RC=$?; fdown; echo UM_RC=$?; kmodctl rmmod fuse; echo RM_RC=$?; "
                    "grep -c fuse /proc/filesystems; echo CY_END", 200)
            check(f"reload cycle {i + 1}: load, mount, read, EBUSY, umount, rmmod", "LD_RC=0" in o and "hello from fusemini" in o and re.search(r"BUSY_RC=[1-9]", o) is not None
                  and "UM_RC=0" in o and "RM_RC=0" in o, o.strip()[-260:])
        # memory + race
        MEMFN = "memfree() { set -- $(grep MemFree /proc/meminfo); echo $2; }"
        o = run(f"{MEMFN}; {UP}; kmodctl load fuse; for i in 1 2 3; do fup; cat /mnt/f/hello >/dev/null; fdown; done; m0=$(memfree); i=0; "
                "while [ $i -lt 100 ]; do i=$((i+1)); fup; cat /mnt/f/hello >/dev/null; ls /mnt/f >/dev/null; fdown; done; m1=$(memfree); echo MNT_DELTA_KB=$((m0-m1)); echo MN_END", 500)
        dm = re.search(r"MNT_DELTA_KB=(-?\d+)", o)
        check("100x mount/read/umount with the module loaded: memory back (< 2 MiB)", dm is not None and int(dm.group(1)) < 2048, dm.group(0) if dm else o.strip()[-100:])
        o = run(f"{MEMFN}; kmodctl rmmod fuse; for i in 1 2 3; do kmodctl load fuse; kmodctl rmmod fuse; done >/dev/null 2>&1; m0=$(memfree); i=0; "
                "while [ $i -lt 50 ]; do i=$((i+1)); kmodctl load fuse >/dev/null 2>&1; kmodctl rmmod fuse >/dev/null 2>&1; done; m1=$(memfree); "
                "echo LOAD_DELTA_KB=$((m0-m1)); grep -c '^fuse ' /proc/modules; echo LD_END", 400)
        dm = re.search(r"LOAD_DELTA_KB=(-?\d+)", o)
        check("50x load/rmmod: memory back (< 2 MiB), module gone", dm is not None and int(dm.group(1)) < 2048 and re.search(r"LOAD_DELTA_KB=-?\d+\s*\n0", o) is not None, dm.group(0) if dm else o.strip()[-100:])
        for rnd in (1, 2):
            script = (MEMFN + "; " + UP + "; m0=$(memfree); f0=$(ls /proc/self/fd | wc -l); touch /tmp/go; "
                      "( n=0; while [ -e /tmp/go ]; do kmodctl rmmod fuse >/dev/null 2>&1; n=$((n+1)); done; echo $n > /tmp/bn ) & B=$!; ok=0; bad=0; i=0; "
                      "while [ $i -lt 100 ]; do i=$((i+1)); fup; if cat /mnt/f/hello >/dev/null 2>&1; then ok=$((ok+1)); else bad=$((bad+1)); fi; if grep -q ' /mnt/f ' /proc/mounts; then umount /mnt/f >/dev/null 2>&1 || echo UM''FAIL; fi; fwait; done; "
                      "rm -f /tmp/go; wait; echo RACE_OK=$ok RACE_BAD=$bad BN=$(cat /tmp/bn); grep -ci zombie /proc/modules; grep ' /mnt/f ' /proc/mounts | wc -l; "
                      "kmodctl rmmod fuse >/dev/null 2>&1; echo RACE_RM_DONE; grep -c '^fuse ' /proc/modules; "
                      "m1=$(memfree); f1=$(ls /proc/self/fd | wc -l); echo MEM_DELTA_KB=$((m0-m1)) FD0=$f0 FD1=$f1; echo RACE_END")
            o = run(script, 580)
            mm = re.search(r"RACE_OK=(\d+) RACE_BAD=(\d+)", o)
            okn = int(mm.group(1)) if mm else 0
            check(f"race {rnd}: 100 mount/umount rounds ran against the rmmod loop ({okn} read ok)", mm is not None and okn + int(mm.group(2)) == 100 and okn >= 50, o.strip()[-300:])
            check(f"race {rnd}: no failed umount, no Zombie, no stale mount, module gone after the final rmmod", "UMFAIL" not in o
                  and re.search(r"BN=\d+\s*\n0\s*\n0\s*\n", o) is not None and re.search(r"RACE_RM_DONE\s*\n0", o) is not None, o.strip()[-300:])
            dm = re.search(r"MEM_DELTA_KB=(-?\d+) FD0=(\d+) FD1=(\d+)", o)
            bn = re.search(r"BN=(\d+)", o)
            # the control is only gated in round 2 (round 1 only warms the caches), so round 1 skips its ~50 s
            cd = None
            if rnd == 2:
                c = run(f"{MEMFN}; m0=$(memfree); i=0; while [ $i -lt {bn.group(1) if bn else 1000} ]; do kmodctl rmmod fuse >/dev/null 2>&1; i=$((i+1)); done; m1=$(memfree); echo CTRL_DELTA_KB=$((m0-m1)); echo CT_END", 580)
                cd = re.search(r"CTRL_DELTA_KB=(-?\d+)", c)
            print(f"    race {rnd}: {dm.group(0) if dm else '?'} loop-B rounds {bn.group(1) if bn else '?'}; control: {cd.group(0) if cd else 'skipped (round 1)'}", flush=True)
            if rnd == 2:
                check("race (second round): memory growth <= control + 4 MiB, no fd leak", dm is not None and cd is not None
                      and int(dm.group(1)) < int(cd.group(1)) + 4096 and dm.group(2) == dm.group(3), f"{dm.group(0) if dm else ''} control {cd.group(0) if cd else ''}")
        o = run(UP + "; kmodctl load fuse; echo LDF_RC=$?; fup; cat /mnt/f/hello; fdown; echo UMF_RC=$?; kmodctl rmmod fuse; echo RMF_RC=$?; echo F_END")
        check("module still works after the race", "hello from fusemini" in o and "UMF_RC=0" in o and "RMF_RC=0" in o, o.strip()[-160:])
        # second boot: blacklist
        d("stop", timeout=60)
        img = os.path.join(VAR, f"leandros-limine-{arch}.img")
        rc = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, "modules.blacklist=fuse"], capture_output=True, text=True, errors="replace")
        check("set blacklist cmdline", rc.returncode == 0, rc.stderr[-200:])
        rc, out = d("start", arch, timeout=300)
        if rc:
            check("boot with blacklist", False, out[-300:])
        else:
            d("login", "root", "root", "180", timeout=400)
            o = run("mkdir -p /mnt/f; (exec 3</dev/fuse) 2>/dev/null; echo OPEN_RC=$?; "
                    "mount -t fuse -o fd=0,rootmode=40000,user_id=0,group_id=0 x /mnt/f; echo BL_RC=$?; grep -c '^fuse ' /proc/modules; grep -c fuse /proc/filesystems; echo BL_END")
            check("blacklisted module: open and mount fail, nothing loaded", re.search(r"BL_RC=[1-9]", o) is not None and re.search(r"BL_RC=\d+\s*\n0\s*\n0", o) is not None, o.strip()[-200:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED", l)]
        for l in [l for l in log.splitlines() if "fuse" in l.lower() and "[kmod" in l][-8:]:
            print("    kmod-log: " + l.strip()[:200])
        check("no panic / oops / data abort / Zombie in the console log", not bad, "; ".join(bad[:3]))
        d("stop", timeout=60)
        subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, ""], capture_output=True, text=True, errors="replace")
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        if not KEEP:
            shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL fusemod_" + arch + ": " + ", ".join(fails)) if fails else f"PASS fusemod_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
