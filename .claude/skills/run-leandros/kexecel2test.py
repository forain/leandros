#!/usr/bin/env python3
"""kexecel2test.py -- the EL2 hypervisor stub hands EL2 down a kexec chain (lane el2stub, aarch64).

A kernel that drops from EL2 to EL1 leaves an EL2 stub (arch/aarch64/src/el2stub.s) so
kexec can start the next kernel at EL2; a VHE KVM kernel (CONFIG_KVM=y) stays at EL2 and
hands over directly. QEMU `virt,virtualization=on` (LEANDROS_VIRT=1) proves it, no Pi needed.

Needs BOTH kernels in the image: /boot/kexec (default, non-KVM) and /boot/kexec-kvm (the
`BUILD_KVM_SIBLING=1 ./scripts/build-all.sh` sibling, target/final-aarch64/kernel-direct-kvm).
Chains (each hop is a `kexec -l` + `kexec -e` over the serial console):
  A  non-KVM -> KVM -> KVM -> non-KVM -> KVM        handover stub, vhe, vhe, stub
  P  the same with kexec.cpuoff=0 (the Pi park route: APs switch to EL2 themselves; asserted via the
     '[KEXEC] secondaries: park loop' line of every kernel that booted with the knob)
  F1 virtualization=off: non-KVM -> KVM -> non-KVM  handover none, EL1, SMP intact
  F2 kexec.el2=0 knob: non-KVM -> non-KVM -> KVM    forced fallback, KVM kernel at EL1
  F3 Limine first boot (EL1 entry, no stub) -> KVM: fallback, EL1. NB: a non-KVM Limine kernel
     does not boot at all under virtualization=on (pre-existing: Limine rev 6 enters at EL2 with the MMU on).
  L  Limine first boot under virtualization=on (EL2 entry, E2H=1, MMU on): the non-KVM kernel drops to EL1 with the
     EL2 stub installed (gen0 logs the stub line), then -> KVM at EL2 (handover stub) -> non-KVM (vhe) -> KVM (stub)
Every kernel in a chain must log its `[el]` line (a non-KVM kernel at EL1 without a stub logs none), every KVM gen at EL2 must have /dev/kvm
and pass `kvmtest all`, and all 4 CPUs must be online. The VM ends kexec'd: run alone.
SKIPs under HVF/KVM (no nested EL2).   G  kvmtest all in a KVM gen, then KVM -> non-KVM with kexec.el2dump=1: timers/GICH/PMU all off (lane pireset)
Usage: LEANDROS_RUN_ID=<lane> python3 kexecel2test.py [A P G F1 F2 F3 L]
"""
import os, re, shutil, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402
import imgclone  # noqa: E402

REPO = driver.REPO_ROOT
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
PUSH = [sys.executable, os.path.join(REPO, "scripts/pi-serial-push.py"), "--port", "unix:" + driver.SERIAL_SOCK]
ENV = dict(os.environ, LEANDROS_PI_SERIAL="unix:" + driver.SERIAL_SOCK, LEANDROS_PI_LOGIN="root:root")
PLAIN, KVM = "/boot/kexec", "/boot/kexec-kvm"
INITRD = "/boot/kexec-initrd"
fails = []


def check(name, ok, detail=""):
    print(f"  {'ok  ' if ok else 'FAIL'} {name}" + (f" ({detail})" if detail and not ok else ""), flush=True)
    if not ok:
        fails.append(name)


def guest(cmd, timeout=120):
    r = subprocess.run(PUSH + ["--timeout", str(timeout), "--cmd", cmd], capture_output=True, text=True, errors="replace", env=ENV)
    return r.returncode, r.stdout + r.stderr


def mark():
    return os.path.getsize(driver.SERIAL_FULL_LOG)


def log_from(m):
    with open(driver.SERIAL_FULL_LOG, "rb") as f:
        f.seek(m)
        return f.read().decode("latin-1")


def drv(*args, env=None, timeout=600):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env or os.environ, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


class Chain:
    def __init__(self, tag, virt, mode="direct"):
        self.tag, self.virt, self.mode, self.gen, self.tmp = tag, virt, mode, 0, None
        self.env = dict(os.environ, LEANDROS_VIRT="1" if virt else "0")

    def start(self):
        if self.mode == "uefi":
            self.tmp = tempfile.mkdtemp(prefix="kexecel2-")
            img, root = os.path.join(self.tmp, "boot.img"), os.path.join(self.tmp, "root.img")
            for src, dst in ((os.path.join(REPO, "leandros-limine-aarch64.img"), img),
                             (os.path.join(REPO, "f2fs-data0-aarch64.img"), root)):
                if subprocess.run([*imgclone.CPC, src, dst], capture_output=True).returncode != 0:
                    imgclone.clone_file(src, dst)
            self.env.update(LEANDROS_DISK_IMAGE=img, LEANDROS_ROOT_IMAGE=root)
        os.environ.update(self.env)
        rc, out = drv("start", "aarch64", self.mode, env=self.env)
        check(f"{self.tag}: VM boots ({self.mode}, virt={int(self.virt)})", rc == 0, out[-200:])
        if rc == 0:
            rc, out = drv("login", "root", "root", "120", env=self.env)
            check(f"{self.tag}: serial root login", rc == 0, out[-200:])
        return rc == 0

    def stop(self):
        try:
            drv("stop", env=self.env, timeout=60)
        except Exception:
            pass
        if self.tmp:
            shutil.rmtree(self.tmp, ignore_errors=True)

    def cpus(self):
        _, out = guest("grep -c '^processor' /proc/cpuinfo")
        return out.split()[-1:] == ["4"]

    def hop(self, kernel, append, want_handover, want_el, kvm_gen, want_park=False, want_dump=False):
        """kexec -l kernel; kexec -e; assert the old kernel's handover line and the new `[el]` line."""
        self.gen += 1
        marker = f"kexec.gen={self.gen}"
        tag = f"{self.tag} gen{self.gen} ({os.path.basename(kernel)})"
        rc, out = guest(f"/bin/kexec -l {kernel} --initrd={INITRD} --append='{marker} {append}'")
        check(f"{tag}: kexec -l", rc == 0, out.strip()[-100:])
        if rc != 0:
            return False
        m = mark()
        rc = subprocess.run(PUSH + ["--timeout", "300", "--kexec-exec", marker], capture_output=True, text=True, errors="replace", env=ENV).returncode
        lg = log_from(m)
        check(f"{tag}: kexec -e reaches the new kernel", rc == 0, lg[-200:].replace("\n", " | "))
        if rc != 0:
            return False
        check(f"{tag}: old kernel logs 'EL2 handover: {want_handover}'", driver.full_log_has(lg, f"[KEXEC] EL2 handover: {want_handover}"),
              " ".join(re.findall(r"EL2 handover: \w+|EL2 stub[^\n]*", lg)) or "no handover line")
        el_seen = " ".join(re.findall(r"\[el\][^\n]*", lg)) or "no [el] line"
        if want_el:
            check(f"{tag}: new kernel logs '[el] {want_el}'", driver.full_log_has(lg, f"[el] {want_el}"), el_seen)
        else:  # a non-KVM kernel at EL1 without a stub prints no [el] line
            check(f"{tag}: new kernel is at EL1 without a stub", not driver.full_log_has(lg, "(EL2 stub)") and not driver.full_log_has(lg, "EL2 (VHE)"), el_seen)
        if want_park:
            check(f"{tag}: old kernel took the park route", driver.full_log_has(lg, "[KEXEC] secondaries: park loop"),
                  " ".join(re.findall(r"secondaries: [^\n]*", lg)) or "no secondaries line")
        if want_dump:
            check_dump(tag, lg)
        check(f"{tag}: 4 CPUs online", self.cpus())
        if kvm_gen:
            _, o = guest("test -c /dev/kvm && echo HAVEKVM")
            check(f"{tag}: /dev/kvm present", "HAVEKVM" in o, "running at EL1: no /dev/kvm" if driver.full_log_has(lg, f"[el] running at EL1") else o.strip()[-60:])
            rc, o = guest("/bin/kvmtest all", timeout=300)
            check(f"{tag}: kvmtest all passes", rc == 0 and "FAIL" not in o, o.strip()[-120:])
        return True


def _hexv(line, key):
    m = re.search(key + r"=0x([0-9a-f]+)", line)
    return int(m.group(1), 16) if m else None


def check_dump(tag, lg):
    """`kexec.el2dump=1` (lane pireset): after kvmtest guests ran, the KVM kernel's state at the jump
    (bsp-post) and the next kernel's boot state must have every timer disabled (CTL.ENABLE=0), GICH_HCR=0
    and the PMU counters off."""
    for which in ("bsp-post", "boot"):
        ln = next((l for l in lg.splitlines() if driver.full_log_has(l, f"[el2dump] {which} ")), "")
        check(f"{tag}: [el2dump] {which} line", bool(ln), "missing")
        if not ln:
            continue
        for k in ("cnthp", "cnthv", "cntp", "cntv"):
            v = _hexv(ln, k)
            if v is not None:
                check(f"{tag}: {which} {k}_ctl ENABLE=0", v & 1 == 0, ln[-160:])
        g = _hexv(ln, "gich_hcr")
        check(f"{tag}: {which} GICH_HCR=0 (or no GICH)", g in (None, 0), ln[-160:])
        pm = _hexv(ln, "pmcnten")
        check(f"{tag}: {which} PMCNTENSET=0", pm in (None, 0), ln[-160:])


def chain(tag, virt, mode, hops, first_el):
    c = Chain(tag, virt, mode)
    try:
        if not c.start():
            return
        _, lg = guest("cat /proc/cmdline; dmesg 2>/dev/null | grep -a '\\[el\\]' | head -n 2")
        full = log_from(0)
        if first_el:
            check(f"{tag} gen0: '[el] {first_el}'", driver.full_log_has(full, f"[el] {first_el}"), " ".join(re.findall(r"\[el\][^\n]*", full)) or "no [el] line")
        else:
            check(f"{tag} gen0: EL1, no stub", not driver.full_log_has(full, "(EL2 stub)"))
        check(f"{tag} gen0: 4 CPUs online", c.cpus())
        for h in hops:
            if not c.hop(*h):
                break
    finally:
        c.stop()


STUB, VHE, EL1 = "running at EL1 (EL2 stub)", "running at EL2 (VHE)", "running at EL1"


def main():
    os.environ["LEANDROS_VIRT"] = "1"
    if not driver._virt_on(driver._accel_flags("aarch64", "uefi")):
        print("kexecel2test: SKIP (accelerated host: no nested EL2)")
        return 0
    for p in ("f2fs-data0-aarch64.img",):
        if not os.path.exists(os.path.join(REPO, p)):
            print("kexecel2test: no image; build first")
            return 1
    if not os.path.exists(os.path.join(REPO, "target/final-aarch64/kernel-direct-kvm")):
        print("kexecel2test: FAIL no target/final-aarch64/kernel-direct-kvm (BUILD_KVM_SIBLING=1 ./scripts/build-all.sh --arch aarch64)")
        return 1
    want = set(sys.argv[1:]) or {"A", "P", "G", "F1", "F2", "F3", "L"}
    el = "ktest=elcheck"
    park = "kexec.cpuoff=0"
    if "A" in want:
        chain("A", True, "direct", [(KVM, el, "stub", VHE, True), (KVM, el, "vhe", VHE, True),
                                    (PLAIN, "", "vhe", STUB, False), (KVM, el, "stub", VHE, True)], STUB)
    if "P" in want:
        chain("P", True, "direct", [(PLAIN, park, "stub", STUB, False), (KVM, f"{park} {el}", "stub", VHE, True, True),
                                    (KVM, f"{park} {el}", "vhe", VHE, True, True), (PLAIN, park, "vhe", STUB, False, True),
                                    (KVM, f"{park} {el}", "stub", VHE, True, True)], STUB)
    if "G" in want:
        # kvmtest all runs in the KVM gen (hop kvm_gen=True) BEFORE the KVM -> non-KVM kexec; both kernels dump.
        dump = "kexec.el2dump=1"
        chain("G", True, "direct", [(KVM, f"{el} {dump}", "stub", VHE, True),
                                    (PLAIN, dump, "vhe", STUB, False, False, True)], STUB)
    if "F1" in want:
        chain("F1", False, "direct", [(KVM, "", "none", EL1, False), (PLAIN, "", "none", None, False)], None)
    if "F2" in want:
        chain("F2", True, "direct", [(PLAIN, "kexec.el2=0", "stub", STUB, False), (KVM, "kexec.el2=0", "none", EL1, False),
                                     (PLAIN, "", "none", None, False)], STUB)
    if "F3" in want:
        chain("F3", False, "uefi", [(KVM, "", "none", EL1, False), (PLAIN, "", "none", None, False)], None)
    if "L" in want:
        chain("L", True, "uefi", [(KVM, el, "stub", VHE, True), (PLAIN, "", "vhe", STUB, False),
                                  (KVM, el, "stub", VHE, True)], STUB)
    print(f"kexecel2test: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
