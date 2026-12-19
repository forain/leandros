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
import time

STALE_S = 2 * 3600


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


def guard(var, repo, arch, keep=False, stale_s=STALE_S):
    """Register cleanup for `var` and sweep stale siblings. keep=True (debug) leaves the tree."""
    for g in sorted(set(sweep(repo, arch, stale_s, skip=var))):
        print(f"vartree: swept stale {g}", flush=True)
    if keep:
        return

    atexit.register(remove, var)

    def on_sig(signum, frame):
        subprocess.run(["pkill", "-TERM", "-P", str(os.getpid())], capture_output=True)
        time.sleep(1)
        remove(var)
        remove(var)  # a dying child may have recreated entries
        signal.signal(signum, signal.SIG_DFL)
        os.kill(os.getpid(), signum)

    for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(s, on_sig)
