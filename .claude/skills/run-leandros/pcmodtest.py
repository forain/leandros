#!/usr/bin/env python3
"""pcmodtest - suite `pcmod`: the PC release configuration (configs/x86_64_pc_defconfig; fleet run --kcfg x86_64_pc
--arch x86_64). Disk drivers are modules of the initrd, every other driver is a module on the root file system and is
loaded when its hardware is there (CONFIG_MODULES_ON_ROOT, kernel/src/kmod/coldplug.rs).

Boots the image with a mixed machine: the root file system on NVMe, the boot disk on virtio-blk, an e1000e and a
virtio-net card, HD Audio, a USB keyboard and mouse, virtio-gpu. Checked:
- the build: the initrd carries the disk modules and names the others in modules.root; the root has every module with
  modules.alias, modules.softdep and modules.dep, and init copies nothing to /run/modules;
- each device has its driver, as a module from the right place, and the module holds the device;
- a module whose hardware is absent lies on the root and is not loaded;
- the devices found before the root are asked for in the order display, input, pci, platform, usb; init goes on only
  after display and input, and no stage ran into its limit;
- network through the modules; mount of a file system that is a module loads it; /dev/fuse and /dev/kvm are there before
  their modules, and opening /dev/fuse loads fuse;
- second boot with modules.blacklist=e1000e,hda: modprobe leaves them out, the rest comes as before;
- an NVMe disk without nvme.rw=1 is read-only; root clears the flag (BLKROSET, as the installer does), a user cannot, and
  root can set it again; a controller with Amazon's behaviour (nvme.quirks=amzn) makes the disk of the root writable and
  no other;
- a boot with a display driver that needs 45 s and a PCI driver that does not end: the keyboard is there at once and
  every other device gets its driver;
- a boot that does not find its root (modules.blacklist=nvme): the console names the disk controllers without a driver.

Usage: LEANDROS_RUN_ID=<id> pcmodtest.py [x86_64]
"""
import os
import re
import subprocess
import sys
import time

import imgclone

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]

# In the initrd (modules/BOOT, built for x86_64) and loaded at the start whatever hardware there is.
INITRD = ["virtio_blk", "nvme", "usb_storage"]
# On the root file system, hardware present in this machine: module, what shows that it has the device.
PRESENT = ["virtio_gpu", "usb_hid", "e1000e", "virtio_net", "hda", "virtio_rng", "i2c_i801"]
# On the root file system, no such hardware here.
ABSENT = ["r8169", "ena", "iwlwifi", "mt7921", "wifi_stack", "i915", "amdgpu", "virtio_snd", "virtio_keyboard", "uvc", "bt",
          "intel_pch_thermal", "k10temp", "xfs"]
STAGES = ["display", "input", "pci", "platform", "usb"]


def config(sym):
    try:
        with open(os.path.join(REPO, "target/kconfig-x86_64/.config")) as f:
            for l in f:
                if l.startswith(f"CONFIG_{sym}="):
                    return l.strip().split("=", 1)[1]
    except OSError:
        pass
    return None


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    if arch != "x86_64":
        print("SKIP pcmod: the PC configuration is for x86_64")
        return 0
    if config("MODULES_ON_ROOT") != "y":
        print("FAIL pcmod: this kernel is not built from configs/x86_64_pc_defconfig "
              "(fleet run <sha> --suite pcmod --kcfg x86_64_pc --arch x86_64; local: build-all.sh --arch x86_64 --kconfig x86_64_pc)")
        return 1
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    rid = f"{caller}-pcmod" if caller else "pcmod"
    boot = os.path.join(REPO, f"pcmod-boot-{rid}.img")
    root = os.path.join(REPO, f"pcmod-root-{rid}.img")   # a copy: the test writes to /etc/modprobe.d
    data = os.path.join(REPO, f"pcmod-data-{rid}.img")   # the NVMe disk of the boots without nvme.rw
    env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_ROOTFS_BUS="nvme", LEANDROS_NIC="e1000e", LEANDROS_NIC2="1",
               LEANDROS_SND="hda", LEANDROS_USB_INPUT="kbd,mouse", LEANDROS_ROOT_IMAGE=root)
    root_src = os.environ.get("LEANDROS_ROOT_IMAGE") or os.path.join(REPO, f"f2fs-data0-{arch}.img")
    fails = []

    def d(*a, timeout=200):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.returncode, p.stdout + p.stderr

    def sh(c, t=60):
        return d("run", c, str(t), timeout=t + 60)[1].replace("\r", "")

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)

    def num(expr):
        m = re.findall(r"NUM=(\d+)", sh(f"echo NUM=$({expr})"))
        return int(m[-1]) if m else -1

    def until(expr, pred, secs=40):
        end = time.time() + secs
        while True:
            v = num(expr)
            if pred(v) or time.time() > end:
                return v
            time.sleep(1)

    def words(expr):
        """The words that `expr` prints in the guest, between two marks (the echo of the command has no `=[`)."""
        m = re.findall(r"W=\[(.*?)\]=W", sh(f"echo W=[$({expr} | tr '\\n' ' ')]=W"), re.S)
        return m[-1].split() if m else []

    def modules():
        """{name: (state, registrations)} of /proc/modules."""
        out = {}
        for l in sh("cat /proc/modules; echo END_MODS").splitlines():
            f = l.split()
            if len(f) >= 5 and f[4] in ("Live", "Failed", "Loading"):
                out[f[0]] = (f[4], int(f[2]) if f[2].isdigit() else 0)
        return out

    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")

    def start(what, cmdline, login=True):
        """Boot a copy of the boot image with `cmdline` (NVMe is read-only without nvme.rw=1)."""
        d("stop", timeout=60)
        if os.path.exists(boot):
            os.unlink(boot)
        if subprocess.run([*imgclone.CPC, src, boot]).returncode != 0:
            import shutil
            shutil.copyfile(src, boot)
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot, cmdline], check=True, stdout=subprocess.DEVNULL)
        env["LEANDROS_DISK_IMAGE"] = boot
        if not login:
            # No prompt will come: `start` reports that as an error after its wait and leaves the machine running.
            rc, out = d("start", arch, timeout=400)
            if rc == 0 or ("shell prompt not seen" in out and "QEMU exited" not in out):
                return True
            print(f"FAIL pcmod: {what}: start\n" + out[-3000:])
            return False
        if d("start", arch, timeout=300)[0] or d("login", "root", "root", "240", timeout=400)[0]:
            print(f"FAIL pcmod: {what}: boot or login\n" + d("log", timeout=60)[1][-3000:])
            return False
        # The last stage is asked for in the background: wait for its end, not for a time.
        check(f"{what}: the devices found before the root were all asked for",
              until("dmesg | grep -a -c '[c]oldplug: done after'", lambda v: v >= 1, 240) >= 1)
        return True

    def no_panic(what):
        bad = [l for l in d("log", timeout=60)[1].splitlines() if re.search(r"KERNEL PANIC|\bOops\b|ZOMBIE", l)]
        check(f"no panic in the console log ({what})", not bad, str(bad[:3]))

    try:
        imgclone.clone_file(root_src, root)
        if not start("first boot", "nvme.rw=1"):
            return 1
        # The kernel's own lines in their order, from the kernel's buffer (the console log has the programs' lines between them).
        log = sh("dmesg | grep -a 'kmod\\]'", 90)
        root_at = log.find("modules are requested from modprobe")
        check("modprobe is asked from the pivot on", root_at >= 0, log[-600:])

        # ---- the build -------------------------------------------------------------------------------------
        in_initrd = words("cat /proc/kmod_initrd")
        on_root = words("ls /lib/modules/$(cat /proc/kmod_buildid)/")
        only_root = words("cat /proc/kmod_initrd | grep -q '^modules.root$' && echo yes")
        check("the initrd carries the disk modules", all(m + ".kmod" in in_initrd for m in INITRD), str(in_initrd))
        check("the initrd carries no other driver", not [m for m in PRESENT + ABSENT if m + ".kmod" in in_initrd], str(in_initrd))
        check("the initrd names the modules of the root (modules.root)", only_root == ["yes"], str(in_initrd))
        check("the root has every module", all(m + ".kmod" in on_root for m in INITRD + PRESENT + ABSENT),
              str([m for m in INITRD + PRESENT + ABSENT if m + ".kmod" not in on_root]))
        check("the root has modules.alias, modules.softdep and modules.dep",
              all(f in on_root for f in ("modules.alias", "modules.softdep", "modules.dep")), str(on_root))
        check("modules.dep names a dependency", num("grep -c '^iwlwifi.kmod: wifi_stack.kmod' /lib/modules/$(cat /proc/kmod_buildid)/modules.dep") == 1)
        check("init copied nothing to /run/modules", num("ls /run/modules 2>/dev/null | grep -c .") == 0)
        check("the root file system is built in", config("F2FS_FS") == "y" and num("grep -c '^f2fs ' /proc/modules") == 0)

        # ---- device files of modules that are not loaded ----------------------------------------------------
        for name, node in (("fuse", "a:e5"), ("kvm", "a:e8")):
            o = words(f"stat -c '%F %t:%T %a' /dev/{name}")
            check(f"/dev/{name} is there", o == ["character", "special", "file", node, "666"], str(o))

        # ---- every device has its driver, from the right place ---------------------------------------------
        mods = modules()
        for m in INITRD:
            check(f"{m} is loaded from the initrd", mods.get(m, ("", 0))[0] == "Live"
                  and re.search(rf"\[kmod\] {m} loaded id", log[:root_at]) is not None, str(mods.get(m)))
        check("nvme holds the root disk", mods.get("nvme", ("", 0))[1] > 0 and num("grep -c ' / ' /proc/mounts") >= 1, str(mods.get("nvme")))
        after = log[root_at:]
        for m in PRESENT:
            check(f"{m} is loaded from the root file system and holds its device",
                  mods.get(m, ("", 0))[0] == "Live" and mods[m][1] > 0 and re.search(rf"\[kmod\] {m} loaded id", after) is not None, str(mods.get(m)))
        check("no module failed", not [m for m, s in mods.items() if s[0] != "Live"], str(mods))
        loaded_absent = [m for m in ABSENT if m in mods]
        check("a module without its hardware is not loaded", not loaded_absent, str(loaded_absent))
        missing = [l for l in log.splitlines() if "not found in initrd" in l or "NotFound" in l]
        check("the kernel asked the initrd for no module that it does not carry", not missing, str(missing[:4]))

        # ---- order -----------------------------------------------------------------------------------------
        pos = [log.find(f"[kmod] coldplug {s}: modprobe is asked for") for s in STAGES]
        seen = [p for p in pos if p >= 0]
        check("display and input are asked for, and first", pos[0] >= 0 and pos[1] >= 0 and seen == sorted(seen) and seen[:2] == pos[:2], str(pos))
        check("the pci stage ran", pos[2] >= 0, str(pos))
        # Platform and usb devices are asked for only when there are some that nobody has.
        for i, s in enumerate(STAGES):
            if pos[i] >= 0:
                check(f"the {s} stage ended", re.search(rf"coldplug {s}: done after \d+ ms", log) is not None)
        m = re.search(r"coldplug: display and input asked for after (\d+) ms, init goes on", log)
        check("init waited for display and input", m is not None, log[log.find("coldplug"):][:600])
        if m:
            print(f"  info display and input after {m.group(1)} ms; " + " ".join(re.findall(r"coldplug(?: \w+)?: done after \d+ ms", log)))
            check("and not for long", int(m.group(1)) < 15000, m.group(1))
            gpu, hid = (re.search(rf"\[kmod\] {x} loaded id", log) for x in ("virtio_gpu", "usb_hid"))
            # The line is written in init's pivot_root, which returns after it.
            check("the display and the keyboard were there before init went on",
                  gpu is not None and hid is not None and root_at < gpu.start() < m.start() and root_at < hid.start() < m.start())
            net = re.search(r"\[kmod\] e1000e loaded id", log)
            check("the network card came after them", net is not None and net.start() > m.start())
        check("no stage ran into its limit", "has not ended after" not in log and "not ready after" not in log and "no answer from" not in log)
        check("the USB keyboard was kept for its module", "kept until the root file system is there" in log)

        # ---- the devices work ------------------------------------------------------------------------------
        check("a display device is there", num("ls /dev/dri/ 2>/dev/null | grep -c '^card'") >= 1)
        check("the keyboard and the mouse are input devices", num("ls /dev/input/ 2>/dev/null | grep -c '^event'") >= 2, sh("ls /dev/input")[-200:])
        check("both network cards are interfaces", until("ls /sys/class/net | grep -c '^eth'", lambda v: v >= 2, 30) >= 2, sh("ls /sys/class/net")[-200:])
        check("the network works", until("ping -c 1 -W 2 10.0.2.2 >/dev/null 2>&1 && echo 1 || echo 0", lambda v: v == 1, 60) == 1, sh("ip addr")[-600:])
        o = sh("mkdir -p /tmp/pcm/m && dd if=/dev/zero of=/tmp/pcm/x.img bs=1M count=8 2>/dev/null && mkfs.vfat /tmp/pcm/x.img 2>&1; echo MKFS_RC=$?")
        check("a FAT image can be made", "MKFS_RC=0" in o, o[-300:])
        check("fat is not loaded before", num("grep -c '^fat ' /proc/modules") == 0)
        o = sh("mount -t vfat -o ro,loop /tmp/pcm/x.img /tmp/pcm/m 2>&1; echo MNT_RC=$?")
        check("a mount loads the module of its file system", "MNT_RC=0" in o and num("grep -c '^fat ' /proc/modules") == 1, o[-300:])
        sh("umount /tmp/pcm/m; rm -rf /tmp/pcm")
        o = sh("(exec 3<>/dev/fuse) && echo OPEN_$((40+2))")
        check("opening /dev/fuse loads fuse", "OPEN_42" in o and num("grep -c '^fuse .*Live' /proc/modules") == 1, o[-300:])
        no_panic("first boot")

        # ---- second boot: the blacklist of the command line counts for these requests ------------------------
        if start("blacklist", "nvme.rw=1 modules.blacklist=e1000e,hda"):
            mods = modules()
            check("blacklisted modules are not loaded", "e1000e" not in mods and "hda" not in mods, str(sorted(mods)))
            check("the others are", all(mods.get(m, ("", 0))[0] == "Live" for m in PRESENT if m not in ("e1000e", "hda")), str(sorted(mods)))
            no_panic("second boot")
            slow = True
        else:
            fails.append("second boot")
            slow = False

        # ---- without nvme.rw: read-only until root clears the flag, and the disk of an Amazon root ---------------
        def ro(disk):
            return num(f"cat /sys/class/block/{disk}/ro")

        def wtest(disk, mib):
            return "WTEST OK" in sh(f"/bin/lsblk --wtest /dev/{disk} {mib << 20}")

        def on_disk(mib):
            with open(data, "rb") as f:
                f.seek(mib << 20)
                return f.read(4096) == b"\xa5" * 4096

        with open(data, "wb") as f:
            f.truncate(64 << 20)
        extra = env.get("LEANDROS_QEMU_EXTRA")
        env["LEANDROS_QEMU_EXTRA"] = f"-drive if=none,id=nv,format=raw,file={data} -device nvme,serial=pcmod0,drive=nv"
        env["LEANDROS_ROOTFS_BUS"] = "virtio"
        if start("no nvme.rw", ""):
            check("nvme is a module here too", modules().get("nvme", ("", 0))[0] == "Live")
            check("the NVMe disk is read-only", ro("nvme0n1") == 1)
            check("a write to it is refused", not wtest("nvme0n1", 1))
            o = sh("chmod 666 /dev/nvme0n1; su leandro -c '/bin/lsblk --setrw /dev/nvme0n1' 2>&1")
            check("a user may not clear the flag", "BLKROSET(0) = -" in o and ro("nvme0n1") == 1, o[-300:])
            o = sh("/bin/lsblk --setrw /dev/nvme0n1 2>&1")
            check("root clears the flag", "BLKROSET(0) = 0" in o and ro("nvme0n1") == 0, o[-300:])
            check("a write is accepted then", wtest("nvme0n1", 2))
            o = sh("/bin/lsblk --setro /dev/nvme0n1 2>&1")
            check("root sets the flag again", "BLKROSET(1) = 0" in o and ro("nvme0n1") == 1, o[-300:])
            check("and a write is refused again", not wtest("nvme0n1", 3))
            no_panic("no nvme.rw")
            d("stop", timeout=60)
            check("only the accepted write is on the disk", [on_disk(i) for i in (1, 2, 3)] == [False, True, False])
        else:
            fails.append("boot without nvme.rw")
        env["LEANDROS_ROOTFS_BUS"] = "nvme"
        if start("Amazon root", "nvme.quirks=amzn"):
            check("the disk of the root is writable without nvme.rw", ro("nvme0n1") == 0)
            o = sh("echo x > /root/pcm.rw && sync && rm /root/pcm.rw && echo RW_$((40+2))")
            check("the root file system takes a write", "RW_42" in o, o[-300:])
            check("the other NVMe disk stays read-only", ro("nvme1n1") == 1 and not wtest("nvme1n1", 1))
            no_panic("Amazon root")
        else:
            fails.append("boot with an Amazon root")
        if extra is None:
            del env["LEANDROS_QEMU_EXTRA"]
        else:
            env["LEANDROS_QEMU_EXTRA"] = extra

        # ---- a slow display driver, and a PCI driver that does not end ---------------------------
        # The first driver of the pci stage hangs, so all the others come after it.
        order = [m for m in re.findall(r"\[kmod\] (\w+) loaded id", log[pos[2]:]) if m in PRESENT and m not in ("virtio_gpu", "usb_hid")]
        if slow:
            check("the pci stage loaded several drivers", len(order) >= 3, str(order))
        if slow and order:
            hang = order[0]
            o = sh("mkdir -p /etc/modprobe.d && printf 'install virtio_gpu sleep 45; exec modprobe -i virtio_gpu\\ninstall "
                   f"{hang} exec sleep 900\\n' > /etc/modprobe.d/pcm.conf && sync && echo CONF_$((40+2))")
            check("the configuration for the hanging driver is written", "CONF_42" in o, o[-300:])
            if start(f"hanging {hang}", "nvme.rw=1"):
                log = sh("dmesg | grep -a 'kmod\\]'", 90)
                again = "modprobe has not ended after"
                hid, early, disp, pci = (log.find(x) for x in ("[kmod] usb_hid loaded id", "init goes on", f"coldplug display: {again}", f"coldplug pci: {again}"))
                check("the slow display driver was noticed", disp >= 0, log[-1500:])
                check("the keyboard did not wait for it", 0 <= hid < min(disp, early), str((hid, early, disp)))
                check("the hanging driver was noticed", pci >= 0, log[-1500:])
                for m in PRESENT:
                    if m != hang:
                        check(f"{m} is loaded although {hang} hangs",
                              until(f"grep -c '^{m} .*Live' /proc/modules", lambda v: v == 1, 90) == 1)
                check(f"{hang} is not loaded", num(f"grep -c '^{hang} ' /proc/modules") == 0)
                no_panic("hanging driver")
            else:
                fails.append("boot with a hanging driver")

        # ---- the disk controller of the root has no driver: the console says so ------------------------------
        if start("no root", "rootwait=5 modules.blacklist=nvme", login=False):
            end = time.time() + 240
            while True:   # the last line of init's attempt
                con = d("log", timeout=60)[1]
                if "mount /dev/root failed" in con or time.time() > end:
                    break
                time.sleep(2)
            said = re.findall(r"root disk not found yet: disk controller .*", con)
            check("init gives up without its root", "mount /dev/root failed" in con, con[-1500:])
            check("the console names the NVMe controller and why it has no driver",
                  any("class 010802" in l and "module nvme is not loaded: blacklisted" in l for l in said), str(said))
            check("each controller is named once", len(said) == len(set(said)), str(said))
            if "ahci.kmod" not in in_initrd:
                check("and the SATA controller, which has no module in the initrd",
                      any("class 010601" in l and "the initrd has no module for it" in l for l in said), str(said))
        else:
            fails.append("boot without a root")
    finally:
        d("stop", timeout=60)
        for f in (boot, root, data):
            if os.path.exists(f):
                os.unlink(f)
    print("pcmod: " + ("FAIL " + ", ".join(fails) if fails else "PASS"))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
