#!/usr/bin/env python3
"""suitetest.py <suite> [runtests options] -- run one suite of runtests.py in a VM of its own.

A suite can need its own kernel command line, RAM or devices (runtests.main() sets them for `--suite <name>`). The
default run has one VM with one command line, so such a suite can only be part of it as a host test that boots for itself:
"host:suitetest.py vrr". The architecture comes from LEANDROS_TEST_ARCH.
"""
import os
import signal
import subprocess
import sys

SELF_BOOTS = True  # runtests.py below does
HERE = os.path.dirname(os.path.abspath(__file__))
ONLY = {"nitrox86": "x86_64", "nitrolevel": "x86_64", "cpuidlepoll": "x86_64", "cpuidleteo": "x86_64", "el2boot": "aarch64", "a64zeroroot": "aarch64",
        "a64asid": "aarch64"}


def main(argv):
    arch, suite = os.environ.get("LEANDROS_TEST_ARCH", "aarch64"), argv[0]
    if ONLY.get(suite, arch) != arch:
        print(f"SKIP {suite}: {ONLY[suite]} only (this run is {arch})")
        return 0
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    env = dict(os.environ, LEANDROS_RUN_ID=f"{os.environ.get('LEANDROS_RUN_ID', 'x')}-{suite}")
    env.pop("LEANDROS_NO_REBOOT", None)
    p = subprocess.Popen([sys.executable, os.path.join(HERE, "runtests.py"), arch, f"{suite}-{arch}", "--suite", *argv], env=env,
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace", bufsize=1)
    ran, skip = 0, False
    try:
        for line in p.stdout:
            ran += line.startswith("=== ")
            skip = skip or line.startswith("SKIP ")   # runtests says that this machine cannot run the suite
            print(line, end="", flush=True)
        rc = p.wait()
    finally:
        if p.poll() is None:   # ended by the time limit: runtests does not stop its VM then
            p.kill()
            p.wait()
            subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "stop"], env=env, capture_output=True, timeout=120)
    if skip and not ran and rc == 0 and suite not in ONLY:   # here it is on the right architecture and has to run
        return 0
    if not ran:
        print(f"suitetest {suite}: no command ran")
    print(f"suitetest {suite} {arch}: {'PASS' if rc == 0 and ran else 'FAIL'}")
    return rc or (0 if ran else 1)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
