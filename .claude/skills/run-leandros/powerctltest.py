#!/usr/bin/env python3
"""powerctltest.py <arch> -- power off / reboot as an unprivileged user, the
way a desktop does it (lane powerctl).

  1. ssh as leandro (not a local session): `reboot` and `systemctl poweroff`
     are refused (init: DENIED) and the VM stays up.
  2. greeter user (cosmic-greeter, uid 990), on the greeter's own bus
     (/run/user/990/bus, which busd/greeter-launch now provide): login1
     CanReboot answers "yes" and Reboot reboots the VM (init: "reboot
     requested ... authorised", then a fresh boot).
  3. greeter login as leandro, then on leandro's session bus: CanPowerOff is
     "yes"; `/bin/reboot` (non-root + a bus => login1) reboots the VM.
  4. greeter login again; login1 PowerOff over D-Bus powers the VM off
     (QEMU exits).

The D-Bus clients are started from the root serial shell with sudo -u; what
init authorises is the login1 service itself (a child of the greeter's or the
session's busd, i.e. of greetd), exactly the process the greeter's buttons and
cosmic-osd reach. Boots its own image clones; LEANDROS_RUN_ID must be set.
Prints `powerctl_<step>: PASS|FAIL` and a summary; exit 0 iff all passed.
"""
import os
import hostclean
import re
import struct
import subprocess
import sys
import tempfile
import time
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402
import imgclone  # noqa: E402
import nmsession as nms  # noqa: E402  (key/typ/drv/clone_path helpers)
import sshsmoke  # noqa: E402

RES = []

# The device hooks run between phase 4 and phase 5. Each of the three texts is written in one piece, but not always at the
# start of a line: another task may have printed half a line (statistics, in pieces) on that CPU just before.
DEVICE_SHUTDOWN = ("[POWER] phase 4 ", "[POWER] device-shutdown: quiesced ", "[POWER] phase 5 ")   # in this order


def device_shutdown(text):
    for line in DEVICE_SHUTDOWN:
        split = driver.full_log_split(text, line)
        if not split:
            return False
        text = split[1]
    return True


def step(name, ok, detail=""):
    RES.append((name, bool(ok)))
    print(f"powerctl_{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)
    return ok


def log_size():
    try:
        return os.path.getsize(driver.SERIAL_FULL_LOG)
    except OSError:
        return 0


def log_since(mark):
    try:
        with open(driver.SERIAL_FULL_LOG, "rb") as f:
            f.seek(mark)
            return f.read().decode(errors="replace")
    except OSError:
        return ""


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    if not driver._gl_capable_qemu(f"qemu-system-{arch}"):
        # The greeter needs a GPU and refuses software rendering; the Pi 5 KVM host's QEMU has no virglrenderer.
        print("powerctltest: SKIP (needs a QEMU with virgl)")
        return 0
    scale = driver.wait_scale(arch)
    REPO = nms.REPO
    for what, src, var in (("boot", f"leandros-limine-{arch}.img", "LEANDROS_DISK_IMAGE"),
                           ("root", f"f2fs-data0-{arch}.img", "LEANDROS_ROOT_IMAGE")):
        img = nms.clone_path(arch, what)
        if os.path.exists(img):
            os.unlink(img)
        imgclone.clone_file(os.path.join(REPO, src), img)
        os.environ[var] = img
    try:
        if nms.drv("start", arch, "--virgl", t=900) != 0:
            step("boot", False, "boot failed; console tail:\n" + log_since(max(0, log_size() - 1500)))
            return 1
        run(arch, scale)
    finally:
        nms.drv("stop", t=60)
        for w in ("boot", "root"):
            try:
                os.unlink(nms.clone_path(arch, w))
            except OSError:
                pass
    ok = bool(RES) and all(v for _, v in RES)
    print(f"powerctltest: {'PASS' if ok else 'FAIL'} " + " ".join(f"{k}={'ok' if v else 'FAIL'}" for k, v in RES))
    return 0 if ok else 1


def run(arch, scale):
    def stall_dump(why):
        """The serial login did not reach a shell: login's state is only visible from another
        door, so list every process with its threads' stat over ssh (kernel alive) and the tail
        of the console log."""
        try:
            h, pt = sshsmoke.target()
            d = tempfile.mkdtemp(prefix="powerctl-stall-")
            hostclean.track(d)
            rc, out, err = sshsmoke.Ssh(h, pt, d).run(
                "leandro", "for p in /proc/[0-9]*; do echo STALLPS $p; cat $p/cmdline $p/task/*/stat 2>/dev/null; echo; done; "
                "cat /proc/locks 2>/dev/null; ls -l /proc/*/fd 2>/dev/null | grep -i 'utmp\\|pwd.lock\\|shadow'",
                password="leandro", timeout=120)
            print(f"powerctl_stall: {why} ssh rc={rc}\n{out[-12000:]}\n{err[-400:]}", flush=True)
        except Exception as e:  # noqa: BLE001
            print(f"powerctl_stall: {why} dump failed: {e}", flush=True)
        print("powerctl_stall: console tail\n" + log_since(max(0, log_size() - 3000)), flush=True)

    def root_login():
        ok = nms.drv("login", "root", "root", str(int(120 * scale)), t=1200) == 0
        if not ok:
            stall_dump("serial root login did not reach a shell")
        return ok

    if not step("login1", root_login()):
        return
    ser = driver._Serial()

    def sh(c, t=60):
        return driver.serial_run(c, timeout=t * scale, arch=arch, ser=ser)["output"]

    argv = 'cat /proc/[0-9]*/cmdline 2>/dev/null | tr "\\0" "\\n"'

    def wait_proc(name, timeout):
        t = time.time()
        while time.time() - t < timeout * scale:
            if any(os.path.basename(l.strip()).startswith(name) for l in sh(argv, 90).splitlines()):
                return True
            ser.pump(4)
        return False

    uid = re.search(r"^(\d+)\s*$", sh("/bin/id -u leandro") or "", re.M)
    uid = uid.group(1) if uid else "1000"

    # 1. a non-session caller (ssh) is refused
    host, port = sshsmoke.target()
    tmp = tempfile.mkdtemp(prefix="powerctl-")
    hostclean.track(tmp)
    ssh = sshsmoke.Ssh(host, port, tmp)
    mark = log_size()
    rc, out, err = ssh.run("leandro", "/bin/reboot; echo rc=$?; /bin/systemctl poweroff; echo rc=$?",
                           password="leandro", timeout=90)
    time.sleep(3)
    text = log_since(mark)
    denied = len(re.findall(r"requested by pid \d+ \(uid \d+\): DENIED", text))
    step("ssh_refused", denied >= 2 and "Access denied" in err and driver._qemu_pid() is not None
         and not driver.full_log_has(text, "going down"), f"denied={denied} rc_lines={out.count('rc=1')} err={err.strip()[-120:]!r}")

    # 2. greeter user: CanReboot + Reboot on the greeter's bus
    if not step("greeter_up", wait_proc("cosmic-greeter", 180)):
        return
    gbus = "DBUS_SYSTEM_BUS_ADDRESS=unix:path=/run/user/990/bus"
    gsys = f"/bin/sudo -u cosmic-greeter /usr/bin/env {gbus} /usr/libexec/leandros-sysbus power"
    can = sh(f"{gsys} CanReboot", 60)
    step("greeter_can_reboot", re.search(r"^yes\s*$", can, re.M), can.strip()[-160:])
    mark = log_size()
    try:
        sh(f"{gsys} Reboot", 30)
    except Exception:  # noqa: BLE001
        pass
    t = time.time()
    while time.time() - t < 60 * scale and not driver.full_log_has(log_since(mark), "System is going down"):
        time.sleep(1)
    text = log_since(mark)
    m = re.search(r"reboot requested by pid \d+ \(uid (\d+)\): (\w+)", text)
    step("greeter_reboot", m and m.group(1) == "990" and m.group(2) == "authorised"
         and driver.full_log_has(text, "System is going down"), m.group(0) if m else text.strip()[-200:])
    ser.close()  # one serial client at a time: `driver.py login` needs the socket
    if not step("boot2", root_login()):
        return
    ser = driver._Serial()

    def picture(name):
        """The screen as /tmp/leandros-<run id>-<name>.png: save_evidence of runtests.py takes it along when the test fails."""
        base = driver.SERIAL_FULL_LOG.replace("-serial-full.log", f"-{name}")
        try:
            nms.shot(base + ".ppm")
            with open(base + ".ppm", "rb") as f:
                data = f.read()
            m = re.match(rb"P6\s+(\d+)\s+(\d+)\s+255\s", data)
            w, h, px = int(m.group(1)), int(m.group(2)), data[m.end():]
            chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))  # noqa: E731
            rows = b"".join(b"\0" + px[y * w * 3:(y + 1) * w * 3] for y in range(h))
            with open(base + ".png", "wb") as f:
                f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
                        + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))
            shots.append(base + ".png")
        except Exception as e:  # noqa: BLE001
            print(f"powerctl_login: no picture {name}: {e}", flush=True)
        finally:
            if os.path.exists(base + ".ppm"):
                os.unlink(base + ".ppm")

    shots = []
    # What the keys met on their way: the counts of the keyboard and of each VT, and the CPU time of who should read them.
    counts = ("cat /proc/uptime /proc/vtstat; for p in /proc/[0-9]*; do case \"$(tr '\\0' ' ' < $p/cmdline 2>/dev/null)\" in "
              "*greetd*|*cosmic-*) cut -d' ' -f1-3,14,15,22 $p/stat;; esac; done")

    def session_login():
        # The greeter process exists long before its window takes keys (a fixed pause lost the
        # keystrokes under load: the panel never came). Keys cannot be observed, the result can:
        # type, wait for the panel, and on no panel flush (Enter submits what a partial type left in
        # the field, a failed attempt clears it) and type again, until the panel is up.
        if not wait_proc("cosmic-greeter", 180):
            return False
        ser.pump(4 * scale)
        seen = [("before the first key", sh(counts))]
        for attempt in range(5):
            if attempt:
                seen.append((f"after attempt {attempt}", sh(counts)))
                if attempt == 1:
                    picture("login-first")
                nms.key("ret")
                if wait_proc("cosmic-panel", 20):
                    return logged_in()
            nms.typ("leandro")
            nms.key("ret")
            if wait_proc("cosmic-panel", 60 if attempt < 4 else 120):
                return logged_in()
        picture("login-last")
        seen.append(("at the end", sh(counts)))
        for when, text in seen:
            print(f"powerctl_login: {when}\n{text}", flush=True)
        print("powerctl_login: greetd.log\n" + sh("tail -n 150 /var/log/greetd.log", 60), flush=True)
        ser.close()  # the stall dump logs in over ssh and reads the console log; release the serial socket
        stall_dump("no cosmic-panel after the greeter login")
        return False

    def logged_in():
        while shots:
            os.unlink(shots.pop())
        return True

    ubus = f"DBUS_SYSTEM_BUS_ADDRESS=unix:path=/run/user/{uid}/bus"
    usys = f"/bin/sudo -u leandro /usr/bin/env {ubus} /usr/libexec/leandros-sysbus power"

    # 3. leandro's session: CanPowerOff, then `reboot` through login1
    if not step("session2", session_login()):
        return
    can = sh(f"{usys} CanPowerOff", 60)
    step("user_can_poweroff", re.search(r"^yes\s*$", can, re.M), can.strip()[-160:])
    mark = log_size()
    try:
        sh(f"/bin/sudo -u leandro /usr/bin/env {ubus} /bin/reboot", 30)
    except Exception:  # noqa: BLE001
        pass
    t = time.time()
    while time.time() - t < 60 * scale and not driver.full_log_has(log_since(mark), "System is going down"):
        time.sleep(1)
    text = log_since(mark)
    m = re.search(r"reboot requested by pid \d+ \(uid (\d+)\): (\w+)", text)
    step("user_reboot_cmd", m and m.group(1) == uid and m.group(2) == "authorised"
         and driver.full_log_has(text, "System is going down"), m.group(0) if m else text.strip()[-200:])
    t = time.time()
    while time.time() - t < 30 * scale and not device_shutdown(log_since(mark)):
        time.sleep(1)
    text = log_since(mark)
    step("reboot_device_shutdown", device_shutdown(text),
         "device-shutdown line between phase 4 and phase 5" if driver.full_log_find(text, DEVICE_SHUTDOWN[1]) else "no device-shutdown line")
    ser.close()
    if not step("boot3", root_login()):
        return
    ser = driver._Serial()

    # 4. leandro's session: PowerOff over D-Bus, QEMU exits
    if not step("session3", session_login()):
        return
    mark = log_size()
    try:
        sh(f"{usys} PowerOff", 30)
    except Exception:  # noqa: BLE001
        pass
    t = time.time()
    while time.time() - t < 90 * scale and driver._qemu_pid() is not None:
        time.sleep(1)
    text = log_since(mark)
    m = re.search(r"power-?off requested by pid \d+ \(uid (\d+)\): (\w+)", text)
    step("poweroff_device_shutdown", driver.full_log_find(text, DEVICE_SHUTDOWN[1]) is not None, "poweroff ran device shutdown")
    step("user_poweroff_dbus", m and m.group(1) == uid and m.group(2) == "authorised"
         and driver._qemu_pid() is None, (m.group(0) if m else text.strip()[-200:])
         + ("" if driver._qemu_pid() is None else " QEMU still running"))


if __name__ == "__main__":
    sys.exit(hostclean.run(main))
