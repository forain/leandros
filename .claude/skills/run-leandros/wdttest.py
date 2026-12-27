#!/usr/bin/env python3
"""wdttest.py [aarch64|x86_64] [--keep] -- /dev/watchdog uapi and softdog reboot in QEMU (lane piwdt).

Linux tools/testing/selftests/watchdog style, in its own boot (run id `<caller>-wdt`):

  boot1     boot + root login
  uapi      /bin/wdttest: open/EBUSY, GETSUPPORT, SETTIMEOUT range, GETTIMEOUT/TIMELEFT, KEEPALIVE,
            write ping, magic close, dup ordering; the machine survives magic-closed short timeouts
  feed      /bin/wdttest feed: a 3 s watchdog fed every second for 9 s does not reset
  starve    /bin/wdttest starve: opened, timeout 2 s, never fed -> `[WDT] softdog: ... restarting`,
            the guest resets inside the same QEMU and a fresh login works (uptime small)
  unclean   /bin/wdttest unclean: closed without the magic char -> the dog keeps running and resets
  wdtd-disk-ok / wdtd-disk-fail  /bin/wdtd -f with a working / unwritable alive file: fed vs. no ping -> reset
  hang      second boot with `stop.test_hang=sync` (the shutdown sleeps before its first sync, like a dead disk):
            starved, the softdog asks for a restart, which hangs; a minute later it resets without a sync
  wdtd-disk-full / wdtd-disk-ro  the alive file on a small f2fs disk that is full (file there, then file missing), then
            remounted read-only: wdtd goes on feeding, no reset
  hostwdtd  userland/wdtd/test_wdtd.py: wdtd's storage check on the host (full, read-only, I/O error)
  hostlogic cargo test of sched/wdtcore-tests (state machine + tryboot backstop policy)

Exit 0 iff all PASS.
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
DRV = os.path.join(HERE, "driver.py")
DOG = "softdog: userspace did not feed"
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))


def main(argv):
    arch, keep = os.environ.get("LEANDROS_TEST_ARCH", "aarch64"), False
    for a in argv:
        if a in ("aarch64", "x86_64"):
            arch = a
        elif a == "--keep":
            keep = True
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    run_id = f"{caller}-wdt" if caller else "wdt"
    env = dict(os.environ, LEANDROS_RUN_ID=run_id)
    env.pop("LEANDROS_NO_REBOOT", None)
    os.environ.update({"LEANDROS_RUN_ID": run_id})
    os.environ.pop("LEANDROS_NO_REBOOT", None)
    sys.path.insert(0, HERE)
    import driver  # noqa: E402
    import hostclean  # noqa: E402
    scale = driver.wait_scale(arch, "uefi")
    results = {}

    def verdict(name, ok, detail=""):
        results[name] = ok
        print(f"{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)

    def login():
        lg = subprocess.run([sys.executable, DRV, "login", "root", "root", str(int(120 * scale))],
                            env=env, capture_output=True, text=True, errors="replace", timeout=1200)
        return lg.returncode == 0

    def log_since(mark):
        try:
            with open(driver.SERIAL_FULL_LOG, "rb") as f:
                f.seek(mark)
                return f.read().decode(errors="replace")
        except FileNotFoundError:
            return ""

    def log_size():
        try:
            return os.path.getsize(driver.SERIAL_FULL_LOG)
        except FileNotFoundError:
            return 0

    def reset_case(name, arg, pid1):
        mark = log_size()
        ran = {}
        try:
            ran = driver.serial_run(f"/bin/wdttest {arg}", timeout=15 * scale, arch=arch)
        except Exception as e:  # noqa: BLE001  (the shell dies with the system)
            ran = {"output": repr(e)}
        t1 = time.time()
        text = ""
        while time.time() - t1 < 120 * scale:
            text = log_since(mark)
            fired = driver.full_log_split(text, DOG)
            if fired and driver.full_log_split(fired[1], "login:"):
                break
            if driver._qemu_pid() is None:
                break
            time.sleep(2)
        hit = driver.full_log_split(text, DOG) is not None
        alive = driver._qemu_pid() is not None and driver._qemu_pid() == pid1
        verdict(name, hit and alive, ("softdog line seen" if hit else "NO softdog line") + ("" if alive else ", QEMU EXITED"))
        if not (hit and alive):  # the next VM starts this log anew: show what tells a missing reset from a missing line
            print(f"{name}: command status {ran.get('status')} rc {ran.get('rc')} echo {ran.get('echo_ok')} output {ran.get('output', '')[-300:]!r}")
            print(f"{name}: console since the command, last 6000 characters:\n{text[-6000:]}", flush=True)
            return False
        ok = login()
        up = None
        if ok:
            rr = driver.serial_run("cat /proc/uptime", timeout=30 * scale, arch=arch)
            m = re.search(r"^(\d+)\.", rr.get("output", ""), re.M)
            up = int(m.group(1)) if m else None
        verdict(name + "-boot2", ok and up is not None and up < 600 * scale, f"uptime {up}")
        return ok

    def hang_case():
        import imgclone  # noqa: E402
        tmp = tempfile.mkdtemp(prefix="wdthang-")
        hostclean.track(tmp)
        try:
            for src, dst, var in ((f"leandros-limine-{arch}.img", "boot.img", "LEANDROS_DISK_IMAGE"),
                                  (f"f2fs-data0-{arch}.img", "root.img", "LEANDROS_ROOT_IMAGE")):
                imgclone.clone_file(os.path.join(REPO, src), os.path.join(tmp, dst))
                env[var] = os.path.join(tmp, dst)
            subprocess.run([os.path.join(REPO, "scripts/set-image-cmdline.sh"), os.path.join(tmp, "boot.img"),
                            "stop.test_hang=sync"], check=True, capture_output=True)
            rs = subprocess.run([sys.executable, DRV, "start", arch], env=env, capture_output=True, text=True,
                                errors="replace", timeout=900)
            if rs.returncode != 0 or not login():
                verdict("hang", False, "boot failed")
                return
            pid, mark = driver._qemu_pid(), log_size()
            try:
                driver.serial_run("/bin/wdttest starve", timeout=15 * scale, arch=arch)
            except Exception:  # noqa: BLE001  (the shell dies with the system)
                pass
            forced, end = "the shutdown did not finish in time: reset without sync", time.time() + 60 + 180 * scale
            while time.time() < end:
                text = log_since(mark)
                done = driver.full_log_split(text, forced)
                if done and driver.full_log_split(done[1], "login:"):
                    break
                time.sleep(2)
            text = log_since(mark)
            done = driver.full_log_split(text, forced)
            hung, reset = driver.full_log_split(text, "shutdown hangs here") is not None, done is not None
            again = reset and driver.full_log_split(done[1], "login:") is not None and driver._qemu_pid() == pid
            verdict("hang", hung and again, f"hung={hung} forced_reset={reset} next_login={again}")
        finally:
            subprocess.run([sys.executable, DRV, "stop"], env=env, capture_output=True, timeout=120)
            for var in ("LEANDROS_DISK_IMAGE", "LEANDROS_ROOT_IMAGE"):
                env.pop(var, None)
            shutil.rmtree(tmp, ignore_errors=True)

    small = os.path.join(REPO, f"wdtfull-{run_id}.img")
    try:
        # Host logic first: no boot needed.
        # For this machine's own target, unless WDT_HOST_TARGET names another; WDT_CARGO_TARGET_DIR keeps the read-only tree clean.
        rustc = subprocess.run(["rustc", "-vV"], cwd=REPO, capture_output=True, text=True, errors="replace").stdout
        cargo = ["cargo", "test", "--release", "--target", os.environ.get("WDT_HOST_TARGET") or re.search(r"^host: (\S+)", rustc, re.M)[1]]
        cenv = dict(os.environ)
        if os.environ.get("WDT_CARGO_TARGET_DIR"):
            cenv["CARGO_TARGET_DIR"] = os.environ["WDT_CARGO_TARGET_DIR"]
        r = subprocess.run(cargo, cwd=os.path.join(REPO, "sched/wdtcore-tests"), capture_output=True, text=True, errors="replace", env=cenv)
        verdict("hostlogic", r.returncode == 0, "" if r.returncode == 0 else (r.stdout[-1500:] + r.stderr[-800:]))

        r = subprocess.run([sys.executable, os.path.join(REPO, "userland/wdtd/test_wdtd.py")], capture_output=True, text=True, errors="replace")
        skipped = re.search(r"^OK \(skipped=\d+\)", r.stderr, re.M)
        verdict("hostwdtd", r.returncode == 0, (skipped.group(0) if skipped else "") if r.returncode == 0 else r.stdout[-400:] + r.stderr[-1200:])

        if driver._qemu_pid() is not None:
            subprocess.run([sys.executable, DRV, "stop"], env=env, capture_output=True, timeout=120)
        subprocess.run([sys.executable, os.path.join(REPO, "scripts/mkfs-f2fs-home.py"), "create", small, "--size", "64M"],
                       check=True, stdout=subprocess.DEVNULL)
        with open(small, "r+b") as f:  # own label in both superblocks: `leandros-home` is the real home volume's
            for base in (0, 4096):
                f.seek(base + 1024 + 124)
                f.write("wdtfull".encode("utf-16-le").ljust(1024, b"\0"))
        env["LEANDROS_QEMU_EXTRA"] = " ".join(filter(None, (
            env.get("LEANDROS_QEMU_EXTRA"), f"-drive if=none,id=wdtfull,format=raw,file={small}",
            "-device virtio-blk-pci,drive=wdtfull" + (",disable-legacy=on" if arch == "aarch64" else ""))))
        t0 = time.time()
        r = subprocess.run([sys.executable, DRV, "start", arch], env=env, capture_output=True, text=True, errors="replace", timeout=900)
        ok = r.returncode == 0 and login()
        verdict("boot1", ok, f"{time.time() - t0:.0f} s")
        if not ok:
            print(r.stdout[-400:], r.stderr[-400:])
            return 1
        pid1 = driver._qemu_pid()

        rr = driver.serial_run("/bin/wdttest", timeout=120 * scale, arch=arch)
        out = rr.get("output", "")
        verdict("uapi", "wdttest: PASS" in out and "FAIL" not in out, out[-300:].replace("\n", " | ") if "wdttest: PASS" not in out else "")

        rr = driver.serial_run("/bin/wdttest feed", timeout=60 * scale, arch=arch)
        out = rr.get("output", "")
        verdict("feed", "wdttest: PASS" in out and "alive" in out, "" if "wdttest: PASS" in out else out[-300:].replace("\n", " | "))

        rr = driver.serial_run("/bin/wdttest wdtd-ok", timeout=60 * scale, arch=arch)
        out = rr.get("output", "")
        verdict("wdtd-disk-ok", "wdttest: PASS" in out, "" if "wdttest: PASS" in out else out[-300:].replace("\n", " | "))

        # wdtd on a full, then a read-only disk. `fill` proves that the disk is full: one more block does not fit.
        def sh(c, t=60):
            return driver.serial_run(c, timeout=t * scale, arch=arch).get("output", "")

        fill = ("dd if=/dev/zero of=/mnt/wf/fill$N bs=64k 2>/dev/null; dd if=/dev/zero of=/mnt/wf/fill$N bs=4k oflag=append conv=notrunc 2>/dev/null; "
                "sync; dd if=/dev/zero of=/mnt/wf/fill$N bs=4k count=1 oflag=append conv=notrunc 2>/dev/null; echo FULLRC=$?")
        def why(ok, out, mark):
            """The detail of a failed disk case. wdtd that sent no ping has reset the machine: say so and log in again, or
            the cases after it type at a login prompt."""
            if ok:
                return ""
            t1, text = time.time(), log_since(mark)
            split = driver.full_log_split
            while split(text, DOG) and not split(split(text, DOG)[1], "login:") and time.time() - t1 < 120 * scale:
                time.sleep(2)
                text = log_since(mark)
            said = [ln.strip()[-200:] for ln in text.splitlines() if split(ln, "storage check") or split(ln, DOG)][-4:]
            again = f"; RESET, next login {'ok' if login() else 'failed'}" if split(text, DOG) else ""
            return " | ".join(said + [out[-300:].replace("\n", " | ")]) + again

        mark = log_size()
        out = sh("mkdir -p /mnt/wf && mount -t f2fs LABEL=wdtfull /mnt/wf && /bin/wdttest wdtd-ok /mnt/wf/alive")
        ok = "wdttest: PASS" in out
        for n, prep in ((1, ""), (2, "rm -f /mnt/wf/alive; ")):
            if not ok:
                break  # the first failure is the one to report
            full = re.search(r"FULLRC=[1-9]", sh(f"N={n}; {prep}{fill}", 180))
            out = sh("/bin/wdttest wdtd-ok /mnt/wf/alive")
            ok = bool(full) and "wdttest: PASS" in out and "not pinging" not in out
            if n == 2:  # the file is missing: nothing can be written, so this must be the full-disk branch
                ok = ok and "still pinging" in out
        verdict("wdtd-disk-full", ok, why(ok, out, mark))
        mark = log_size()
        out = sh("mkdir -p /mnt/wf; grep -q ' /mnt/wf ' /proc/mounts || mount -t f2fs LABEL=wdtfull /mnt/wf; mount -o remount,ro /mnt/wf && /bin/wdttest wdtd-ok /mnt/wf/alive; umount /mnt/wf")
        ok = "wdttest: PASS" in out and "still pinging" in out
        verdict("wdtd-disk-ro", ok, why(ok, out, mark))

        if reset_case("starve", "starve", pid1) and reset_case("unclean", "unclean", pid1):
            # wdtd with a failing storage check withholds its pings: the softdog resets
            reset_case("wdtd-disk-fail", "wdtd-fail", pid1)
        subprocess.run([sys.executable, DRV, "stop"], env=env, capture_output=True, timeout=120)
        hang_case()
    finally:
        if not keep:
            subprocess.run([sys.executable, DRV, "stop"], env=env, capture_output=True, timeout=120)
            if os.path.exists(small):
                os.unlink(small)
    ok = bool(results) and all(results.values())
    print(f"wdttest: {'PASS' if ok else 'FAIL'} " + " ".join(f"{k}={'ok' if v else 'FAIL'}" for k, v in results.items()))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
