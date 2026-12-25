"""Landlock ABI 1 with `landlock=on`: /bin/landlocktest on tmpfs and on the root file system.
Landlock is a boot option, so a private image copy is booted with it.
Usage: LEANDROS_RUN_ID=<id> python3 landlocktest.py [aarch64|x86_64]
"""
import imgclone
import os, shutil, subprocess, sys
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
RUN_ID = os.environ.get("LEANDROS_RUN_ID", "")


def drv(*args, timeout=200, env=None):
    try:
        p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                           timeout=timeout, env=env, cwd=REPO)
    except subprocess.TimeoutExpired:
        return 124, f"driver {args[0]} timed out after {timeout}s"
    return p.returncode, p.stdout + p.stderr


def lockdep_word(img):
    """The lockdep= option the image was given: the command line set here replaces it."""
    r = subprocess.run(["mtype", "-i", f"{img}@@{2048 * 512}", "::/limine.conf"], capture_output=True, text=True, errors="replace")
    return next((w for w in r.stdout.split() if w.startswith("lockdep=")), "")


def one(arch, img):
    lockdep = lockdep_word(img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, f"landlock=on {lockdep}".strip()],
                   check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ, LEANDROS_DISK_IMAGE=img)
    drv("stop", timeout=120)
    try:
        rc, o = drv("start", arch, timeout=400, env=env)
        if rc != 0:
            print("FAIL: boot\n" + o[-800:]); return False
        if drv("login", "root", "root", "240", timeout=300)[0] != 0:
            print("FAIL: root login"); return False
        ok = True
        for where in ("/tmp", "/root"):
            rc, o = drv("run", f"/bin/landlocktest {where} on", "500", arch, env=env, timeout=560)
            passed = rc == 0 and "LANDLOCKTEST: PASS" in o
            print(f"{where}:\n" + "\n".join(l for l in o.splitlines() if "FAIL" in l or "SKIP" in l or l.startswith("LANDLOCKTEST")))
            if not passed: print(o[-800:])
            ok = ok and passed
        if lockdep:
            o = drv("run", "grep -E '^lockdep ' /proc/lockdep", "60", arch, env=env, timeout=120)[1]
            print("\n".join(l for l in o.splitlines() if l.startswith("lockdep ")) or "FAIL: no summary in /proc/lockdep")
            ok = ok and any(l.startswith("lockdep ") and not l.startswith("lockdep off") and l.rstrip().endswith("reports 0") for l in o.splitlines())
        return ok
    finally:
        drv("stop", timeout=60)


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    out = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"landlock-{RUN_ID or arch}")
    os.makedirs(out, exist_ok=True)
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    img = os.path.join(out, f"landlock-{arch}.img")
    if os.path.exists(img): os.unlink(img)
    if subprocess.run([*imgclone.CPC, src, img]).returncode != 0:
        shutil.copyfile(src, img)
    ok = one(arch, img)
    print("PASS" if ok else "FAIL")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
