#!/usr/bin/env python3
"""dbwindowstest.py [arch]: install next to a Windows in QEMU (scripts/dualboot-windows-test.sh, which says what is checked).

It makes its own disk and boots its own QEMU VMs (five boots). Opt-in: not in the default run. Exit 0 iff the script prints
"PASS: dualboot-windows-test".
"""
import os, subprocess, sys

SELF_BOOTS = True
REPO = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
r = subprocess.run(["bash", os.path.join(REPO, "scripts", "dualboot-windows-test.sh"), arch], cwd=REPO, stdout=subprocess.PIPE,
                   stderr=subprocess.STDOUT, text=True, errors="replace")
print(r.stdout[-6000:])
ok = r.returncode == 0 and "PASS: dualboot-windows-test" in r.stdout
print(f"dbwindows: {'PASS' if ok else 'FAIL'} ({arch}, rc={r.returncode})")
sys.exit(0 if ok else 1)
