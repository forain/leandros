#!/usr/bin/env python3
"""sysroot-base.py <static sysroot> <shim sysroot> <dest>  -- the base folder of the dynamic musl sysroot, from nothing.

Puts into the new folder <dest> exactly the files scripts/toolchain/dyn/base-files.list names (scripts/alpine-dev.py
copies those into every dynamic sysroot it makes):
  musl: loader, libc.so, crt*.o, lib*.a, headers   from <static sysroot> (scripts/toolchain/mk-sysroot.sh: the musl and
                                                   musl-dev packages of ports/alpine/toolchain.lock)
  usr/lib/libgcc_s.a                               <static sysroot>/usr/lib/libunwind.a: Rust's musl targets link the
                                                   unwinder under that name
  libseat, libudev                                 from <shim sysroot> (ports/input-stack/build-shims.sh)
A line of the list that no file answers is an error, and so is a link whose target is not in <dest>.
scripts/release/inputs.sh calls this; scripts/release/inputs-test.sh tests it.
"""
import glob
import os
import shutil
import sys

LIST = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "toolchain", "dyn", "base-files.list")
UNWINDER = ("usr/lib/libgcc_s.a", "usr/lib/libunwind.a")


def found(top, pat):
    """[(file, path below top)] for one line of the list."""
    if pat.endswith("/"):
        return [(os.path.join(r, f), os.path.relpath(os.path.join(r, f), top))
                for r, ds, fs in os.walk(os.path.join(top, pat))
                for f in fs + [d for d in ds if os.path.islink(os.path.join(r, d))]]
    return [(h, os.path.relpath(h, top)) for h in glob.glob(os.path.join(glob.escape(top), pat))]


def main(a):
    if len(a) != 4:
        sys.exit(__doc__)
    musl, shims, dest = a[1:4]
    os.mkdir(dest)
    missing = []
    for line in open(os.environ.get("LEANDROS_BASE_LIST", LIST)):
        pat = line.split("#")[0].strip()
        if not pat:
            continue
        if pat == UNWINDER[0]:
            hits = [(os.path.join(musl, UNWINDER[1]), pat)] if os.path.isfile(os.path.join(musl, UNWINDER[1])) else []
        else:
            hits = found(shims, pat) or found(musl, pat)
        if not hits:
            missing.append(pat)
        for src, rel in hits:
            dst = os.path.join(dest, rel)
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            if os.path.islink(src):
                os.symlink(os.readlink(src), dst)   # relative links inside a sysroot (libc.so, libseat.so)
            else:
                shutil.copy2(src, dst)
    if missing:
        sys.exit("sysroot-base: no file for: " + " ".join(missing))
    for r, ds, fs in os.walk(dest):
        for f in fs + ds:
            p = os.path.join(r, f)
            if os.path.islink(p) and not os.path.exists(p):
                sys.exit("sysroot-base: %s is a link to %s, which is not there" % (p, os.readlink(p)))


if __name__ == "__main__":
    main(sys.argv)
