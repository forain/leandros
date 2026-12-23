#!/usr/bin/env python3
"""mt7921simtest - the MT7921 operational-mode bring-up against the in-kernel mock (lane mtup).

The default image has no mt7921 module (CONFIG_MT7921 defaults to n), so this test builds a private variant of
the tree (reflink copy next to it) with CONFIG_MODULES=y + CONFIG_MT7921=m, sets the variant's kernel command
line to `mt7921.sim=1`, and boots it in QEMU (x86_64; the MT7961 firmware files come from ports/alpine/firmware.list
and are staged for x86_64 only). The default build and the images of the tree under test are never touched. Then:
  load      `kmodctl load mt7921` succeeds; /proc/net/wifi carries `mt7921: chip 7961 rev .... fw '...' (...) patch ... mac M`
            with the mock's MAC; /proc/net/nic lists a wifi netif of driver mt7921; the module is Live
  shutdown  `kmodctl rmmod mt7921` succeeds, the console says `mt7921: shutdown clean (driver-own, DMA cleanup,
            WFSYS reset, firmware-own)`, the line is gone from /proc/net/wifi and the netif from /proc/net/nic
  re-probe  load + unload again: the chip came back from the reset (the warm-reset property of design 2.1 step 8)
  radio     a second boot with `mt7921.sim=1 mt7921.net=1`: the mock's radio is registered with the connection
            manager, and rmmod ends the manager and hands the card back, twice
  whole run no panic / oops / data abort / Zombie in the console log
Usage: mt7921simtest.py [arch]   (default $LEANDROS_TEST_ARCH; aarch64 is build-only: no firmware is staged there)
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
VAR = f"{REPO}-mtvar-{arch}-{os.getpid()}"
MOCK_MAC = "02:57:53:79:21:01"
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
        f.write("CONFIG_MODULES=y\nCONFIG_MT7921=m\n")
    env = dict(os.environ, KMOD_ONLY="1", LEANDROS_RUN_ID=f"{rid}-var")
    env.pop("KMOD_TEST", None)
    with open(os.path.join(VAR, "mt7921sim-build.log"), "w") as lg:
        r = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=VAR, env=env, stdout=lg,
                           stderr=subprocess.STDOUT)
    if r.returncode:
        print(f"FAIL: variant build rc={r.returncode}")
        print(subprocess.run(["tail", "-n", "25", os.path.join(VAR, "mt7921sim-build.log")],
                             capture_output=True, text=True, errors="replace").stdout)
        return False
    return True


def main():
    if not build():
        return 1
    if arch != "x86_64":
        print(f"PASS mt7921sim_{arch} (build only: the MT7961 firmware is staged for x86_64)")
        shutil.rmtree(VAR, ignore_errors=True)
        return 0
    img = os.path.join(VAR, f"leandros-limine-{arch}.img")
    r = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, "mt7921.sim=1"], capture_output=True, text=True, errors="replace")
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

    line_re = re.compile(r"^mt7921: chip 7961 rev [0-9a-f]{4} fw '[^']+' \(\d+\) patch \S+ mac " + MOCK_MAC + r"$", re.M)
    try:
        rc, out = d("start", arch, timeout=300)
        if rc:
            print("FAIL: boot\n" + out[-600:])
            return 1
        rc, out = d("login", "root", "root", "180", timeout=400)
        if rc:
            print("FAIL: login\n" + out[-600:])
            return 1
        o = run("grep -c 'mt7921.sim=1' /proc/cmdline; ls -l /lib/firmware/mediatek/ 2>&1 | head -n 4; echo PRE_END")
        check("kernel command line carries mt7921.sim=1", re.search(r"^1\s*$", o, re.M) is not None, o.strip()[-200:])
        for i in (1, 2):
            o = run("kmodctl load mt7921; echo LD_RC=$?; n=$(grep '^mt7921 ' /proc/modules | wc -l); echo LISTED=$((n)); "
                    "grep -a '^mt7921:' /proc/net/wifi; echo WIFI_END; echo NIC_END", 150)
            check(f"load #{i}: kmodctl load mt7921 rc 0", "LD_RC=0" in o, o.strip()[-200:])
            check(f"load #{i}: module Live in /proc/modules", "LISTED=1" in o)
            check(f"load #{i}: /proc/net/wifi has the chip/rev/firmware/MAC line", line_re.search(o) is not None, o.strip()[-300:])
            o2 = run("cat /proc/net/nic | grep -a -A1 -B3 mt7921 | head -n 12; echo NIC2_END")
            check(f"load #{i}: wifi netif of driver mt7921 in /proc/net/nic", "mt7921_state: sim" in o2, o2.strip()[-300:])
            check(f"load #{i}: the scan found the mock's two networks", "mt7921_scan: 2 networks" in o2, o2.strip()[-300:])
            o = run("kmodctl rmmod mt7921; echo RM_RC=$?; n=$(grep '^mt7921 ' /proc/modules | wc -l); echo LISTED=$((n)); "
                    "grep -a -c '^mt7921:' /proc/net/wifi; echo RM_END", 150)
            check(f"unload #{i}: rmmod rc 0", "RM_RC=0" in o, o.strip()[-200:])
            check(f"unload #{i}: not listed any more", "LISTED=0" in o)
            check(f"unload #{i}: the /proc/net/wifi line is gone", re.search(r"^0\s*$", o, re.M) is not None)
        log = d("log", timeout=60)[1]
        for l in [l for l in log.splitlines() if "mt7921" in l][-14:]:
            print("    mt7921-log: " + l.strip()[:200])
        n_clean = len(re.findall(r"mt7921: shutdown clean \(driver-own, DMA cleanup, WFSYS reset, firmware-own\)", log))
        check("console reports a clean shutdown (own, DMA cleanup, WFSYS reset, firmware-own) per unload", n_clean >= 2, f"seen {n_clean}")
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED", l)]
        check("no panic / oops / data abort / Zombie in the console log", not bad, "; ".join(bad[:3]))

        d("stop", timeout=60)
        r = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, "mt7921.sim=1 mt7921.net=1"],
                           capture_output=True, text=True, errors="replace")
        check("radio: kernel command line set", r.returncode == 0, r.stderr[-300:])
        up = d("start", arch, timeout=300)[0] == 0 and d("login", "root", "root", "180", timeout=400)[0] == 0
        check("radio: boot and login", up)
        for i in (1, 2) if up else ():
            o = run("kmodctl load mt7921; echo LD_RC=$?; sleep 3; cat /proc/net/nic | grep -a mt7921; echo NIC_END", 150)
            check(f"radio load #{i}: rc 0", "LD_RC=0" in o, o.strip()[-200:])
            check(f"radio load #{i}: the radio runs", re.search(r"mt7921_state: (up|scanning)", o) is not None, o.strip()[-300:])
            o = run("kmodctl rmmod mt7921; echo RM_RC=$?; n=$(grep '^mt7921 ' /proc/modules | wc -l); echo LISTED=$((n))", 150)
            check(f"radio unload #{i}: rmmod rc 0 and gone", "RM_RC=0" in o and "LISTED=0" in o, o.strip()[-200:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED|shutdown FAILED", l)]
        check("radio: clean console log", not bad, "; ".join(bad[:3]))
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL mt7921sim_" + arch + ": " + ", ".join(fails)) if fails else f"PASS mt7921sim_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
