#!/usr/bin/env python3
"""Track the inputs of a musl userland link that cargo's fingerprint does not see.

A static musl binary embeds libc.a, crt*.o, libunwind.a and compiler-rt builtins from the
clang/lld sysroot (scripts/toolchain), linked through the linker-*/cc-*/ar-* wrappers. Cargo
tracks none of those files: after the sysroot is rebuilt it reports the crate Fresh and keeps
the old binary (the aarch64 sshd of 2026-11-29 survived two later sysroot/toolchain changes).

  sysroot_guard.py hash <arch>      print the input hash
  sysroot_guard.py wipe <arch> [root]   drop every <crate>/target/<triple> whose stamp
                                        (.leandros-sysroot) differs, then write the stamp
  sysroot_guard.py stamp <arch> [root]  stamp dirs without one (new this build)
  sysroot_guard.py check <binary>   exit 1 + message when the binary's target dir stamp differs

stale_check.py imports stale(). Not stamped (never built through build-all) counts as stale.
"""
import hashlib
import os
import shutil
import sys

STAMP = ".leandros-sysroot"
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
SCAN = ("userland", "servers", "lib", "ports")


def lock_key(repo=None):
    """First 12 hex of sha256(ports/alpine/toolchain.lock): the sysroot dir name suffix (env.sh TC_LOCK_KEY)."""
    try:
        with open(os.path.join(repo or REPO, "ports", "alpine", "toolchain.lock"), "rb") as f:
            return hashlib.sha256(f.read()).hexdigest()[:12]
    except OSError:
        return "missing"


def toolchain_root(repo=None):
    """<llvm-musl>/lock-<key>: one sysroot per toolchain.lock, so trees on different locks never share a dir."""
    base = _toolchain_base()
    return os.path.join(base, "lock-" + lock_key(repo)) if base else None


def _toolchain_base():
    t = os.environ.get("LEANDROS_TOOLCHAIN")
    if t:
        return t
    art = os.environ.get("LEANDROS_ARTIFACTS")
    cands = [art] if art else [os.path.join(REPO, "..", "leandros-artifacts"),
                               os.path.expanduser("~/code/leandros-artifacts")]
    for d in cands:
        if d and os.path.isdir(d):
            return os.path.join(os.path.abspath(d), "llvm-musl")
    return None


def _files(arch, repo):
    tc = toolchain_root(repo)
    out = []
    if tc:
        base = os.path.join(tc, arch)
        out.append(os.path.join(base, "stamp"))
        lib = os.path.join(base, "sysroot", "usr", "lib")
        if os.path.isdir(lib):
            out += [os.path.join(lib, f) for f in sorted(os.listdir(lib))
                    if f.endswith((".a", ".o"))]
        for d, _s, fs in os.walk(os.path.join(base, "resource", "lib")):
            out += [os.path.join(d, f) for f in sorted(fs)]
    sc = os.path.join(repo, "scripts")
    for f in sorted(os.listdir(sc)):
        if f.endswith("-musl.sh"):
            out.append(os.path.join(sc, f))
    for f in ("musl-driver.sh", "env.sh", "%s-linux-musl-cc" % arch, "%s-linux-musl-c++" % arch):
        out.append(os.path.join(sc, "toolchain", f))
    out.append(os.path.join(repo, "rust-toolchain.toml"))
    return out


def sysroot_hash(arch, repo=REPO):
    h = hashlib.sha256()
    for p in _files(arch, repo):
        h.update(os.path.basename(p).encode() + b"\0")
        try:
            with open(p, "rb") as f:
                for blk in iter(lambda: f.read(1 << 20), b""):
                    h.update(blk)
        except OSError:
            h.update(b"<missing>")
    return h.hexdigest()[:16]


def _triple_dirs(repo, arch):
    tri = "%s-unknown-linux-musl" % arch
    for top in SCAN:
        for d, dirs, _f in os.walk(os.path.join(repo, top)):
            dirs[:] = [x for x in dirs if x not in (".git", "vendor", "node_modules", "out")]
            if os.path.basename(d) == "target":
                if os.path.isdir(os.path.join(d, tri)):
                    yield os.path.join(d, tri)
                dirs[:] = []


def wipe(arch, repo=REPO):
    want = sysroot_hash(arch, repo)
    n = 0
    for t in _triple_dirs(repo, arch):
        sp = os.path.join(t, STAMP)
        have = open(sp).read().strip() if os.path.isfile(sp) else None
        if have == want:
            continue
        for e in os.listdir(t):
            p = os.path.join(t, e)
            shutil.rmtree(p) if os.path.isdir(p) and not os.path.islink(p) else os.unlink(p)
        open(sp, "w").write(want + "\n")
        n += 1
        print("  sysroot changed (%s -> %s): wiped %s" % (have or "unstamped", want, os.path.relpath(t, repo)))
    print("sysroot_guard %s: %s, %d target dir(s) wiped" % (arch, want, n))


def stamp(arch, repo=REPO):
    """Stamp target dirs that have none (created by this build, so linked with the current sysroot)."""
    want = sysroot_hash(arch, repo)
    for t in _triple_dirs(repo, arch):
        sp = os.path.join(t, STAMP)
        if not os.path.isfile(sp):
            open(sp, "w").write(want + "\n")


def stale(binpath):
    """None when fine or not a musl crate binary, else a message."""
    p = os.path.abspath(binpath)
    if not p.startswith(os.path.realpath(REPO) + os.sep) and not p.startswith(REPO + os.sep):
        return None   # ../brush, ../coreutils, ... are shared checkouts build-all does not stamp
    for arch in ("aarch64", "x86_64"):
        tri = "%s-unknown-linux-musl" % arch
        mark = os.sep + "target" + os.sep + tri + os.sep
        i = p.find(mark)
        if i <= 0 or not os.path.exists(p):
            continue
        sp = os.path.join(p[:i + len(mark) - 1], STAMP)
        want = sysroot_hash(arch)
        have = open(sp).read().strip() if os.path.isfile(sp) else None
        if have != want:
            return ("%s was linked against another musl sysroot/toolchain (stamp %s, now %s): "
                    "rerun ./scripts/build-all.sh (it wipes the target dir)" % (binpath, have or "missing", want))
    return None


if __name__ == "__main__":
    c = sys.argv[1] if len(sys.argv) > 1 else ""
    if c == "hash":
        print(sysroot_hash(sys.argv[2]))
    elif c == "wipe":
        wipe(sys.argv[2], os.path.abspath(sys.argv[3]) if len(sys.argv) > 3 else REPO)
    elif c == "stamp":
        stamp(sys.argv[2], os.path.abspath(sys.argv[3]) if len(sys.argv) > 3 else REPO)
    elif c == "check":
        m = stale(sys.argv[2])
        if m:
            print(m)
            sys.exit(1)
    else:
        sys.exit(__doc__)
