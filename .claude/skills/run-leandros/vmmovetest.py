"""A VM that is saved and started again elsewhere keeps its clock: no reading goes back.
Stand-in for a move of the VM to another host, on one host: the guest runs `vdsotest watch` (CLOCK_MONOTONIC by turns
through the vDSO and the syscall, on one CPU after the other), QEMU is stopped, writes its state to a file and ends,
and a second QEMU with the same command line starts from that file. The host gives every vCPU a new TSC offset and new
pvclock records then, as after a move. A move to a host with another TSC rate or kernel needs two machines: see
"Live migration" in docs/kernel/time.md.
Usage: LEANDROS_RUN_ID=<id> python3 vmmovetest.py [x86_64]
  VMMOVE_PAUSE=<s>  how long no QEMU runs (default 5)
"""
import os, re, shutil, subprocess, sys, tempfile, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver
import imgclone
SELF_BOOTS = True
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
PAUSE = float(os.environ.get("VMMOVE_PAUSE", "5"))
LOG = "/tmp/vmmove.log"


def drv(*args, timeout=200, env=None):
    try:
        p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                           timeout=timeout, env=env, cwd=REPO)
    except subprocess.TimeoutExpired:
        return 124, f"driver {args[0]} timed out after {timeout}s"
    return p.returncode, p.stdout + p.stderr


def qmp(command, arguments=None):
    """The answer's `return`; RuntimeError with QEMU's words if it refuses."""
    s = driver._qmp_open()
    try:
        r = driver._qmp_command(s, command, arguments, timeout=60)
    finally:
        s.close()
    if r is None and command == "quit":
        return {}
    if not r or "return" not in r:
        raise RuntimeError(f"QMP {command}: {r!r}")
    return r["return"]


def wait_for(what, cond, secs):
    end = time.time() + secs
    while not cond():
        if time.time() > end:
            raise RuntimeError(f"{what}: not after {secs} s")
        time.sleep(0.2)


def migrated():
    r = qmp("query-migrate")
    if r.get("status") in ("failed", "cancelled"):
        raise RuntimeError(f"state not transferred: {r!r}")
    return r.get("status") == "completed"


def move(state):
    """Save this run's QEMU to `state`, end it, and start another one from there. Returns the new process."""
    pid = driver._qemu_pid()
    with open(f"/proc/{pid}/cmdline", "rb") as f:
        args = f.read().decode().split("\0")[:-1]
    print("accelerator: " + ("kvm" if "kvm" in args else "none, the CPUs are emulated"), flush=True)
    qmp("stop")
    qmp("migrate", {"uri": f"exec:cat > {state}"})
    wait_for("the state is saved", migrated, 300)
    qmp("quit")
    if not driver._wait_ended(pid, 60):
        raise RuntimeError(f"QEMU (PID {pid}) still runs 60 s after quit")
    print(f"saved: {os.path.getsize(state) >> 20} MiB; no QEMU runs for {PAUSE} s", flush=True)
    time.sleep(PAUSE)
    with open(driver.QEMU_STDERR_LOG, "wb") as err:
        p = subprocess.Popen(args + ["-incoming", f"exec:cat {state}"], stdout=subprocess.DEVNULL, stderr=err, env=driver._qemu_env(args))
    with open(driver.PID_FILE, "w") as f:
        f.write(str(p.pid))

    def loaded():
        if p.poll() is not None:
            with open(driver.QEMU_STDERR_LOG, errors="replace") as f:
                raise RuntimeError(f"the second QEMU ended with {p.returncode}: {f.read()[-600:]}")
        return os.path.exists(driver._qmp_sock_path()) and qmp("query-status")["status"] != "inmigrate"
    wait_for("the state is loaded", loaded, 300)
    qmp("cont")
    return p


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    if not sys.platform.startswith("linux"):
        print("vmmovetest: SKIP (reads QEMU's command line from /proc)")
        return 0
    # The state is as large as the guest's used memory: next to the image, not in a small /tmp.
    tmp = tempfile.mkdtemp(prefix="vmmove-", dir=os.environ.get("TMPDIR"))
    img, state = os.path.join(tmp, "boot.img"), os.path.join(tmp, "state")
    # QEMU cannot save virtio-sound and the 3D display device, but can save HD Audio and the plain display device.
    # USB input: the guest's virtio-input driver does not accept VIRTIO_F_VERSION_1, so the second QEMU looks for its
    # queue in the place of the old layout and refuses the state.
    env = dict(os.environ, LEANDROS_DISK_IMAGE=img, LEANDROS_SND="hda", LEANDROS_VIRGL="0", LEANDROS_USB_INPUT="1")
    fails, second = [], None

    def check(name, ok, detail=""):
        print(f"vmmove_{name}: {'PASS' if ok else 'FAIL'}" + (f" ({detail})" if detail and not ok else ""), flush=True)
        if not ok:
            fails.append(name)
        return ok

    try:
        imgclone.clone_file(os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img"), img)
        drv("stop", timeout=120, env=env)
        rc, out = drv("start", arch, timeout=600, env=env)
        if not check("boot", rc == 0, out[-400:]):
            return 1
        rc, out = drv("login", "root", "root", "240", timeout=400, env=env)
        if not check("login", rc == 0, out[-300:]):
            return 1
        rc, out = drv("run", f"(vdsotest watch 60; echo rc=$?) >{LOG} 2>&1 & until grep -q 'fast path' {LOG}; do sleep 1; done; cat {LOG}", "60", arch, env=env)
        if not check("watch_started", "fast path" in out, out[-300:]):
            return 1
        time.sleep(5)
        try:
            second = move(state)
            check("moved", True)
        except (RuntimeError, OSError, SystemExit) as e:
            check("moved", False, str(e))
            return 1
        rc, out = drv("run", f"until grep -q rc= {LOG}; do sleep 1; done; cat {LOG}; dmesg | grep TSCSYNC | tail -8", "180", arch, timeout=300, env=env)
        print("\n".join(l for l in out.splitlines() if "watch" in l or "TSCSYNC" in l or "rc=" in l))
        check("guest_runs_on", "watch: reads" in out, out[-400:])
        back = re.search(r"readings that went back (\d+)", out)
        check("no_reading_went_back", bool(back) and back.group(1) == "0", back.group(0) if back else "no count")
    finally:
        if second and second.poll() is None:
            drv("stop", timeout=60, env=env)
            second.wait(timeout=60)
        else:
            drv("stop", timeout=60, env=env)
        shutil.rmtree(tmp, ignore_errors=True)
        print(f"vmmovetest {arch}: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
