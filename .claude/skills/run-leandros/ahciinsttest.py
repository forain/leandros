#!/usr/bin/env python3
"""ahciinsttest.py [arch]: scripts/installer-test.sh onto a SATA disk (QEMU ich9-ahci with ide-hd).

Boots the stick image with a blank SATA disk, installs onto it, checks the result on the host, boots the disk alone and
with the stick attached. Needs a kernel with CONFIG_AHCI (--kcfg ahci or ahcimod); a skip without. It boots its own VMs.
Exit 0 iff installer-test.sh prints PASS.
"""
import os, subprocess, sys

SELF_BOOTS = True
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
try:
    with open(os.path.join(REPO, f"target/kconfig-{arch}/.config")) as f:
        built = any(l.startswith("CONFIG_AHCI=") for l in f)
except OSError:
    built = True  # no .config to read: the test tells
if not built:
    print("ahciinst: SKIP (kernel built without CONFIG_AHCI; build with --kcfg ahci or ahcimod)")
    sys.exit(0)
r = subprocess.run(["bash", os.path.join(REPO, "scripts", "installer-test.sh"), arch, "ahci"], cwd=REPO,
                   stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
print(r.stdout[-12000:])
ok = r.returncode == 0 and f"PASS: installer-test {arch} ahci" in r.stdout
print(f"ahciinst: {'PASS' if ok else 'FAIL'} ({arch}, rc={r.returncode})")
sys.exit(0 if ok else 1)
