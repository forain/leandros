#!/usr/bin/env python3
"""Host test (no network): alpine-dev.py stage/trees refuses a -dev package whose version differs from the
image lock's runtime package (libinput-dev 1.32.0 against locked libinput 1.33.0), and accepts a matching one.

Usage: python3 scripts/alpine_dev_test.py
"""
import hashlib
import importlib.util
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("alpine_dev", os.path.join(HERE, "alpine-dev.py"))
ad = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ad)

fails = []


def check(n, ok):
    print(("ok   " if ok else "FAIL ") + n, flush=True)
    if not ok:
        fails.append(n)


def run(dev_ver, lock_ver):
    tmp = tempfile.mkdtemp(prefix="alpdevtest-")
    f = os.path.join(tmp, "x.apk")
    open(f, "w").write("apk")
    sha = hashlib.sha256(b"apk").hexdigest()
    dev = {"libinput-dev": {"name": "libinput-dev", "ver": dev_ver, "repo": "community", "C": "Q1x", "sha256": sha, "scripts": []}}
    lock = {"libinput": {"name": "libinput", "ver": lock_ver, "repo": "community", "C": "Q1y", "sha256": "0", "scripts": []}}
    idx = {"libinput-dev": {"deps": ["libinput=" + dev_ver, "so:libc.musl-x86_64.so.1"]}}
    ad.read_devlock = lambda arch: (lock, dev)
    ad.lk.pkginfo = lambda path: {"depend": idx["libinput-dev"]["deps"]}
    ad.lk.apk_path = lambda arch, p: f if p["name"] == "libinput-dev" else os.path.join(tmp, "none.apk")
    ad.lk.extract_one = lambda arch, p: "/x/" + p["name"]
    ad.lk.fetch_pinned = lambda arch, p, lock=None: f
    try:
        return [n for n, _ in ad.trees("x86_64")]
    except SystemExit as e:
        return str(e)


r = run("1.33.0-r0", "1.33.0-r0")
check("matching dev and runtime versions stage", r == ["libinput", "libinput-dev"])
r = run("1.32.0-r0", "1.33.0-r0")
check("stale devlock version is refused", isinstance(r, str) and "out of step" in r and "1.33.0-r0" in r)
sys.exit(1 if fails else 0)
