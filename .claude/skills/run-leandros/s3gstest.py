"""The user's GS base over a suspend (x86_64): `pthreadtest s3gs`, first with pm_test=core, then through a real S3 with an RTC
alarm. Own boot of a private image copy with `nosmp pm.s3=1`.
Usage: LEANDROS_RUN_ID=<id> python3 s3gstest.py [x86_64]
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


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    if arch != "x86_64":
        print("SKIP: x86_64 only"); return 0
    out = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"s3gs-{RUN_ID or arch}")
    os.makedirs(out, exist_ok=True)
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    img = os.path.join(out, f"s3gs-{arch}.img")
    if os.path.exists(img): os.unlink(img)
    if subprocess.run([*imgclone.CPC, src, img]).returncode != 0:
        shutil.copyfile(src, img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, "nosmp pm.s3=1"],
                   check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ, LEANDROS_DISK_IMAGE=img)
    ok = True
    drv("stop", timeout=120)
    try:
        rc, o = drv("start", arch, timeout=400, env=env)
        if rc != 0:
            print("FAIL: boot\n" + o[-800:]); ok = False
        elif drv("login", "root", "root", "240", timeout=300)[0] != 0:
            print("FAIL: root login"); ok = False
        else:
            for level in ("core", "none"):
                rc, o = drv("run", f"/bin/pthreadtest s3gs {level}", "120", arch, env=env, timeout=180)
                good = rc == 0 and "gs_over_suspend: PASS" in o
                print(f"pm_test={level}: {'ok' if good else o.strip()[-400:]}")
                ok = ok and good
    finally:
        drv("stop", timeout=60)
    print("PASS" if ok else "FAIL")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
