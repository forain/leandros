#!/usr/bin/env python3
"""s3guesttest.py [arch] [tag] [nvme|ahci]: suspend to RAM and back in a guest (x86_64).

Runs `runtests.py --suite s3guest` in a VM of its own with `pm.s3=1 nosmp`. The guest part is
`/bin/suspendtest --s3`: it arms the RTC alarm, sleeps, and checks clocks, timers, steal time and disks after the wake, twice. This script
then reads the kernel's log of the sleeps: real resumes, every virtio device set up again, and on KVM the clock record of the boot CPU registered
again. With `nvme` the root file system is on an NVMe disk, whose controller loses its queues in the sleep: the disk checks
of the guest part then need the driver's own hooks, and their two lines are read too. With `ahci` it is on a SATA disk (kernel with CONFIG_AHCI),
whose controller is reset and whose drive is spun up again. The boot is time-bounded: a guest that does not wake up is a FAIL. Exit 0 iff everything passed.
"""
import glob
import hashlib
import os
import re
import subprocess
import sys
import driver

SELF_BOOTS = True  # through runtests.py
HERE = os.path.dirname(os.path.abspath(__file__))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
tag = sys.argv[2] if len(sys.argv) > 2 else f"s3guest-{arch}"
NVME = "nvme" in sys.argv[3:]
AHCI = "ahci" in sys.argv[3:]
BOOT_TIMEOUT = int(os.environ.get("S3GUEST_BOOT_TIMEOUT", "600"))


def reap(rid):
    """Stop only the VM(s) of this LEANDROS_RUN_ID (and its -sN shards), by their own pid files."""
    ids = [rid] + [os.path.basename(f)[len("leandros-"):-len("-qemu.pid")]
                   for f in glob.glob(f"/tmp/leandros-{glob.escape(rid)}-s[0-9]*-qemu.pid")]
    for i in ids:
        subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "stop"], env=dict(os.environ, LEANDROS_RUN_ID=i),
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)


def judge(log):
    """(name, ok, detail) of what the kernel says about the sleep."""
    lines = [x for x in log.splitlines() if driver.full_log_has(x, "[PM]") or driver.full_log_has(x, "[TSCSYNC] resume")]
    has = lambda s: any(s in x for x in lines)
    wakes = [x.strip() for x in lines if driver.full_log_has(x, "RESUMED from S3")]
    # The hooks of the real sleeps: a virtio device was reset, so "state kept" would mean that nobody noticed.
    asleep = driver.full_log_split(log, "RESUMED from S3")[1].splitlines() if wakes else []
    hooks = [x.strip() for x in asleep if driver.full_log_has(x, "[PM] resume ")]
    virtio = [x for x in hooks if driver.full_log_has(x, "resume virtio-")]
    bad = [x for x in hooks if driver.full_log_has(x, "FAILED")] + [x for x in virtio if not driver.full_log_has(x, "set up again")]
    out = [("s3_core_restore", has("core restore done"), ""),
           ("s3_resumed_twice", len(wakes) == 2 and all(driver.full_log_has(x, "RTC 1") for x in wakes), f"{len(wakes)} wakes; {wakes[-1][-150:] if wakes else ''}"),
           ("s3_complete", sum(driver.full_log_has(x, "S3: resume complete") for x in lines) >= 3, ""),
           ("s3_devices", (NVME or AHCI or sum(driver.full_log_has(x, "resume virtio-blk") for x in virtio) == 2) and not bad, "; ".join(bad)[-300:]),
           ("s3_canary", not has("S3 VERIFY FAILED"), ""),
           ("s3_no_panic", not driver.full_log_has(log, "KERNEL PANIC"), "")]
    if NVME:
        nv = [x for x in hooks if driver.full_log_has(x, "resume nvme:")]
        out.append(("s3_nvme", len(nv) == 2 and all(driver.full_log_has(x, "set up again") for x in nv), "; ".join(nv)[-200:] or "no hook ran"))
    if AHCI:
        nv = [x for x in hooks if driver.full_log_has(x, "resume ahci:")]
        out.append(("s3_ahci", len(nv) == 2 and all(driver.full_log_has(x, "set up again") for x in nv), "; ".join(nv)[-200:] or "no hook ran"))
        out.append(("s3_ahci_root", re.search(r"ahci\d+ port \d+: registered as block device", log) is not None and not driver.full_log_has(log, "marked dead"), ""))
    pv = [x.strip() for x in lines if driver.full_log_has(x, "[TSCSYNC] resume")]
    if pv:  # only where the kernel uses KVM's clock record
        out.append(("s3_pvclock", all(driver.full_log_has(x, "registered again") and not driver.full_log_has(x, "not stable") for x in pv), pv[-1][-120:]))
    else:
        print("s3_pvclock: SKIP (no KVM clock record in use)")
    return out


def ahci_built():
    try:
        with open(os.path.join(driver.REPO_ROOT, f"target/kconfig-{arch}/.config")) as f:
            return any(l.startswith("CONFIG_AHCI=") for l in f)
    except OSError:
        return True  # no .config to read: the boot tells


def main():
    if arch != "x86_64":
        print(f"s3guesttest.py {arch}: SKIP (x86_64 only)")
        return 0
    base = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"s3guest-{os.getpid()}")
    os.makedirs(base, exist_ok=True)
    # Short: it lands in the path of a unix socket.
    rid = f"{hashlib.sha1(os.environ.get('LEANDROS_RUN_ID', 'x').encode()).hexdigest()[:8]}-s3-{os.getpid()}"
    env = dict(os.environ, LEANDROS_RUN_ID=rid, FFSESSION_OUT=base)
    more = []
    if NVME:
        env["LEANDROS_ROOTFS_BUS"] = "nvme"
        more = ["--cmdline", "pm.s3=1 nosmp nvme.quirks=amzn nvme.rw=1"]
    if AHCI:
        if not ahci_built():
            print(f"s3guesttest.py {arch} ahci: SKIP (kernel built without CONFIG_AHCI; build with --kcfg ahci or ahcimod)")
            return 0
        env["LEANDROS_ROOTFS_BUS"] = "ahci"
        more = ["--cmdline", "pm.s3=1 nosmp"]
    bad, said = 0, ""
    try:
        p = subprocess.run([sys.executable, os.path.join(HERE, "runtests.py"), arch, tag, "--suite", "s3guest", *more],
                           env=env, timeout=BOOT_TIMEOUT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
        said = p.stdout or ""
        print(said, end="", flush=True)
        if p.returncode != 0:
            print(f"s3_guest: FAIL rc={p.returncode}")
            bad += 1
    except subprocess.TimeoutExpired as e:
        print((e.stdout or b"").decode(errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or ""), end="")
        print(f"s3_guest: FAIL no result within {BOOT_TIMEOUT} s: the guest did not wake up, or did not boot")
        bad += 1
    # The summary of runtests: the guest program ran once and passed. No boot (0/0) and a skip are not a pass.
    ran = "/bin/suspendtest --s3: 1/1 RC=0" in said
    print(f"s3_guest_ran: {'PASS' if ran else 'FAIL'}")
    bad += not ran
    reap(rid)
    # Not the copies under fail/, which runtests makes when the guest part fails: every sleep would be counted twice.
    logs = [f for f in glob.glob(os.path.join(base, "**", "serial-full.log"), recursive=True) if "/fail/" not in f]
    log = "".join(open(f, errors="replace").read() for f in logs)
    for name, ok, detail in judge(log):
        print(f"{name}: {'PASS' if ok else 'FAIL'} {detail}")
        bad += not ok
    print(f"s3guesttest.py {arch}: {'PASS' if not bad else 'FAIL'}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
