#!/usr/bin/env python3
"""
Private CONFIG_MODULES=y CONFIG_OVERLAY_FS=m variant of the tree. In the guest:
  no overlay     at boot: no overlay in /proc/modules or /proc/filesystems
  autoload       mount -t overlay loads overlay.ko (alias `fs overlay`); the mount merges lower + upper, copy-up and whiteout work
  EBUSY          rmmod while an overlay is mounted (module Live); works after umount
  ovltest        the whole overlay suite (/bin/ovltest) passes under =m
  reload x3      load / mount / read / EBUSY / umount / rmmod, three times
  race           100x mount/read/umount against a background rmmod loop: no hang, no Zombie, memory <= control + 4 MiB, no fd leak
  blacklist      second boot with modules.blacklist=overlay: mount -t overlay fails, nothing loaded
  whole run      no panic / oops / data abort / Zombie in the console log
Usage: ovlmodtest.py [arch]   (default $LEANDROS_TEST_ARCH)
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
VAR = os.environ.get("OVLMOD_VAR") or f"{REPO}-ovlmodvar-{arch}-{os.getpid()}"
KEEP = bool(os.environ.get("OVLMOD_KEEP"))  # debugging: keep the variant tree; OVLMOD_VAR=<dir> reuses a kept one
import driver  # noqa: E402
import modrace  # noqa: E402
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
    if os.environ.get("OVLMOD_VAR") and os.path.exists(os.path.join(VAR, "target", f"final-{arch}", "kernel")):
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
        f.write("CONFIG_MODULES=y\nCONFIG_OVERLAY_FS=m\n")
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
    if not build():
        return 1
    env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-var",
               LEANDROS_DISK_IMAGE=os.path.join(VAR, f"leandros-limine-{arch}.img"),
               LEANDROS_ROOT_IMAGE=os.path.join(VAR, f"f2fs-data0-{arch}.img"),
               LEANDROS_VARS_FD=os.path.join(VAR, f"{arch}_vars.fd"))
    drv = [sys.executable, os.path.join(VAR, ".claude/skills/run-leandros/driver.py")]

    def d(*a, timeout=300):
        p = subprocess.run(drv + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=VAR)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to=120):
        o = modrace.run(d, cmd, to)
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        print("    | " + o.strip().replace("\n", " / ")[-500:], flush=True)
        return o.replace("\r", "")

    SETUP = ("ovsetup() { rm -rf /tmp/o; mkdir -p /tmp/o/l /tmp/o/u /tmp/o/w /mnt/ovm; echo lowerdata > /tmp/o/l/f; }; "
             "ovmount() { mount -t overlay overlay -o lowerdir=/tmp/o/l,upperdir=/tmp/o/u,workdir=/tmp/o/w /mnt/ovm; }; ovsetup")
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
        o = run("grep -c overlay /proc/modules; grep -c overlay /proc/filesystems; echo PRE_END")
        check("no overlay in /proc/modules or /proc/filesystems at boot", re.search(r"(?:^|\n)0\s*\n0\s*\nPRE_END", o) is not None, o.strip()[-80:])
        o = run(SETUP + "; ovmount; echo MNT_RC=$?; grep '^overlay ' /proc/modules | cut -d' ' -f1,5; grep -c overlay /proc/filesystems; cat /mnt/ovm/f; "
                "echo up > /mnt/ovm/f; echo newfile > /mnt/ovm/n; cat /mnt/ovm/f /mnt/ovm/n; cat /tmp/o/l/f; rm /mnt/ovm/f; ls /mnt/ovm; ls /tmp/o/u; "
                "kmodctl rmmod overlay; echo EB_RC=$?; grep '^overlay ' /proc/modules | cut -d' ' -f1,5; umount /mnt/ovm; echo UM_RC=$?; kmodctl rmmod overlay; echo RM_RC=$?; grep -c '^overlay ' /proc/modules; echo A_END", 120)
        check("mount -t overlay autoloads overlay.ko; /proc/filesystems lists overlay", "MNT_RC=0" in o and re.search(r"^overlay Live", o, re.M) is not None and "lowerdata" in o, o.strip()[-300:])
        check("copy-up, create and whiteout work through the module", re.search(r"^up\s*\nnewfile\s*\nlowerdata", o, re.M) is not None and re.search(r"^n\s*$", o, re.M) is not None, o.strip()[-300:])
        check("rmmod is EBUSY while mounted; after umount rmmod works, module gone", re.search(r"EB_RC=[1-9]", o) is not None and "UM_RC=0" in o and re.search(r"RM_RC=0\s*\n0", o) is not None, o.strip()[-260:])
        o = run(SETUP + "; /bin/fsmodhold fsopt overlay /mnt/ovm lowerdir=/tmp/o/l upperdir=/tmp/o/u workdir=/tmp/o/w; cat /mnt/ovm/f; umount /mnt/ovm; echo UM_RC=$?; "
                "/bin/fsmodhold fsopt overlay /mnt/ovm nosuchoption=1; kmodctl rmmod overlay; echo RM_RC=$?; echo OPT_END")
        check("the mount API takes the module's options and refuses an unknown one", re.search(r"^FSOPT ok\s*\nlowerdata", o, re.M) is not None and "UM_RC=0" in o
              and "FSOPT nosuchoption: Invalid argument" in o and "RM_RC=0" in o, o.strip()[-300:])
        o = run("kmodctl load overlay; echo PCR0=$(grep -ao 'ovl_map_redirect [0-9]*' /proc/pcache | cut -d' ' -f2) PCF0=$(grep -ao 'ovl_map_fallback [0-9]*' /proc/pcache | cut -d' ' -f2); "
                "/bin/ovltest > /tmp/ot.out 2>&1; echo OT_RC=$?; echo PCR1=$(grep -ao 'ovl_map_redirect [0-9]*' /proc/pcache | cut -d' ' -f2) PCF1=$(grep -ao 'ovl_map_fallback [0-9]*' /proc/pcache | cut -d' ' -f2); echo PASSES=$(grep -c '^PASS' /tmp/ot.out); grep '^FAIL' /tmp/ot.out; tail -n 3 /tmp/ot.out; echo OT_END", 580)
        mp = re.search(r"PASSES=(\d+)", o)
        check("ovltest: every check passes with OVERLAY_FS=m", "OT_RC=0" in o and mp is not None and int(mp.group(1)) >= 20 and "FAIL " not in o.split("PASSES=", 1)[-1], o.strip()[-300:])
        pc = re.search(r"PCR0=(\d+) PCF0=(\d+)", o); pd = re.search(r"PCR1=(\d+) PCF1=(\d+)", o)
        check("overlay=m: mappings were redirected to the real layer (ovl_map_redirect grew)", pc is not None and pd is not None and int(pd.group(1)) > int(pc.group(1)), o.strip()[-300:])
        check("overlay=m: ovl_map_fallback grew only for the tmproot layers (bounded)", pc is not None and pd is not None and 0 < int(pd.group(2)) - int(pc.group(2)) < int(pd.group(1)) - int(pc.group(1)), o.strip()[-300:])
        o = run("kmodctl rmmod overlay; echo OTRM_RC=$?; grep -c '^overlay ' /proc/modules")
        check("rmmod after the suite (no overlay left mounted)", "OTRM_RC=0" in o, o.strip()[-120:])
        # Layers on a tmpfs INSTANCE (fscore inodes): the legacy /tmp root has no redirect target.
        o = run("mkdir -p /mnt/mhb /mnt/ovm; mount -t tmpfs tmpfs /mnt/mhb; mkdir /mnt/mhb/l /mnt/mhb/u /mnt/mhb/w; echo lowerdata > /mnt/mhb/l/f; kmodctl load overlay; "
                "mount -t overlay overlay -o lowerdir=/mnt/mhb/l,upperdir=/mnt/mhb/u,workdir=/mnt/mhb/w /mnt/ovm; echo MNT=$?; rm -f /tmp/mh.go; "
                "/bin/ovltest maphold /mnt/ovm/f > /tmp/mh.out 2>&1 & sleep 2; cat /tmp/mh.out; umount /mnt/ovm; echo UM=$?; umount -l /mnt/ovm; echo UML=$?; kmodctl rmmod overlay; "
                "touch /tmp/mh.go; wait; echo W=$?; dd if=/mnt/mhb/u/f bs=1 count=6 2>/dev/null; echo; dd if=/mnt/mhb/u/f bs=1 skip=4096 count=5 2>/dev/null; echo; umount /mnt/mhb; "
                "i=0; while grep -q '^overlay ' /proc/modules && [ $i -lt 10 ]; do kmodctl rmmod overlay; i=$((i+1)); sleep 1; done; echo LEFT=$(grep -c '^overlay ' /proc/modules); echo MH_END", 200)
        check("overlay=m: a redirected mapping keeps the mount busy and outlives umount -l; the module can go afterwards", "READY" in o and re.search(r"UM=[1-9]", o) is not None
              and "UML=0" in o and "LEFT=0" in o and "W=0" in o and re.search(r"^BEFORE\s*$", o, re.M) is not None and re.search(r"^AFTER\s*$", o, re.M) is not None, o.strip()[-300:])
        for i in range(3):
            o = run(SETUP + "; kmodctl load overlay; echo LD_RC=$?; ovmount; cat /mnt/ovm/f; kmodctl rmmod overlay; echo BUSY_RC=$?; umount /mnt/ovm; echo UM_RC=$?; kmodctl rmmod overlay; echo RM_RC=$?; "
                    "grep -c overlay /proc/filesystems; echo CY_END", 200)
            check(f"reload cycle {i + 1}: load, mount, read, EBUSY, umount, rmmod", "LD_RC=0" in o and "lowerdata" in o and re.search(r"BUSY_RC=[1-9]", o) is not None
                  and "UM_RC=0" in o and "RM_RC=0" in o, o.strip()[-260:])
        MEMFN = "memfree() { set -- $(grep MemFree /proc/meminfo); echo $2; }"
        o = run(f"{MEMFN}; {SETUP}; kmodctl load overlay; for i in 1 2 3; do ovmount; cat /mnt/ovm/f >/dev/null; umount /mnt/ovm; done; m0=$(memfree); i=0; "
                "while [ $i -lt 100 ]; do i=$((i+1)); ovmount; cat /mnt/ovm/f >/dev/null; ls /mnt/ovm >/dev/null; umount /mnt/ovm; done; m1=$(memfree); echo MNT_DELTA_KB=$((m0-m1)); echo MN_END", 500)
        dm = re.search(r"MNT_DELTA_KB=(-?\d+)", o)
        check("100x mount/read/umount with the module loaded: memory back (< 2 MiB)", dm is not None and int(dm.group(1)) < 2048, dm.group(0) if dm else o.strip()[-100:])
        for rnd in (1, 2):
            script = (MEMFN + "; " + SETUP + "; m0=$(memfree); f0=$(ls /proc/self/fd | wc -l); touch /tmp/go; "
                      "( n=0; while [ -e /tmp/go ]; do kmodctl rmmod overlay >/dev/null 2>&1; n=$((n+1)); done; echo $n > /tmp/bn ) & B=$!; ok=0; bad=0; i=0; "
                      "while [ $i -lt 100 ] || { [ $ok -lt 10 ] && [ $i -lt 3000 ]; }; do i=$((i+1)); if ovmount >/dev/null 2>&1; then if cat /mnt/ovm/f >/dev/null 2>&1; then ok=$((ok+1)); else bad=$((bad+1)); fi; umount /mnt/ovm >/dev/null 2>&1 || echo UM''FAIL; else bad=$((bad+1)); fi; done; "
                      "rm -f /tmp/go; wait; echo RACE_OK=$ok RACE_BAD=$bad BN=$(cat /tmp/bn); grep -ci zombie /proc/modules; grep ' /mnt/ovm ' /proc/mounts | wc -l; "
                      "kmodctl rmmod overlay >/dev/null 2>&1; echo RACE_RM_DONE; grep -c '^overlay ' /proc/modules; "
                      "m1=$(memfree); f1=$(ls /proc/self/fd | wc -l); echo MEM_DELTA_KB=$((m0-m1)) FD0=$f0 FD1=$f1; echo RACE_END")
            o = re.sub(r"\[\s*\d+\.\d+\][^\n]*", "", run(script, 580 * driver.wait_scale(arch)))  # kernel log lines land mid-line on a busy console
            mm = re.search(r"RACE_OK=(\d+) RACE_BAD=(\d+)", o)
            okn = int(mm.group(1)) if mm else 0
            check(f"race {rnd}: 100 mount/umount rounds ran against the rmmod loop ({okn} read ok)", mm is not None and okn + int(mm.group(2)) >= 100 and okn >= 10, o.strip()[-300:])
            check(f"race {rnd}: no failed umount, no Zombie, no stale mount, module gone after the final rmmod", "UMFAIL" not in o
                  and re.search(r"BN=\d+\s*\n0\s*\n0\s*\n", o) is not None and re.search(r"RACE_RM_DONE\s*\n0", o) is not None, o.strip()[-300:])
            # Round 1 only warms the caches.
            if rnd == 2:
                bn = re.search(r"\bBN=(\d+)", o)
                good, why = modrace.judge(o, run(modrace.control("overlay", bn.group(1)), 300) if bn else "")
                check("race (second round): memory growth <= control + 4 MiB, no fd leak" + (": not measured" if "not measured" in why else ""), good, why)
        o = run(SETUP + "; kmodctl load overlay; echo LDF_RC=$?; ovmount; cat /mnt/ovm/f; umount /mnt/ovm; echo UMF_RC=$?; kmodctl rmmod overlay; echo RMF_RC=$?; echo F_END")
        check("module still works after the race", "lowerdata" in o and "UMF_RC=0" in o and "RMF_RC=0" in o, o.strip()[-160:])
        # The console log of this boot: the next start begins a new one.
        log1 = d("log", timeout=60)[1]
        # second boot: blacklist
        d("stop", timeout=60)
        img = os.path.join(VAR, f"leandros-limine-{arch}.img")
        rc = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, "modules.blacklist=overlay"], capture_output=True, text=True, errors="replace")
        check("set blacklist cmdline", rc.returncode == 0, rc.stderr[-200:])
        rc, out = d("start", arch, timeout=300)
        if rc:
            check("boot with blacklist", False, out[-300:])
        else:
            d("login", "root", "root", "180", timeout=400)
            o = run(SETUP + "; ovmount; echo BL_RC=$?; grep -c '^overlay ' /proc/modules; grep -c overlay /proc/filesystems; echo BL_END")
            check("blacklisted module: mount -t overlay fails, nothing loaded", re.search(r"BL_RC=[1-9]", o) is not None and re.search(r"BL_RC=\d+\s*\n0\s*\n0", o) is not None, o.strip()[-200:])
        log = log1 + "\n" + d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED", l)]
        for l in [l for l in log.splitlines() if "overlay" in l.lower() and "[kmod" in l][-8:]:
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
    print(("FAIL ovlmod_" + arch + ": " + ", ".join(fails)) if fails else f"PASS ovlmod_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
