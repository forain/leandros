"""vartree - lifetime guard for the private variant tree a module test builds next to the repo (`<tree>-<tag>-<arch>-<pid>`).

guard() removes the tree at exit, on SIGTERM/SIGINT/SIGHUP (children killed first, then re-raised) and sweeps stale siblings
of dead pids (untouched > STALE_S) at start. A killed/timed-out test used to leak 22-32 GB each.
"""
import atexit
import glob
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time

STALE_S = 2 * 3600
BEAT_S = 60
LOG_NAMES = ("kmodsuite-build.log", "build.log")   # what the variant build of fsabi/kmodsuite/fsmod/ovlmod/fusemod writes


def _log(var):
    for n in LOG_NAMES:
        p = os.path.join(var, n)
        if os.path.isfile(p):
            return p
    return None


def log_tail(var, n=40):
    """Last n lines of the variant build log ('' when there is none)."""
    p = _log(var)
    if not p:
        return ""
    try:
        with open(p, "rb") as f:
            f.seek(0, os.SEEK_END)
            f.seek(max(0, f.tell() - 65536))
            return b"\n".join(f.read().splitlines()[-n:]).decode("utf-8", "replace")
    except OSError:
        return ""


def heartbeat(var, period=BEAT_S, out=None):
    """Print one progress line every `period` s (log size, age of the last write, last log line) until exit, so a
    timeout shows where the variant build hung. Daemon thread. Returns the stop Event."""
    stop = threading.Event()
    t0 = time.time()
    out = out or sys.stdout

    def run():
        while not stop.wait(period):
            p = _log(var)
            if p:
                try:
                    st = os.stat(p)
                    last = (log_tail(var, 1).strip() or "-")[:160]
                    msg = f"log {st.st_size} B, last write {int(time.time() - st.st_mtime)} s ago, last line: {last}"
                except OSError:
                    msg = "log unreadable"
            else:
                msg = "no build log yet"
            print(f"vartree: [{int(time.time() - t0)} s] variant build {os.path.basename(var)}: {msg}", file=out, flush=True)

    threading.Thread(target=run, daemon=True).start()
    return stop


def _alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def sweep(repo, arch, stale_s=STALE_S, skip=None):
    """Remove `<repo>-*var-<arch>-<pid>` dirs whose pid is dead and that were untouched for stale_s. Returns the removed list."""
    gone = []
    for p in glob.glob(glob.escape(repo) + f"-*var-{arch}-*"):
        m = re.fullmatch(re.escape(repo) + r"-[A-Za-z0-9_]*var-" + re.escape(arch) + r"-(\d+)", p)
        if not m or p == skip or not os.path.isdir(p) or _alive(int(m.group(1))):
            continue
        try:
            if time.time() - os.stat(p).st_mtime < stale_s:
                continue
        except OSError:
            continue
        shutil.rmtree(p, ignore_errors=True)
        gone.append(p)
    return gone


def remove(var):
    shutil.rmtree(var, ignore_errors=True)


def guard(var, repo, arch, keep=False, stale_s=STALE_S, beat_s=BEAT_S):
    """Register cleanup for `var` and sweep stale siblings. keep=True (debug) leaves the tree."""
    for g in sorted(set(sweep(repo, arch, stale_s, skip=var))):
        print(f"vartree: swept stale {g}", flush=True)
    if keep:
        return

    atexit.register(remove, var)

    heartbeat(var, beat_s)

    def on_sig(signum, frame):
        t = log_tail(var)
        if t:
            print(f"vartree: signal {signum}, last 40 lines of the variant build log:\n{t}", flush=True)
        subprocess.run(["pkill", "-TERM", "-P", str(os.getpid())], capture_output=True)
        time.sleep(1)
        remove(var)
        remove(var)  # a dying child may have recreated entries
        signal.signal(signum, signal.SIG_DFL)
        os.kill(os.getpid(), signum)

    for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(s, on_sig)
