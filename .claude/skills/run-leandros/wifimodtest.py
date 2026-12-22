#!/usr/bin/env python3
"""wifimodtest - CONFIG_WIFI_STACK=m: the shared Wi-Fi stack as a loadable module (modsplit W2).

Builds a private variant of the tree (reflink copy) from configs/wifimod.config (MODULES=y, WIFI_STACK=m,
IWLWIFI/BRCMF/MT7921=m, WIFI_SIM off), kernel command line `wifi_stack.selftest=1 modules.load=iwlwifi`, and boots it. Then:
  softdep   `modules.load=iwlwifi` (no hardware: ENODEV) first loads wifi_stack through modules.softdep
  stack     wifi_stack is Live; its self-test registered a mock radio through kapi_wifi_register -> kernel class slot ->
            module manager thread, attached the netctl side (backend table -> kernel registry), and the manager scanned
  permanent `kmodctl rmmod wifi_stack` is refused and the module stays listed
  whole run no panic / oops / data abort / Zombie in the console log
Usage: wifimodtest.py [arch]   (default $LEANDROS_TEST_ARCH)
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
VAR = f"{REPO}-wfvar-{arch}-{os.getpid()}"
fails = []


def check(name, ok, detail=""):
    print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
    if not ok:
        fails.append(name)


def build():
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
        f.write(open(os.path.join(VAR, "configs", "wifimod.config")).read())
    env = dict(os.environ, KMOD_ONLY="1", LEANDROS_RUN_ID=f"{rid}-var")
    env.pop("KMOD_TEST", None)
    with open(os.path.join(VAR, "wifimod-build.log"), "w") as lg:
        r = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=VAR, env=env, stdout=lg,
                           stderr=subprocess.STDOUT)
    if r.returncode:
        print(f"FAIL: variant build rc={r.returncode}")
        print(subprocess.run(["tail", "-n", "25", os.path.join(VAR, "wifimod-build.log")],
                             capture_output=True, text=True, errors="replace").stdout)
        return False
    return True


def main():
    if not build():
        return 1
    img = os.path.join(VAR, f"leandros-limine-{arch}.img")
    r = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, "wifi_stack.selftest=1 modules.load=iwlwifi"], capture_output=True, text=True, errors="replace")
    if r.returncode:
        print("FAIL: set-image-cmdline: " + r.stderr[-300:])
        return 1
    env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-var", LEANDROS_DISK_IMAGE=img,
               LEANDROS_ROOT_IMAGE=os.path.join(VAR, f"f2fs-data0-{arch}.img"),
               LEANDROS_VARS_FD=os.path.join(VAR, f"{arch}_vars.fd"))
    drv = [sys.executable, os.path.join(VAR, ".claude/skills/run-leandros/driver.py")]

    def d(*a, timeout=300):
        p = subprocess.run(drv + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=VAR)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to=120):
        o = d("run", cmd, str(to), timeout=to + 60)[1]
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        o = re.sub(r"(?<=\d)(?=(RM_RC|LD_RC)=)", "\n", o)
        print("    | " + o.strip().replace("\n", " / ")[-500:], flush=True)
        return o

    try:
        rc, out = d("start", arch, timeout=300)
        if rc:
            print("FAIL: boot\n" + out[-600:])
            return 1
        rc, out = d("login", "root", "root", "180", timeout=400)
        if rc:
            print("FAIL: login\n" + out[-600:])
            return 1
        o = run("grep -c 'wifi_stack.selftest=1' /proc/cmdline; grep -c '^wifi_stack ' /proc/modules; grep -c '^iwlwifi ' /proc/modules; echo PRE_END")
        check("kernel command line carries wifi_stack.selftest=1", re.search(r"^1\s*$", o, re.M) is not None, o.strip()[-200:])
        nums = re.findall(r"^(\d+)\s*$", o.replace("\r", ""), re.M)
        # modules.load=iwlwifi: autoload loads the softdep wifi_stack first; iwlwifi itself refuses (no hardware)
        check("softdep: modules.load=iwlwifi loaded wifi_stack first", nums[:3] == ["1", "1", "0"], str(nums))
        o = run("kmodctl load iwlwifi; echo LD_RC=$?; grep -c '^wifi_stack ' /proc/modules; echo POST_END", 150)
        check("iwlwifi without hardware is refused (ENODEV)", re.search(r"LD_RC=[1-9]", o) is not None, o.strip()[-200:])
        o = run("sleep 4; cat /proc/net/wifi | head -n 12; echo WIFI_END", 60)
        log = d("log", timeout=60)[1]
        for l in [l for l in log.splitlines() if re.search(r"wifi_stack|wfstest|wfst0|selftest", l)][-14:]:
            print("    wifi-log: " + l.strip()[:200])
        check("self-test: radio registered through the kernel class", re.search(r"selftest: radio registered through the kernel class", log) is not None)
        check("self-test: netctl backend attached (kernel registry accepted it)", re.search(r"wfst0 attached to the netctl seam as ifindex 90 \(ok\)", log) is not None)
        o = run("kmodctl rmmod wifi_stack; echo RM_RC=$?; grep -c '^wifi_stack ' /proc/modules; echo RM_END", 150)
        check("rmmod wifi_stack is refused (permanent)", re.search(r"RM_RC=[1-9]", o) is not None, o.strip()[-200:])
        check("wifi_stack still listed", re.search(r"^1\s*$", o, re.M) is not None)
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED", l)]
        check("no panic / oops / data abort / Zombie in the console log", not bad, "; ".join(bad[:3]))
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL wifimod_" + arch + ": " + ", ".join(fails)) if fails else f"PASS wifimod_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
