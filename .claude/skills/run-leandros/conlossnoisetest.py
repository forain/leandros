#!/usr/bin/env python3
"""conlossnoisetest.py -- conlosstest with kernel diagnostic lines printed during the flood
(lane x86splice). A background loop of fsyncs (the long [fsync] summary line) and forks
([FORK] lines) runs next to /bin/conloss; the same lossless + no-splice checks apply.
Own boot with `fsync.console=1` (the summary is kernel-log-only by default). Reports how many kernel lines landed inside the flood (a run with none proves nothing)."""
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402
import conlosstest  # noqa: E402

_orig = driver.serial_run
NOISE = ("(i=0; while [ $i -lt 400 ]; do dd if=/dev/zero of=/home/.cn bs=4k count=1 conv=fsync 2>/dev/null; "
         "/bin/true; i=$((i+1)); done; rm -f /home/.cn) &")


def run(cmd, *a, **k):
    if cmd.startswith("/bin/conloss"):
        cmd = f"{NOISE} {cmd}; wait"
    return _orig(cmd, *a, **k)


driver.serial_run = run
conlosstest.NOISE = True
_seg = conlosstest.segment


def seg(buf):
    s = _seg(buf)
    if s:
        k = len(re.findall(rb"(?m)^\[ *\d+\.\d+\] ", s))
        print(f"  kernel lines inside the flood: {k}")
    return s


conlosstest.segment = seg


def boot():
    """Own VM on a clone of the image with `fsync.console=1`; returns (rc, env updates)."""
    import imgclone
    repo = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
    arch = os.environ.get("LEANDROS_TEST_ARCH") or next((a for a in sys.argv[1:] if a in ("x86_64", "aarch64")), None) or "x86_64"
    run_id = os.environ.get("LEANDROS_RUN_ID", "")
    out = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"conlossnoise-{run_id or arch}")
    os.makedirs(out, exist_ok=True)
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(repo, f"leandros-limine-{arch}.img")
    img = os.path.join(out, f"conlossnoise-{arch}.img")
    if os.path.exists(img):
        os.unlink(img)
    if subprocess.run([*imgclone.CPC, src, img], stderr=subprocess.DEVNULL).returncode != 0:
        shutil.copyfile(src, img)
    subprocess.run([os.path.join(repo, "scripts", "set-image-cmdline.sh"), img, "fsync.console=1"],
                   check=True, stdout=subprocess.DEVNULL)
    os.environ["LEANDROS_DISK_IMAGE"] = img
    drv = [sys.executable, os.path.join(HERE, "driver.py")]
    subprocess.run(drv + ["stop"], capture_output=True, timeout=120, cwd=repo)
    p = subprocess.run(drv + ["start", arch], capture_output=True, text=True, errors="replace", timeout=400, cwd=repo)
    if p.returncode != 0:
        print("FAIL: boot\n" + (p.stdout + p.stderr)[-800:])
        return 1, drv, repo
    p = subprocess.run(drv + ["login", "root", "root", "240"], capture_output=True, text=True, errors="replace", timeout=300, cwd=repo)
    if p.returncode != 0:
        print("FAIL: root login")
        return 1, drv, repo
    return 0, drv, repo


rc, _drv, _repo = boot()
if rc == 0:
    try:
        rc = conlosstest.main()
    finally:
        subprocess.run(_drv + ["stop"], capture_output=True, timeout=60, cwd=_repo)
sys.exit(rc)
