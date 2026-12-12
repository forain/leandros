"""Cheap disk-image copies for the test harnesses."""
import os
import shutil
import subprocess
import sys


# argv prefix for a copy-on-write clone: APFS `/bin/cp -c` on macOS (absolute: Homebrew coreutils gnubin cp shadows it and has no -c), reflink elsewhere
CPC = ["/bin/cp", "-c"] if sys.platform == "darwin" else ["cp", "--reflink=auto", "--sparse=always"]


def clone_file(src, dst):
    """Copy a disk image keeping it cheap: APFS clone / reflink when possible,
    else a sparse copy (a plain copy would turn holes into real blocks)."""
    try:
        os.unlink(dst)
    except OSError:
        pass
    # GNU cp accepts -c (= --preserve=context) and would make a full dense copy, so
    # only use it on macOS.
    clone = ["/bin/cp", "-c", src, dst] if sys.platform == "darwin" else ["cp", "--reflink=always", src, dst]
    for cmd in (clone, ["cp", "--reflink=always", src, dst],
                ["cp", "--sparse=always", src, dst]):
        if subprocess.run(cmd, stderr=subprocess.DEVNULL).returncode == 0:
            return
    shutil.copyfile(src, dst)


def ensure_remote_key(img, key=None):
    """Make root key login work in a cloned image. build-all only embeds
    ~/.ssh/leandros_remote.pub when it exists at build time; a build host
    without the key (the regress box) yields an image sshd refuses
    ("Permission denied (publickey,password)"). Create the key if missing and
    copy its public half into the clone's ESP (::/leandros/authorized_keys).
    With `key` (a path under the run's own temp dir) the key is generated there for this run only, so
    the clone trusts exactly that key and no shared private key is read or copied."""
    key = key or os.path.expanduser(os.environ.get("LEANDROS_REMOTE_KEY", "~/.ssh/leandros_remote"))
    if not os.path.exists(key + ".pub"):
        os.makedirs(os.path.dirname(key), mode=0o700, exist_ok=True)
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "leandros-remote", "-f", key],
                       check=True, stdout=subprocess.DEVNULL)
    esp = f"{img}@@{2048 * 512}"
    subprocess.run(["mmd", "-i", esp, "::/leandros"], stderr=subprocess.DEVNULL)
    subprocess.run(["mcopy", "-o", "-i", esp, key + ".pub", "::/leandros/authorized_keys"], check=True)


# ---- per-run image copies in /tmp: removed when the creating process ends ----
_tracked = set()
_installed = False


def _cleanup():
    for p in list(_tracked):
        try:
            os.unlink(p)
        except OSError:
            pass
        _tracked.discard(p)


def sweep_stale(hours=6):
    """Remove /tmp/leandros-*-{boot,root}-<arch>.img copies older than `hours` that no process holds open
    (fuser must be available, else nothing is removed). Names are per run, so a live run is never matched
    by age + unheld."""
    import glob
    import time
    if shutil.which("fuser") is None:
        return
    for p in glob.glob("/tmp/leandros-*-*-*-*.img"):
        base = os.path.basename(p)
        if not (base.endswith(("-boot-x86_64.img", "-root-x86_64.img", "-boot-aarch64.img", "-root-aarch64.img"))
                and "session" in base):
            continue
        try:
            if time.time() - os.stat(p).st_mtime < hours * 3600:
                continue
            if subprocess.run(["fuser", "-s", p], stderr=subprocess.DEVNULL).returncode == 0:
                continue  # held open by a live process
            os.unlink(p)
        except OSError:
            pass


def track(path):
    """Register a per-run /tmp image copy for deletion at process exit (normal, exception, SIGTERM/SIGINT/SIGHUP).
    Opt out with LEANDROS_KEEP_IMG=1 (or --keep on the command line)."""
    global _installed
    if os.environ.get("LEANDROS_KEEP_IMG") or "--keep" in sys.argv:
        return
    _tracked.add(path)
    if _installed:
        return
    _installed = True
    import atexit
    import signal
    atexit.register(_cleanup)
    for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        try:
            if signal.getsignal(s) in (signal.SIG_DFL, signal.default_int_handler):
                signal.signal(s, lambda n, f: sys.exit(128 + n))
        except (ValueError, OSError):
            pass
    try:
        sweep_stale()
    except Exception:
        pass
