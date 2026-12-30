#!/usr/bin/env bash
# smoke.sh [options] <image>: is this release image worth publishing?
#
#   leandros-V-pc-x86_64.iso[.xz]   boots in QEMU (q35, UEFI) until the serial console shows the marker; with
#                                   --install it then installs to a blank disk and boots that disk alone.
#                                   An .xz is checked and unpacked into the work directory first
#   leandros-V-rpi5-aarch64.img.xz  structure only (no Pi 5 machine in QEMU): the archive is intact, the partition
#                                   table is sound, the boot partition holds config.txt and the kernel it names,
#                                   and a partition holds an F2FS file system
#   any other *.img                 a raw PC disk image, booted like the ISO
#
# A `<image>.sha256` beside the image is checked first. Exit 0 only when every check holds.
#
# Options (each also as an environment variable):
#   --media LIST      SMOKE_MEDIA       how the PC image is attached, one boot per entry: usb (written to a stick,
#                                       the default), cdrom (a USB CD drive), virtio, nvme
#   --marker REGEX    SMOKE_MARKER      what the serial console must show (default 'login: ')
#   --timeout SEC     SMOKE_TIMEOUT     for each boot (default 300 with KVM, 1200 without)
#   --install         SMOKE_INSTALL=1   install to a blank disk and boot it
#   --work DIR        SMOKE_WORK        where logs and the scratch disks go (default: a new temporary directory,
#                                       removed afterwards unless --keep or a check failed)
#   --keep
# More: SMOKE_FAIL (regex that fails a boot at once), SMOKE_MEM (MiB, 4096), SMOKE_CPUS (2), SMOKE_ACCEL (kvm|tcg),
# SMOKE_QEMU_EXTRA (further QEMU arguments), and for --install SMOKE_LOGIN (account typed at the login prompt,
# default leandro, the live user, who has no password; empty: the marker already is a shell), SMOKE_PASSWORD,
# SMOKE_SUDO (prefix for what needs root, default 'sudo -n'; empty: none), SMOKE_TARGET_BUS (nvme|virtio, default nvme),
# SMOKE_TARGET_GIB (24, sparse), SMOKE_INSTALL_TIMEOUT (1800).
set -euo pipefail

usage() { sed -n '2,27p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; }
die() { echo "smoke: $*" >&2; exit 2; }

IMAGE=""
MEDIA="${SMOKE_MEDIA:-usb}"
MARKER="${SMOKE_MARKER:-login: }"
TIMEOUT="${SMOKE_TIMEOUT:-}"
INSTALL="${SMOKE_INSTALL:-0}"
WORK="${SMOKE_WORK:-}"
KEEP=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --media) MEDIA="${2:?--media needs a value}"; shift 2 ;;
        --marker) MARKER="${2:?--marker needs a value}"; shift 2 ;;
        --timeout) TIMEOUT="${2:?--timeout needs a value}"; shift 2 ;;
        --install) INSTALL=1; shift ;;
        --work) WORK="${2:?--work needs a value}"; shift 2 ;;
        --keep) KEEP=1; shift ;;
        -h|--help) usage; exit 0 ;;
        -*) die "unknown option $1 (see --help)" ;;
        *) [[ -z "$IMAGE" ]] || die "one image at a time"; IMAGE="$1"; shift ;;
    esac
done
[[ -n "$IMAGE" ]] || { usage >&2; exit 2; }
[[ -f "$IMAGE" ]] || die "no such file: $IMAGE"
[[ -z "$TIMEOUT" || "$TIMEOUT" =~ ^[0-9]+$ ]] || die "--timeout takes seconds"
command -v python3 >/dev/null || die "python3 is needed"

made_work=0 UNPACKED=""
if [[ -z "$WORK" ]]; then WORK="$(mktemp -d "${TMPDIR:-/tmp}/leandros-smoke.XXXXXX")"; made_work=1; fi
mkdir -p "$WORK"
finish() {
    local rc=$?
    if [[ -n "$UNPACKED" && "$KEEP" == 0 ]]; then rm -f "$UNPACKED"; fi
    if [[ "$made_work" == 1 && "$KEEP" == 0 && "$rc" == 0 ]]; then rm -rf "$WORK"; else echo "smoke: logs in $WORK"; fi
}
trap finish EXIT

name="$(basename "$IMAGE")"
size="$(stat -c %s "$IMAGE")"
echo "smoke: $name, $size bytes"
[[ "$size" -gt 0 ]] || { echo "FAIL $name: empty file"; exit 1; }

if [[ -f "$IMAGE.sha256" ]]; then
    want="$(awk 'NR==1{print $1}' "$IMAGE.sha256")"
    have="$(sha256sum "$IMAGE" | awk '{print $1}')"
    [[ "$want" == "$have" ]] || { echo "FAIL $name: SHA-256 is $have, $name.sha256 says $want"; exit 1; }
    echo "ok: SHA-256 matches $name.sha256"
fi

case "$name" in
    *rpi5*.img.xz|*rpi5*.img) kind=rpi5 ;;
    *.iso|*.iso.xz) kind=iso ;;
    *.img) kind=disk ;;
    *) die "do not know what $name is (expected *.iso, *.iso.xz, *.img or *rpi5*.img.xz)" ;;
esac

# ── Raspberry Pi 5 image: structure only ────────────────────────────────────────────────────────────────────────────
if [[ "$kind" == rpi5 ]]; then
    if ! command -v mdir >/dev/null || ! command -v mtype >/dev/null; then die "mtools is needed (mdir, mtype)"; fi
    if [[ "$name" == *.xz ]]; then
        command -v xz >/dev/null || die "xz is needed"
        xz -t "$IMAGE" || { echo "FAIL $name: xz reports a damaged archive"; exit 1; }
        echo "ok: xz archive is intact"
    fi
    python3 -I - "$IMAGE" "$WORK" <<'PY'
import os, re, struct, subprocess, sys

image, work = sys.argv[1], sys.argv[2]
name = os.path.basename(image)
SECTOR, MIB = 512, 1 << 20
F2FS_MAGIC = 0xF2F52010
FAT_CAP = 2048 * MIB          # no boot partition is larger than this
bad = []

def ok(msg): print("ok: " + msg, flush=True)
def fail(msg):
    bad.append(msg); print(f"FAIL {name}: {msg}", flush=True)
def done():
    print(f"smoke: {name}: " + ("structure is sound" if not bad else f"{len(bad)} fault(s)"))
    sys.exit(1 if bad else 0)

# The image is read once from start to end (an .xz cannot seek): Stream keeps what was asked for.
class Stream:
    def __init__(self, path):
        self.pos = 0
        if path.endswith(".xz"):
            self.total = int(subprocess.run(["xz", "--robot", "-l", path], capture_output=True, text=True, check=True)
                             .stdout.strip().splitlines()[-1].split("\t")[4])
            self.proc = subprocess.Popen(["xz", "-dc", path], stdout=subprocess.PIPE)
            self.f = self.proc.stdout
        else:
            self.total = os.path.getsize(path)
            self.proc = None
            self.f = open(path, "rb")
    def read_at(self, off, n, to_file=None):
        """Bytes [off, off+n); offsets only grow. With to_file they go there and the count is returned."""
        assert off >= self.pos, "ranges must be asked for in order"
        self._skip(off - self.pos)
        if to_file is None:
            out = self._take(n)
            return out
        got = 0
        with open(to_file, "wb") as o:
            while got < n:
                b = self._take(min(4 * MIB, n - got))
                if not b: break
                o.write(b); got += len(b)
        return got
    def _take(self, n):
        chunks = []
        while n > 0:
            b = self.f.read(n)
            if not b: break
            chunks.append(b); n -= len(b); self.pos += len(b)
        return b"".join(chunks)
    def _skip(self, n):
        while n > 0:
            b = self.f.read(min(4 * MIB, n))
            if not b: break
            n -= len(b); self.pos += len(b)
    def close(self):
        if self.proc:
            self.proc.stdout.close(); self.proc.terminate(); self.proc.wait()
        else:
            self.f.close()

s = Stream(image)
print(f"smoke: image is {s.total} bytes ({s.total / (1 << 30):.2f} GiB) when unpacked")
if s.total % SECTOR: fail(f"size {s.total} is no multiple of {SECTOR}")
head = s.read_at(0, MIB)
if len(head) < MIB or head[510:512] != b"\x55\xaa":
    fail("no partition table (the first sector does not end in 55 AA)"); done()

parts = []   # (number, start byte, length bytes, type text)
mbr = [struct.unpack_from("<B3xB3xII", head, 446 + 16 * i) for i in range(4)]
if any(e[1] == 0xEE for e in mbr):
    if head[512:520] != b"EFI PART":
        fail("protective MBR without a GPT header"); done()
    lba, count, esize = struct.unpack_from("<QII", head, 512 + 72)
    for i in range(count):
        off = lba * SECTOR + i * esize
        if off + esize > len(head): break
        e = head[off:off + esize]
        if e[:16] == bytes(16): continue
        first, last = struct.unpack_from("<QQ", e, 32)
        parts.append((i + 1, first * SECTOR, (last - first + 1) * SECTOR, "GPT " + e[:16].hex()))
    table = "GPT"
else:
    for i, (_boot, typ, start, length) in enumerate(mbr):
        if typ and length: parts.append((i + 1, start * SECTOR, length * SECTOR, f"MBR type {typ:#04x}"))
    table = "MBR"
if not parts:
    fail(f"{table} holds no partition"); done()
parts.sort(key=lambda p: p[1])
end = 0
for n, start, length, typ in parts:
    print(f"  p{n}: start {start // MIB} MiB, {length // MIB} MiB, {typ}")
    if start % MIB: fail(f"p{n} does not start on a MiB boundary")
    if start < end: fail(f"p{n} overlaps the partition before it")
    if start + length > s.total: fail(f"p{n} ends behind the image")
    end = start + length
if not bad: ok(f"{table} with {len(parts)} partition(s), none overlapping, all inside the image")

boot_img, f2fs = None, []
for n, start, length, typ in parts:
    if start + 4096 > s.total: continue
    first = s.read_at(start, 4096)
    is_fat = first[510:512] == b"\x55\xaa" and (first[82:87] == b"FAT32" or first[54:57] == b"FAT")
    if len(first) >= 1028 and struct.unpack_from("<I", first, 1024)[0] == F2FS_MAGIC:
        f2fs.append(n)
    elif is_fat and boot_img is None:
        if length > FAT_CAP:
            fail(f"p{n} (FAT) is {length // MIB} MiB, more than this check reads"); continue
        boot_img = os.path.join(work, f"rpi5-p{n}.fat")
        with open(boot_img, "wb") as o: o.write(first)
        tail = os.path.join(work, "rest")
        got = s.read_at(start + 4096, length - 4096, to_file=tail)
        with open(boot_img, "ab") as o, open(tail, "rb") as t:
            while True:
                b = t.read(4 * MIB)
                if not b: break
                o.write(b)
        os.remove(tail)
        if got != length - 4096: fail(f"p{n} (FAT) is cut short")
        boot_n = n
s.close()

if f2fs: ok("F2FS file system on " + ", ".join(f"p{n}" for n in f2fs))
else: fail("no partition holds an F2FS file system (the root)")

if boot_img is None:
    fail("no FAT boot partition (the Pi firmware reads config.txt and the kernel from one)"); done()

def mtools(*a):
    return subprocess.run(a, capture_output=True, text=True, errors="replace", env=dict(os.environ, MTOOLS_SKIP_CHECK="1"))
ls = mtools("mdir", "-i", boot_img, "-b", "-s", "::")
if ls.returncode:
    fail(f"p{boot_n}: mtools cannot read the FAT file system: {ls.stderr.strip()[:200]}"); done()
files = {l.strip()[3:].lower(): l.strip()[3:] for l in ls.stdout.splitlines() if l.strip().startswith("::/")}
def size_of(path):
    r = mtools("mtype", "-i", boot_img, "::" + files[path.lower()])
    return len(r.stdout.encode()) if r.returncode == 0 else -1
ok(f"p{boot_n} is the FAT boot partition, {len(files)} file(s)")
if "config.txt" not in files:
    fail("the boot partition has no config.txt"); done()
config = mtools("mtype", "-i", boot_img, "::" + files["config.txt"]).stdout
kernel = None
for line in config.splitlines():
    m = re.match(r"\s*kernel\s*=\s*(\S+)", line)
    if m: kernel = m[1]
candidates = [kernel] if kernel else ["kernel_2712.img", "kernel8.img"]
found = [k for k in candidates if k.lower() in files]
if not found: fail("config.txt names the kernel " + " or ".join(candidates) + ", which is not on the boot partition")
elif size_of(found[0]) < 65536: fail(f"the kernel {found[0]} is too small to be one")
else: ok(f"config.txt and its kernel {found[0]} are there")
if not any(f.endswith(".dtb") and "bcm2712" in f for f in files):
    fail("no bcm2712 device tree (*.dtb) on the boot partition")
if "cmdline.txt" in files:
    cmdline = mtools("mtype", "-i", boot_img, "::" + files["cmdline.txt"]).stdout.strip()
    if "root=" in cmdline: ok("cmdline.txt names the root: " + " ".join(w for w in cmdline.split() if w.startswith("root=")))
    else: fail("cmdline.txt names no root=")
# nothing of the machine that built it: the files a Pi image is personalised with
private = [f for f in files if os.path.basename(f) in ("wpa_supplicant.conf", "userconf.txt", "userconf", "ssh", "ssh.txt", "firstrun.sh", "network-config", "user-data")]
if private: fail("personal set-up files on the boot partition: " + ", ".join(sorted(private)))
os.remove(boot_img)
done()
PY
    exit 0
fi

# ── PC image: boot it ───────────────────────────────────────────────────────────────────────────────────────────────
[[ "$(uname -m)" == x86_64 ]] || echo "smoke: note: this machine is $(uname -m), the PC image runs under emulation"
command -v qemu-system-x86_64 >/dev/null || die "qemu-system-x86_64 is needed"
if [[ "$name" == *.xz ]]; then
    command -v xz >/dev/null || die "xz is needed"
    UNPACKED="$WORK/smoke-${name%.xz}"   # another name than the .iso that may lie in the same directory
    xz -dc "$IMAGE" > "$UNPACKED" || { echo "FAIL $name: xz reports a damaged archive"; exit 1; }
    IMAGE="$UNPACKED"
    echo "ok: xz archive is intact, $(stat -c %s "$IMAGE") bytes when unpacked"
fi
python3 -I - "$IMAGE" "$WORK" "$kind" "$MEDIA" "$MARKER" "${TIMEOUT:-0}" "$INSTALL" "$name" <<'PY'
import json, os, re, secrets, shlex, shutil, struct, subprocess, sys, threading, time

image, work, kind, media_list, marker, timeout, install, name = sys.argv[1:9]
image = os.path.abspath(image)
env = os.environ.get
GIB = 1 << 30

def ok(msg): print("ok: " + msg, flush=True)
def fail(msg):
    print(f"FAIL {name}: {msg}", flush=True); sys.exit(1)

# What the file is, before any boot.
with open(image, "rb") as f:
    sector0 = f.read(512)
    f.seek(0x8000); pvd = f.read(8)
    f.seek(0x8800); boot_record = f.read(64)
hybrid = sector0[510:512] == b"\x55\xaa" and any(sector0[446 + 16 * i + 4] for i in range(4))
if kind == "iso":
    if pvd[1:6] != b"CD001": fail("no ISO 9660 volume descriptor")
    if b"EL TORITO SPECIFICATION" not in boot_record: fail("no El Torito boot record: a PC cannot boot this disc")
    ok("ISO 9660 with an El Torito boot record" + (", and a partition table for USB sticks" if hybrid else ""))
elif not hybrid:
    fail("no partition table")

media = [m for m in media_list.split(",") if m]
for m in media:
    if m not in ("usb", "cdrom", "virtio", "nvme"): fail(f"unknown --media {m}")
    if m == "cdrom" and kind != "iso": fail("--media cdrom needs an ISO")
    if m != "cdrom" and not hybrid: fail(f"--media {m}: the image has no partition table, so it cannot boot from a disk or a stick")

accel = env("SMOKE_ACCEL") or ("kvm" if os.access("/dev/kvm", os.R_OK | os.W_OK) and os.uname().machine == "x86_64" else "tcg")
timeout = int(timeout) or (300 if accel == "kvm" else 1200)
fail_re = re.compile(env("SMOKE_FAIL") or r"KERNEL PANIC|ERROR: Failed to mount the root filesystem")
marker_re = re.compile(marker)
# The firmware or the boot loader could not read the medium, before a byte of LeandrOS ran. QEMU 11.1 does that in about
# one USB boot of ten, QEMU 8.2 (Ubuntu 24.04) in none of forty, so such a boot is tried again and each time is reported.
LOADER_FAULT = re.compile(r"PANIC: limine: Failed to open|No bootable option or device was found")
LOADER_TRIES = 3
ESCAPES = re.compile(r"\x1b\[[0-9;?=]*[A-Za-z]")
class LoaderFault(Exception): pass
print(f"smoke: accelerator {accel}, {timeout} s for each boot, marker /{marker}/", flush=True)

def firmware():
    """(code, vars template or None): the UEFI firmware of the machine's QEMU."""
    pairs = [("/usr/share/OVMF/OVMF_CODE_4M.fd", "/usr/share/OVMF/OVMF_VARS_4M.fd"),
             ("/usr/share/OVMF/OVMF_CODE.fd", "/usr/share/OVMF/OVMF_VARS.fd"),
             ("/usr/share/edk2/x64/OVMF_CODE.4m.fd", "/usr/share/edk2/x64/OVMF_VARS.4m.fd"),
             ("/usr/share/edk2-ovmf/x64/OVMF_CODE.fd", "/usr/share/edk2-ovmf/x64/OVMF_VARS.fd"),
             ("/usr/share/edk2/ovmf/OVMF_CODE.fd", "/usr/share/edk2/ovmf/OVMF_VARS.fd"),
             ("/usr/share/ovmf/OVMF.fd", None)]
    if env("SMOKE_OVMF_CODE"): pairs.insert(0, (env("SMOKE_OVMF_CODE"), env("SMOKE_OVMF_VARS")))
    for code, vars_ in pairs:
        if os.path.isfile(code) and (vars_ is None or os.path.isfile(vars_)): return code, vars_
    fail("no UEFI firmware found (Debian/Ubuntu: apt install ovmf); SMOKE_OVMF_CODE and SMOKE_OVMF_VARS name one")

def disk_args(path, ident, bus, boot, snapshot=False):
    drive = f"if=none,id={ident},format=raw,file={path}" + (",snapshot=on" if snapshot else "")
    b = ",bootindex=0" if boot else ""
    if bus == "usb": return ["-device", "qemu-xhci,id=xhci", "-drive", drive, "-device", f"usb-storage,bus=xhci.0,drive={ident}{b}"]
    if bus == "cdrom": return ["-device", "qemu-xhci,id=xhci", "-drive", f"if=none,id={ident},media=cdrom,format=raw,readonly=on,file={path}",
                               "-device", f"usb-storage,bus=xhci.0,drive={ident}{b}"]
    if bus == "virtio": return ["-drive", drive, "-device", f"virtio-blk-pci,drive={ident}{b}"]
    if bus == "nvme": return ["-drive", drive, "-device", f"nvme,drive={ident},serial=smoke{ident}{b}"]
    raise ValueError(bus)

class VM:
    """One QEMU with its serial console on our pipes; everything it prints goes to <work>/<label>.log."""
    def __init__(self, label, disks):
        self.label, self.buf, self.lock = label, bytearray(), threading.Lock()
        code, vars_ = firmware()
        cmd = ["qemu-system-x86_64", "-machine", "q35", "-accel", accel, "-cpu", "host" if accel == "kvm" else "max",
               "-smp", env("SMOKE_CPUS") or "2", "-m", env("SMOKE_MEM") or "4096",
               "-display", "none", "-serial", "stdio", "-monitor", "none", "-nic", "none", "-no-reboot"]
        if vars_:
            mine = os.path.join(work, f"{label}-vars.fd")
            shutil.copyfile(vars_, mine)
            cmd += ["-drive", f"if=pflash,format=raw,readonly=on,file={code}", "-drive", f"if=pflash,format=raw,file={mine}"]
        else:
            cmd += ["-bios", code]
        cmd += disks + shlex.split(env("SMOKE_QEMU_EXTRA") or "")
        self.logpath = os.path.join(work, f"{label}.log")
        self.log = open(self.logpath, "wb")
        self.log.write(("$ " + " ".join(shlex.quote(c) for c in cmd) + "\n").encode()); self.log.flush()
        self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        threading.Thread(target=self._pump, daemon=True).start()
    def _pump(self):
        fd = self.p.stdout.fileno()
        while True:
            b = os.read(fd, 65536)
            if not b: return
            with self.lock: self.buf += b
            self.log.write(b); self.log.flush()
    def text(self, since=0):
        with self.lock: return self.buf[since:].decode("utf-8", "replace")
    def mark(self):
        with self.lock: return len(self.buf)
    def wait(self, pattern, seconds, what, since=0):
        """The match of `pattern` in what was printed after `since`; stops the run on the fail pattern, an exit or the time."""
        deadline = time.monotonic() + seconds
        while True:
            t = self.text(since)
            m = pattern.search(t)
            if m: return m
            f = LOADER_FAULT.search(ESCAPES.sub("", self.text()))
            if f: raise LoaderFault(f[0])
            f = fail_re.search(self.text())
            if f: self.give_up(f"{what}: the console shows '{f[0]}'")
            if self.p.poll() is not None: self.give_up(f"{what}: QEMU ended (status {self.p.returncode}) before /{pattern.pattern}/")
            if time.monotonic() > deadline: self.give_up(f"{what}: no /{pattern.pattern}/ within {seconds} s")
            time.sleep(0.2)
    def send(self, line):
        self.p.stdin.write(line.encode() + b"\n"); self.p.stdin.flush()
    def run(self, command, seconds, what):
        """Type a shell command; (status, output)."""
        since = self.mark()
        self.send(f"{command}; echo SMOKE-RC=$?")
        m = self.wait(re.compile(r"SMOKE-RC=(\d+)"), seconds, what, since)
        return int(m[1]), ESCAPES.sub("", self.text(since))
    def stop(self):
        if self.p.poll() is None:
            self.p.terminate()
            try: self.p.wait(10)
            except subprocess.TimeoutExpired: self.p.kill(); self.p.wait()
        self.log.close()
    def give_up(self, msg):
        tail = "\n".join(self.text().splitlines()[-25:])
        self.stop()
        print(f"--- last lines of {self.logpath}\n{tail}\n---", flush=True)
        fail(f"{self.label}: {msg}")

def boot(label, disks, what):
    for attempt in range(1, LOADER_TRIES + 1):
        start = time.monotonic()
        vm = VM(label if attempt == 1 else f"{label}-try{attempt}", disks)
        try: vm.wait(marker_re, timeout, what)
        except LoaderFault as e:
            if attempt == LOADER_TRIES: vm.give_up(f"{what}: '{e}' in each of {LOADER_TRIES} attempts")
            vm.stop()
            print(f"smoke: note: {what}: '{e}' before the kernel ran, attempt {attempt} of {LOADER_TRIES}", flush=True)
            continue
        ok(f"{what}: marker after {time.monotonic() - start:.0f} s")
        return vm

for m in media:
    boot(f"boot-{m}", disk_args(image, "boot", m, True, snapshot=(m != "cdrom")), f"boot from {m}").stop()

if install == "1":
    first = media[0]
    bus = env("SMOKE_TARGET_BUS") or "nvme"
    if bus not in ("nvme", "virtio"): fail(f"SMOKE_TARGET_BUS={bus}: nvme or virtio")
    target = os.path.join(work, "target.img")
    with open(target, "wb") as f: f.truncate(int(env("SMOKE_TARGET_GIB") or 24) * GIB)
    vm = boot("install", disk_args(image, "boot", first, True, snapshot=(first != "cdrom")) + disk_args(target, "tgt", bus, False),
              f"boot from {first} with a blank {bus} disk")
    login = env("SMOKE_LOGIN") if env("SMOKE_LOGIN") is not None else "leandro"
    if login:
        since = vm.mark()
        vm.send(login)
        # an account without a password may still be asked for one: the answer is an empty line then
        try_password = vm.wait(re.compile(r"[Pp]assword:|[#$] ?(\x1b\[[0-9;?]*[A-Za-z])*\s*$"), 60, "log in", since)
        if "assword" in try_password[0]: vm.send(env("SMOKE_PASSWORD") or "")
        time.sleep(1)
    # kernel messages land behind the prompt, so the shell is known by an answer, not by how the text ends
    since = vm.mark()
    vm.send("echo SMOKE-SHELL=$((40+2))")
    vm.wait(re.compile(r"SMOKE-SHELL=42"), 60, "a shell on the console", since)
    ok(f"logged in as {login}" if login else "the console is a shell")
    sudo = env("SMOKE_SUDO") if env("SMOKE_SUDO") is not None else "sudo -n"
    sudo = sudo + " " if sudo else ""
    rc, out = vm.run(f"{sudo}leandros-install list --json", 120, "leandros-install list")
    disks = []
    for line in out.splitlines():
        line = line.strip()
        if line.startswith("{") and '"name"' in line:
            try: disks.append(json.loads(line))
            except ValueError: pass
    eligible = [d["name"] for d in disks if d.get("eligible")]
    if rc or len(eligible) != 1:
        vm.give_up(f"leandros-install list (status {rc}) shows {len(eligible)} disk(s) to install to, expected the one blank disk: {disks}")
    ok(f"the installer offers /dev/{eligible[0]}")
    start = time.monotonic()
    # the installer wants an account that can log in; this one lives only on the throwaway disk
    rc, out = vm.run(f"echo {secrets.token_hex(12)} | {sudo}leandros-install install --target /dev/{eligible[0]} --yes --json "
                     "--user smoke --password-stdin --timezone UTC", int(env("SMOKE_INSTALL_TIMEOUT") or 1800), "install")
    if rc or '"ev":"done"' not in out: vm.give_up(f"the install ended with status {rc}" + ("" if rc else " but without a done event"))
    ok(f"installed in {time.monotonic() - start:.0f} s")
    vm.send(f"sync; {sudo}poweroff")
    try: vm.p.wait(120)
    except subprocess.TimeoutExpired: print("smoke: note: no power-off within 120 s, stopping QEMU", flush=True)
    vm.stop()
    with open(target, "rb") as f: s0 = f.read(1024)
    if s0[510:512] != b"\x55\xaa" or s0[512:520] != b"EFI PART": fail("the installed disk has no GPT")
    used = os.stat(target).st_blocks * 512
    ok(f"the installed disk has a GPT and holds {used / GIB:.1f} GiB")
    boot("installed", disk_args(target, "tgt", bus, True), f"boot from the installed {bus} disk alone").stop()
    os.remove(target)

print(f"smoke: {name}: passed")
PY
