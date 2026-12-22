#!/usr/bin/env python3
"""nvmodtest - NVIDIA (OpenRM) as a loadable module in QEMU x86_64 (lane nvkmod, design nvmod-design.md lane 6).

Needs a tree built with CONFIG_NVIDIA=m (nvidia.kmod staged; needs NVIDIA's libnvrm.a from ports/openrm).
By default a private variant of the tree is built (reflink copy, like kmodsuitetest.py); NVMOD_TREE=<dir> boots an
already built =m tree instead (its images are copied, never modified). Without libnvrm.a or on aarch64 the test
prints "skipped" and exits 0 (not a failure).

  (a) no GPU, no testdev: `kmodctl load nvidia` fails with ENODEV (No such device) 3x; nothing is listed in
      /proc/modules, no Zombie; the module can be tried again.
  (b) `-device edu` + `nvrm.testdev=1234:11e8` (the stand-in PCI function): load -> Live, the RM callback
      self-test prints `testdev: N pass, 0 fail` (the two firmware checks may fail where the GSP image is not staged), rmmod works; unload + reload 3 times: every cycle has the same N,
      registrations (/proc/modules column 3) are 0 again after each rmmod and the module is gone from the list, MemFree
      returns to its first-cycle level (no leak beyond a small tolerance), no "exit left N DMA pages owned", no Zombie.
  (c) `nvrm.hold_ms=25000`: rmmod while the bring-up thread runs is refused (rc != 0, still Live, kernel says
      "gpu bring-up in progress"); after `bring-up finished` rmmod works.
  whole run: no panic / oops / data abort in the console log.
Usage: nvmodtest.py [arch]   (default x86_64)
"""
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
rid = os.environ.get("LEANDROS_RUN_ID", "nvmod").replace("/", "_")
TREE_ENV = os.environ.get("NVMOD_TREE")
VAR = TREE_ENV or f"{REPO}-nvmodvar-{arch}-{os.getpid()}"
fails = []
MEM_TOL_KB = int(os.environ.get("NVMOD_MEM_TOL_KB", "96"))  # per cycle: the shell/console noise of the test itself is ~50 kB; the old kva page-table leak was ~170 kB


def check(name, ok, detail=""):
    print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
    if not ok:
        fails.append(name)


def openrm_lib():
    for dd in (os.environ.get("NVRM_LIB_DIR", ""),
               os.path.join(os.environ.get("OPENRM_CACHE") or os.path.expanduser("~/.cache/leandros/openrm"), "build-x86_64")):
        if dd and os.path.isfile(os.path.join(dd, "libnvrm.a")):
            return os.path.join(dd, "libnvrm.a")
    return None


def build():
    src = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))
    os.makedirs(VAR, exist_ok=True)
    ents = [os.path.join(src, n) for n in sorted(os.listdir(src)) if n != "logs" and not n.startswith(".busy")]
    r = subprocess.run(["cp", "-a", "--reflink=auto", *ents, VAR + "/"], capture_output=True, text=True, errors="replace")
    if r.returncode:
        print("FAIL: cp of tree: " + r.stderr[-300:])
        return False
    if os.path.realpath(os.path.join(VAR, "target")) != os.path.join(VAR, "target"):
        print("FAIL: variant tree shares its target dir with another tree")
        return False
    import glob
    for stale in glob.glob(os.path.join(VAR, "target", f"final-{arch}", "kernel*")):
        os.unlink(stale)
    with open(os.path.join(VAR, ".config"), "w") as f:
        f.write("CONFIG_MODULES=y\nCONFIG_NVIDIA=m\n")
    env = dict(os.environ, KMOD_ONLY="1", LEANDROS_RUN_ID=f"{rid}-var")
    env.pop("KMOD_TEST", None)
    with open(os.path.join(VAR, "nvmod-build.log"), "w") as lg:
        r = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=VAR, env=env, stdout=lg, stderr=subprocess.STDOUT)
    if r.returncode:
        print(f"FAIL: variant build rc={r.returncode}")
        print(subprocess.run(["tail", "-n", "25", os.path.join(VAR, "nvmod-build.log")], capture_output=True, text=True, errors="replace").stdout)
        return False
    return True


def clone_img(tag, cmdline):
    """A private copy of the boot image with `cmdline` appended (the originals stay untouched)."""
    srcimg = os.path.join(VAR, f"leandros-limine-{arch}.img")
    dst = os.path.join(VAR, f"nvmod-{tag}.img")
    if subprocess.run(["cp", "--reflink=auto", srcimg, dst]).returncode:
        shutil.copyfile(srcimg, dst)
    subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), dst, cmdline], check=True, stdout=subprocess.DEVNULL)
    return dst


class Guest:
    def __init__(self, tag, cmdline, qemu_extra, runid):
        self.env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-{runid}",
                        LEANDROS_DISK_IMAGE=clone_img(tag, cmdline),
                        LEANDROS_ROOT_IMAGE=os.path.join(VAR, f"f2fs-data0-{arch}.img"),
                        LEANDROS_VARS_FD=os.path.join(VAR, f"{arch}_vars.fd"))
        if qemu_extra:
            self.env["LEANDROS_QEMU_EXTRA"] = qemu_extra
        self.drv = [sys.executable, os.path.join(VAR, ".claude/skills/run-leandros/driver.py")]

    def d(self, *a, timeout=300):
        p = subprocess.run(self.drv + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=self.env, cwd=VAR)
        return p.returncode, p.stdout + p.stderr

    def run(self, cmd, to=120):
        o = self.d("run", cmd, str(to), timeout=to + 60)[1]
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        o = re.sub(r"(?<=\d)(?=(RM_RC|LD_RC|MemFree|REGS)[=:])", "\n", o)
        print("    | " + o.strip().replace("\n", " / ")[-300:], flush=True)
        return o

    def boot(self):
        rc, out = self.d("start", arch, timeout=300)
        if rc:
            print("FAIL: boot\n" + out[-600:])
            return False
        rc, out = self.d("login", "root", "root", "180", timeout=400)
        if rc:
            print("FAIL: login\n" + out[-600:])
            return False
        return True

    def log(self):
        return self.d("log", timeout=60)[1]

    def stop(self):
        try:
            self.d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass


STAT = "grep '^MemFree' /proc/meminfo; echo REGS=$(grep -c '^nvidia ' /proc/modules); grep '^nvidia ' /proc/modules; echo STAT_END"


def mf(o):
    m = re.search(r"MemFree:\s+(\d+)", o)
    return int(m.group(1)) if m else None


def phase_a():
    print("== (a) no GPU: ENODEV", flush=True)
    g = Guest("a", "", None, "a")
    try:
        if not g.boot():
            fails.append("boot (a)")
            return
        g.run("grep -q ' nvidia$' /proc/modules; echo; ls /lib/modules/*/nvidia.kmod; echo LS_END")
        for i in (1, 2, 3):
            o = g.run("kmodctl load nvidia; echo LD_RC=$?; echo LISTED=$(grep -c '^nvidia ' /proc/modules); cat /proc/nvrm_state 2>&1 | head -n 1; echo A_END", 150)
            check(f"(a) load #{i}: ENODEV, not loaded", re.search(r"LD_RC=[1-9]", o) is not None and "No such device" in o, o.strip()[-200:])
            check(f"(a) load #{i}: nothing listed (no Zombie, no half-registered module)", "LISTED=0" in o)
        log = g.log()
        check("(a) the init said why (no NVIDIA display controller)", "no NVIDIA display controller" in log)
        check("(a) no Zombie / panic in the console log",
              not [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE", l)])
    finally:
        g.stop()


def phase_b():
    print("== (b) edu + nvrm.testdev: Live, unload, reload x3", flush=True)
    g = Guest("b", "nvrm.testdev=1234:11e8", "-device edu", "b")
    try:
        if not g.boot():
            fails.append("boot (b)")
            return
        base = g.run(STAT)
        passes = []
        mems = []
        for i in (1, 2, 3, 4):
            o = g.run("kmodctl load nvidia; echo LD_RC=$?; grep '^nvidia ' /proc/modules; echo LD_END", 150)
            check(f"(b) load #{i}", "LD_RC=0" in o and re.search(r"^nvidia .*Live", o, re.M) is not None, o.strip()[-200:])
            o2 = ""
            for _ in range(60):   # the RM self-test runs in the [nvrm] thread (~2 s)
                o2 = g.run("echo FIN=$(grep -ac 'testdev: [0-9]* pass' /proc/klog); grep -ao 'testdev: [0-9]* pass, [0-9]* fail' /proc/klog; echo POLL_END", 30)
                m = re.search(r"FIN=(\d+)", o2)
                if m and int(m.group(1)) >= i:
                    break
            o += o2
            tds = re.findall(r"testdev: (\d+) pass, (\d+) fail", o)
            td = re.match(r"(\d+)\D+(\d+)", "%s %s" % tds[-1]) if tds else None
            # The two firmware checks need the GSP image in the rootfs (absent in the test farm's chroot): they may fail
            # there, nothing else may (checked on the whole log below).
            check(f"(b) load #{i}: testdev ran (<= 2 firmware-only fails)", td is not None and int(td.group(2)) <= 2, o.strip()[-160:])
            if td:
                passes.append(int(td.group(1)))
            o = g.run("kmodctl rmmod nvidia; echo RM_RC=$?; sleep 1; " + STAT, 120)
            check(f"(b) rmmod #{i}", "RM_RC=0" in o and "REGS=0" in o and not re.search(r"^nvidia ", o, re.M), o.strip()[-200:])
            if mf(o) is not None:
                mems.append(mf(o))
        check("(b) testdev pass count stable across reloads", len(passes) == 4 and len(set(passes)) == 1, str(passes))
        if len(mems) == 4:
            drift = mems[0] - mems[-1]
            check(f"(b) MemFree drift over 3 reload cycles within {MEM_TOL_KB} kB per cycle (no DMA/page leak)", drift <= 3 * MEM_TOL_KB,
                  f"MemFree kB: {mems} (base {mf(base)})")
        else:
            check("(b) memory samples", False, str(mems))
        log = g.log()
        bad_td = [l.strip() for l in log.splitlines() if re.search(r"testdev: FAIL", l) and not re.search(r"firmware|nv_get_firmware", l)]
        check("(b) every non-firmware testdev check passed", not bad_td, "; ".join(bad_td[:3]))
        leaks = [l for l in log.splitlines() if re.search(r"nvidia exit left [0-9]+ DMA pages", l)]
        check("(b) exit leaves no DMA pages owned", not leaks, "; ".join(leaks[:2]))
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|TLB shootdown unacked", l)]
        check("(b) no Zombie / panic / unacked shootdown in the console log", not bad, "; ".join(bad[:3]))
    finally:
        g.stop()


def phase_c():
    print("== (c) rmmod mid bring-up is refused with EBUSY, then works once the bring-up finished", flush=True)
    g = Guest("c", "nvrm.testdev=1234:11e8 nvrm.hold_ms=25000", "-device edu", "c")
    try:
        if not g.boot():
            fails.append("boot (c)")
            return
        o = g.run("kmodctl load nvidia; echo LD_RC=$?; grep -c ' nvidia$' /proc/modules; echo LD_END", 150)
        check("(c) load", "LD_RC=0" in o, o.strip()[-160:])
        o = g.run("kmodctl rmmod nvidia; echo RM_RC=$?; echo LISTED=$(grep -c '^nvidia ' /proc/modules); grep '^nvidia ' /proc/modules; echo RM_END", 60)
        check("(c) rmmod mid bring-up refused (rc != 0, module still Live)",
              re.search(r"RM_RC=[1-9]", o) is not None and "LISTED=1" in o and re.search(r"^nvidia .*Live", o, re.M) is not None, o.strip()[-200:])
        for _ in range(40):
            o = g.run("echo FIN=$(grep -ac 'testdev: [0-9]* pass' /proc/klog); echo POLL_END", 30)
            if re.search(r"FIN=[1-9]", o):
                break
        o = g.run("sleep 2; kmodctl rmmod nvidia; echo RM_RC=$?; sleep 1; " + STAT, 120)
        check("(c) rmmod after the bring-up finished works", "RM_RC=0" in o and "REGS=0" in o and not re.search(r"^nvidia ", o, re.M), o.strip()[-200:])
        log = g.log()
        check("(c) the refusal was the kernel's busy answer (gpu bring-up in progress)", "gpu bring-up in progress" in log)
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|TLB shootdown unacked", l)]
        check("(c) no Zombie / panic in the console log", not bad, "; ".join(bad[:3]))
    finally:
        g.stop()


def main():
    if arch != "x86_64":
        print("skipped nvmodtest: x86_64 only (NVIDIA depends on ARCH_X86_64)")
        return 0
    if not TREE_ENV and openrm_lib() is None:
        print("skipped nvmodtest: libnvrm.a not found (build ports/openrm or set NVRM_LIB_DIR); not a failure")
        return 0
    try:
        if not TREE_ENV and not build():
            return 1
        if not os.path.exists(os.path.join(VAR, f"leandros-limine-{arch}.img")):
            print("FAIL: no image in " + VAR)
            return 1
        phase_a()
        phase_b()
        phase_c()
    finally:
        if not TREE_ENV:
            shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL nvmod_" + arch + ": " + ", ".join(fails)) if fails else f"PASS nvmod_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
