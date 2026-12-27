#!/usr/bin/env python3
"""How late a kernel thread wakes from a sleep of 100 ms during the boot, over several boots.

ktest=bootsleep sleeps 80 times a boot and tells the causes of a late wake-up apart (kernel/src/ktest.rs t_bootsleep). With `sync`
it boots ktest=sync instead, whose mutex holder sleeps 100 ms once and reports how late it woke.
Usage: bootsleeptest.py [aarch64|x86_64] [bootsleep|sync] [BOOTS] [roundN]   (roundN only tells equal commands apart)
"""
import os, re, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
args = sys.argv[1:]
arch = next((a for a in args if a in ("aarch64", "x86_64")), os.environ.get("LEANDROS_TEST_ARCH", "aarch64"))
name = "sync" if "sync" in args else "bootsleep"
boots = next((int(a) for a in args if a.isdigit()), 1)
os.environ["KTEST_NAME"] = name
sys.argv = [sys.argv[0], arch]
import kmodkapitest

WANTED = re.compile(r"\[KTEST\] bootsleep: |holder woke \d+ us late|KVM|clocksource")
run_id = os.environ.get("LEANDROS_RUN_ID", "")
serial = {"LEANDROS_RUN_ID": f"{run_id}-{name}" if run_id else name}
bad = 0
for n in range(1, boots + 1):
    print(f"--- boot {n} of {boots} (ktest={name})", flush=True)
    bad += kmodkapitest.main() != 0
    for line in (kmodkapitest.serial_log(serial) or "no serial log").splitlines():
        if WANTED.search(line) or line == "no serial log":
            print(line.strip(), flush=True)
print(f"bootsleep {name} {arch}: {boots - bad} of {boots} boots passed")
sys.exit(1 if bad else 0)
