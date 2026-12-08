"""Refuse to pack a cargo-built binary that is older than its sources.

A userland binary under <crate>/target/<triple>/release/ that was built before the newest
source file of its crate (or of a path dependency of it) was last changed is stale: the
build skipped it or failed quietly, and shipping it puts old code on the target.
LEANDROS_ALLOW_STALE=1 downgrades the error to a warning.

Used by scripts/mkfs-f2fs-populated.py (so card prep and `remote.py pi-sync`, which runs it
for the manifest, both stop). Host test: scripts/stale_check_test.py.
"""
import os
import re
import sys

_PATH_DEP = re.compile(r'path\s*=\s*"([^"]+)"')


def crate_root(binpath):
    """<crate> for <crate>/target/<triple>/release/<bin>, else None."""
    p = os.path.abspath(binpath)
    i = p.find(os.sep + "target" + os.sep)
    if i <= 0:
        return None
    ct = os.path.join(p[:i], "Cargo.toml")
    if not os.path.isfile(ct):
        return None
    try:
        if re.search(r"^\[workspace\]", open(ct).read(), re.M):
            return None          # a workspace shares one target/: no single crate to compare against
    except OSError:
        return None
    return p[:i]


def _newest(root, seen):
    """Newest (mtime, path) over the crate's files (target/ and .git excluded) and its path deps."""
    root = os.path.realpath(root)
    if root in seen:
        return (0, "")
    seen.add(root)
    best = (0, "")
    deps = []
    for d, dirs, files in os.walk(root):
        dirs[:] = [x for x in dirs if x not in ("target", ".git")]
        for f in files:
            if not (f.endswith(".rs") or f in ("Cargo.toml", "Cargo.lock")):
                continue
            fp = os.path.join(d, f)
            try:
                m = os.stat(fp).st_mtime
            except OSError:
                continue
            if m > best[0]:
                best = (m, fp)
            if f == "Cargo.toml":
                try:
                    txt = open(fp).read()
                except OSError:
                    continue
                for rel in _PATH_DEP.findall(txt):
                    dp = os.path.normpath(os.path.join(d, rel))
                    if os.path.isdir(dp) and not dp.startswith(root + os.sep):
                        deps.append(dp)
    for dp in deps:
        n = _newest(dp, seen)
        if n[0] > best[0]:
            best = n
    return best


def _sysroot_stale(binpath):
    """musl binary whose target dir was not stamped with the current sysroot hash."""
    if os.environ.get("LEANDROS_STALE_NO_SYSROOT") == "1":
        return None
    sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "toolchain"))
    try:
        import sysroot_guard
    except ImportError:
        return None
    return sysroot_guard.stale(binpath)


def stale(binpath):
    """None when fine (or not a crate binary), else a message."""
    m = _sysroot_stale(binpath)
    if m:
        return m
    root = crate_root(binpath)
    if root is None or not os.path.exists(binpath):
        return None
    bm = os.stat(binpath).st_mtime
    nm, np_ = _newest(root, set())
    if nm > bm + 2:
        return (f"{binpath} is older than {np_} by {int(nm - bm)} s: not rebuilt after its "
                f"source changed (rebuild it, e.g. its build.sh)")
    return None


def check_all(paths, allow=None):
    """Raise SystemExit listing every stale binary in paths (warn if allowed)."""
    if allow is None:
        allow = os.environ.get("LEANDROS_ALLOW_STALE") == "1"
    bad = [m for m in (stale(p) for p in dict.fromkeys(paths)) if m]
    if not bad:
        return
    msg = "stale binaries refused:\n  " + "\n  ".join(bad)
    if allow:
        print("WARNING (LEANDROS_ALLOW_STALE=1): " + msg)
        return
    raise SystemExit(msg)
