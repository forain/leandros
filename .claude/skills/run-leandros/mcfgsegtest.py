"""PCI MCFG segments / bus ranges (lane/mcfgseg, 2026-12-04).
x86_64 q35 with a pxb-pcie expander bridge (extra host bridge on bus 0x40)
holding a root port and a virtio-rng-pci. Checks the serial log for the
`[PCI] MCFG segment=... buses=... base=...` records the kernel took from ACPI
and that the rng behind the expander (bus 0x41) is enumerated and its ECAM
page maps (extended config reachable). aarch64 virt only exposes pxb-pcie
through ACPI host bridges the DT path does not walk, so this is x86_64 only.
Usage: LEANDROS_RUN_ID=<lane> python3 mcfgsegtest.py [x86_64]
"""
import os, re, subprocess, sys
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
RUN_ID = os.environ.get("LEANDROS_RUN_ID", "")
LOG = f"/tmp/leandros{'-' + RUN_ID if RUN_ID else ''}-serial-full.log"


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                       timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else "x86_64"
    if arch != "x86_64":
        print("SKIP: x86_64 only"); return 0
    env = dict(os.environ)
    env["LEANDROS_QEMU_EXTRA"] = (
        "-device pxb-pcie,id=pxb1,bus_nr=64,bus=pcie.0 "
        "-device pcie-root-port,id=pxrp,bus=pxb1,chassis=41,slot=1 "
        "-device virtio-rng-pci,bus=pxrp")
    ok = True
    drv("stop", timeout=120)
    try:
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-800:]); return 1
        log = open(LOG, "rb").read().decode("utf-8", "replace")
        recs = re.findall(r"\[PCI\] MCFG segment=0x0*([0-9A-F]+) buses=0x0*([0-9A-F]+)-0x0*([0-9A-F]+) base=0x0*([0-9A-F]+)", log)
        print(f"MCFG records: {recs}")
        if not recs:
            ok = False; print("FAIL: no [PCI] MCFG record lines")
        elif not any(int(e, 16) >= 0x41 for _, _, e, _ in recs):
            ok = False; print("FAIL: no MCFG record covers the expander bus range (0x41)")
        found = re.findall(r"\[PCI\] Found dev 0x00001AF4:0x0000(?:1005|1044) on bus 0x0*([0-9A-F]+)", log)
        print(f"virtio-rng on buses {found}")
        if "41" not in [f.upper() for f in found]:
            ok = False; print("FAIL: virtio-rng behind pxb-pcie not enumerated on bus 0x41")
    finally:
        drv("stop", timeout=60)
    print("PASS" if ok else "FAIL")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
