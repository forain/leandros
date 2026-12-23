"""A disk that does not answer must not stop the tasks queued on the CPU that waits for it.
The holder of the virtio-blk lock keeps its CPU with preemption off until the request is done. On a
busy machine the tasks in that CPU's queue waited just as long: killmt and futextest failed on test
machines with a slow card whenever one request took seconds.
Boots a private image copy with virtio_blk.inject_every=K:2000 (every K-th request answers 2 s late) and
runs `schedstress short heldcpu`: two spinning threads per CPU beside a thread that writes and syncs.
Checks: requests were delayed while it ran, and no spinner stood still for a second. Without the fix
(sched HELD_CPUS) one of them stands still for the whole 2 s.
Usage: LEANDROS_RUN_ID=<id> python3 heldcputest.py [aarch64|x86_64]
"""
import imgclone
import os, re, shutil, subprocess, sys, tempfile
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
CMDLINE = f"virtio_blk.inject_every={os.environ.get('HELDCPU_EVERY', '150')}:2000 virtio_blk.slow_ms=60000"


def drv(*args, timeout=200, env=None):
    try:
        p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                           timeout=timeout, env=env, cwd=REPO)
    except subprocess.TimeoutExpired:
        return 124, f"driver {args[0]} timed out after {timeout}s"
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    tmp = tempfile.mkdtemp(prefix="heldcpu-")
    img = os.path.join(tmp, "boot.img")
    fails = []

    def check(name, ok, detail=""):
        print(f"heldcpu_{name}: {'PASS' if ok else 'FAIL'}" + (f" ({detail})" if detail and not ok else ""))
        if not ok:
            fails.append(name)

    try:
        imgclone.clone_file(os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img"), img)
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, CMDLINE], check=True, stdout=subprocess.DEVNULL)
        env = dict(os.environ, LEANDROS_DISK_IMAGE=img)
        drv("stop", timeout=120, env=env)
        rc, out = drv("start", arch, timeout=600, env=env)
        check("boot", rc == 0, out[-400:])
        if rc == 0:
            rc, out = drv("login", "root", "root", "240", timeout=400, env=env)
            check("login", rc == 0, out[-300:])
        if rc == 0:
            rc, out = drv("run", "/bin/schedstress short heldcpu; echo rc=$?; grep -o 'held_pulls [0-9]*' /proc/rqhold", "120", arch, timeout=200, env=env)
            print("\n".join(l for l in out.splitlines() if "heldcpu" in l or "held_pulls" in l))
            m = re.search(r"slowest (\d+) ms", out)
            check("disk_was_slow", bool(m) and int(m.group(1)) >= 1500, "no request was delayed: lower HELDCPU_EVERY")
            check("tasks_kept_running", "rc=0" in out and "heldcpu: PASS" in out, out[-400:])
    finally:
        drv("stop", timeout=60, env=dict(os.environ, LEANDROS_DISK_IMAGE=img))
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"heldcputest {arch}: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
