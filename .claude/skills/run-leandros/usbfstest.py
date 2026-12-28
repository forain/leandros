#!/usr/bin/env python3
"""usbfs (CONFIG_USB_DEVIO): /dev/bus/usb/BBB/DDD driven by `usbfstest` the way libusb does.

Private build: CONFIG_MODULES=y USB_DEVIO=m USB_STORAGE=m USB_HID=m (--kconfig usbfsmod), or the same with
USB_DEVIO=y (--kconfig usbfsy), where only the unloading and reloading of `module` is left out. The specific
usb_storage / usb_hid modules are blacklisted, so the `usb * * 00 00 00` alias autoloads usbfs at
enumerate and the catch-all claims the QEMU usb-storage stick and usb-kbd.

  storage  usbfstest storage: BOT INQUIRY + READ(10) via bulk URBs and sync BULK ioctls, control URB,
           claim rules, timeout, DISCARDURB, CLEAR_HALT
  altset   usbfstest altset on the device of usbaltdev.py: SETINTERFACE to settings whose endpoint has another packet
           size or type, a refused setting, URBs under way, release and close. A QEMU without usb-redir
           cannot run it: a skip when it is asked for alone, a failure together with other parts (it would read as passed)
  kbd      interrupt IN URB completes on a QMP key press
  reset    USBDEVFS_RESET of the stick (USB3 port), the keyboard (USB2 port) and a tablet behind a hub: claims, node and
           device number stay, a pending URB ends, transfers work, the hot-plug scan sees no unplug (`altset` resets too)
  unplug   QMP device_del: POLLHUP|POLLERR, ENODEV, pending URB reaped with -ENODEV, node gone
  module   URBs held pending: idle host CPU stays low; rmmod EBUSY while the node is open (URBs running),
           ok after close (cancelled workers drained); reload claims again

Usage: LEANDROS_RUN_ID=<lane> python3 usbfstest.py [x86_64|aarch64] [--only <part>[,<part>...]]   (default: all parts)
"""
import imgclone
import argparse, json, os, re, subprocess, sys, tempfile, time
import usbaltdev

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
PAT = "USBFSPATTERN-0123"
PARTS = ["storage", "altset", "kbd", "reset", "module", "unplug"]


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def sh(cmd, t=60):
    try:
        return drv("run", cmd, str(t), timeout=t + 60)[1]
    except subprocess.TimeoutExpired:
        return ""


def boot(arch, env, extra, cmdline="modules.blacklist=usb_storage,usb_hid"):
    drv("stop", timeout=60)
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    bimg = os.path.join(REPO, f"usbfs-boot-{os.environ['LEANDROS_RUN_ID']}.img")
    if os.path.exists(bimg): os.unlink(bimg)
    if subprocess.run([*imgclone.CPC, src, bimg]).returncode != 0:
        import shutil; shutil.copyfile(src, bimg)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), bimg, cmdline], check=True, stdout=subprocess.DEVNULL)
    env = dict(env)
    env["LEANDROS_DISK_IMAGE"] = bimg
    env["LEANDROS_QEMU_EXTRA"] = extra
    # The keyboard the harness injects QMP keys into is a USB one (id usbkbd, own xHCI): the default route
    # of QMP keys is the newest keyboard handler, which would otherwise be the virtio keyboard.
    env["LEANDROS_USB_INPUT"] = "kbd"
    env["LEANDROS_NO_I8042"] = "1"
    rc, out = drv("start", arch, timeout=300, env=env)
    if rc != 0: print("FAIL: boot\n" + out[-800:]); return None
    rc, out = drv("login", "root", "root", "240", timeout=400, env=env)
    if rc != 0: print("FAIL: login\n" + out[-800:]); return None
    return env


def make_stick(path):
    with open(path, "wb") as f:
        f.write(PAT.encode().ljust(512, b"\0"))
        f.write(os.urandom(8 * 1024 * 1024))


def nodes():
    out = sh("usbfstest list", 60)
    return dict((m.group(1), m.group(2)) for m in re.finditer(r"NODE (\S+) ([0-9a-f:]+)", out)), out


def verdict(name, out, need):
    ok = all(re.search(n, out) for n in need) and "FAIL" not in out
    for l in out.splitlines():
        if l.startswith(("PASS", "FAIL")): print("  " + l)
    print(f"{name}: " + ("PASS" if ok else "FAIL"))
    if not ok: print(out[-1500:])
    return ok


def cpu_seconds(pid):
    """CPU time process `pid` of this host has used, or None. macOS has no /proc: its ps gives [hh:]mm:ss.cc."""
    if os.path.exists("/proc/self/stat"):
        try:
            f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
        except OSError:
            return None
        return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK")
    return ps_seconds(subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True, errors="replace").stdout.strip())


def ps_seconds(t):
    if not t: return None
    days, t = t.split("-") if "-" in t else (0, t)
    s = 0.0
    for p in t.split(":"): s = s * 60 + float(p)
    return int(days) * 86400 + s


def has_redir(arch):
    import driver
    try:
        p = subprocess.run([driver._qemu_bin(f"qemu-system-{arch}"), "-device", "help"], capture_output=True, text=True, errors="replace", timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return '"usb-redir"' in p.stdout + p.stderr


def run(arch, which, run_id):
    import driver
    stick = os.path.join(REPO, f"usbfs-stick-{run_id}.img"); make_stick(stick)
    extra = ("-device qemu-xhci,id=xhs,p2=5 "  # port 5 has no SuperSpeed half, see usbaltdev.qemu_args
             f"-drive if=none,id=stk,format=raw,file={stick} -device usb-storage,bus=xhs.0,drive=stk,id=stick0 "
             # A tablet behind a hub, 056a:0000
             "-device usb-hub,bus=xhs.0,port=4,id=rhub -device usb-wacom-tablet,bus=xhs.0,port=4.1,id=hubtab ")
    alt = "altset" in which
    sockdir = tempfile.TemporaryDirectory(prefix="usbalt-") if alt else None
    if alt:
        usbaltdev.selftest(False); usbaltdev.selftest(True)
        path = os.path.join(sockdir.name, "s")
        listener = usbaltdev.serve(path)
        extra += usbaltdev.qemu_args(path, "xhs.0", 5)
    env = boot(arch, dict(os.environ), extra)
    if env is None: return False
    ok = True
    try:
        out = sh("if grep -a -q '^usbfs ' /proc/modules; then echo USBFS''MODS_1; elif [ -r /proc/modules ]; then echo USBFS''MODS_0; fi; ls -l /dev/bus/usb/*/ 2>&1 | head", 30); print(out)
        m = re.search(r"USBFSMODS_([01])\b", out)
        if not m: print("FAIL: /proc/modules cannot be read"); return False
        builtin = m.group(1) == "0"
        print("usbfs is " + ("built into this kernel" if builtin else "a module"))
        n, raw = nodes()
        print("nodes:", n)
        st = next((p for p, v in n.items() if v.startswith("46f4:0001") or v.startswith("0000:") or "storage" in v), None)
        # QEMU usb-storage is 46f4:0001, usb-kbd 0627:0001
        st = next((p for p, v in n.items() if v == "46f4:0001"), None)
        kb = next((p for p, v in n.items() if v == "0627:0001"), None)
        if not st or not kb:
            print("FAIL: usbfs nodes for the stick and the keyboard are missing\n" + raw)
            print(sh("dmesg | grep -a -i 'usb\\|kmod\\|xhci' | cut -c1-200 | tail -40; cat /proc/modules | cut -c1-80", 30))
            return False
        out = sh(f"ls -l {st}; stat -c %a:%u:%g {st}", 20); print(out.strip())
        if "600:0:0" not in out: ok = False; print("FAIL: node mode is not 0600 root:root")
        # libusb leaves out a device whose /sys directory has no `descriptors`; the usbfs node gives the same bytes.
        # Compared in the guest: kernel log lines may fall between the lines of a dump. The answer is not in the echoed command.
        out = sh(f"n=$(head -c 4096 {st} | sha256sum); for d in /sys/bus/usb/devices/*-*; do case $d in *:*) continue;; esac; "
                 "[ \"$(cat $d/idVendor)\" = 46f4 ] || continue; "
                 "[ $(cat $d/descriptors | wc -c) -ge 27 ] && [ \"$(sha256sum < $d/descriptors)\" = \"$n\" ] && "
                 "[ \"$(cat $d/bConfigurationValue)\" != 0 ] && echo SYSDESC_$((40+2)); done", 30)
        if "SYSDESC_42" not in out:
            ok = False; print("FAIL: /sys/bus/usb/devices/*/descriptors is not what the usbfs node gives\n" + out[-1500:])
        else: print("  PASS sysfs descriptors match the usbfs node")
        if "storage" in which:
            ok &= verdict("storage", sh(f"usbfstest storage {st} {PAT}", 120), [r"STORAGE_DONE fails=0"])
        if alt:
            an = next((p for p, v in n.items() if v == f"{usbaltdev.VID:04x}:{usbaltdev.PID:04x}"), None)
            if an is None: ok = False; print("FAIL: no usbfs node for the device with alternate settings")
            else: ok &= verdict("altset", sh(f"usbfstest altset {an}", 120), [r"ALTSET_DONE fails=0"])
            print(f"altset: {sum(c.high for c in usbaltdev.conns)} of {sum(c.ids for c in usbaltdev.conns)} transfers had an id above 32 bits")
        if "kbd" in which:
            sh(f"sh -c 'usbfstest kbd {kb} > /tmp/kbd.out 2>&1 &' ; true", 20)
            t0 = time.time()
            while time.time() - t0 < 30 and "KBD_READY" not in sh("cat /tmp/kbd.out", 20): time.sleep(1)
            hk = subprocess.run([sys.executable, os.path.join(HERE, "hidkeytest.py")], env=env, cwd=REPO, capture_output=True, text=True, errors="replace")
            print("hidkeytest:", (hk.stdout + hk.stderr).strip()[-200:])
            t0 = time.time()
            while time.time() - t0 < 15 and "KBD_DONE" not in sh("cat /tmp/kbd.out", 20): time.sleep(1)
            ok &= verdict("kbd", sh("cat /tmp/kbd.out", 20), [r"KBD_DONE fails=0"])
        if "reset" in which:
            tab = next((p for p, v in n.items() if v == "056a:0000"), None)
            for what, node, arg in (("stick", st, " " + PAT), ("keyboard", kb, ""), ("tablet behind a hub", tab, "")):
                if node is None: ok = False; print(f"FAIL: no usbfs node for the {what}"); continue
                ok &= verdict(f"reset {what}", sh(f"usbfstest reset {node}{arg}", 120), [r"RESET_DONE fails=0"])
            n4, _ = nodes()
            if n4 != n: ok = False; print("FAIL: the resets changed the nodes", n4)
        if "module" in which:
            mod = True
            def qcpu():
                pid = driver._qemu_pid()
                return None if pid is None else cpu_seconds(pid)
            def window(sec):
                c0, t0 = qcpu(), time.time(); time.sleep(sec)
                c1, t1 = qcpu(), time.time()
                return None if c0 is None or c1 is None else (c1 - c0) / (t1 - t0)
            base = window(5)
            sh(f"sh -c 'usbfstest hold {kb} > /tmp/hold.out 2>&1 & echo $! > /tmp/hold.pid' ; true", 20)
            t0 = time.time()
            while time.time() - t0 < 30 and "HOLD_READY" not in sh("cat /tmp/hold.out", 20): time.sleep(1)
            busy = window(5)
            print(f"host CPU of the QEMU process: idle {base} cores, with a pending IN URB {busy} cores")
            if base is not None and busy is not None and busy > base + 0.15:
                mod = False; print("FAIL: an idle pending IN URB costs more than 0.15 core")
            if not builtin:
                o = sh("kmodctl rmmod usbfs; echo RM1=$?", 30)
                print(o.strip()[-120:])
                if "RM1=0" in o: mod = False; print("FAIL: rmmod usbfs must be refused (EBUSY) while a node is open with a URB pending")
            sh("kill $(cat /tmp/hold.pid); sleep 2; true", 30)
            if builtin:
                print("SKIP module: no unloading and reloading, usbfs is built in")
            else:
                o = sh("kmodctl rmmod usbfs; echo RM2=$?", 30)
                print(o.strip()[-120:])
                if "RM2=0" not in o: mod = False; print("FAIL: rmmod usbfs must succeed after the node closed")
                o = sh("dmesg | grep -a -i 'workers still live\\|panic\\|oops\\|zombie' | tail -5; echo END", 30)
                if re.search(r"still live|panic|oops|zombie", "\n".join(l for l in o.splitlines() if "grep" not in l and "brush" not in l)): mod = False; print("FAIL: dmesg after unload:\n" + o)
                sh("kmodctl load usbfs", 30); time.sleep(3)
                n3, _ = nodes()
                if kb not in n3 or st not in n3: mod = False; print("FAIL: reloaded usbfs did not claim the devices again", n3)
            print("module: " + ("PASS" if mod else "FAIL")); ok &= mod
        if "unplug" in which:
            sh(f"sh -c 'usbfstest unplug {kb} > /tmp/unplug.out 2>&1 &' ; true", 20)
            t0 = time.time()
            while time.time() - t0 < 30 and "UNPLUG_READY" not in sh("cat /tmp/unplug.out", 20): time.sleep(1)
            rc, o = drv("qmp", "device_del", json.dumps({"id": "usbkbd"}), timeout=60); print("device_del", rc)
            t0 = time.time()  # the program itself gives up after 80 s
            while time.time() - t0 < 90 and "UNPLUG_DONE" not in sh("cat /tmp/unplug.out", 20): time.sleep(1)
            ok &= verdict("unplug", sh("cat /tmp/unplug.out", 20), [r"UNPLUG_DONE fails=0"])
            n2, _ = nodes()
            if kb in n2: ok = False; print("FAIL: node still listed after unplug")
        print(sh("dmesg | grep -a -i 'usbfs\\|kmod\\] chrdev' | tail -12", 30))
    finally:
        drv("stop", timeout=60)
        if alt: listener.close(); sockdir.cleanup()
    return ok


def config_lacks(arch):
    """What the kernel under test lacks of each configs/usbfs*.config, [] when it has all of one. Also [] when its .config is not here."""
    try:
        have = set(open(os.path.join(REPO, f"target/kconfig-{arch}/.config")).read().split("\n"))
    except OSError:
        return []
    lacks = [[l for l in open(os.path.join(REPO, "configs", f"{c}.config")).read().split("\n") if l.startswith("CONFIG_") and l not in have]
             for c in ("usbfsmod", "usbfsy")]
    return min(lacks, key=len)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("arch", nargs="?", choices=["x86_64", "aarch64"], default=os.environ.get("LEANDROS_TEST_ARCH", "x86_64"))
    p.add_argument("--only", type=lambda s: s.split(","), default=PARTS)
    a = p.parse_args()
    arch, which = a.arch, a.only
    if not set(which) <= set(PARTS): p.error("the parts are " + ", ".join(PARTS))
    lacks = config_lacks(arch)
    if lacks:
        print(f"FAIL: this kernel was built without {' '.join(lacks)}: the test needs a build with --kconfig usbfsmod or usbfsy\nFAIL usbfs")
        return 1
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    run_id = f"{caller}-usbfs" if caller else "x"
    os.environ["LEANDROS_RUN_ID"] = run_id
    sys.path.insert(0, HERE)
    import driver  # noqa: E402
    driver.claim_run_id("usbfstest.py " + ",".join(which), run_id)
    if "altset" in which and not has_redir(arch):
        print("SKIP altset: this QEMU has no usb-redir")
        if which == ["altset"]:
            print("usbfstest: SKIP (altset needs a QEMU with usb-redir)")
            return 0
        print(f"FAIL usbfs: altset cannot run here; ask for the others: --only {','.join(x for x in which if x != 'altset')}")
        return 1
    ok = run(arch, which, run_id)
    print("PASS usbfs" if ok else "FAIL usbfs")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
