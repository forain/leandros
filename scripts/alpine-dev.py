#!/usr/bin/env python3
"""Build-time Alpine -dev packages for the cross sysroot (stdlib only, no container).

  alpine-dev.py lock  <arch>              resolve ports/alpine/devworld -> ports/alpine/<arch>.devlock
  alpine-dev.py stage <arch> <dest>       extract the -dev packages + their locked runtime packages into <dest>
  alpine-dev.py sysroot <arch>            print the folder that holds sysroot-<arch> for these packages, made when missing

The runtime half is the very package ports/alpine/<arch>.lock ships in the image, so the
libraries consumers link against are byte-identical to the image's. The -dev half is pinned
(sha256) in <arch>.devlock, which must name the same release and the same version as the lock.

A sysroot is made once, from nothing, and never changed again: the base files (scripts/toolchain/dyn/base-files.list) and
the packages. Its folder is named by a hash of both, so trees with different locks do not see each other's files and no
file of an older package version stays behind. Folders nobody asked for in SYSROOT_DAYS days are removed.
"""
import glob
import hashlib
import importlib.util
import os
import re
import shutil
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("alpine_lock", os.path.join(HERE, "alpine-lock.py"))
lk = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(lk)

BASE_LIST = os.path.join(HERE, "toolchain", "dyn", "base-files.list")
SYSROOT_RECIPE = "1"      # goes up when the way a sysroot is put together changes
SYSROOT_DAYS = 30
SKIP_TOP = ("usr/share/man", "usr/share/doc", "usr/share/aclocal", "usr/share/bash-completion", "usr/share/info")


def devlock_path(arch):
    return os.path.join(lk.ADIR, arch + ".devlock")


def bases(p):
    return [d.split("=")[0] for d in p["deps"] if re.match(r"^[a-z0-9][\w.+-]*=", d) and not d.startswith(("so:", "pc:", "cmd:"))]


def out_of_step(n, ver, q, lock):
    """Locked runtime packages the -dev package n (at ver) pairs with that sit at another version."""
    return [(b, lock[b]["ver"]) for b in bases(q) if b in lock and lock[b]["ver"] != ver]


def dev_entries(arch, lock, idx, old=None, behind=None):
    """{name: pin} of ports/alpine/devworld for the index `idx`. A -dev package whose base package is locked at another
    version is an error, unless `old` (the current devlock) still has it: then the old pin stays and its name goes into
    `behind` (our own package is behind Alpine's)."""
    out = {}
    for n in lk.read_list(os.path.join(lk.ADIR, "devworld")):
        q = idx.get(n) or lk.die("devworld package %s is not in the index" % n)
        off = out_of_step(n, q["ver"], q, lock)
        if off and old is not None and n in old:
            behind.append("%s %s: Alpine has %s %s, locked %s %s" % (n, old[n]["ver"], n, q["ver"], off[0][0], off[0][1]))
            out[n] = old[n]
            continue
        if old is not None and n in old and old[n]["ver"] == q["ver"] and old[n]["C"] == q["C"]:
            out[n] = old[n]                       # same version, same hash: the entry stays
            continue
        for b, v in off:
            lk.die("%s %s is out of step with locked %s %s; refresh the lock" % (n, q["ver"], b, v))
        e = {"name": n, "ver": q["ver"], "repo": q["repo"], "C": q["C"], "sha256": "", "scripts": []}
        f, e["scripts"] = lk.fetch_listed(arch, e)
        e["sha256"] = lk.sha256_file(f)
        if e["scripts"]:
            lk.die("%s has maintainer scripts" % n)
        out[n] = e
    return out


def write_devlock(arch, out):
    text = "# release %s\n# build-time -dev packages for the cross sysroot; scripts/alpine-dev.py lock\n" % lk.REL
    for n in sorted(out):
        p = out[n]
        text += "pkg %s %s %s %s %s -\n" % (n, p["ver"], p["repo"], p["C"], p["sha256"])
    try:
        if open(devlock_path(arch)).read() == text:
            return                    # same versions and hashes: the file stays as it is
    except OSError:
        pass
    with open(devlock_path(arch), "w") as f:
        f.write(text)


def cmd_lock(arch):
    lock, _, _ = lk.read_lock(arch)
    out = dev_entries(arch, lock, lk.load_index(arch, True))
    write_devlock(arch, out)
    print("%s: %d -dev packages" % (arch, len(out)))


def read_devlock(arch):
    lock, _, _ = lk.read_lock(arch)
    if lk.lock_release(arch) not in open(devlock_path(arch)).readline():
        sys.exit("alpine-dev: %s is for another release than the lock; run alpine-dev.py lock %s" % (devlock_path(arch), arch))
    dev = {}
    for line in open(devlock_path(arch)):
        t = line.split()
        if t and t[0] == "pkg":
            dev[t[1]] = {"name": t[1], "ver": t[2], "repo": t[3], "C": t[4], "sha256": t[5], "scripts": []}
    return lock, dev


def wanted(arch):
    """{name: pin} : the -dev packages and the locked runtime packages they pair with."""
    lock, dev = read_devlock(arch)
    want = {}
    for n, p in dev.items():
        f = lk.fetch_pinned(arch, p, arch + ".devlock")
        want[n] = p
        q = {"deps": lk.pkginfo(f).get("depend", [])}   # the pinned package's own metadata, not today's index
        for b, v in out_of_step(n, p["ver"], q, lock):   # a stale devlock must not stage headers of another version than the image's libraries
            sys.exit("alpine-dev: %s %s in %s is out of step with locked %s %s; run alpine-dev.py lock %s" % (n, p["ver"], devlock_path(arch), b, v, arch))
        for b in bases(q):
            if b in lock:
                want[b] = lock[b]
    return want


def extracted(arch, want):
    """[(pkg, extracted dir)]"""
    for n in sorted(want):  # the runtime halves are fetched the same way the image does it
        lk.fetch_pinned(arch, want[n])
    return [(n, lk.extract_one(arch, want[n])) for n in sorted(want)]


def trees(arch):
    return extracted(arch, wanted(arch))


def stage(found, dest):
    """Copy the trees `found` into the empty folder dest."""
    for n, d in found:
        for r, ds, fs in os.walk(d):
            rel = os.path.relpath(r, d)
            if rel != "." and any(rel == s or rel.startswith(s + "/") for s in SKIP_TOP):
                ds[:] = []
                continue
            os.makedirs(os.path.join(dest, rel), exist_ok=True)
            for fn in fs + [x for x in ds if os.path.islink(os.path.join(r, x))]:
                if fn == ".done":
                    continue
                src, dst = os.path.join(r, fn), os.path.join(dest, rel, fn)
                if os.path.lexists(dst):
                    os.unlink(dst)
                if os.path.islink(src):
                    os.symlink(os.readlink(src), dst)
                else:
                    shutil.copy2(src, dst)
                    os.chmod(dst, 0o644 if not os.access(src, os.X_OK) else 0o755)
    for r, ds, fs in os.walk(dest):  # a -dev symlink whose runtime half is not wanted (libxkbcommon-x11.so)
        for fn in fs + ds:
            p = os.path.join(r, fn)
            if os.path.islink(p) and not os.path.exists(p):
                os.unlink(p)


def cmd_stage(arch, dest):
    shutil.rmtree(dest, ignore_errors=True)
    os.makedirs(dest)
    stage(trees(arch), dest)
    print("staged %s into %s" % (arch, dest))


def base_files(top):
    """Paths below `top` that base-files.list names, sorted."""
    out = set()
    for pat in lk.read_list(BASE_LIST) or sys.exit("alpine-dev: no %s" % BASE_LIST):
        if pat.endswith("/"):
            hits = [os.path.join(r, f) for r, ds, fs in os.walk(os.path.join(top, pat))
                    for f in fs + [d for d in ds if os.path.islink(os.path.join(r, d))]]
        else:
            hits = glob.glob(os.path.join(glob.escape(top), pat))
        if not hits:
            sys.exit("alpine-dev: %s has no %s (%s)" % (top, pat, BASE_LIST))
        out.update(os.path.relpath(h, top) for h in hits)
    return sorted(out)


def copy_entry(src, dst):
    if os.path.islink(src):
        os.symlink(os.readlink(src), dst)
    else:
        shutil.copy2(src, dst)


def sysroot_key(arch, base, files, want):
    h = hashlib.sha256(("recipe %s %s\n" % (SYSROOT_RECIPE, arch)).encode())
    for f in files:
        p = os.path.join(base, f)
        h.update(("%s %s\n" % (f, "-> " + os.readlink(p) if os.path.islink(p) else lk.sha256_file(p))).encode())
    for n in sorted(want):
        h.update(("%s %s\n" % (n, want[n]["sha256"])).encode())
    return h.hexdigest()[:16]


def prune(top, keep):
    """Remove sysroots, and the leftovers of builds that were stopped, that nobody asked for in SYSROOT_DAYS days."""
    for n in os.listdir(top):
        d = os.path.join(top, n)
        try:
            if d != keep and time.time() - os.stat(d).st_mtime > SYSROOT_DAYS * 86400:
                gone = tempfile.mkdtemp(prefix=".old-", dir=top)
                os.rename(d, os.path.join(gone, n))   # gone at once for everybody who looks for it
                shutil.rmtree(gone, ignore_errors=True)
        except OSError:
            pass                                  # another build was faster


def cmd_sysroot(arch):
    """Print the folder F of these packages; F/sysroot-<arch> is the sysroot (F is what DYN_S3 of the dyn wrappers names)."""
    art = os.environ.get("LEANDROS_ARTIFACTS") or os.path.expanduser("~/code/leandros-artifacts")
    base = os.path.join(art, "m3-gl-stack", "sysroot-" + arch)
    if not os.path.isdir(base):
        sys.exit("alpine-dev: no %s: the base files of the dynamic sysroot are taken from there" % base)
    files, want = base_files(base), wanted(arch)
    top = os.path.join(art, "m3-gl-stack", "sysroots")
    dest = os.path.join(top, "%s-%s" % (arch, sysroot_key(arch, base, files, want)))
    if not os.path.isdir(dest):
        os.makedirs(top, exist_ok=True)
        tmp = tempfile.mkdtemp(prefix=".new-", dir=top)
        try:
            root = os.path.join(tmp, "sysroot-" + arch)
            os.mkdir(root)
            stage(extracted(arch, want), root)
            for f in files:
                p = os.path.join(root, f)
                if not os.path.lexists(p):        # a package's file wins
                    os.makedirs(os.path.dirname(p), exist_ok=True)
                    copy_entry(os.path.join(base, f), p)
            os.chmod(tmp, 0o755)
            try:
                os.rename(tmp, dest)
                print("alpine-dev: made %s" % dest, file=sys.stderr)
            except OSError:
                if not os.path.isdir(dest):       # else another build made the same one meanwhile
                    raise
        finally:
            shutil.rmtree(tmp, ignore_errors=True)
        prune(top, dest)
    os.utime(dest)                                # in use: see prune()
    print(dest)


def main(a):
    if len(a) >= 3 and a[1] == "lock" and a[2] in lk.ARCHS:
        lk.read_lock(a[2])
        return cmd_lock(a[2])
    if len(a) >= 4 and a[1] == "stage" and a[2] in lk.ARCHS:
        lk.read_lock(a[2])
        return cmd_stage(a[2], a[3])
    if len(a) >= 3 and a[1] == "sysroot" and a[2] in lk.ARCHS:
        lk.read_lock(a[2])
        return cmd_sysroot(a[2])
    sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
