#!/usr/bin/env python3
"""instsetuptest.py [arch]: personalized wipe-mode install (userland/leandros-install/test/installer-setup-test.sh) on nvme.

Installs with --user alice --timezone Europe/Berlin --keymap de:nodeadkeys --lock-root, boots the target alone and
checks account, home, time zone, keymap files and the root lock. It boots its own QEMU VMs.
The virtio bus is ~2 h per install (slow copy path), so the suite uses nvme.
Exit 0 iff installer-setup-test.sh prints PASS.
"""
import os, subprocess, sys

SELF_BOOTS = True
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
sh = os.path.join(REPO, "userland", "leandros-install", "test", "installer-setup-test.sh")
env = dict(os.environ, ROOT=REPO)
r = subprocess.run(["bash", sh, arch, "nvme"], cwd=REPO, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                   text=True, errors="replace")
print(r.stdout[-6000:])
ok = r.returncode == 0 and "PASS: installer-setup-test" in r.stdout
print(f"instsetup: {'PASS' if ok else 'FAIL'} ({arch}, rc={r.returncode})")
sys.exit(0 if ok else 1)
