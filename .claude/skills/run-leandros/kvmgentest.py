#!/usr/bin/env python3
"""ktest=kvmgen with a real guest: the KVM hooks called from inside another module (CONFIG_KVM=m).

The kernel test (kernel/src/ktest.rs t_kvmgen) puts itself between the kernel and the kvm module's range-invalidate hook
and the object-put hook and calls them under a foreign module generation, as write-back of a file system that is a module does. This script boots
with that test and `modules.load=kvm`, logs in, runs the phase of `/bin/kvmtest` that takes guest RAM away under a running
vCPU once the test says it is ready (pages are unpinned and the stage-2 TLB is flushed in that call) and requires
`[KTEST] kvmgen PASS`. A guest that does not answer is a failed check with the end of its serial log.
Needs `fleet run <sha> --kcfg kvmmod`. aarch64: TCG only (virtualization=on). x86_64: a CPU with SVM.
Usage: LEANDROS_RUN_ID=<lane> python3 kvmgentest.py [aarch64|x86_64]
"""
import os, re, shutil, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402
import imgclone  # noqa: E402
import runtests  # noqa: E402
from kmodkapitest import drv, serial_log  # noqa: E402
REPO = driver.REPO_ROOT
PHASE = {"aarch64": "unmap", "x86_64": "unmapmid"}  # munmap of guest RAM under a running vCPU, by the names kvmtest has for it


def ask(*args, timeout, env):
    """drv(), with the return code None when the driver itself did not come back in time."""
    try:
        return drv(*args, timeout=timeout, env=env)
    except subprocess.TimeoutExpired:
        return None, f"driver.py {args[0]}: no answer within {timeout} s"


def wait_log(env, secs, *needles):
    """The serial log as soon as one of `needles` is in it, else what there is after `secs`."""
    end = time.time() + secs
    while True:
        log = serial_log(env) or ask("log", timeout=60, env=env)[1]
        if driver.full_log_find(log, *needles) or time.time() > end:
            return log
        time.sleep(3)


def main():
    arch = next((a for a in sys.argv[1:] if a in ("x86_64", "aarch64")), None) or os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    # With KVM built in or left out the kernel test can only skip: say what is missing instead of booting for that.
    cfg = runtests.kernel_cfg(arch, "KVM")
    if cfg in ("y", "n") or (cfg is None and os.path.exists(os.path.join(REPO, f"target/kconfig-{arch}/.config"))):
        print(f"[FAIL] KVM is a module (fleet run <sha> --suite kvmgen --kcfg kvmmod) (CONFIG_KVM={cfg or 'n'})")
        return 1
    if arch == "aarch64":
        os.environ["LEANDROS_VIRT"] = "1"
        if not driver._virt_on(driver._accel_flags("aarch64", "uefi")):
            print("kvmgentest: SKIP (accelerated host: no nested EL2)")
            return 0
    else:
        os.environ["LEANDROS_X86_SVM"] = "1"
    env = dict(os.environ, LEANDROS_RUN_ID=f"{caller}-kvmgen" if caller else "kvmgen")
    fails = []

    def check(name, cond, detail=""):
        print(f"[{'PASS' if cond else 'FAIL'}] {name}" + (f" ({detail})" if detail and not cond else ""))
        if not cond:
            fails.append(name)
        return cond

    def answered(name, cond, detail):
        """A step that needs the guest's answer: without it the end of the serial log says what the guest did instead."""
        if not check(name, cond, detail):
            tail = (serial_log(env) or "").splitlines()[-60:]
            print("\n".join([f"--- last {len(tail)} lines of the guest's serial log ---", *(l[:300] for l in tail), "--- end of the serial log ---"]))
        return cond

    tmp = tempfile.mkdtemp(prefix="kvmgen-")
    img, root = os.path.join(tmp, "boot.img"), os.path.join(tmp, "root.img")
    try:
        for src, dst in ((os.path.join(REPO, f"leandros-limine-{arch}.img"), img),
                         (os.path.join(REPO, f"f2fs-data0-{arch}.img"), root)):
            if subprocess.run([*imgclone.CPC, src, dst], capture_output=True).returncode != 0:
                imgclone.clone_file(src, dst)
        r = subprocess.run([os.path.join(REPO, "scripts/set-image-cmdline.sh"), img, "ktest=kvmgen modules.load=kvm"],
                           capture_output=True, text=True, errors="replace")
        check("cmdline set", r.returncode == 0, r.stdout + r.stderr)
        env.update(LEANDROS_DISK_IMAGE=img, LEANDROS_ROOT_IMAGE=root)
        try: os.unlink(f"/tmp/leandros-{env['LEANDROS_RUN_ID']}-serial-full.log")  # only this boot's report counts
        except OSError: pass
        rc, out = ask("start", arch, timeout=600, env=env)
        up = answered("boot", rc == 0, out[-200:])
        if up:
            rc, out = ask("login", "root", "root", "240", timeout=300, env=env)
            up = answered("login", rc == 0, out[-200:])
        ended = ("[KTEST] kvmgen PASS", "[KTEST] kvmgen FAIL", "[KTEST] kvmgen SKIP")
        log = wait_log(env, 300 if up else 0, "[KTEST] kvmgen: ready", *ended)
        if up and driver.full_log_find(log, "[KTEST] kvmgen: ready"):
            cmd = f"/bin/kvmtest {PHASE[arch]}"
            # The driver's own limit is 200 s; typing the command and reading its status back come on top.
            rc, out = ask("run", cmd, "200", arch, timeout=480, env=env)
            print(out.strip()[-600:])
            # 124 and 125 of the driver: still running at the limit, no status to be had.
            up = answered("the guest answers", rc not in (None, 124, 125), f"{cmd}: rc {rc}")
            if up and arch == "x86_64" and re.search(r"KVMTEST \S+ SKIP", out):
                print("kvmgentest: SKIP (the CPU of this VM has no SVM)")
                return 1 if fails else 0
            if up:
                check(f"kvmtest {PHASE[arch]}", rc == 0 and "SKIP" not in out, f"rc {rc}")
            log = wait_log(env, 240 if up else 0, *ended)
        lines = [l.strip() for l in log.splitlines() if "[KTEST] kvmgen" in l]
        print("\n".join(lines))
        check("ktest kvmgen PASS", driver.full_log_find(log, "[KTEST] kvmgen PASS") is not None,
              "; ".join(l for l in lines if "FAIL" in l or "SKIP" in l) or "no verdict")
    finally:
        try: drv("stop", timeout=60, env=env)
        except Exception: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"kvmgentest {arch}: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
