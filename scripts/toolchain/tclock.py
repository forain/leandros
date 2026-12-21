#!/usr/bin/env python3
"""Portable mutual exclusion and pruning for the musl sysroot dirs (macOS has no flock(1)).

  tclock.py run <lockfile> [--timeout S] -- cmd args...   run cmd while holding an flock on <lockfile>
  tclock.py prune <base> <keep-key> [--keep N] [--min-age-h H]
                                  remove old <base>/lock-* sysroot dirs: never keep-key, never the N newest
                                  (default 3), never one touched within H hours (default 72; check.sh touches
                                  the dir of every toolchain that passes), never one whose build lock
                                  <base>/.mk-<key>.lock is held

The lock is fcntl.flock on a lock file that is never removed: the kernel releases it when the holder dies
(SIGKILL included), so there is no stale-lock logic and no takeover race. The command runs in its
own process group (tclock itself stays in the caller's group) and inherits the locked descriptor: when the
holder dies the lock stays held until the command's processes are gone. A normal exit, a signal (SIGINT, SIGTERM,
SIGHUP: the signal is re-raised with its default action afterwards so the calling shell aborts) or the death of the
holder's parent kills the command's whole group, leftover grandchildren included.
Waiting prints a line every 30 s.
"""
import fcntl
import os
import shutil
import signal
import subprocess
import sys
import time


def acquire(lockfile, timeout=3600, poll=0.2):
    """Open lockfile and take its exclusive flock; returns the open fd (the lock lives as long as it is open)."""
    fd = os.open(lockfile, os.O_RDWR | os.O_CREAT, 0o644)
    t0 = last = time.time()
    while True:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return fd
        except OSError:
            if time.time() - t0 > timeout:
                os.close(fd)
                raise TimeoutError("tclock: timeout waiting for %s" % lockfile)
            if time.time() - last > 30:
                last = time.time()
                print("tclock: waiting for %s" % lockfile, file=sys.stderr, flush=True)
            time.sleep(poll)


def release(fd):
    os.close(fd)


def held(lockfile):
    """True when some process holds the flock on lockfile."""
    try:
        fd = os.open(lockfile, os.O_RDONLY)
    except OSError:
        return False
    try:
        fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
        return False
    except OSError:
        return True
    finally:
        os.close(fd)


def run(lockfile, cmd, timeout=3600):
    fd = acquire(lockfile, timeout)
    ppid = os.getppid()
    state = {"pg": None}

    def killgrp():
        pg = state["pg"]
        if pg is None or pg == os.getpgrp():   # never signal our own (the caller's) group
            return
        for sg in (signal.SIGTERM, signal.SIGKILL):
            try:
                os.killpg(pg, sg)
            except OSError:
                pass
            if sg == signal.SIGTERM:
                time.sleep(0.3)

    def on_signal(sig, _frame):
        killgrp()
        signal.signal(sig, signal.SIG_DFL)
        os.kill(os.getpid(), sig)   # die by the same signal so the parent shell aborts too
        time.sleep(5)
        os._exit(128 + sig)

    for sg in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sg, on_signal)
    os.set_inheritable(fd, True)   # the command keeps the lock if this process is killed
    # tclock stays in the caller's process group (so Ctrl-C and group signals reach it); only the command
    # gets a new group of its own, which one killpg ends. Failure to create the group aborts.
    if sys.version_info >= (3, 11):
        p = subprocess.Popen(cmd, pass_fds=(fd,), process_group=0)
    else:
        p = subprocess.Popen(cmd, pass_fds=(fd,), preexec_fn=os.setpgrp)
    state["pg"] = p.pid
    try:
        while True:
            try:
                return p.wait(timeout=0.5)
            except subprocess.TimeoutExpired:
                if os.getppid() != ppid:   # whoever started us is gone
                    on_signal(signal.SIGTERM, None)
    finally:
        killgrp_hard = state["pg"]
        try:
            os.killpg(killgrp_hard, signal.SIGKILL)   # leftover grandchildren would keep the lock fd
        except OSError:
            pass
        release(fd)


def prune(base, keep_key, keep=3, min_age_h=72.0):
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
        if held(os.path.join(base, ".mk-%s.lock" % n[5:])):   # a build holds this sysroot's lock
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
        return run(lockdir, rest, timeout)
    if len(a) >= 3 and a[0] == "prune":
        keep, age, rest = 3, 72.0, a[3:]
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
