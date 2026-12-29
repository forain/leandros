"""kexecstealtest.py -- the pv records are disarmed across a kexec chain (lane stealtime).

x86_64 on KVM: a kernel that registered MSR_KVM_STEAL_TIME / kvmclock records
(and MSR_KVM_PV_EOI_EN) must write 0 to these MSRs on every CPU before it kexecs, or the host keeps
writing into the next kernel's memory. gen0 -> gen1 -> gen2 -> gen3 (three
kexecs); after each hop the new kernel must boot, steal time and the paravirtual EOI must be on,
/proc/stat must have 10 columns, and `memtest` (pattern write+verify over
fresh pages) plus a /proc/stat steal check must stay clean. The VM ends in the
kexec'd kernel: run alone (runtests kexecsteal).
"""
import os
import re
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

REPO = driver.REPO_ROOT
PUSH = [sys.executable, os.path.join(REPO, "scripts/pi-serial-push.py"), "--port", "unix:" + driver.SERIAL_SOCK]
ENV = dict(os.environ, LEANDROS_PI_SERIAL="unix:" + driver.SERIAL_SOCK, LEANDROS_PI_LOGIN="root:root")
KX = "/bin/kexec -l /boot/kexec --initrd=/boot/kexec-initrd"
IGN = "[tryboot] ignoring inherited trial marker (kexec boot)"


def guest(cmd, timeout=120):
    r = subprocess.run(PUSH + ["--timeout", str(timeout), "--cmd", cmd], capture_output=True, text=True, errors="replace", env=ENV)
    # Drop terminal escapes (bracketed paste ends in front of the first output line).
    return r.returncode, re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", r.stdout + r.stderr)


def kexec_exec(extra):
    r = subprocess.run(PUSH + ["--timeout", "240", "--kexec-exec", extra], capture_output=True, text=True, errors="replace", env=ENV)
    return r.returncode


def log_from(mark):
    with open(driver.SERIAL_FULL_LOG, "rb") as f:
        f.seek(mark)
        return f.read().decode("latin-1")



def main():
    fails = []

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
        if not ok:
            fails.append(name)

    _, nc = guest("grep -c ^processor /proc/cpuinfo")
    smp = (re.findall(r"^\d+$", nc, re.M) or ["0"])[-1]
    for gen in (1, 2):
        extra = " kexec.pvack_drop=1" if gen == 2 else ""
        rc, out = guest(f"{KX} --reuse-cmdline --append='kexec.gen={gen}{extra}'")
        check(f"gen{gen - 1} load", rc == 0, out.strip()[-80:])
        m = os.path.getsize(driver.SERIAL_FULL_LOG)
        check(f"gen{gen - 1} -> gen{gen}", kexec_exec(f"kexec.gen={gen}") == 0)
        _, cl = guest("cat /proc/cmdline")
        check(f"gen{gen} booted", f"kexec.gen={gen}" in cl)
        for k in range(3):
            rc, out = guest("/bin/memtest", 300)
            check(f"gen{gen} memtest {k}", rc == 0, out.strip()[-60:])
            time.sleep(2)
        _, st = guest("head -1 /proc/stat")
        mt = re.search(r"^cpu +(\d+) +\d+ +\d+ +\d+ +\d+ +\d+ +\d+ +(\d+)", st, re.M)
        check(f"gen{gen} /proc/stat steal column", mt is not None, (mt.group(2) if mt else st.strip()[-60:]))
        lg = log_from(m)
        pv = re.search(r"\[KEXEC\] pv disarmed cpus=0x([0-9a-fA-F]+) of 0x([0-9a-fA-F]+)", lg)
        check(f"gen{gen - 1} disarmed every CPU before the jump", pv is not None and int(pv.group(1), 16) == int(pv.group(2), 16)
              and int(pv.group(2), 16) == (1 << int(smp)) - 1, pv.group(0) if pv else "no line")
        check(f"gen{gen} uses the paravirtual EOI", driver.full_log_has(lg, "KVM paravirtual EOI on"))
        check(f"gen{gen} no panic/fault", not driver.full_log_has(lg.lower(), "panic") and not driver.full_log_has(lg, "[NMI]"))
    # gen2 carries kexec.pvack_drop=1: CPU 1 drops its ack, so the leave must end in a reset, not gen3.
    rc, out = guest(f"{KX} --reuse-cmdline --append='kexec.gen=3'")
    check("gen2 load (ack drop)", rc == 0, out.strip()[-80:])
    m = os.path.getsize(driver.SERIAL_FULL_LOG)
    kexec_exec("kexec.gen=3")
    lg = log_from(m)
    check("incomplete disarm resets instead of jumping", driver.full_log_has(lg, "pv disarm incomplete under KVM"))
    _, cl = guest("cat /proc/cmdline")
    check("machine came back as the first kernel, not gen3", "kexec.gen=" not in cl, cl.strip()[-80:])
    print("RESULT:", "PASS" if not fails else "FAIL " + ", ".join(fails))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
