"""EC2-like x86_64 without CPUID TSC leaves (lane/ec2qemu).
Run inside `runtests.py x86_64 <tag> --suite nitrolevel`: the guest boots with no
PIT/HPET/i8042 (as nitrox86) and `-cpu host,level=0xd` under KVM, so leaves
0x15/0x16 are absent and the only stated TSC rate is the kvmclock (pvclock)
scale. Checks: the [TSC] line names kvmclock, and the guest clock agrees with
the host's within 0.1 % (clockdrift.py). Fails without /dev/kvm (TCG has no kvmclock).
"""
import os, re, subprocess, sys
import driver
RUN_ID = os.environ.get("LEANDROS_RUN_ID", "")
LOG = f"/tmp/leandros{'-' + RUN_ID if RUN_ID else ''}-serial-full.log"
HERE = os.path.dirname(os.path.abspath(__file__))


def main():
    if not os.path.exists("/dev/kvm"):
        print("FAIL nitrolevel: not tested, this machine has no KVM"); return 1
    log = open(LOG, "rb").read().decode("utf-8", "replace")
    tsc = [l[l.index("[TSC]"):] for l in log.splitlines() if driver.full_log_has(l, "[TSC]")]
    print(tsc[-1] if tsc else "no [TSC] line")
    ok = True
    if not tsc or not driver.full_log_has(tsc[-1], "(kvmclock)"):
        ok = False; print("FAIL: TSC frequency not from kvmclock")
    r = subprocess.run([sys.executable, os.path.join(HERE, "clockdrift.py"), "20", "nitrolevel"],
                       capture_output=True, text=True, errors="replace", timeout=120)
    out = (r.stdout or "").strip(); print(out, (r.stderr or "")[-200:])
    m = re.search(r"err=([-+0-9.]+)", out)
    if not m or abs(float(m.group(1))) >= 0.1:
        ok = False; print("FAIL: clock drift >= 0.1 %")
    print("PASS" if ok else "FAIL")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
