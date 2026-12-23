#!/usr/bin/env python3
"""s3guesttest.py [arch] [tag]: suspend to RAM and back in a guest (x86_64).

SELF_BOOTS: runs `runtests.py --suite s3guest` in a VM of its own with `pm.s3=1 nosmp`. The guest part is
`/bin/suspendtest --s3`: it arms the RTC alarm, sleeps, and checks clocks, timers, steal time and disks after the wake. This script
then reads the kernel's log of the sleep: a real resume, the devices back, and on KVM the clock record of the boot CPU registered
again. The boot is time-bounded: a guest that does not wake up is a FAIL. Exit 0 iff everything passed.
"""
import glob
import hashlib
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
tag = sys.argv[2] if len(sys.argv) > 2 else f"s3guest-{arch}"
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
    lines = [x for x in log.splitlines() if "[PM]" in x or "[TSCSYNC] resume" in x]
    has = lambda s: any(s in x for x in lines)
    wake = next((x for x in lines if "RESUMED from S3" in x), "no line")
    out = [("s3_core_restore", has("core restore done"), ""),
           ("s3_resumed", "RESUMED from S3" in wake and "RTC 1" in wake, wake.strip()[-150:]),
           ("s3_complete", has("S3: resume complete"), ""),
           ("s3_canary", not has("S3 VERIFY FAILED"), ""),
           ("s3_no_panic", "KERNEL PANIC" not in log, "")]
    pv = [x.strip() for x in lines if "[TSCSYNC] resume" in x]
    if pv:  # only where the kernel uses KVM's clock record
        out.append(("s3_pvclock", all("registered again" in x and "not stable" not in x for x in pv), pv[-1][-120:]))
    else:
        print("s3_pvclock: SKIP (no KVM clock record in use)")
    return out


def main():
    if arch != "x86_64":
        print(f"s3guesttest.py {arch}: SKIP (x86_64 only)")
        return 0
    base = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"s3guest-{os.getpid()}")
    os.makedirs(base, exist_ok=True)
    # Short: it lands in the path of a unix socket.
    rid = f"{hashlib.sha1(os.environ.get('LEANDROS_RUN_ID', 'x').encode()).hexdigest()[:8]}-s3-{os.getpid()}"
    env = dict(os.environ, LEANDROS_RUN_ID=rid, FFSESSION_OUT=base)
    bad = 0
    try:
        p = subprocess.run([sys.executable, os.path.join(HERE, "runtests.py"), arch, tag, "--suite", "s3guest"],
                           env=env, timeout=BOOT_TIMEOUT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
        print(p.stdout or "", end="", flush=True)
        if p.returncode != 0:
            print(f"s3_guest: FAIL rc={p.returncode}")
            bad += 1
    except subprocess.TimeoutExpired as e:
        print((e.stdout or b"").decode(errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or ""), end="")
        print(f"s3_guest: FAIL no result within {BOOT_TIMEOUT} s: the guest did not wake up, or did not boot")
        bad += 1
    reap(rid)
    logs = glob.glob(os.path.join(base, "**", "serial-full.log"), recursive=True)
    log = "".join(open(f, errors="replace").read() for f in logs)
    for name, ok, detail in judge(log):
        print(f"{name}: {'PASS' if ok else 'FAIL'} {detail}")
        bad += not ok
    print(f"s3guesttest.py {arch}: {'PASS' if not bad else 'FAIL'}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
