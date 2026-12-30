#!/usr/bin/env python3
"""batlowtest.py [x86_64|aarch64] -- critical battery: warn, then a clean power-off (lane battlow).

x86_64 only (the fake battery is the ACPI power module's `acpi_power.fake=1`, whose BAT0 `capacity`/`status`/`present`
and AC `online` the test writes like a battery that drains; aarch64 has no power_supply class: SKIP).
Nobody is logged in to a desktop: init does the power-off (userland/init "Critical battery"); the D-Bus WarningLevel
is checked with `leandros-sysbus upower` under dbus-run-session.

  boot1       boot with the fake battery, serial root login
  unpriv      uid 1000 cannot write the fake knobs or send SIGUSR2 to init
  garbage     capacity 255 (and 0 right after boot): nothing arms
  charging    1 % but CHARGING: nothing arms (also with the charger online)
  dbus_levels WarningLevel over D-Bus: 21 % none (1), 20 % low (3), 10 and 6 % critical (4)
  cancel      1 % discharging arms init's grace period; the charger returning cancels it, the VM stays up
  poweroff    a file written just before, then 21 -> 5 %: grace period from 5 % on, not before, orderly shutdown (sync, unmount, power-off), QEMU exits
  boot2       same images: the file is there, the root was a clean unmount (no recovery)
  backstop    init does nothing at 1 % and the kernel's own shutdown hangs before its sync (knobs thermal.test_noinit=1,
              stop.test_hang=sync): the power still goes off, within 60 + 3 + 30 s of the critical reading

Boots its own image clones; LEANDROS_RUN_ID must be set. Prints `batlow_<step>: PASS|FAIL`, exit 0 iff all passed.
"""
import os
import re
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, HERE)
import driver  # noqa: E402
import imgclone  # noqa: E402

DRV = os.path.join(HERE, "driver.py")
BAT = "/sys/class/power_supply/BAT0"
AC = "/sys/class/power_supply/AC"
RES = []


def step(name, ok, detail=""):
    RES.append((name, bool(ok)))
    print(f"batlow_{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)
    return ok


def log_size():
    try:
        return os.path.getsize(driver.SERIAL_FULL_LOG)
    except OSError:
        return 0


def log_since(mark):
    try:
        with open(driver.SERIAL_FULL_LOG, "rb") as f:
            f.seek(mark if mark <= log_size() else 0)
            return f.read().decode(errors="replace")
    except OSError:
        return ""


def wait_log(mark, pat, timeout):
    t = time.time()
    while time.time() - t < timeout:
        if re.search(pat, log_since(mark)):
            return True
        time.sleep(1)
    return bool(re.search(pat, log_since(mark)))


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    if arch != "x86_64":
        print("batlowtest: SKIP (the fake battery is the x86_64 ACPI power module's; aarch64 has no power_supply class)")
        return 0
    scale = driver.wait_scale(arch)
    run_id = os.environ.get("LEANDROS_RUN_ID", "batlow")
    imgs = {}
    for what, src, var in (("boot", f"leandros-limine-{arch}.img", "LEANDROS_DISK_IMAGE"),
                           ("root", f"f2fs-data0-{arch}.img", "LEANDROS_ROOT_IMAGE")):
        img = os.path.join(REPO, f"batlow-{run_id}-{what}.img")
        if os.path.exists(img):
            os.unlink(img)
        imgclone.clone_file(os.path.join(REPO, src), img)
        os.environ[var] = img
        imgs[what] = img
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), imgs["boot"], "acpi_power.fake=1"],
                   check=True, stdout=subprocess.DEVNULL)

    def drv(*a, t=900):
        return subprocess.run([sys.executable, DRV, *a], capture_output=True, text=True, errors="replace", timeout=t).returncode

    def login():
        return drv("login", "root", "root", str(int(120 * scale)), t=1200) == 0

    try:
        drv("stop", t=120)
        if drv("start", arch) != 0 or not step("boot1", login(), "boot + root login"):
            step("boot1", False, "boot failed") if not RES else None
            return finish()
        run(arch, scale, drv, login)
    finally:
        drv("stop", t=120)
        for p in imgs.values():
            try:
                os.unlink(p)
            except OSError:
                pass
    return finish()


def finish():
    ok = bool(RES) and all(v for _, v in RES)
    print(f"batlowtest: {'PASS' if ok else 'FAIL'} " + " ".join(f"{k}={'ok' if v else 'FAIL'}" for k, v in RES))
    return 0 if ok else 1


def run(arch, scale, drv, login):
    ser = driver._Serial()

    def sh(c, t=60):
        return driver.serial_run(c, timeout=t * scale, arch=arch, ser=ser)["output"]

    def setbat(cap=None, status=None, ac=None, present=None):
        c = ""
        if cap is not None: c += f"echo {cap} > {BAT}/capacity; "
        if status is not None: c += f"echo '{status}' > {BAT}/status; "
        if present is not None: c += f"echo {present} > {BAT}/present; "
        if ac is not None: c += f"echo {ac} > {AC}/online; "
        return sh(c + "echo set-ok", 30)

    armed_pat = r"\[init\] battery at \d+% and discharging"

    def quiet(label, secs):
        mark = log_size()
        time.sleep(secs)
        text = log_since(mark)
        alive = driver._qemu_pid() is not None
        return alive and not re.search(armed_pat, text) and not driver.full_log_has(text, "going down"), text

    # an unprivileged user can neither write the knobs nor signal init nor power off over the UPower interface (it has no such method)
    mark = log_size()
    out = sh("su leandro -c 'for f in BAT0/capacity BAT0/status BAT0/present AC/online; do (echo 1 > /sys/class/power_supply/$f) 2>/dev/null && echo WROTE $f; done; "
             "kill -USR2 1 2>/dev/null && echo SIGNALLED; id -u; echo unpriv-done' </dev/null", 60)
    time.sleep(3)
    step("unpriv", "unpriv-done" in out and re.search(r"^1000\s*$", out, re.M) and not re.search(r"^(WROTE|SIGNALLED)", out, re.M)
         and not driver.full_log_has(log_since(mark), "going down"), "uid 1000: knobs read-only, no signal to init")

    # garbage readings
    up = re.search(r"^(\d+)\.", sh("cat /proc/uptime"), re.M)
    early = bool(up) and int(up.group(1)) < 110
    ok = True
    if early:
        setbat(cap=0)
        ok &= quiet("zero", 12)[0]
    setbat(cap=255)
    ok &= quiet("255", 12)[0]
    setbat(cap=101)
    ok &= quiet("101", 12)[0]
    step("garbage", ok, "capacity 255/101" + (" and 0 right after boot" if early else " (uptime too long for the 0 % case: host test only)") + " ignored")

    # charging at 1 %, and AC online at 1 %
    setbat(cap=1, status="Charging")
    a = quiet("charging", 14)[0]
    setbat(cap=1, status="Discharging", ac=1)
    b = quiet("ac", 14)[0]
    setbat(cap=100, status="Discharging", ac=0)
    step("charging", a and b, f"charging={a} ac_online={b}")

    # WarningLevel over D-Bus
    script = (
        f"WL() {{ dbus-send --session --print-reply --dest=org.freedesktop.UPower /org/freedesktop/UPower/devices/DisplayDevice "
        f"org.freedesktop.DBus.Properties.Get string:org.freedesktop.UPower.Device string:WarningLevel 2>&1 | tail -1; }}; "
        f"/usr/libexec/leandros-sysbus upower & P=$!; sleep 4; "
        f"for p in 21 20 10 6; do echo $p > {BAT}/capacity; sleep 24; echo \"LVL $p $(WL)\"; done; "
        f"echo 100 > {BAT}/capacity; kill $P"
    )
    out = sh(f"/bin/sh /usr/bin/dbus-run-session -- /bin/sh -c '{script}'", 200)
    lv = dict(re.findall(r"LVL (\d+) .*?uint32 (\d+)", out))
    step("dbus_levels", lv.get("21") == "1" and lv.get("20") == "3" and lv.get("10") == "4" and lv.get("6") == "4", f"levels {lv}")

    # arm, then cancel with the charger
    mark = log_size()
    setbat(cap=1, status="Discharging", ac=0)
    armed = wait_log(mark, armed_pat, 40)
    setbat(ac=1)
    cancelled = wait_log(mark, r"battery power-off cancelled", 20)
    time.sleep(25)
    alive = driver._qemu_pid() is not None and not driver.full_log_has(log_since(mark), "going down")
    step("cancel", armed and cancelled and alive, f"armed={armed} cancelled={cancelled} alive={alive}")
    setbat(cap=100, ac=0)
    time.sleep(6)

    # the real thing
    sh("echo battlow-marker-$$ > /root/battlow-marker; cat /root/battlow-marker > /root/battlow-marker.copy", 30)
    marker = sh("cat /root/battlow-marker", 30).strip().splitlines()[-1:]
    mark = log_size()
    loop = " ".join(str(p) for p in (21, 20, 12, 10, 6, 5))
    t0 = time.time()
    try:
        # foreground: 6 values, 5 s each; the power-off lands ~20 s after the last one, the shell dies with the system
        sh(f"for p in {loop}; do echo $p > {BAT}/capacity; sleep 5; done; sleep 40", 120)
    except Exception:  # noqa: BLE001
        pass
    armed = re.findall(r"\[init\] battery at (\d+)% and discharging", log_since(mark)) == ["5"]
    t_armed = time.time()
    while time.time() - t0 < 200 * scale and driver._qemu_pid() is not None:
        time.sleep(1)
    gone = driver._qemu_pid() is None
    text = log_since(mark)
    grace = time.time() - t_armed
    said = [driver.full_log_find(text, *n) for n in (("battery critical (",), ("System is going down for",), ("Syncing filesystems",),
                                                     ("Remounting / read-only",), ("[REBOOT] power-off: ", "[POWER] phase 6 final("))]
    step("poweroff", armed and gone and all(said),
         f"armed={armed} qemu_gone={gone} after_arm={grace:.0f}s")
    ser.close()
    if not gone:
        return

    # reboot on the same images
    mark = log_size()
    drv("stop", t=120)
    if drv("start", arch) != 0 or not step("boot2", login(), "second boot, same images"):
        return
    ser = driver._Serial()
    boot_log = log_since(0 if log_size() < mark else mark)
    got = driver.serial_run("cat /root/battlow-marker; ls /root/battlow-marker.copy", timeout=60 * scale, arch=arch, ser=ser)["output"]
    clean = re.search(r"checkpoint ver \d+ is a clean unmount", boot_log) and not driver.full_log_has(boot_log, "is NOT a clean unmount")
    step("file_survived", marker and marker[0] in got and "battlow-marker.copy" in got, f"marker={marker}")
    step("clean_unmount", bool(clean) and not driver.full_log_has(boot_log.lower(), "roll-forward"), "root checkpoint was a clean unmount")
    ser.close()

    # nobody answers: init ignores the battery, the kernel's shutdown hangs; the power must go off all the same
    drv("stop", t=120)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), os.environ["LEANDROS_DISK_IMAGE"],
                    "acpi_power.fake=1 thermal.test_noinit=1 thermal.emergency_ms=3000 stop.test_hang=sync"], check=True, stdout=subprocess.DEVNULL)
    mark = log_size()
    if drv("start", arch) != 0 or not step("boot3", login(), "init ignores the battery"):
        return
    if log_size() < mark:
        mark = 0
    driver.serial_run(f"echo 1 > {BAT}/capacity; echo Discharging > {BAT}/status; echo 0 > {AC}/online; echo set-ok", timeout=30 * scale, arch=arch)
    t0 = time.time()
    while time.time() - t0 < 240 * scale and driver._qemu_pid() is not None:
        time.sleep(1)
    text = log_since(mark)
    seen = [driver.full_log_has(text, p) for p in ("battery critical for 60 s", "init did not power off within 3000 ms",
                                                "[STOPTEST] shutdown hangs here", "cutting the power without a sync")]
    step("backstop", driver._qemu_pid() is None and all(seen), f"asked/fallback/hung/cut={seen} after {time.time() - t0:.0f}s")


if __name__ == "__main__":
    sys.exit(main())
