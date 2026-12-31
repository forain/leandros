#!/usr/bin/env python3
"""iso-test.py: boot the PC release image in QEMU, install from it, boot the installed disk.

  iso-test.py <leandros-V-pc-x86_64.iso | .iso.xz> [--work DIR] [--steps usb,install,installed,cd,bios,desktop]
                                                   [--bus nvme|virtio|sata] [--cd usb|sata] [--smp N] [--mem SIZE]

It needs nothing of the tree but this file and scripts/fsck-f2fs.py (when present), so it also tests an image that
was downloaded. Everything goes over the serial console: the released image has no ssh key and no password, the
live session's user logs in without one.

Steps (default: usb,install,installed,cd):
  usb        the image as a USB stick (usb-storage on xHCI), UEFI: the serial login comes; / is an overlay with
             the image's root partition below, read-only; root= names that partition; the live user has sudo
             without a password; root and the image's own accounts have no password, the image no host key and
             no machine id; the installer sees the stick as the boot disk
  install    in that boot: leandros-install onto a blank disk (--bus, default nvme; sata needs a kernel with the AHCI
             driver), with an account
  installed  the installed disk alone: root and /home are its partitions, no leandros.live, the account of the
             install logs in with its password, sudo asks for it, nothing of the live session is there
  cd         the image in a CD drive (2048-byte sectors, read-only; --cd usb or sata, the second needs a kernel with
             the AHCI driver), UEFI: the same checks as `usb`, and a dry run of the installer
  bios       the image as a USB stick with SeaBIOS instead of UEFI: the serial login comes
  desktop    the image as a USB stick with a GPU (virtio-gpu, OpenGL of this host): COSMIC comes up by itself, the
             installer does not; "Install LeandrOS" is an icon on the desktop, a double click on it opens the
             installer, which lists the blank disk without a password: its backend runs as root.
             Pictures: <work>/desktop-*.png

After the usb and install steps the image file must have the sha256 it had before: the medium is never written,
although the stick is attached writable.

Exit 0 and "PASS: iso-test ..." when every step held. One VM at a time; KVM when /dev/kvm can be used.
"""
import argparse
import base64
import hashlib
import json
import os
import re
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import zlib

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


class Qmp:
    """QEMU's control socket. A thread asks for the status ten times a second: with KVM, QEMU's main loop
    sometimes sleeps on a finished disk read until something else wakes it (seen with 11.1.4 in the firmware and
    the boot loader, 4 of 40 boots; 0 of 40 with this thread, 0 of 40 under TCG)."""

    def __init__(self, path):
        end = time.time() + 20
        while True:
            self.s = socket.socket(socket.AF_UNIX)
            try:
                self.s.connect(path)
                break
            except OSError:
                self.s.close()
                if time.time() > end:
                    raise Fail("QEMU's control socket did not come up")
                time.sleep(0.05)
        self.s.settimeout(30)
        self.f = self.s.makefile("rb")
        self.lock = threading.Lock()
        self.f.readline()
        self.cmd("qmp_capabilities")
        self.stop = threading.Event()
        threading.Thread(target=self._poke, daemon=True).start()

    def _poke(self):
        try:
            while not self.stop.wait(0.1):
                self.cmd("query-status")
        except (OSError, ValueError, Fail):
            pass                              # QEMU has ended

    def cmd(self, name, **args):
        with self.lock:
            self.s.sendall(json.dumps({"execute": name, "arguments": args}).encode() + b"\n")
            while line := self.f.readline():
                m = json.loads(line)
                if "error" in m:
                    raise Fail(f"QMP {name}: {m['error']}")
                if "return" in m:
                    return m["return"]
        raise Fail(f"QMP {name}: QEMU has ended")

    def close(self):
        self.stop.set()
        self.s.close()


class Screen:
    """One picture of the screen: size and RGB bytes."""

    def __init__(self, w, h, rgb):
        self.w, self.h, self.rgb = w, h, rgb

    def save(self, path):
        def chunk(kind, d):
            return struct.pack(">I", len(d)) + kind + d + struct.pack(">I", zlib.crc32(kind + d))
        rows = b"".join(b"\0" + self.rgb[y * self.w * 3:(y + 1) * self.w * 3] for y in range(self.h))
        with open(path, "wb") as f:
            f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", self.w, self.h, 8, 2, 0, 0, 0))
                    + chunk(b"IDAT", zlib.compress(rows, 6)) + chunk(b"IEND", b""))

    def changed(self, other, cell=8, by=24):
        """The cells of `cell` pixels that differ by more than `by` between two pictures, as (column, row)."""
        if (self.w, self.h) != (other.w, other.h):
            raise Fail("the screen changed its size")
        out = set()
        for y in range(cell // 2, self.h, cell):
            a = self.rgb[y * self.w * 3:(y + 1) * self.w * 3]
            b = other.rgb[y * self.w * 3:(y + 1) * self.w * 3]
            if a != b:
                out.update((i // 3 // cell, y // cell) for i in range(len(a)) if abs(a[i] - b[i]) > by)
        return out


def vnc_grab(path):
    """One full picture from QEMU's VNC socket (RFB 3.8, no password, raw encoding). A GL display has no other
    way out: the monitor's screendump finds no surface there."""
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(30)
    s.connect(path)
    f = s.makefile("rb")

    def rd(n):
        b = f.read(n)
        if len(b) != n:
            raise Fail("VNC: the connection ended")
        return b
    try:
        rd(12)
        s.sendall(b"RFB 003.008\n")
        if 1 not in rd(rd(1)[0]):
            raise Fail("VNC: QEMU wants a password")
        s.sendall(b"\x01")
        rd(4)
        s.sendall(b"\x01")
        w, h = struct.unpack(">HH", rd(4))
        rd(16)
        rd(struct.unpack(">I", rd(4))[0])
        s.sendall(struct.pack(">BxxxBBBBHHHBBBxxx", 0, 32, 24, 0, 1, 255, 255, 255, 16, 8, 0)
                  + struct.pack(">BxHi", 2, 1, 0) + struct.pack(">BBHHHH", 3, 0, 0, 0, w, h))
        rgb, got = bytearray(w * h * 3), 0
        while got < w * h:
            kind = rd(1)[0]
            if kind == 2:
                continue
            if kind == 3:
                rd(3)
                rd(struct.unpack(">I", rd(4))[0])
                continue
            if kind != 0:
                raise Fail(f"VNC: message {kind}")
            rd(1)
            for _ in range(struct.unpack(">H", rd(2))[0]):
                x, y, rw, rh, enc = struct.unpack(">HHHHi", rd(12))
                if enc != 0:
                    raise Fail(f"VNC: encoding {enc}")
                d = rd(rw * rh * 4)
                for j in range(rh):
                    row, o = d[j * rw * 4:(j + 1) * rw * 4], ((y + j) * w + x) * 3
                    rgb[o:o + rw * 3:3], rgb[o + 1:o + rw * 3:3], rgb[o + 2:o + rw * 3:3] = row[2::4], row[1::4], row[0::4]
                got += rw * rh
        return Screen(w, h, bytes(rgb))
    finally:
        s.close()


LOADER_TRIES = 3
KERNEL_LINE = re.compile(rb"\[ +\d+\.\d+\]|login: ?$")
LOADER_ERROR = re.compile(rb"PANIC: limine|No bootable option or device")


class VM:
    """One QEMU with its serial console on a pipe."""

    def __init__(self, name, work, drives, uefi=True, smp="4", mem="4G", gpu=False):
        self.name = name
        self.log_path = os.path.join(work, f"{name}.log")
        self.log = open(self.log_path, "wb")
        kvm = os.access("/dev/kvm", os.R_OK | os.W_OK)
        self.dir = tempfile.mkdtemp(prefix="iso-test-")   # the path of a socket must be short
        cmd = [os.environ.get("QEMU", "qemu-system-x86_64"), "-machine", "q35", "-smp", smp, "-m", mem,
               *(["-accel", "kvm", "-cpu", "host"] if kvm else ["-accel", "tcg", "-cpu", "max"]),
               "-vga", "none", "-qmp", f"unix:{self.dir}/qmp,server=on,wait=off", "-serial", "stdio", "-monitor", "none", "-nic", "none",
               "-device", "virtio-rng-pci", "-device", "qemu-xhci,id=xhci", "-no-reboot"]
        if uefi:
            vars_fd = os.path.join(work, f"{name}-vars.fd")
            shutil.copyfile(first(OVMF_VARS, "UEFI variable store"), vars_fd)
            cmd += ["-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={first(OVMF_CODE, 'UEFI firmware')}",
                    "-drive", f"if=pflash,unit=1,format=raw,file={vars_fd}"]
        self.env = dict(os.environ)
        if gpu:
            # COSMIC wants a GPU: OpenGL of this host through virtio-gpu, the picture over a VNC socket.
            cmd += ["-device", "virtio-vga-gl,id=gpu0", "-display", "egl-headless", "-vnc", f"unix:{self.dir}/vnc,display=gpu0",
                    "-device", "virtio-keyboard-pci", "-device", "virtio-tablet-pci"]
            self.env.setdefault("GALLIUM_THREAD", "0")    # amdgpu hosts: threaded radeonsi faults the host's GPU
        else:
            cmd += ["-display", "none"]
        cmd += drives
        self.scale = 1 if kvm else 8
        self.accel = "kvm" if kvm else "tcg"
        self.cmd = cmd
        self.start()

    def start(self):
        self.buf = b""
        self.seen = 0
        self.p = subprocess.Popen(self.cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=self.env)
        os.set_blocking(self.p.stdout.fileno(), False)
        self.pend = b""
        print(f"== {self.name}: QEMU pid {self.p.pid} ({self.accel}), log {self.log_path}", flush=True)
        try:
            self.qmp = Qmp(f"{self.dir}/qmp")
        except Fail as e:
            self.pump(1)
            self.kill()
            raise Fail(f"{self.name}: {e}: {self.buf[-600:].decode(errors='replace')}")

    def screen(self, save=None):
        s = vnc_grab(f"{self.dir}/vnc")
        if save:
            s.save(save)
        return s

    def click(self, x, y, s, times=1):
        """Move the pointer to the pixel (x, y) of the picture `s` and click the left button."""
        self.qmp.cmd("input-send-event", events=[
            {"type": "abs", "data": {"axis": a, "value": v * 32767 // (n - 1)}} for a, v, n in (("x", x, s.w), ("y", y, s.h))])
        time.sleep(0.5)
        for _ in range(times):
            for down in (True, False):
                self.qmp.cmd("input-send-event", events=[{"type": "btn", "data": {"down": down, "button": "left"}}])
                time.sleep(0.06)

    def key(self, *codes):
        """Press keys together, by their QEMU names (ret, shift, a)."""
        self.qmp.cmd("send-key", keys=[{"type": "qcode", "data": c} for c in codes])
        time.sleep(0.15)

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
        """Wait until the kernel speaks. Firmware or boot loader can stand still or fail to read the disk (see
        Qmp; that is QEMU's, no code of the system has run by then), so the VM is started again: LOADER_TRIES
        times at most, and every restart is printed."""
        for n in range(1, LOADER_TRIES + 1):
            end = time.time() + 60 * self.scale
            while time.time() < end and self.p.poll() is None:
                if KERNEL_LINE.search(self.buf):
                    return
                if LOADER_ERROR.search(self.buf):
                    break
                self.pump(0.5)
            why = "reported a read error" if LOADER_ERROR.search(self.buf) else "ended" if self.p.poll() is not None else "stood still"
            if n == LOADER_TRIES:
                raise Fail(f"{self.name}: firmware or boot loader {why}, {n} starts out of {n} (see {self.log_path})")
            print(f"NOTE: {self.name}: firmware or boot loader {why} before the kernel started; start {n + 1} of {LOADER_TRIES}", flush=True)
            self.qmp.close()
            self.p.kill()                     # our own child, by its handle
            self.p.wait()
            self.start()

    def login(self, user, password, timeout=420):
        """Reach a shell on the serial console."""
        self.past_loader()
        # Not only at the end of the output: a daemon that starts late may write behind the prompt.
        self.expect(r"login: ", timeout, "the serial login prompt")
        if b"Kernel panic" in self.buf or b"KERNEL PANIC" in self.buf:
            raise Fail(f"{self.name}: kernel panic during the boot")
        time.sleep(1)
        self.send(user + "\n")
        m = self.expect(r"[Pp]assword: |[$#] $", 60, "a password prompt or a shell")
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
        # The kernel log comes over the same line; a prompt may stand before its first one.
        out = re.sub(r"(?m)^\[ +\d+\.\d+\] .*\n?", "", out).strip("\n")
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
        if getattr(self, "qmp", None):
            self.qmp.close()
        shutil.rmtree(self.dir, ignore_errors=True)
        self.log.close()


def usb_disk(path, boot=True, ro=False):
    return ["-drive", f"if=none,id=stick,format=raw,file={path}{',readonly=on' if ro else ''}",
            "-device", f"usb-storage,bus=xhci.0,drive=stick{',bootindex=0' if boot else ''}"]


def cd_drive(path, kind):
    dev = "usb-storage,bus=xhci.0" if kind == "usb" else "ide-cd,bus=ide.0"      # q35: ide.0 is its AHCI port 0
    return ["-drive", f"if=none,id=cd,format=raw,media=cdrom,readonly=on,file={path}",
            "-device", f"{dev},drive=cd,bootindex=0"]


def target_disk(path, bus, boot=False):
    b = ",bootindex=0" if boot else ""
    if bus == "nvme":
        return ["-drive", f"if=none,id=tgt,format=raw,file={path}", "-device", f"nvme,drive=tgt,serial=leandrosiso{b}"]
    dev = "ide-hd,bus=ide.1" if bus == "sata" else "virtio-blk-pci"      # q35: ide.1 is its AHCI port 1
    return ["-drive", f"if=none,id=tgt,format=raw,file={path}", "-device", f"{dev},drive=tgt{b}"]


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


ICON = f"/home/{LIVE_USER}/Desktop/com.leandros.Installer.desktop"
# Stands before the backend in the live system (never on an installed one) and notes who runs it, and for what.
BACKEND = "/usr/sbin/leandros-install"
NOTE = f"""#!/bin/sh
echo "backend uid=$(id -u) $*" >> /run/backend.log
exec {BACKEND}.real "$@"
"""


def still(vm, timeout=90):
    """A picture that does not change any more (the clock and a cursor may)."""
    end, last = time.time() + timeout, vm.screen()
    while time.time() < end:
        time.sleep(3)
        now = vm.screen()
        if len(now.changed(last)) < 40:
            return now
        last = now
    raise Fail(f"{vm.name}: the screen did not come to rest in {timeout} s")


def window_pid(vm):
    """The pids of the installer's window and their user, from /proc."""
    out = vm.run("for d in /proc/[0-9]*; do case \"$(readlink $d/exe 2>/dev/null || sudo -n readlink $d/exe 2>/dev/null)\" in "
                 "*/leandros-installer) echo pid=${d#/proc/} uid=$(stat -c %u $d);; esac; done")
    return re.findall(r"pid=(\d+) uid=(\d+)", out)


def desktop_step(vm, work):
    def pic(name):
        return os.path.join(work, f"desktop-{name}.png")
    vm.run("i=0; until cat /proc/[0-9]*/comm 2>/dev/null | grep -q ^cosmic-files-ap; do sleep 1; i=$((i+1)); test $i -lt 240 || exit 1; done", 300)
    time.sleep(10)
    shown = still(vm)
    shown.save(pic("1-live"))
    if window_pid(vm):
        raise Fail("desktop: the installer opened by itself")
    ok("desktop: COSMIC is up, the installer did not open by itself")
    # Which part of the screen is the icon: what goes away with the file and comes back with it.
    vm.run(f"mv {ICON} /home/{LIVE_USER}/.icon-away")
    time.sleep(4)
    without = still(vm)
    vm.run(f"mv /home/{LIVE_USER}/.icon-away {ICON}")
    time.sleep(4)
    back = still(vm)
    cells = without.changed(back) & without.changed(shown)
    # The clock in the panel may have changed too: keep to the largest connected patch.
    best = set()
    while cells:
        todo, patch = [cells.pop()], set()
        while todo:
            c = todo.pop()
            patch.add(c)
            near = {(c[0] + i, c[1] + j) for i in range(-3, 4) for j in range(-3, 4)} & cells
            cells -= near
            todo += near
        best = max(best, patch, key=len)
    if len(best) < 15:
        raise Fail(f"desktop: no icon on the desktop for {ICON} (see {pic('1-live')})")
    xs, ys = [c[0] for c in best], [c[1] for c in best]
    x, y = (min(xs) + max(xs) + 1) * 4, (min(ys) + max(ys) + 1) * 4
    w, h = (max(xs) - min(xs) + 1) * 8, (max(ys) - min(ys) + 1) * 8
    if w > 300 or h > 300:
        raise Fail(f"desktop: what changed with the file is no icon: {w}x{h} at {x},{y}")
    ok(f"desktop: the icon of {os.path.basename(ICON)} is on the desktop, {w}x{h} pixels around {x},{y}")

    vm.run(f"echo {base64.b64encode(NOTE.encode()).decode()} | base64 -d > /tmp/note.sh")
    vm.run(f"sudo -n mv {BACKEND} {BACKEND}.real && sudo -n install -m 755 /tmp/note.sh {BACKEND} "
           f"&& sudo -n install -m 644 /dev/null /run/backend.log")
    vm.click(x, y, back, times=2)
    end = time.time() + 60
    while not (win := window_pid(vm)):
        if time.time() > end:
            vm.screen(pic("2-no-installer"))
            raise Fail("desktop: the double click on the icon started nothing")
        time.sleep(1)
    if len(win) != 1 or win[0][1] == "0":
        raise Fail(f"desktop: want one installer window, run by the user: {win}")
    time.sleep(5)
    opened = still(vm)
    opened.save(pic("2-installer"))
    if len(opened.changed(back, by=8)) < opened.w * opened.h // 64 // 5:    # both are dark
        raise Fail(f"desktop: the installer runs but shows no window (see {pic('2-installer')})")
    ok("desktop: a double click on the icon opened the installer, as the live user")
    vm.key("ret")                                    # keyboard page -> start page
    time.sleep(3)
    start = still(vm)
    start.save(pic("3-start"))
    if "backend" in (early := vm.run("cat /run/backend.log")):
        raise Fail(f"desktop: the installer started its backend before the user went on: {early!r}")
    vm.key("ret")                                    # -> the disks: the backend lists them
    time.sleep(5)
    disks = still(vm)
    disks.save(pic("4-disks"))
    for name, a, b in (("start", opened, start), ("disk", start, disks)):
        if len(a.changed(b)) < 40:
            raise Fail(f"desktop: the {name} page did not come up")
    log = vm.run("cat /run/backend.log")
    if "backend uid=0 list" not in log or re.search(r"backend uid=[^0]", log):
        raise Fail(f"desktop: the installer's backend did not run as root: {log!r}")
    if window_pid(vm) != win:
        raise Fail("desktop: the installer did not stay open")
    ok("desktop: the installer went on to the disks without a password, its backend ran as root")


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("image")
    ap.add_argument("--work", default=None)
    ap.add_argument("--steps", default="usb,install,installed,cd")
    ap.add_argument("--bus", default="nvme", choices=("nvme", "virtio", "sata"))
    ap.add_argument("--cd", default="usb", choices=("usb", "sata"))
    ap.add_argument("--smp", default="4")
    ap.add_argument("--mem", default="4G")
    a = ap.parse_args()
    steps = [s for s in a.steps.split(",") if s]
    for s in steps:
        if s not in ("usb", "install", "installed", "cd", "bios", "desktop"):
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
                dev = {"nvme": "/dev/nvme0n1", "virtio": "/dev/vda"}.get(a.bus)
                if dev is None:     # the stick is an sd disk too, and which of the two comes first is open: ask for the size
                    dev = "/dev/" + vm.run(f"grep -lx {(24 << 30) // 512} /sys/block/sd*/size").strip().split("/")[-2]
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
            p = {"nvme": "/dev/nvme0n1p", "virtio": "/dev/vda", "sata": "/dev/sda"}[a.bus]
            if not re.search(rf"^{p}2 / f2fs ", mounts, re.M) or not re.search(rf"^{p}4 /home f2fs ", mounts, re.M):
                raise Fail(f"installed: root and /home are not partitions 2 and 4 of the disk:\n{mounts}")
            ok("installed: boots alone, / and /home are its own partitions, no leandros.live")
            rc, _ = vm.run("sudo -n true", check=False)
            if rc == 0:
                raise Fail("installed: sudo works without a password")
            rc, _ = vm.run("test -e /run/leandros-live || test -e /etc/written-in-memory || grep -q initial_session /etc/greetd/greetd.conf "
                           "|| grep -q NOPASSWD:.ALL /etc/sudoers 2>/dev/null || ls /etc/xdg/autostart/com.leandros.Installer.desktop /home/*/Desktop/com.leandros.Installer.desktop 2>/dev/null | grep -q .", check=False)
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
            vm = VM("cd", work, cd_drive(image, a.cd) + ["-drive", f"if=none,id=tgt,format=raw,file={blank}", "-device", "nvme,drive=tgt,serial=leandroscd"],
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

        if "desktop" in steps:
            blank = os.path.join(work, "desktop-target.img")
            with open(blank, "wb") as f:
                f.truncate(24 << 30)
            made.append(blank)
            vm = VM("desktop", work, usb_disk(image) + target_disk(blank, a.bus), smp=a.smp, mem=a.mem, gpu=True)
            vm.login(LIVE_USER, "")
            desktop_step(vm, work)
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
