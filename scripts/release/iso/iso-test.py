#!/usr/bin/env python3
"""iso-test.py: boot the PC release image in QEMU, install from it, boot the installed disk.

  iso-test.py <leandros-V-pc-x86_64.iso | .iso.xz> [--work DIR] [--steps usb,install,installed,cd,bios]
                                                   [--bus nvme|virtio] [--smp N] [--mem SIZE]

It needs nothing of the tree but this file and scripts/fsck-f2fs.py (when present), so it also tests an image that
was downloaded. Everything goes over the serial console: the released image has no ssh key and no password, the
live session's user logs in without one.

Steps (default: usb,install,installed,cd):
  usb        the image as a USB stick (usb-storage on xHCI), UEFI: the serial login comes; / is an overlay with
             the image's root partition below, read-only; root= names that partition; the live user has sudo
             without a password; root and the image's own accounts have no password, the image no host key and
             no machine id; the installer sees the stick as the boot disk
  install    in that boot: leandros-install onto a blank disk (--bus, default nvme), with an account
  installed  the installed disk alone: root and /home are its partitions, no leandros.live, the account of the
             install logs in with its password, sudo asks for it, nothing of the live session is there
  cd         the image in a USB CD drive (2048-byte sectors, read-only), UEFI: the same checks as `usb`, and a
             dry run of the installer
  bios       the image as a USB stick with SeaBIOS instead of UEFI: the serial login comes

After the usb and install steps the image file must have the sha256 it had before: the medium is never written,
although the stick is attached writable.

Exit 0 and "PASS: iso-test ..." when every step held. One VM at a time; KVM when /dev/kvm can be used.
"""
import argparse
import hashlib
import os
import re
import select
import shutil
import struct
import subprocess
import sys
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
OVMF_CODE = ["/usr/share/edk2/x64/OVMF_CODE.4m.fd", "/usr/share/OVMF/OVMF_CODE_4M.fd", "/usr/share/OVMF/OVMF_CODE.fd",
             "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd", "/usr/share/edk2/ovmf/OVMF_CODE.fd", "/usr/share/qemu/edk2-x86_64-code.fd",
             "/opt/homebrew/share/qemu/edk2-x86_64-code.fd"]
OVMF_VARS = ["/usr/share/edk2/x64/OVMF_VARS.4m.fd", "/usr/share/OVMF/OVMF_VARS_4M.fd", "/usr/share/OVMF/OVMF_VARS.fd",
             "/usr/share/edk2-ovmf/x64/OVMF_VARS.fd", "/usr/share/edk2/ovmf/OVMF_VARS.fd", "/usr/share/qemu/edk2-i386-vars.fd",
             "/opt/homebrew/share/qemu/edk2-i386-vars.fd"]
LIVE_USER = "leandro"
NEW_USER = "tester"
NEW_PASS = "Vier-Kiesel-93-Lampe"       # only ever in this throwaway disk image
ANSI = re.compile(rb"\x1b\[[0-9;?]*[a-zA-Z]|\x1b[=>78]|\r")


class Fail(Exception):
    pass


def ok(msg):
    print(f"ok: {msg}", flush=True)


def first(paths, what):
    for p in paths:
        if os.path.exists(p):
            return p
    raise Fail(f"{what} not found (looked in {' '.join(paths)})")


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(1 << 22)
            if not b:
                return h.hexdigest()
            h.update(b)

LOADER_TRIES = 3


class VM:
    """One QEMU with its serial console on a pipe."""

    def __init__(self, name, work, drives, uefi=True, smp="4", mem="4G"):
        self.name = name
        self.log_path = os.path.join(work, f"{name}.log")
        self.log = open(self.log_path, "wb")
        kvm = os.access("/dev/kvm", os.R_OK | os.W_OK)
        cmd = [os.environ.get("QEMU", "qemu-system-x86_64"), "-machine", "q35", "-smp", smp, "-m", mem,
               *(["-accel", "kvm", "-cpu", "host"] if kvm else ["-accel", "tcg", "-cpu", "max"]),
               "-display", "none", "-vga", "none", "-serial", "stdio", "-monitor", "none", "-nic", "none",
               "-device", "virtio-rng-pci", "-device", "qemu-xhci,id=xhci", "-no-reboot"]
        if uefi:
            vars_fd = os.path.join(work, f"{name}-vars.fd")
            shutil.copyfile(first(OVMF_VARS, "UEFI variable store"), vars_fd)
            cmd += ["-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={first(OVMF_CODE, 'UEFI firmware')}",
                    "-drive", f"if=pflash,unit=1,format=raw,file={vars_fd}"]
        cmd += drives
        self.scale = 1 if kvm else 8
        self.accel = "kvm" if kvm else "tcg"
        self.cmd = cmd
        self.start()

    def start(self):
        self.buf = b""
        self.seen = 0
        self.p = subprocess.Popen(self.cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        os.set_blocking(self.p.stdout.fileno(), False)
        self.pend = b""
        print(f"== {self.name}: QEMU pid {self.p.pid} ({self.accel}), log {self.log_path}", flush=True)

    def pump(self, wait):
        r, _, _ = select.select([self.p.stdout], [], [], wait)
        if r:
            try:
                d = os.read(self.p.stdout.fileno(), 65536)
            except BlockingIOError:
                d = b""
            if d:
                self.log.write(d)
                self.log.flush()
                # An escape sequence may be cut by the read: keep its start for the next one.
                d = self.pend + d
                cut = d.rfind(b"\x1b")
                if cut >= 0 and len(d) - cut < 16 and not ANSI.match(d, cut):
                    d, self.pend = d[:cut], d[cut:]
                else:
                    self.pend = b""
                self.buf += ANSI.sub(b"", d)
                return True
        return False

    def send(self, text):
        self.p.stdin.write(text.encode())
        self.p.stdin.flush()

    def expect(self, pattern, timeout, what=None):
        """Wait for the regex after everything already consumed; returns the match."""
        rx = re.compile(pattern.encode() if isinstance(pattern, str) else pattern, re.S)
        end = time.time() + timeout * self.scale
        while True:
            m = rx.search(self.buf, self.seen)
            if m:
                self.seen = m.end()
                return m
            if self.p.poll() is not None and not self.pump(0.2):
                raise Fail(f"{self.name}: QEMU ended while waiting for {what or pattern!r} (see {self.log_path})")
            if time.time() > end:
                tail = self.buf[-600:].decode(errors="replace")
                raise Fail(f"{self.name}: no {what or pattern!r} within {timeout * self.scale} s; the console ends with:\n{tail}")
            self.pump(0.5)

    def past_loader(self):
        """Wait until Limine has handed over to the kernel. Under KVM the firmware's disk reads sometimes never
        complete (USB and NVMe, any image layout, not under TCG): the loader then reports that it cannot open the
        kernel, or stands still. No code of the system has run by then, so the VM is started again: LOADER_TRIES
        times at most, and every restart is printed."""
        for n in range(1, LOADER_TRIES + 1):
            end = time.time() + 45 * self.scale
            while time.time() < end and self.p.poll() is None:
                if re.search(rb"PANIC: limine|ELF entry point|login: ?$", self.buf):
                    break
                self.pump(0.5)
            if b"PANIC: limine" not in self.buf and (b"ELF entry point" in self.buf or b"Loading executable" not in self.buf):
                return                        # in the kernel, or a loader that prints nothing: the login decides
            why = "reported a read error" if b"PANIC: limine" in self.buf else "stood still"
            if n == LOADER_TRIES:
                raise Fail(f"{self.name}: the boot loader {why} in {n} starts out of {n} (see {self.log_path})")
            print(f"NOTE: {self.name}: the boot loader {why} before the kernel started; start {n + 1} of {LOADER_TRIES}", flush=True)
            self.p.kill()                     # our own child, by its handle
            self.p.wait()
            self.start()

    def login(self, user, password, timeout=420):
        """Reach a shell on the serial console."""
        self.past_loader()
        self.expect(r"login: ?$", timeout, "the serial login prompt")
        if b"Kernel panic" in self.buf or b"KERNEL PANIC" in self.buf:
            raise Fail(f"{self.name}: kernel panic during the boot")
        time.sleep(1)
        self.send(user + "\n")
        m = self.expect(r"[Pp]assword: ?$|[$#] $", 60, "a password prompt or a shell")
        if b"assword" in m.group(0):
            self.send(password + "\n")
        # A line of our own makes sure a shell answers, whatever its prompt looks like.
        out = self.run("id -un", 60)
        if out.strip().splitlines()[-1:] != [user]:
            raise Fail(f"{self.name}: logged in as {out.strip()!r}, wanted {user}")
        ok(f"{self.name}: serial login as {user}")

    def run(self, cmd, timeout=60, check=True):
        """Run a shell command, return its output; with check, a status other than 0 fails."""
        tag = uuid.uuid4().hex[:10]
        self.seen = len(self.buf)
        # The echo of this line holds "$?" where the output holds digits, so only the result matches.
        self.send(f"{cmd}; echo \"<<{tag}:$?>>\"\n")
        m = self.expect(rf"<<{tag}:(\d+)>>", timeout, f"the end of `{cmd[:60]}`")
        start = self.buf.rfind(b'>>"', 0, m.start())
        out = self.buf[start + 3 if start >= 0 else 0:m.start()].decode(errors="replace").replace("\n\n", "\n").strip("\n")
        rc = int(m.group(1))
        if check and rc != 0:
            raise Fail(f"{self.name}: `{cmd}` exited {rc}:\n{out[-1500:]}")
        return out if check else (rc, out)

    def poweroff(self, cmd="poweroff"):
        try:
            self.send(cmd + "\n")
            end = time.time() + 90 * self.scale
            while self.p.poll() is None and time.time() < end:
                self.pump(0.5)
        finally:
            self.kill()

    def kill(self):
        if self.p.poll() is None:
            self.p.kill()                     # our own child, by its handle
            self.p.wait()
        self.log.close()


def usb_disk(path, boot=True, ro=False):
    return ["-drive", f"if=none,id=stick,format=raw,file={path}{',readonly=on' if ro else ''}",
            "-device", f"usb-storage,bus=xhci.0,drive=stick{',bootindex=0' if boot else ''}"]


def usb_cd(path):
    return ["-drive", f"if=none,id=cd,format=raw,media=cdrom,readonly=on,file={path}",
            "-device", "usb-storage,bus=xhci.0,drive=cd,bootindex=0"]


def target_disk(path, bus, boot=False):
    b = ",bootindex=0" if boot else ""
    if bus == "nvme":
        return ["-drive", f"if=none,id=tgt,format=raw,file={path}", "-device", f"nvme,drive=tgt,serial=leandrosiso{b}"]
    return ["-drive", f"if=none,id=tgt,format=raw,file={path}", "-device", f"virtio-blk-pci,drive=tgt{b}"]


def image_layout(path):
    """(root PARTUUID, [(number, type, start, bytes)]) from the image's GPT."""
    with open(path, "rb") as f:
        f.seek(512)
        h = f.read(512)
        if h[:8] != b"EFI PART":
            raise Fail("the image has no GPT at byte 512")
        ent_lba, n, esz = struct.unpack_from("<QII", h, 72)
        f.seek(ent_lba * 512)
        ents = f.read(n * esz)
    parts = []
    for i in range(n):
        e = ents[i * esz:(i + 1) * esz]
        if e[:16] != bytes(16):
            first_lba, last = struct.unpack_from("<QQ", e, 32)
            parts.append((i + 1, str(uuid.UUID(bytes_le=e[0:16])), str(uuid.UUID(bytes_le=e[16:32])), first_lba * 512, (last + 1 - first_lba) * 512))
    return parts


ROOT_TYPE = "3f2d991b-d385-4fff-9cf1-a0db03062de5"


def live_checks(vm, root_uuid, medium):
    """What must hold in a live session, whatever the medium."""
    cmdline = vm.run("cat /proc/cmdline")
    if f"root=PARTUUID={root_uuid}" not in cmdline or "leandros.live=1" not in cmdline:
        raise Fail(f"{medium}: unexpected kernel command line: {cmdline}")
    mounts = vm.run("cat /proc/mounts")
    root_lines = [l.split() for l in mounts.splitlines() if len(l.split()) > 2 and l.split()[1] == "/"]
    if not root_lines or root_lines[-1][2] != "overlay":
        raise Fail(f"{medium}: / is not an overlay:\n{mounts}")
    low = [l.split() for l in mounts.splitlines() if len(l.split()) > 3 and l.split()[1] == "/run/live/ro"]
    if not low or low[-1][2] != "f2fs" or "ro" not in low[-1][3].split(","):
        raise Fail(f"{medium}: the root volume is not mounted read-only on /run/live/ro:\n{mounts}")
    if any(len(l.split()) > 1 and l.split()[1] == "/home" for l in mounts.splitlines()):
        raise Fail(f"{medium}: the live session mounted a /home volume")
    ok(f"{medium}: / is an overlay over {low[-1][0]} (read-only), root=PARTUUID={root_uuid}")
    vm.run("sudo -n true")
    vm.run("test -e /run/leandros-live && sudo -n touch /etc/written-in-memory && test -e /etc/written-in-memory && test ! -e /run/live/ro/etc/written-in-memory")
    ok(f"{medium}: the session can write, and the write is not on the medium")
    vm.run("sudo -n true")
    shadow = vm.run("sudo -n cat /run/live/ro/etc/shadow")
    fields = {l.split(":")[0]: l.split(":")[1] for l in shadow.splitlines() if l.count(":") >= 2}
    bad = {u: h for u, h in fields.items() if not h.startswith("!") and h != "*"}
    if bad or "root" not in fields:
        raise Fail(f"{medium}: the image's /etc/shadow has accounts with a password or none at all: {sorted(bad)}")
    live = vm.run("sudo -n cat /etc/shadow")
    lf = {l.split(":")[0]: l.split(":")[1] for l in live.splitlines() if l.count(":") >= 2}
    if lf.get(LIVE_USER) != "" or not lf.get("root", "").startswith("!"):
        raise Fail(f"{medium}: live /etc/shadow: {LIVE_USER}={lf.get(LIVE_USER)!r} root={lf.get('root')!r}")
    ok(f"{medium}: every account of the image is locked; only the live session's {LIVE_USER} has no password")
    ident = vm.run("sudo -n sh -c 'ls /run/live/ro/etc/ssh/ /run/live/ro/etc/machine-id /run/live/ro/var/lib/dbus/machine-id "
                   "/run/live/ro/root/.ssh /run/live/ro/home/*/.ssh 2>/dev/null; cat /run/live/ro/etc/leandros/network/profiles.a "
                   "/run/live/ro/etc/leandros/network/profiles.b /run/live/ro/etc/leandros/wifi.conf 2>/dev/null; true'")
    leaks = [l for l in ident.splitlines() if re.search(r"ssh_host_|machine-id|authorized_keys|id_[a-z0-9]+|ssid|psk", l)]
    if leaks:
        raise Fail(f"{medium}: the image carries identity or network data: {leaks}")
    ok(f"{medium}: no host key, machine id, ssh key or saved network in the image")
    lst = vm.run("sudo -n leandros-install list --json", 120)
    boots = re.findall(r'\{[^\n]*"boot":true[^\n]*\}', lst)
    if len(boots) != 1 or '"eligible":false' not in boots[0]:
        raise Fail(f"{medium}: the installer does not see exactly one boot disk:\n{lst}")
    name = re.search(r'"name":"([^"]+)"', boots[0]).group(1)
    ok(f"{medium}: the installer names {name} as the boot disk")
    return lst


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("image")
    ap.add_argument("--work", default=None)
    ap.add_argument("--steps", default="usb,install,installed,cd")
    ap.add_argument("--bus", default="nvme", choices=("nvme", "virtio"))
    ap.add_argument("--smp", default="4")
    ap.add_argument("--mem", default="4G")
    a = ap.parse_args()
    steps = [s for s in a.steps.split(",") if s]
    for s in steps:
        if s not in ("usb", "install", "installed", "cd", "bios"):
            sys.exit(f"unknown step: {s}")
    if "install" in steps and "usb" not in steps:
        sys.exit("the install step runs in the boot of the usb step: give both")
    work = os.path.abspath(a.work or os.path.join(os.path.dirname(os.path.abspath(a.image)), "iso-test-work"))
    os.makedirs(work, exist_ok=True)
    image = os.path.abspath(a.image)
    made = []
    vm = None
    t0 = time.time()
    try:
        if image.endswith(".xz"):
            out = os.path.join(work, os.path.basename(image)[:-3])
            print(f"== unpacking {os.path.basename(image)}", flush=True)
            with open(out, "wb") as o:
                subprocess.run(["xz", "-dc", image], stdout=o, check=True)
            made.append(out)
            image = out
        parts = image_layout(image)
        roots = [p for p in parts if p[1] == ROOT_TYPE]
        if len(roots) != 1:
            raise Fail(f"want exactly one LeandrOS root partition in the image, found {len(roots)}")
        root_uuid = roots[0][2]
        size = os.path.getsize(image)
        if size % 2048:
            raise Fail("the image is not a multiple of 2048 bytes: no optical drive can hold it")
        before = sha256(image)
        ok(f"image {size >> 20} MiB, root partition {roots[0][4] >> 20} MiB PARTUUID {root_uuid}, sha256 {before[:16]}…")
        target = os.path.join(work, "target.img")
        new_root = None

        if "usb" in steps:
            if "install" in steps:
                if os.path.exists(target):
                    os.unlink(target)
                with open(target, "wb") as f:
                    f.truncate(24 << 30)
                made.append(target)
            vm = VM("usb", work, usb_disk(image) + (target_disk(target, a.bus) if "install" in steps else []), smp=a.smp, mem=a.mem)
            vm.login(LIVE_USER, "")
            lst = live_checks(vm, root_uuid, "usb")
            if "install" in steps:
                dev = "/dev/nvme0n1" if a.bus == "nvme" else "/dev/vda"
                if not re.search(r'"name":"%s"[^\n]*"eligible":true' % dev[5:], lst):
                    raise Fail(f"usb: {dev} is not an eligible target:\n{lst}")
                rc, out = vm.run(f"sudo -n leandros-install install --target {dev} --yes --json > /tmp/noacct.log 2>&1", 120, check=False)
                msg = vm.run("cat /tmp/noacct.log")
                if rc == 0 or "account" not in msg:
                    raise Fail(f"usb: an install without an account was not refused (rc {rc}):\n{msg}")
                ok("usb: an install without --user is refused (the image has no account with a password)")
                t = time.time()
                vm.run(f"printf '%s\\n' '{NEW_PASS}' | sudo -n leandros-install install --target {dev} --yes --json "
                       f"--user {NEW_USER} --password-stdin --timezone UTC > /tmp/install.log 2>&1; r=$?; tail -c 1500 /tmp/install.log; "
                       f"test $r = 0", 3600)
                done = vm.run("grep '\"ev\":\"done\"' /tmp/install.log")
                new_root = re.search(r'"root_partuuid":"([^"]+)"', done).group(1)
                ok(f"install: done in {time.time() - t:.0f} s, root PARTUUID {new_root}")
            vm.poweroff("sudo -n poweroff")
            vm = None
            after = sha256(image)
            if after != before:
                raise Fail(f"the image was written while it was the boot stick: sha256 {before} -> {after}")
            ok("the image file is unchanged after the boot from it" + (" and the install" if "install" in steps else ""))

        if "installed" in steps:
            if not os.path.exists(target):
                raise Fail("no installed disk: run the usb and install steps first (same --work)")
            vm = VM("installed", work, target_disk(target, a.bus, boot=True), smp=a.smp, mem=a.mem)
            vm.login(NEW_USER, NEW_PASS)
            cmdline = vm.run("cat /proc/cmdline")
            if "leandros.live" in cmdline or "root=PARTUUID=" not in cmdline or (new_root and f"root=PARTUUID={new_root}" not in cmdline):
                raise Fail(f"installed: unexpected kernel command line: {cmdline}")
            mounts = vm.run("cat /proc/mounts")
            p = "/dev/nvme0n1p" if a.bus == "nvme" else "/dev/vda"
            if not re.search(rf"^{p}2 / f2fs ", mounts, re.M) or not re.search(rf"^{p}4 /home f2fs ", mounts, re.M):
                raise Fail(f"installed: root and /home are not partitions 2 and 4 of the disk:\n{mounts}")
            ok("installed: boots alone, / and /home are its own partitions, no leandros.live")
            rc, _ = vm.run("sudo -n true", check=False)
            if rc == 0:
                raise Fail("installed: sudo works without a password")
            rc, _ = vm.run("test -e /run/leandros-live || test -e /etc/written-in-memory || grep -q initial_session /etc/greetd/greetd.conf "
                           "|| grep -q NOPASSWD:.ALL /etc/sudoers 2>/dev/null || test -e /etc/xdg/autostart/com.leandros.Installer.desktop", check=False)
            if rc == 0:
                raise Fail("installed: something of the live session is on the installed system")
            shadow = vm.run(f"printf '%s\\n' '{NEW_PASS}' | sudo -S cat /etc/shadow 2>/dev/null")
            f = {l.split(":")[0]: l.split(":")[1] for l in shadow.splitlines() if l.count(":") >= 2}
            if not f.get(NEW_USER, "").startswith("$6$") or not f.get("root", "").startswith("!") or LIVE_USER in f:
                raise Fail(f"installed: accounts: {NEW_USER}={f.get(NEW_USER, '')[:4]!r} root={f.get('root')!r} {LIVE_USER} present={LIVE_USER in f}")
            ok(f"installed: {NEW_USER} has the password of the install, root is locked, sudo asks, nothing of the live session")
            ident = vm.run("i=0; while [ ! -s /etc/machine-id ] && [ $i -lt 60 ]; do sleep 1; i=$((i+1)); done; test -s /etc/machine-id && ls /etc/ssh/")
            if "ssh_host_" not in ident:
                raise Fail(f"installed: no host key was made on the first boot: {ident}")
            ok("installed: the first boot made a host key and a machine id")
            vm.poweroff(f"printf '%s\\n' '{NEW_PASS}' | sudo -S poweroff")
            vm = None

        if "cd" in steps:
            blank = os.path.join(work, "cd-target.img")
            with open(blank, "wb") as f:
                f.truncate(24 << 30)
            made.append(blank)
            vm = VM("cd", work, usb_cd(image) + ["-drive", f"if=none,id=tgt,format=raw,file={blank}", "-device", "nvme,drive=tgt,serial=leandroscd"],
                    smp=a.smp, mem=a.mem)
            vm.login(LIVE_USER, "")
            live_checks(vm, root_uuid, "cd")
            dry = vm.run("sudo -n leandros-install install --target /dev/nvme0n1 --dry-run --json 2>&1", 120)
            if '"dry_run":true' not in dry or "leandros.live" in dry.split('"new":')[-1]:
                raise Fail(f"cd: the installer's dry run did not finish, or keeps leandros.live in the new boot entry:\n{dry[-1500:]}")
            ok("cd: 2048-byte sectors, read-only: the installer finds its source and plans an install without leandros.live")
            vm.poweroff("sudo -n poweroff")
            vm = None

        if "bios" in steps:
            vm = VM("bios", work, usb_disk(image, ro=True), uefi=False, smp=a.smp, mem=a.mem)
            vm.login(LIVE_USER, "")
            live_checks(vm, root_uuid, "bios")
            vm.poweroff("sudo -n poweroff")
            vm = None

        print(f"PASS: iso-test {os.path.basename(image)} steps={','.join(steps)} ({time.time() - t0:.0f} s)", flush=True)
        return 0
    except Fail as e:
        print(f"FAIL: {e}", flush=True)
        return 1
    finally:
        if vm is not None:
            vm.kill()
        for p in made:
            if os.path.exists(p) and not os.environ.get("ISO_TEST_KEEP"):
                os.unlink(p)


if __name__ == "__main__":
    sys.exit(main())
