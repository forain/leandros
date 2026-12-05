#!/usr/bin/env python3
"""dbreinstalltest.py [arch]: `install --mode dualboot --reinstall` in QEMU (scripts/dualboot-reinstall-test.sh).

Needs the dual-boot gap fixture (FX_DIR, default: first of ~/code/leandros-artifacts/dualboot or /data/leandros-fx/dualboot holding fxgap-*.img, 60 GiB sparse). Opt-in: not in the
default run. It boots its own QEMU VMs. Exit 0 iff the script prints "PASS: dualboot-reinstall-test". Without the fixture it
reports SKIP and exits 0.
"""
import os, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
def _default_fx():
    import glob
    for d in (os.path.expanduser("~/code/leandros-artifacts/dualboot"), "/data/leandros-fx/dualboot"):
        if glob.glob(os.path.join(d, "fxgap-*.img")):
            return d
    return os.path.expanduser("~/code/leandros-artifacts/dualboot")
fx = os.environ.get("FX_DIR") or _default_fx()
if not os.path.isdir(fx):
    print(f"dbreinstall: SKIP (no fixture dir {fx})")
    sys.exit(0)
sh = os.path.join(REPO, "scripts", "dualboot-reinstall-test.sh")
r = subprocess.run(["bash", sh, arch], cwd=REPO, env=dict(os.environ, FX_DIR=fx), stdout=subprocess.PIPE,
                   stderr=subprocess.STDOUT, text=True, errors="replace")
print(r.stdout[-6000:])
ok = r.returncode == 0 and "PASS: dualboot-reinstall-test" in r.stdout
print(f"dbreinstall: {'PASS' if ok else 'FAIL'} ({arch}, rc={r.returncode})")
sys.exit(0 if ok else 1)
