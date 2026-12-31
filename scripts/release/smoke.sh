#!/usr/bin/env bash
# smoke.sh [options] <image>: is this release image worth publishing?
#
#   leandros-V-pc-x86_64.iso[.xz]   boots in QEMU (q35, UEFI) until the serial console shows the marker; with
#                                   --install it then installs to a blank disk and boots that disk alone.
#                                   An .xz is checked and unpacked into the work directory first
#   leandros-V-rpi5-{usb-installer,sdcard-text,sdcard-desktop}.img[.xz]
#                                   QEMU has no Pi 5. The content is checked: rpi5/check-image.py, and that a USB
#                                   image starts the live system and an SD card image does not. With --pi-boot the
#                                   image's initrd, command line and root file system then start in QEMU's arm64
#                                   machine up to the marker, on the kernel of FILE. That says nothing about the
#                                   Pi 5's firmware, config.txt, device tree, the image's own kernel or its drivers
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
#   --pi-boot FILE    SMOKE_PI_BOOT     leandros-limine-aarch64.img, which scripts/build-all.sh --arch aarch64 leaves
#                                       in the tree: the boot loader and the kernel for a Pi image's start in QEMU
#   --work DIR        SMOKE_WORK        where logs and the scratch disks go (default: a new temporary directory,
#                                       removed afterwards unless --keep or a check failed)
#   --keep
# More: SMOKE_FAIL (regex that fails a boot at once), SMOKE_MEM (MiB, 4096), SMOKE_CPUS (2), SMOKE_ACCEL (kvm|tcg),
# SMOKE_QEMU_EXTRA (further QEMU arguments), and for --install SMOKE_LOGIN (account typed at the login prompt,
# default leandro, the live user, who has no password; empty: the marker already is a shell), SMOKE_PASSWORD,
# SMOKE_SUDO (prefix for what needs root, default 'sudo -n'; empty: none), SMOKE_TARGET_BUS (nvme|virtio, default nvme),
# SMOKE_TARGET_GIB (24, sparse), SMOKE_INSTALL_TIMEOUT (1800).
set -euo pipefail

usage() { sed -n '2,32p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; }
die() { echo "smoke: $*" >&2; exit 2; }

IMAGE=""
MEDIA="${SMOKE_MEDIA:-usb}"
MARKER="${SMOKE_MARKER:-login: }"
TIMEOUT="${SMOKE_TIMEOUT:-}"
INSTALL="${SMOKE_INSTALL:-0}"
PI_BOOT="${SMOKE_PI_BOOT:-}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="${SMOKE_WORK:-}"
KEEP=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --media) MEDIA="${2:?--media needs a value}"; shift 2 ;;
        --marker) MARKER="${2:?--marker needs a value}"; shift 2 ;;
        --timeout) TIMEOUT="${2:?--timeout needs a value}"; shift 2 ;;
        --install) INSTALL=1; shift ;;
        --pi-boot) PI_BOOT="${2:?--pi-boot needs a value}"; shift 2 ;;
        --work) WORK="${2:?--work needs a value}"; shift 2 ;;
        --keep) KEEP=1; shift ;;
        -h|--help) usage; exit 0 ;;
        -*) die "unknown option $1 (see --help)" ;;
        *) [[ -z "$IMAGE" ]] || die "one image at a time"; IMAGE="$1"; shift ;;
    esac
done
[[ -n "$IMAGE" ]] || { usage >&2; exit 2; }
[[ -f "$IMAGE" ]] || die "no such file: $IMAGE"
[[ -z "$PI_BOOT" || -f "$PI_BOOT" ]] || die "no such file: $PI_BOOT"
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
    *rpi5-usb-installer.img|*rpi5-usb-installer.img.xz) kind=rpi5-usb variant=usb ;;
    *rpi5-sdcard-text.img|*rpi5-sdcard-text.img.xz) kind=rpi5-sd variant=sd-text ;;
    *rpi5-sdcard-desktop.img|*rpi5-sdcard-desktop.img.xz) kind=rpi5-sd variant=sd-desktop ;;
    *rpi5*) die "$name: a Pi 5 image is named …-rpi5-usb-installer, …-rpi5-sdcard-text or …-rpi5-sdcard-desktop" ;;
    *.iso|*.iso.xz) kind=iso ;;
    *.img|*.img.xz) kind=disk ;;
    *) die "do not know what $name is (expected *.iso, *.img, or either with .xz)" ;;
esac

# ── Before anything is started ──────────────────────────────────────────────────────────────────────────────────────
guest=x86_64; [[ "$kind" != rpi5-* ]] || guest=aarch64
if [[ "$guest" == x86_64 ]]; then
    [[ "$(uname -m)" == x86_64 ]] || echo "smoke: note: this machine is $(uname -m), the PC image runs under emulation"
elif ! command -v mcopy >/dev/null || ! command -v fsck.f2fs >/dev/null; then
    die "mtools and f2fs-tools are needed for a Pi 5 image"
fi
if [[ "$guest" == x86_64 || -n "$PI_BOOT" ]]; then command -v "qemu-system-$guest" >/dev/null || die "qemu-system-$guest is needed"; fi
if [[ "$name" == *.xz ]]; then
    command -v xz >/dev/null || die "xz is needed"
    UNPACKED="$WORK/smoke-${name%.xz}"   # another name than the unpacked image that may lie in the same directory
    xz -dc "$IMAGE" > "$UNPACKED" || { echo "FAIL $name: xz reports a damaged archive"; exit 1; }
    IMAGE="$UNPACKED"
    echo "ok: xz archive is intact, $(stat -c %s "$IMAGE") bytes when unpacked"
fi
if [[ "$guest" == aarch64 ]]; then
    check="$HERE/rpi5/check-image.py"
    [[ -f "$check" ]] || die "$check is not in this tree: it checks what is in a Pi 5 image"
    python3 "$check" "$IMAGE" --variant "$variant" --lock "$HERE/rpi5/boot-files.lock" || { echo "FAIL $name: check-image.py found faults"; exit 1; }
fi

# ── What the file is, and its start in QEMU ─────────────────────────────────────────────────────────────────────────
python3 -I - "$IMAGE" "$WORK" "$kind" "$MEDIA" "$MARKER" "${TIMEOUT:-0}" "$INSTALL" "$name" "$PI_BOOT" <<'PY'
import json, os, re, secrets, shlex, shutil, struct, subprocess, sys, threading, time

image, work, kind, media_list, marker, timeout, install, name, pi_boot = sys.argv[1:10]
image = os.path.abspath(image)
pi = kind.startswith("rpi5-")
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

if pi:
    # the FAT boot partition: the command line and the initrd that the Pi's firmware would hand to the kernel
    start, = struct.unpack_from("<I", sector0, 446 + 8)
    def pi_file(path, to="-"):
        r = subprocess.run(["mcopy", "-n", "-i", f"{image}@@{start * 512}", "::" + path, to], capture_output=True)
        if r.returncode: fail(f"boot partition: {path}: {r.stderr.decode(errors='replace').strip()}")
        return r.stdout.decode("utf-8", "replace")
    cmdline = " ".join(pi_file("cmdline.txt").split())
    initrd = re.search(r"^\s*initramfs\s+(\S+)", pi_file("config.txt"), re.M)
    if not initrd: fail("config.txt names no initramfs")
    if not re.search(r"(^| )root=\S", cmdline): fail("cmdline.txt names no root=")
    live = "leandros.live=1" in cmdline.split()
    if live != (kind == "rpi5-usb"):
        fail("cmdline.txt has leandros.live=1: an SD card image is an installed system" if live else
             "cmdline.txt has no leandros.live=1: the USB image must start the live system")
    ok("cmdline.txt starts " + ("the live system" if live else "the installed system, no live mode"))
    if not pi_boot:
        print(f"smoke: {name}: content checked, nothing started (no --pi-boot)"); sys.exit(0)

media = [] if pi else [m for m in media_list.split(",") if m]
for m in media:
    if m not in ("usb", "cdrom", "virtio", "nvme"): fail(f"unknown --media {m}")
    if m == "cdrom" and kind != "iso": fail("--media cdrom needs an ISO")
    if m != "cdrom" and not hybrid: fail(f"--media {m}: the image has no partition table, so it cannot boot from a disk or a stick")

accel = env("SMOKE_ACCEL") or ("kvm" if os.access("/dev/kvm", os.R_OK | os.W_OK) and os.uname().machine == ("aarch64" if pi else "x86_64") else "tcg")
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
    if pi: pairs = [("/usr/share/AAVMF/AAVMF_CODE.fd", "/usr/share/AAVMF/AAVMF_VARS.fd"),
                    ("/usr/share/edk2/aarch64/QEMU_EFI.fd", "/usr/share/edk2/aarch64/QEMU_VARS.fd")]
    if env("SMOKE_OVMF_CODE"): pairs.insert(0, (env("SMOKE_OVMF_CODE"), env("SMOKE_OVMF_VARS")))
    for code, vars_ in pairs:
        if os.path.isfile(code) and (vars_ is None or os.path.isfile(vars_)): return code, vars_
    fail("no UEFI firmware found (Debian/Ubuntu: apt install " + ("qemu-efi-aarch64" if pi else "ovmf") + "); SMOKE_OVMF_CODE and SMOKE_OVMF_VARS name one")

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
        cpu = "host" if accel == "kvm" else "max,lpa2=off" if pi else "max"    # Limine stops on a CPU with LPA2
        cmd = [*(["qemu-system-aarch64", "-machine", "virt,gic-version=3"] if pi else ["qemu-system-x86_64", "-machine", "q35"]),
               "-accel", accel, "-cpu", cpu, "-smp", env("SMOKE_CPUS") or "2", "-m", env("SMOKE_MEM") or "4096",
               "-display", "none", "-serial", "stdio", "-monitor", "none", "-nic", "none", "-no-reboot"]
        if vars_:
            mine = os.path.join(work, f"{label}-vars.fd")
            shutil.copyfile(vars_, mine)
            if pi:    # the flash of the arm64 machine is 64 MiB, the files of some distributions are shorter
                shutil.copyfile(code, code := os.path.join(work, "aavmf-code.fd"))
                for f in (code, mine): os.truncate(f, 64 << 20)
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

if pi:
    # The boot loader's disk gets the image's initrd and command line; only the loader and the kernel are not its own.
    loader = os.path.join(work, "pi-loader.img")
    shutil.copyfile(pi_boot, loader)
    pi_file(initrd[1], os.path.join(work, "pi-initrd"))
    with open(os.path.join(work, "pi-limine.conf"), "w") as f:
        f.write("timeout: 0\nserial: yes\n\n/LeandrOS\n\tprotocol: limine\n\tpath: boot():/kernel.elf\n"
                f"\tcmdline: {cmdline}\n\tmodule_path: boot():/initrd.gz\n\tmodule_cmdline: initrd\n\tKASLR: no\n")
    for src, dst in (("pi-initrd", "initrd.gz"), ("pi-limine.conf", "limine.conf")):
        r = subprocess.run(["mcopy", "-o", "-i", f"{loader}@@1M", os.path.join(work, src), "::/" + dst], capture_output=True, text=True)
        if r.returncode: fail(f"{pi_boot}: {dst}: {r.stderr.strip()}")
    label = "boot-" + re.sub(r"^.*rpi5-|\.img(\.xz)?$", "", name)
    bus = "usb" if live else "virtio"
    disks = ["-drive", f"if=none,id=loader,format=raw,file={loader}", "-device", "virtio-blk-pci,disable-legacy=on,drive=loader,bootindex=0"]
    vm = boot(label, disks + disk_args(image, "pi", bus, False, snapshot=True), f"start of the system in QEMU's arm64 machine, image on {bus}")
    vm.stop()
    said = vm.text()
    if ("Mounting the live root" in said) != live: fail("init " + ("did not mount" if live else "mounted") + " a live root")
    for f in ("pi-loader.img", "pi-initrd", "pi-limine.conf", "aavmf-code.fd", *(x for x in os.listdir(work) if x.startswith(label) and x.endswith("-vars.fd"))):
        os.remove(os.path.join(work, f))
    print(f"smoke: {name}: content checked, system started in QEMU on another kernel; not started on a Pi 5"); sys.exit(0)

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
