#!/usr/bin/env python3
"""Host test (no network): alpine-dev.py stage/trees refuses a -dev package whose version differs from the
image lock's runtime package (libinput-dev 1.32.0 against locked libinput 1.33.0), and accepts a matching one. A sysroot
holds the base files and the packages and nothing else, has a folder of its own per content, and goes when unused.

Usage: python3 scripts/alpine_dev_test.py
"""
import hashlib
import importlib.util
import io
import os
import shutil
import sys
import tempfile
import time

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


# -- sysroot ------------------------------------------------------------------
art = tempfile.mkdtemp(prefix="alpdevtest-art-")
os.environ["LEANDROS_ARTIFACTS"] = art


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(text)


base = os.path.join(art, "m3-gl-stack", "sysroot-x86_64")
write(base + "/usr/lib/libc.so", "libc")
write(base + "/usr/lib/libz.so.1.3", "z")
os.symlink("libz.so.1.3", base + "/usr/lib/libz.so.1")
write(base + "/usr/include/sys/types.h", "types")
write(base + "/usr/include/a.h", "a.h by hand")
write(base + "/usr/lib/libold.so.60", "left by an old package")
write(art + "/list", "# base\nusr/lib/libc.so\nusr/lib/libz.so*\nusr/include/sys/\nusr/include/a.h\n")
ad.BASE_LIST = art + "/list"


def sysroot(ver):
    """Path of the sysroot for liba-dev at `ver`, whose files are liba.so.<ver> and a.h."""
    x = os.path.join(art, "x", ver)
    write(x + "/usr/lib/liba.so." + ver, "a " + ver)
    write(x + "/usr/include/a.h", "a.h of " + ver)
    if not os.path.lexists(x + "/usr/lib/libnone.so"):
        os.symlink("libnone.so.1", x + "/usr/lib/libnone.so")
    ad.wanted = lambda arch: {"liba-dev": {"name": "liba-dev", "sha256": "sha-" + ver}}
    ad.lk.extract_one = lambda arch, p: x
    out, sys.stdout = sys.stdout, io.StringIO()
    try:
        ad.cmd_sysroot("x86_64")
        return sys.stdout.getvalue().strip() + "/sysroot-x86_64"
    finally:
        sys.stdout = out


def files(top):
    return sorted(os.path.relpath(os.path.join(r, f), top) for r, _, fs in os.walk(top) for f in fs)


one = sysroot("1")
check("a sysroot holds the base files and the packages only", files(one) == [
    "usr/include/a.h", "usr/include/sys/types.h", "usr/lib/liba.so.1", "usr/lib/libc.so", "usr/lib/libz.so.1", "usr/lib/libz.so.1.3"])
check("a package's file wins over the base file", open(one + "/usr/include/a.h").read() == "a.h of 1")
check("a base link stays a link", os.readlink(one + "/usr/lib/libz.so.1") == "libz.so.1.3")
ino = os.stat(one).st_ino
check("the same packages give the same folder, not made again", sysroot("1") == one and os.stat(one).st_ino == ino)
two = sysroot("2")
check("other packages give another folder without old files", two != one and "usr/lib/liba.so.2" in files(two) and "usr/lib/liba.so.1" not in files(two))
check("the first folder is unchanged", "usr/lib/liba.so.1" in files(one) and "usr/lib/liba.so.2" not in files(one))
old = time.time() - (ad.SYSROOT_DAYS + 1) * 86400
os.utime(os.path.dirname(one), (old, old))
three = sysroot("3")
check("an unused folder is removed when a new one is made, a used one stays", not os.path.exists(one) and os.path.exists(two) and os.path.exists(three))
write(base + "/usr/lib/libc.so", "libc 2")
check("a changed base file gives another folder", sysroot("3") != three)
write(art + "/list", "usr/lib/libmissing.so\n")
try:
    sysroot("3")
    check("a base file that is not there is an error", False)
except SystemExit as e:
    check("a base file that is not there is an error", "libmissing.so" in str(e))
top = os.path.join(art, "m3-gl-stack", "sysroots")
check("no unfinished folders are left", not [n for n in os.listdir(top) if n.startswith(".")])
shutil.rmtree(art)
sys.exit(1 if fails else 0)
