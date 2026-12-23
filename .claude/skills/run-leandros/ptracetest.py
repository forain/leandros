"""ptrace(2) under each yama.ptrace_scope: `exectest ptrace <scope>`.
The scope is a boot option, so a private image copy is booted once for each: 1 (refusals and what strace and gdb need), 0 (the same
without the rule about descendants), 2 (root only) and 3 (nobody).
Usage: LEANDROS_RUN_ID=<id> python3 ptracetest.py [aarch64|x86_64]    PTRACE_SCOPES=1 for some of them
"""
import imgclone
import os, shutil, subprocess, sys
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
RUN_ID = os.environ.get("LEANDROS_RUN_ID", "")


BAD = []   # the cases that failed, again at the end: a report shows the last lines only


def drv(*args, timeout=200, env=None):
    try:
        p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                           timeout=timeout, env=env, cwd=REPO)
    except subprocess.TimeoutExpired:
        return 124, f"driver {args[0]} timed out after {timeout}s"
    return p.returncode, p.stdout + p.stderr


def one(arch, img, scope):
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, f"yama.ptrace_scope={scope}"],
                   check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ, LEANDROS_DISK_IMAGE=img)
    drv("stop", timeout=120)
    try:
        rc, o = drv("start", arch, timeout=400, env=env)
        if rc != 0:
            print(f"FAIL: scope {scope}: boot\n" + o[-800:]); return False
        if drv("login", "root", "root", "240", timeout=300)[0] != 0:
            print(f"FAIL: scope {scope}: root login"); return False
        rc, o = drv("run", f"/bin/exectest ptrace {scope}", "240", arch, env=env, timeout=300)
        print(f"scope {scope}:\n" + "\n".join(l for l in o.splitlines() if l.startswith(("ptrace_", "EXECTEST"))))
        BAD.extend(f"scope {scope}: {l}" for l in o.splitlines() if l.startswith("ptrace_") and "FAIL" in l)
        return rc == 0 and "EXECTEST PTRACE: PASS" in o
    finally:
        drv("stop", timeout=60)


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    out = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"ptrace-{RUN_ID or arch}")
    os.makedirs(out, exist_ok=True)
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    img = os.path.join(out, f"ptrace-{arch}.img")
    if os.path.exists(img): os.unlink(img)
    if subprocess.run([*imgclone.CPC, src, img]).returncode != 0:
        shutil.copyfile(src, img)
    ok = all([one(arch, img, s) for s in os.environ.get("PTRACE_SCOPES", "1 0 2 3").split()])
    print("\n".join(BAD + ["PASS" if ok else "FAIL"]))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
