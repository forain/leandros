#!/usr/bin/env python3
"""piinstalltest.py [aarch64]: leandros-install in its Raspberry Pi way, in a virtual machine.

A USB stick is laid out like the installer stick of the Raspberry Pi 5 (MBR, FAT partition with config.txt, cmdline.txt,
kernel, initrd and device tree, then the root) and the guest starts from its root as a live session. The installer knows
the board by that stick, no switch tells it. The firmware of the board is not there: a Limine image starts the kernel,
initrd and command line that stand on the FAT partition of the disk in question.

  live     the installer names the board, offers the empty USB disk and refuses the stick, a disk that is too small and
           the ways of a PC; a dry run writes nothing; then it installs
  disk     partition table, signature, boot files and command line of the new disk, its file systems; the stick is as before
  alone    the new disk starts without the stick: its own root and home, writable, the new account logs in
  both     with the stick still plugged in, and first on the bus, the new disk's root is mounted, not the stick's

Usage: LEANDROS_RUN_ID=<lane> python3 piinstalltest.py [aarch64]      (needs mtools; about 7 GB in the source tree)
"""
import hashlib, json, os, re, shutil, signal, struct, subprocess, sys, time

import imgclone
from rootstricttest import REPO, copy_sparse, drv, serial, sha256_file

SELF_BOOTS = True
MIB, GIB = 1 << 20, 1 << 30
SECTOR = 512
STICK_SIG, SMALL = 0x51AB1E05, 256 * MIB
BOOT_MIB = 256   # of the stick; the installer makes 512
USER, PASSWORD = "tester", "pi-install-7"
LIMIT = 2700          # the whole test; HOST_TIMEOUTS of runtests.py is a little more, so that this one reports first
INSTALL_SECS = 1500
STALL_SECS = 240      # neither a new line of the installer nor a sector moved on a USB disk
T0 = time.time()
# The names the firmware wants. kernel.img and initrd.cpio are the files of the virtual machine.
CONFIG = "arm_64bit=1\nkernel=kernel.img\nkernel_address=0x200000\ninitramfs initrd.cpio 0x10000000\n"
FILES = ["config.txt", "cmdline.txt", "kernel.img", "initrd.cpio", "bcm2712-rpi-5-b.dtb", "overlays/overlay_map.dtb",
         "overlays/bcm2712d0.dtbo", "licences/COPYING.linux", "README.txt"]


def mtool(img, off, *args):
    return subprocess.run([args[0], "-i", f"{img}@@{off}", *args[1:]], env=dict(os.environ, MTOOLS_SKIP_CHECK="1"),
                          stdin=subprocess.DEVNULL, capture_output=True, check=True, timeout=300).stdout


def fat_names(img, off):
    return sorted(l[3:] for l in mtool(img, off, "mdir", "-/", "-b", "-a", "::/").decode().split("\n") if l.startswith("::/") and not l.rstrip().endswith("/"))


def read_mbr(img):
    """-> (signature, [(active, type, first byte, bytes)])"""
    with open(img, "rb") as f:
        m = f.read(512)
    if m[510:] != b"\x55\xaa":
        return 0, []
    e = [m[446 + 16 * i:462 + 16 * i] for i in range(4)]
    return struct.unpack_from("<I", m, 440)[0], [(x[0] == 0x80, x[4], *(v * SECTOR for v in struct.unpack_from("<II", x, 8))) for x in e]


def f2fs(img, off):
    """-> (label, bytes) or None"""
    with open(img, "rb") as f:
        f.seek(off + 1024)
        s = f.read(3072)
    if struct.unpack_from("<I", s)[0] != 0xF2F52010:
        return None
    return s[124:1148].decode("utf-16-le", "replace").split("\0")[0], struct.unpack_from("<Q", s, 36)[0] << struct.unpack_from("<I", s, 16)[0]


def extract(img, off, size, out):
    """The data of a partition as a file of its own; holes stay holes."""
    with open(img, "rb") as f, open(out, "wb") as g:
        g.truncate(size)
        pos = off
        while pos < off + size:
            try:
                d = max(pos, f.seek(pos, os.SEEK_DATA))
            except OSError:
                break
            h = min(f.seek(d, os.SEEK_HOLE), off + size)
            f.seek(d)
            g.seek(d - off)
            while d < h:
                b = f.read(min(h - d, 8 * MIB))
                g.write(b)
                d += len(b)
            pos = h


class T:
    def __init__(self, tmp):
        self.tmp, self.fails = tmp, []
        self.boot_img = os.path.join(REPO, "leandros-limine-aarch64.img")
        self.root_img = os.path.join(REPO, "f2fs-data0-aarch64.img")
        self.stick, self.disk, self.small = (os.path.join(tmp, n) for n in ("stick.img", "disk.img", "small.img"))

    def check(self, name, cond, detail=""):
        print(f"[{'PASS' if cond else 'FAIL'}] {time.time() - T0:5.0f} s {name}" + (f" ({detail})" if detail and not cond else ""), flush=True)
        if not cond:
            self.fails.append(name)
        return bool(cond)

    def make_stick(self):
        d = os.path.join(self.tmp, "p1")
        for s in ("overlays", "licences"):
            os.makedirs(os.path.join(d, s))
        for esp, name in (("kernel.elf", "kernel.img"), ("initrd.gz", "initrd.cpio")):
            mtool(self.boot_img, MIB, "mcopy", "-n", f"::/{esp}", os.path.join(d, name))
        text = {"config.txt": CONFIG, "cmdline.txt": f"rootwait=60 root=PARTUUID={STICK_SIG:08x}-02 leandros.live=1 pitest.keep=1\n"}
        for n in FILES[4:]:
            text[n] = f"stand-in for {n}\n" * 500
        for n, s in text.items():
            with open(os.path.join(d, n), "w") as f:
                f.write(s)
        size = os.path.getsize(self.root_img)
        at = (1 + BOOT_MIB) * MIB
        with open(self.stick, "wb") as f:
            f.truncate(at + size)
            f.seek(440)
            f.write(struct.pack("<I", STICK_SIG))
            f.seek(446)
            for active, kind, a, n in ((0x80, 0x0C, MIB, BOOT_MIB * MIB), (0, 0x83, at, size)):
                f.write(struct.pack("<B3sB3sII", active, b"\xfe\xff\xff", kind, b"\xfe\xff\xff", a // SECTOR, n // SECTOR))
            f.seek(510)
            f.write(b"\x55\xaa")
        mtool(self.stick, MIB, "mformat", "-F", "-T", str(BOOT_MIB * MIB // SECTOR), "-h", "255", "-s", "63", "-v", "RPI5BOOT", "::")
        mtool(self.stick, MIB, "mcopy", "-s", *(os.path.join(d, n) for n in sorted(os.listdir(d))), "::/")
        copy_sparse(self.root_img, self.stick, at)
        shutil.rmtree(d)
        for p, n in ((self.disk, size + 8 * GIB), (self.small, SMALL)):
            with open(p, "wb") as f:
                f.truncate(n)

    def env(self, case, source, disks):
        """The guest of one boot: what the firmware would load from `source`, and `disks` on the USB bus in this order.
        /dev/vdb is an empty file, so there is no other root to fall back to."""
        img, d = os.path.join(self.tmp, "boot.img"), os.path.join(self.tmp, "load")
        imgclone.clone_file(self.boot_img, img)
        os.makedirs(d, exist_ok=True)
        for name, esp in (("kernel.img", "kernel.elf"), ("initrd.cpio", "initrd.gz")):
            f = os.path.join(d, name)
            mtool(source, MIB, "mcopy", "-n", "-o", f"::/{name}", f)
            mtool(img, MIB, "mcopy", "-o", f, f"::/{esp}")
        line = mtool(source, MIB, "mtype", "::/cmdline.txt").decode().strip()
        subprocess.run(["bash", os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, line], check=True, capture_output=True, cwd=REPO, timeout=120)
        extra = "-device qemu-xhci,id=xhs"
        for i, p in enumerate(disks):
            extra += f" -drive if=none,id=dpi{i},format=raw,file={p} -device usb-storage,bus=xhs.0,port={i + 1},drive=dpi{i},id=pi{i}"
        return dict(os.environ, LEANDROS_RUN_ID=f"{os.environ.get('LEANDROS_RUN_ID', 'x')}-pi{case}-{os.getpid()}",
                    LEANDROS_DISK_IMAGE=img, LEANDROS_ROOT_IMAGE=self.small, LEANDROS_QEMU_EXTRA=extra)

    def up(self, case, env, user, password):
        rc, out = drv("start", "aarch64", timeout=600, env=env)
        if not self.check(f"{case}: boot", rc == 0, out[-400:]):
            return False
        rc, out = drv("login", user, password, "240", timeout=400, env=env)
        return self.check(f"{case}: {user} logs in", rc == 0, out[-400:])

    def run(self, env, cmd, secs=60):
        """-> (exit status of the command, or 124/125 of the driver; output)"""
        return drv("run", cmd, str(secs), timeout=secs + 60, env=env)

    def root(self, case, env, disk):
        """/ and /home are on `disk`, told from the stick by its size."""
        _, out = self.run(env, "grep -E ' (/|/home) ' /proc/mounts; for d in /sys/class/block/sd?; do echo size ${d##*/} $(cat $d/size); done")
        m = {b: (a, t) for a, b, t in re.findall(r"^/dev/(\w+) (/\S*) (\w+) ", out, re.M)}
        size = {a: int(b) * SECTOR for a, b in re.findall(r"^size (sd\w) (\d+)", out, re.M)}
        want = [a for a, b in size.items() if b == os.path.getsize(disk)]
        self.check(f"{case}: / is the second partition of the new disk", len(want) == 1 and m.get("/") == (want[0] + "2", "f2fs"), out[-600:])
        self.check(f"{case}: /home is its fourth", len(want) == 1 and m.get("/home") == (want[0] + "4", "f2fs"), out[-600:])

    # ── the installer in the live session ────────────────────────────────────
    def live(self):
        env = self.env("live", self.stick, [self.stick, self.disk])
        try:
            if not self.up("live", env, "root", "root"):
                return None
            self.run(env, "echo x > /from-the-live-session; sync")
            _, out = self.run(env, "grep ' / ' /proc/mounts; leandros-install list --json")
            self.check("live: / is an overlay", re.search(r"^\S+ / overlay ", out, re.M), out[:300])
            disks = {}
            for l in out.splitlines():
                if l.startswith('{"ev":"disk"'):
                    j = json.loads(l)
                    disks[j["size"]] = j
            stick, disk, small = (disks.get(os.path.getsize(p), {}) for p in (self.stick, self.disk, self.small))
            self.check("live: every disk names the board", len(disks) >= 3 and all(j.get("board") == "rpi5" for j in disks.values()), out[-1500:])
            self.check("live: the stick is the boot disk and not offered", stick.get("boot") is True and stick.get("eligible") is False, str(stick))
            self.check("live: the empty USB disk is offered", disk.get("eligible") is True and disk.get("bus") == "sd" and not disk.get("dualboot"), str(disk))
            self.check("live: a small disk is refused for its size", small.get("eligible") is False and "too small" in small.get("reason", ""), str(small))
            if not (stick and disk):
                return None
            go = f"leandros-install install --json --yes --user {USER} --password-stdin --timezone UTC --target "
            feed = f"printf '%s\\n' '{PASSWORD}' | "
            for name, cmd, why in (
                    ("the stick", feed + go + stick["dev"], "boot disk"),
                    ("a partition", feed + go + disk["dev"] + "2", "not a whole disk"),
                    ("an installation next to another system", feed + go + disk["dev"] + " --mode dualboot --use-free", "only a whole disk"),
                    ("no account", f"leandros-install install --json --yes --target {disk['dev']}", "no account with a password"),
                    ("no --yes", feed + go.replace(" --yes", "") + disk["dev"], "without --yes")):
                rc, out = self.run(env, cmd, 120)
                self.check(f"live: refused: {name}", rc == 1 and why in out, f"rc {rc}: {out[-400:]}")
            rc, out = self.run(env, feed + go + disk["dev"] + " --dry-run", 120)
            self.check("live: dry run", rc == 0 and '"dry_run":true' in out, out[-600:])
            _, out = self.run(env, f"head -c {4 * MIB} {disk['dev']} | sha256sum", 120)
            self.check("live: nothing written so far", hashlib.sha256(bytes(4 * MIB)).hexdigest() in out, out[-300:])

            t0 = time.time()
            # in braces: the driver puts "; ..." behind the command, and "&;" is a syntax error
            rc, out = self.run(env, f"{{ ({feed}{go}{disk['dev']} > /tmp/pi.log 2>&1; echo $? > /tmp/pi.rc) > /dev/null 2>&1 & }}; sleep 2; ls /tmp/pi.log")
            if not self.check("live: the installer starts", rc == 0, out[-400:]):
                return None
            rc, seen, moved = None, None, time.time()
            while rc is None and time.time() - t0 < INSTALL_SECS and time.time() - moved < STALL_SECS:
                _, out = self.run(env, "n=0; while [ ! -s /tmp/pi.rc ] && [ $n -lt 15 ]; do sleep 2; n=$((n+1)); done; echo END=$(cat /tmp/pi.rc); tail -n 1 /tmp/pi.log; grep ' sd[a-z] ' /proc/diskstats", 90)
                m = re.search(r"END=(\d+)", out)
                rc = int(m[1]) if m else None
                last = [l for l in out.splitlines() if l.startswith("{")]
                # sectors read and written of every USB disk
                io = re.findall(r"^\s*\d+\s+\d+ (sd[a-z]) \d+ \d+ (\d+) \d+ \d+ \d+ (\d+) ", out, re.M)
                if (last or io) and (last[-1:], io) != seen:
                    seen, moved = (last[-1:], io), time.time()
                print(f"  {time.time() - t0:.0f} s: {last[-1][:160] if last else out[-200:]!r} {io}", flush=True)
            if rc is None:
                self.stuck(env)
            _, log = self.run(env, "grep -v '\"ev\":\"step\"' /tmp/pi.log | tail -n 30")
            done = next((json.loads(l) for l in log.splitlines() if l.startswith('{"ev":"done"')), None)
            if not self.check("live: installed", rc == 0 and done and done.get("board") == "rpi5", f"rc {rc}: {log[-2000:]}"):
                return None
            self.check("live: the user is told to remove the stick", "remove the USB stick" in log, log[-1200:])
            _, out = self.run(env, "sync; leandros-install list --json", 120)
            line = next((l for l in out.splitlines() if f'"dev":"{disk["dev"]}"' in l), "")
            self.check("live: the new disk is not mounted any more", '"eligible":true' in line, line or out[-1000:])
            return done
        finally:
            drv("stop", timeout=90, env=env)

    def stuck(self, env):
        """The installer does not end: what it waits for, before the guest is stopped."""
        for cmd in ("tail -n 5 /tmp/pi.log; grep -E 'Mem|Dirty|Writeback|Cached' /proc/meminfo; cat /proc/diskstats",
                    "for c in $(grep -l leandros-ins /proc/[0-9]*/comm); do p=$(echo $c | cut -d/ -f3); grep -E 'State|VmRSS' /proc/$p/status; cat /proc/$p/wchan /proc/$p/syscall /proc/$p/stack; done; ps -A | tail -n 30",
                    "dmesg | tail -n 40"):
            try:
                rc, out = self.run(env, cmd, 30)
            except subprocess.TimeoutExpired:
                rc, out = "none", "the driver itself did not answer"
            print(f"--- stuck: {cmd[:60]} (rc {rc})\n{out[-4000:]}", flush=True)
        print("--- stuck: end of the console\n" + serial(env["LEANDROS_RUN_ID"])[-5000:], flush=True)

    # ── the new disk, seen from outside ──────────────────────────────────────
    def look(self, done, sums):
        size = os.path.getsize(self.disk)
        sig, p = read_mbr(self.disk)
        ok = self.check("disk: MBR with four partitions", len(p) == 4 and all(x[3] for x in p), str(p))
        if not ok:
            return False
        boot, root, log, home = p
        self.check("disk: p1 is an active FAT32 (LBA) of 512 MiB at 1 MiB", boot == (True, 0x0C, MIB, 512 * MIB), str(boot))
        self.check("disk: p2 is Linux, directly behind", root[:3] == (False, 0x83, boot[2] + boot[3]), str(root))
        self.check("disk: p3 is the console log, p4 the home", log[:2] == (False, 0xDA) and home[:2] == (False, 0x83), str(p))
        order = sorted(x[2:] for x in p)
        self.check("disk: no overlap, all inside the disk", all(a + n <= b for (a, n), (b, _) in zip(order, order[1:])) and sum(order[-1]) <= size, str(order))
        with open(self.disk, "rb") as f:
            f.seek(SECTOR)
            head = f.read(SECTOR)
            f.seek(size - SECTOR)
            self.check("disk: no GPT", b"EFI PART" not in head + f.read(SECTOR))
        self.check("disk: a signature of its own", sig not in (0, STICK_SIG) and done["root_partuuid"] == f"{sig:08x}-02", f"{sig:08x}, {done}")

        with open(self.disk, "rb") as f:
            f.seek(boot[2])
            b = f.read(512)
        self.check("disk: p1 holds FAT32, label RPI5BOOT", b[82:90] == b"FAT32   " and b[71:82] == b"RPI5BOOT   ", str(b[71:90]))
        self.check("disk: the boot files are those of the stick", fat_names(self.disk, MIB) == fat_names(self.stick, MIB) == sorted(FILES), str(fat_names(self.disk, MIB)))
        same = [n for n in FILES if n != "cmdline.txt" and mtool(self.disk, MIB, "mtype", f"::/{n}") != mtool(self.stick, MIB, "mtype", f"::/{n}")]
        self.check("disk: their contents too", not same, str(same))
        line = mtool(self.disk, MIB, "mtype", "::/cmdline.txt").decode()
        words = line.split()
        self.check("disk: cmdline.txt is one line", line.endswith("\n") and line.count("\n") == 1, repr(line))
        self.check("disk: it names the new root, once", [w for w in words if w.startswith("root=")] == [f"root=PARTUUID={sig:08x}-02"], line)
        self.check("disk: nothing of the live session in it, the rest kept",
                   "leandros.live" not in line and "sdhci.trust" not in line and "pitest.keep=1" in words and "rootwait=60" in words, line)

        r, h = f2fs(self.disk, root[2]), f2fs(self.disk, home[2])
        self.check("disk: p2 is f2fs, label leandros-root, inside its partition", r and r[0] == "leandros-root" and r[1] <= root[3], str(r))
        self.check("disk: p4 is f2fs, label leandros-home, inside its partition", h and h[0] == "leandros-home" and h[1] <= home[3], str(h))
        if r:
            one = os.path.join(self.tmp, "p2.img")
            extract(self.disk, root[2], r[1], one)
            k = subprocess.run([sys.executable, os.path.join(REPO, "scripts", "fsck-f2fs.py"), one], capture_output=True, text=True, errors="replace")
            self.check("disk: the root file system is consistent", k.returncode == 0, (k.stdout + k.stderr)[-800:])
            os.unlink(one)
        self.check("disk: the stick is unchanged", sha256_file(self.stick) == sums)
        return True

    # ── the installed system ─────────────────────────────────────────────────
    def installed(self, case, disks):
        env = self.env(case, self.disk, disks)
        try:
            if not self.up(case, env, USER, PASSWORD):
                return
            self.root(case, env, self.disk)
            _, out = self.run(env, "id; cat /proc/cmdline; ls /from-the-live-session; echo hello > ~/note-$$ && sync && cat ~/note-$$; pwd")
            self.check(f"{case}: the account and its home", f"({USER})" in out and "hello" in out and f"/home/{USER}" in out, out[-600:])
            self.check(f"{case}: not a live session, and nothing of it was copied", "leandros.live" not in out and "No such file" in out, out[-600:])
        finally:
            drv("stop", timeout=90, env=env)


class OutOfTime(Exception):
    pass


def out_of_time(*_):
    raise OutOfTime(f"the test did not end within {LIMIT} s")


def main():
    if [a for a in sys.argv[1:] if a != "aarch64"]:
        sys.exit("piinstalltest.py: aarch64 only")
    tmp = os.path.join(REPO, f"piinstall-{os.environ.get('LEANDROS_RUN_ID', 'x')}")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    t = T(tmp)
    signal.signal(signal.SIGALRM, out_of_time)
    signal.alarm(LIMIT)
    try:
        t.make_stick()
        before = sha256_file(t.stick)
        done = t.live()
        if done and t.look(done, before):
            t.installed("alone", [t.disk])
            t.installed("both", [t.stick, t.disk])
            t.check("both: the stick is unchanged", sha256_file(t.stick) == before)
    except (OutOfTime, subprocess.TimeoutExpired) as e:
        t.check("the test ends in time", False, str(e)[:400])
    finally:
        signal.alarm(0)
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"piinstalltest aarch64: {'PASS' if not t.fails else 'FAIL ' + ', '.join(t.fails)}")
    return 1 if t.fails else 0


if __name__ == "__main__":
    sys.exit(main())
