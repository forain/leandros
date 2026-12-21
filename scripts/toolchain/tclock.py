#!/usr/bin/env python3
"""Portable mutual exclusion and pruning for the musl sysroot dirs (macOS has no flock(1)).

  tclock.py run <lockdir> [--timeout S] -- cmd args...   run cmd while holding the mkdir lock <lockdir>
  tclock.py prune <base> <keep-key> [--keep N] [--min-age-h H]
                                  remove old <base>/lock-* sysroot dirs: never keep-key, never the N newest
                                  (default 3), never one touched within H hours (default 24: a build in use
                                  touches its dir through mk-sysroot.sh)

The lock is a directory holding a `pid` file. A lock whose pid is dead (or that has no pid file and is older
than 30 s) is stale: it is removed and taken over. Waiting prints a line every 30 s.
"""
import os
import shutil
import subprocess
import sys
import time


def _alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _stale(lockdir):
    try:
        pid = int(open(os.path.join(lockdir, "pid")).read().strip())
    except (OSError, ValueError):
        try:
            return time.time() - os.stat(lockdir).st_mtime > 30   # owner died between mkdir and pid write
        except OSError:
            return False
    return not _alive(pid)


def acquire(lockdir, timeout=3600, poll=0.2):
    t0 = last = time.time()
    while True:
        try:
            os.mkdir(lockdir)
        except FileExistsError:
            if _stale(lockdir):
                # take over: rename first so two waiters cannot both remove a lock the other just took
                g = "%s.stale.%d" % (lockdir, os.getpid())
                try:
                    os.rename(lockdir, g)
                except OSError:
                    continue
                shutil.rmtree(g, ignore_errors=True)
                print("tclock: removed stale lock %s" % lockdir, file=sys.stderr, flush=True)
                continue
            if time.time() - t0 > timeout:
                raise TimeoutError("tclock: timeout waiting for %s" % lockdir)
            if time.time() - last > 30:
                last = time.time()
                print("tclock: waiting for %s" % lockdir, file=sys.stderr, flush=True)
            time.sleep(poll)
            continue
        with open(os.path.join(lockdir, "pid"), "w") as f:
            f.write("%d\n" % os.getpid())
        return


def release(lockdir):
    shutil.rmtree(lockdir, ignore_errors=True)


def prune(base, keep_key, keep=3, min_age_h=24.0):
    ents = []
    for n in os.listdir(base):
        p = os.path.join(base, n)
        if n.startswith("lock-") and os.path.isdir(p):
            ents.append((os.stat(p).st_mtime, n))
    ents.sort(reverse=True)
    gone = []
    for i, (mt, n) in enumerate(ents):
        if n == "lock-" + keep_key or i < keep or time.time() - mt < min_age_h * 3600:
            continue
        shutil.rmtree(os.path.join(base, n), ignore_errors=True)
        gone.append(n)
    return gone


def main(a):
    if len(a) >= 2 and a[0] == "run":
        lockdir, rest, timeout = a[1], a[2:], 3600
        if rest[:1] == ["--timeout"]:
            timeout, rest = float(rest[1]), rest[2:]
        if rest[:1] == ["--"]:
            rest = rest[1:]
        if not rest:
            sys.exit(__doc__)
        os.makedirs(os.path.dirname(os.path.abspath(lockdir)), exist_ok=True)
        acquire(lockdir, timeout)
        try:
            return subprocess.call(rest)
        finally:
            release(lockdir)
    if len(a) >= 3 and a[0] == "prune":
        keep, age, rest = 3, 24.0, a[3:]
        while rest:
            if rest[0] == "--keep":
                keep = int(rest[1])
            elif rest[0] == "--min-age-h":
                age = float(rest[1])
            rest = rest[2:]
        for n in prune(a[1], a[2], keep, age):
            print("tclock: pruned old sysroot %s" % n)
        return 0
    sys.exit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
