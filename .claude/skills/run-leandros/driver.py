#!/usr/bin/env python3
"""LeandrOS QEMU driver for agent interaction.

Usage:
  driver.py start [aarch64|x86_64] [mode] [--venus|--virgl] [--no-desktop]  Launch QEMU, wait for shell prompt
      (--no-desktop / LEANDROS_NO_DESKTOP=1: boot nvrm.desktop=0 so venustest/drmsmoke are the sole GPU client)
  driver.py cmd "<command>"           Send shell command, print output
  driver.py run "<command>" [timeout] [arch]
                                      Run a command and report its exit
                                      status reliably (sentinel + status
                                      file, see serial_run); prints output,
                                      then `RC=<n> status=<s>`; exit code =
                                      the command's (124 timeout, 125 lost)
  driver.py screenshot [out.ppm]      Capture GPU framebuffer via monitor
  driver.py stop                      Quit QEMU cleanly
  driver.py status                    Check if QEMU is running
  driver.py ssh-target                Print `<host> <port>` of the guest sshd
  driver.py log                       Dump accumulated serial log
  driver.py state <file>              Save the state of a guest that gives no answer: registers of every CPU
                                      (QEMU monitor) and the kernel's task list (Ctrl-T on the serial line)
  driver.py session <step_s> <cmd>... Pump one command per step_s seconds over
                                       one held serial connection (see
                                       cmd_session's docstring for the timing
                                       hazard this fixed re: `evsplit`/`vttest`)
  driver.py chord <qcode> [<qcode>...] Hold a key chord via QMP, e.g.
                                       `driver.py chord ctrl alt f2` for the
                                       VT-switch combo (see below — HMP
                                       `sendkey` cannot hold a chord at all).
  driver.py wheel <up|down|left|right> [count] [x y]
                                      Scroll the wheel via QMP (each detent =
                                      EV_REL REL_WHEEL/REL_HWHEEL +-1); x/y
                                      (0..32767) moves the pointer first
  driver.py qmp <command> [json-args] Send one raw QMP command and print its
                                       JSON reply, e.g.
                                       `driver.py qmp query-status`

A permanent QMP socket is set up by every `start` (unless
LEANDROS_QEMU_EXTRA already supplies its own `-qmp`), unique per run
(arch+pid) so concurrent QEMUs don't collide. It backs `chord`/`qmp` above and
is required for correct pointer injection too: HMP `mouse_move` is RELATIVE
and our virtio-tablet is absolute-only, so HMP silently drops every injected
move — use QMP `input-send-event` with abs axes instead (see
qmp_pointer_abs()).

`mode` (aarch64 only, default "uefi"): on an Apple Silicon host, "uefi" now
boots with HVF acceleration automatically (fixed 2026-07-15). Pass "uefi-tcg"
to force software emulation instead, or "uefi-hvf" to force HVF even on a
non-Apple-Silicon host (where it will fail to launch). "direct" and
"raspi4b" remain TCG-only regardless of host.

`--venus` (any position after `start`): boots the exact
`virtio-gpu-gl-pci,venus=on,blob=on,hostmem=4G,id=venusgpu` device line proven
by `scripts/run-qemu.sh --venus` (landed b2260b4), under `-display
egl-headless` instead of the default `-display none`. UEFI boot modes only —
refused on "direct"/"raspi4b" and on macOS (no host EGL; verify on the Linux
box). `cmd_screenshot`'s bare `screendump` (no `device=`) captures the q35
std-VGA *text console*, NOT the GL scanout — do not read it as a picture of
what the guest presented.

Passing `device=venusgpu` resolves (the device line carries `id=venusgpu`) but
still fails `"no surface"` once a frame is presented. The reason is NOT that a
virgl scanout has no DisplaySurface — it has one, correctly sized, and
egl-headless fills it with real pixels. `virgl_cmd_set_scanout()` calls
`qemu_console_resize()` (allocating that surface) and then
`dpy_gl_scanout_texture()`, which sets `console->scanout.kind =
SCANOUT_TEXTURE`; `qemu_console_surface()` returns NULL for any kind other
than SCANOUT_SURFACE, so screendump refuses pixels that are in fact present.
`screendump` therefore cannot photograph a Venus session at all, on any
device= argument.

The GL scanout is photographed instead through the VNC listener this driver
now attaches in venus mode (see VENUS_VNC_ADDR): egl-headless reads the GL
framebuffer back into that same console surface and calls dpy_gfx_update(),
and a 2D listener is what turns that into pixels a client can fetch.

`--virgl` (any position after `start`): a virgl 3D device — aarch64
`virtio-gpu-gl-pci,id=virglgpu`, x86_64 `virtio-vga-gl,id=virglgpu` — under
`-display egl-headless` plus a loopback VNC listener on that console
(LEANDROS_VNC_PORT, default 5909). `LEANDROS_GPU=virgl` does the same.
On macOS this needs a GPU QEMU from scripts/mac-qemu-gpu/build.sh (virgl on
ANGLE; `--angle-vulkan` gives the guest GLES 3.1 so wgpu works); `screenshot` then photographs the GL scanout over that VNC
listener (screendump has no surface for a GL scanout — see above).

Host QEMU: `LEANDROS_QEMU_PREFIX=<prefix>` runs <prefix>/bin/qemu-system-*
with <prefix>/share/qemu firmware. On macOS, when unset, the first installed of
~/.local/qemu-gpu-gles31 (build.sh --angle-vulkan: ANGLE on Vulkan/MoltenVK,
guest GLES 3.1 + SSBOs) and ~/.local/qemu-gpu (build.sh default, ANGLE/Metal,
GLES 3.0) is used. The --angle-vulkan build needs `brew install molten-vk
vulkan-loader`; VK_DRIVER_FILES is pointed at MoltenVK's ICD automatically.

All paths relative to the repo root (three levels up from this file).
"""

import hashlib
import json
import shlex
import socket
import subprocess
import sys
import time
import os
import re
import select
import threading
import platform
import shutil
import signal

# LEANDROS_RUN_ID scopes every host-side path this driver owns, so two trees
# (or two agents) can each drive their own QEMU on one machine. Unset, the
# paths are the historical ones and behaviour is unchanged. Every later
# `driver.py` invocation (cmd/screenshot/stop/...) must carry the same value.
RUN_ID = os.environ.get("LEANDROS_RUN_ID", "")
_TAG = f"-{RUN_ID}" if RUN_ID else ""
SERIAL_SOCK  = f"/tmp/leandros{_TAG}-serial.sock"
MONITOR_SOCK = f"/tmp/leandros{_TAG}-monitor.sock"
PID_FILE     = f"/tmp/leandros{_TAG}-qemu.pid"
SERIAL_LOG   = f"/tmp/leandros{_TAG}-serial.log"
# Everything the guest wrote to the serial port, written by QEMU itself
# (chardev logfile=). SERIAL_LOG only holds what a driver client was connected
# to read: QEMU's socket chardev drops output while no client is attached, so
# a kernel line printed between two driver calls (aarch64's "[NET] DHCP
# configured" lands right after "login: ", when `start` disconnects) is never
# in SERIAL_LOG. Truncated at every start.
SERIAL_FULL_LOG = f"/tmp/leandros{_TAG}-serial-full.log"


def full_log_find(text, *needles):
    """The match of the earliest of `needles` in text of SERIAL_FULL_LOG, or None. Several needles are lines that the same
    step prints, any of which proves it. A line is not always there as the guest code wrote it:
    - each character may be there more than once: when the client's socket is full, QEMU (chardev/char.c,
      qemu_chr_write_buffer) writes the byte to the logfile although the socket refused it, and the 16550 sends it again
      (one write of more than about 278 bytes is enough);
    - another CPU's output may be mixed into it byte by byte: past a spin budget the kernel prints without the console
      lock (`with_console_lock`), which happens when the host does not run the CPU that holds it.
    So a needle of 16 characters or more may have up to 3 foreign bytes between two of its own. Shorter ones may not:
    they could be put together from text that does not say them."""
    found = []
    for n in needles:
        gap = r"[\s\S]{0,3}?" if len(n) >= 16 else ""
        m = re.search(gap.join(re.escape(c) + "+" for c in n), text)
        if m:
            found.append(m)
    return min(found, key=lambda m: m.start(), default=None)


def full_log_split(text, *needles):
    """(before, after) what full_log_find found, or None."""
    m = full_log_find(text, *needles)
    return (text[:m.start()], text[m.end():]) if m else None


def full_log_has(text, *needles):
    """Whether full_log_split finds one of the needles."""
    return full_log_split(text, *needles) is not None


def full_log_pieces(text, needle):
    """text split at every place full_log_split finds the needle: one piece more than there are places."""
    pieces = []
    while split := full_log_split(text, needle):
        pieces.append(split[0])
        text = split[1]
    return pieces + [text]


QEMU_STDERR_LOG = f"/tmp/leandros{_TAG}-qemu-stderr.log"
QEMU_TRACE_LOG = f"/tmp/leandros{_TAG}-qemu-trace.log"
# What the lock checker (lockdep=1) printed on the console of the VMs a test started and stopped itself: only while
# LEANDROS_LOCKDEP_GUARD is set (by runtests, to the time the test began), one text per line, read back by runtests after the test.
# runtests names the file: most such tests give their VMs a LEANDROS_RUN_ID of their own.
LOCKDEP_NOTE = os.environ.get("LEANDROS_LOCKDEP_NOTE") or f"/tmp/leandros{_TAG}-lockdep.txt"
LOCKDEP_FINDING = re.compile(rb"\[LOCKDEP\] (?!on \(|held at |strict:| )([^\r\n]+)")


def lockdep_text(m):
    """A finding without the address of its lock, which differs from boot to boot; the two places in the source do not."""
    return re.sub(r"class 0x[0-9a-f]+ ", "", m[1].decode(errors="replace")).strip()


def note_lockdep(since=None):
    """Adds the findings of the console log of the VM that ran last to LOCKDEP_NOTE, each once. `start` calls it before the log is
    begun anew, `stop` after the VM ended: every boot of a test is seen. A log older than `since` (default: the value of
    LEANDROS_LOCKDEP_GUARD; without one, nothing is done) is an earlier test's."""
    since = since if since is not None else os.environ.get("LEANDROS_LOCKDEP_GUARD")
    if since is None:
        return
    try:
        if os.path.getmtime(SERIAL_FULL_LOG) < float(since):
            return
        with open(LOCKDEP_NOTE, encoding="utf-8", errors="replace") as f:
            seen = set(f.read().splitlines())
    except FileNotFoundError:
        seen = set()
        if not os.path.exists(SERIAL_FULL_LOG):
            return
    except (OSError, ValueError):
        return
    new = []
    with open(SERIAL_FULL_LOG, "rb") as f:
        for line in f:
            if b"[LOCKDEP]" in line:
                for m in LOCKDEP_FINDING.finditer(line):
                    t = lockdep_text(m)
                    if t not in seen:
                        seen.add(t)
                        new.append(t)
    if new:
        with open(LOCKDEP_NOTE, "a", encoding="utf-8") as f:
            f.write("".join(t + "\n" for t in new))


START_ERROR = f"/tmp/leandros{_TAG}-start-error.log"   # why the last `start` failed, for the caller's second try
SHARED_VM_NOTE = "LEANDROS_SHARED_VM_NOTE"   # set by runtests for a test that must not start a VM (see cmd_start)

# Progress must be visible when the output is piped or captured: line-buffer
# stdout/stderr regardless of how python was started (no `python3 -u` needed).
for _s in (sys.stdout, sys.stderr):
    try:
        _s.reconfigure(line_buffering=True)
    except Exception:
        pass


def ensure_trace_log(tokens, path=None):
    """Host tracing (-d <items>, -trace ...) writes to stderr unless -D/file= is
    given, flooding it. Append `-D <path>` when tracing is on and no log is set."""
    tokens = list(tokens)
    path = path or QEMU_TRACE_LOG
    tracing = any(t == "-d" or t == "-trace" or t.startswith("-trace=") for t in tokens)
    if not tracing or "-D" in tokens:
        return tokens
    # `-trace ...,file=X` already redirects trace-event output (but not -d).
    if "-d" not in tokens and any("file=" in t for t in tokens):
        return tokens
    print(f"driver: host tracing on, adding -D {path}", flush=True)
    return tokens + ["-D", path]


_HARNESS_LOCK = None


def claim_run_id(who, run_id=None):
    """Hold an exclusive per-LEANDROS_RUN_ID lock for a whole test harness run
    (runtests.py, usbunplugtest.py). Two harnesses sharing a run id share one
    QEMU: the second one's `stop`+`start` kills the first one's VM (its client
    sees EPIPE) and truncates serial-full.log, which then gets copied while the
    new VM is still in early boot. That looked like an aarch64 boot hang right
    after "[early] dtb ram scan" (openbugs L8.11, integ9). Refuse instead.
    Ad-hoc `driver.py` calls do not take this lock."""
    global _HARNESS_LOCK
    import fcntl
    rid = RUN_ID if run_id is None else run_id
    path = f"/tmp/leandros{'-' + rid if rid else ''}-harness.lock"
    f = open(path, "a+")
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        f.seek(0)
        holder = f.read().strip() or "?"
        sys.exit(f"{who}: LEANDROS_RUN_ID={rid!r} is already in use by another test harness "
                 f"({holder}); give each concurrent run its own LEANDROS_RUN_ID")
    f.seek(0); f.truncate(); f.write(f"pid {os.getpid()} {who}\n"); f.flush()
    _HARNESS_LOCK = f
# Not a socket itself — the resolved path of THIS run's QMP unix socket,
# written by _prepare_qmp() at `start` time (or parsed out of a
# caller-supplied LEANDROS_QEMU_EXTRA that already set -qmp) so later
# `driver.py` invocations (cmd/screenshot/chord/qmp/...) can find it. See
# former work-tracker item 18 gap 1: driver.py had no QMP socket at all, so HMP
# `mouse_move` (relative; our virtio-tablet is absolute-only) and HMP
# `sendkey` (cannot hold a chord) were the only injection paths — meaning
# Ctrl+Alt+Fn could not be injected at all.
QMP_SOCK_FILE = f"/tmp/leandros{_TAG}-qmp-sockpath"

REPO_ROOT = os.path.normpath(
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../..")
)

def _home_image(arch):
    """The image for vdc, the /home volume (LABEL=leandros-home).

    The persistent one is f2fs-data1-<arch>.img: the user's home, kept across
    builds (scripts/mkfs-f2fs-home.py creates it when missing). Automated runs
    must neither dirty it nor share one writable image between concurrent
    QEMUs, so by default every `start` boots a fresh copy-on-write clone of it,
    f2fs-data1-<arch>.run<-RUN_ID>.img (APFS clone / reflink: instant, costs
    only what the guest writes), replaced at the next start and removed by
    `stop`. Seeded home content is all there; the guest's writes are thrown
    away. LEANDROS_PERSIST_HOME=1 boots the persistent image itself (for
    checking that something persists; one run at a time)."""
    persistent = os.path.join(REPO_ROOT, f"f2fs-data1-{arch}.img")
    tool = os.path.join(REPO_ROOT, "scripts", "mkfs-f2fs-home.py")
    subprocess.run([sys.executable, tool, "ensure", persistent], check=True,
                   stdout=subprocess.DEVNULL)
    if os.environ.get("LEANDROS_PERSIST_HOME") == "1":
        return persistent
    scratch = _scratch_home(arch)
    subprocess.run([sys.executable, tool, "clone", persistent, scratch], check=True)
    return scratch


def _scratch_home(arch):
    return os.path.join(REPO_ROOT, f"f2fs-data1-{arch}.run{_TAG or '-default'}.img")


def _angle_vulkan_loader(prefix):
    """The absolute libvulkan path an --angle-vulkan ANGLE dlopens, or None
    when the prefix's ANGLE is the Metal-only build."""
    import re
    try:
        with open(os.path.join(prefix, "lib", "libGLESv2.dylib"), "rb") as f:
            m = re.search(rb"(/[\x21-\x7e]*/libvulkan\.1\.dylib)\x00", f.read())
    except OSError:
        return None
    return m.group(1).decode() if m else None


def _moltenvk_icd(prefix):
    """MoltenVK ICD json (symlinks resolved, since its library_path is relative)
    for an --angle-vulkan prefix, or None after printing what is missing."""
    loader = _angle_vulkan_loader(prefix)
    icd = next((p for p in ("/opt/homebrew/etc/vulkan/icd.d/MoltenVK_icd.json",
                            "/usr/local/etc/vulkan/icd.d/MoltenVK_icd.json")
                if os.path.exists(p)), None)
    if loader and os.path.exists(loader) and icd:
        return os.path.realpath(icd)
    print(f"ERROR: {prefix} is an ANGLE-on-Vulkan QEMU; it needs Homebrew's Vulkan runtime:",
          file=sys.stderr)
    if not (loader and os.path.exists(loader)):
        print(f"ERROR:   missing vulkan-loader ({loader})", file=sys.stderr)
    if not icd:
        print("ERROR:   missing molten-vk (etc/vulkan/icd.d/MoltenVK_icd.json)", file=sys.stderr)
    print("ERROR: Install with:  brew install molten-vk vulkan-loader", file=sys.stderr)
    return None


def _qemu_prefix():
    """(install prefix of the QEMU to run or None for $PATH, MoltenVK ICD or None).

    macOS: Homebrew's qemu has no virglrenderer, so a GPU build from
    scripts/mac-qemu-gpu/build.sh wins when installed: ~/.local/qemu-gpu-gles31
    (--angle-vulkan, guest GLES 3.1, wgpu works) first, then ~/.local/qemu-gpu
    (ANGLE/Metal, GLES 3.0). LEANDROS_QEMU_PREFIX overrides on any host."""
    p = os.environ.get("LEANDROS_QEMU_PREFIX")
    if p:
        p = os.path.expanduser(p)
        if sys.platform == "darwin" and _angle_vulkan_loader(p):
            icd = _moltenvk_icd(p)
            if not icd:
                sys.exit(1)
            return p, icd
        return p, None
    if sys.platform == "darwin":
        d = os.path.expanduser("~/.local/qemu-gpu-gles31")
        if os.access(os.path.join(d, "bin", "qemu-system-aarch64"), os.X_OK):
            icd = _moltenvk_icd(d)
            if icd:
                return d, icd
            print("ERROR: falling back to the next GPU QEMU: the guest gets GLES 3.0, "
                  "so no wgpu.", file=sys.stderr)
        d = os.path.expanduser("~/.local/qemu-gpu")
        if os.access(os.path.join(d, "bin", "qemu-system-aarch64"), os.X_OK):
            return d, None
    return None, None


QEMU_PREFIX, MOLTENVK_ICD = _qemu_prefix()


def _qemu_bin(name):
    return os.path.join(QEMU_PREFIX, "bin", name) if QEMU_PREFIX else name


def _prefix_fw(*names):
    return [os.path.join(QEMU_PREFIX, "share", "qemu", n) for n in names] if QEMU_PREFIX else []


AARCH64_FW_PATHS = _prefix_fw("edk2-aarch64-code.fd") + [
    "/opt/homebrew/share/qemu/edk2-aarch64-code.fd",
    "/usr/share/AAVMF/AAVMF_CODE.fd",
    "/usr/share/edk2-armvirt/aarch64/QEMU_EFI-pflash.raw",
    # Arch/EndeavourOS layout. edk2-armvirt renamed the firmware to QEMU_CODE
    # only recently; older packages still ship it as QEMU_EFI.fd, already padded
    # to the 64 MiB pflash size (unlike the same name on some other distros).
    "/usr/share/edk2/aarch64/QEMU_CODE.4m.fd",
    "/usr/share/edk2/aarch64/QEMU_CODE.fd",
    "/usr/share/edk2/aarch64/QEMU_EFI.fd",
]
X86_64_FW_PATHS = _prefix_fw("edk2-x86_64-code.fd") + [
    "/opt/homebrew/share/qemu/edk2-x86_64-code.fd",
    "/usr/share/ovmf/OVMF.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd",
    # Arch/EndeavourOS layout
    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
    "/usr/share/edk2/x64/OVMF_CODE.fd",
]
# Writable VARS templates matching the split CODE firmwares above. A combined
# image (OVMF.fd) carries its own vars and needs none of these.
AARCH64_VARS_PATHS = _prefix_fw("edk2-arm-vars.fd") + [
    "/opt/homebrew/share/qemu/edk2-arm-vars.fd",
    "/usr/share/edk2/aarch64/QEMU_VARS.4m.fd",
    "/usr/share/edk2/aarch64/QEMU_VARS.fd",
    "/usr/share/edk2-armvirt/aarch64/vars-template-pflash.raw",
    "/usr/share/AAVMF/AAVMF_VARS.fd",
]
X86_64_VARS_PATHS = _prefix_fw("edk2-i386-vars.fd") + [
    "/opt/homebrew/share/qemu/edk2-i386-vars.fd",
    "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
    "/usr/share/edk2/x64/OVMF_VARS.fd",
    "/usr/share/edk2-ovmf/x64/OVMF_VARS.fd",
    "/usr/share/OVMF/OVMF_VARS.fd",
]

# Venus (Vulkan over virtio-gpu) device line. Must stay byte-identical to
# run-qemu.sh's --venus block (landed b2260b4) — that is the exact line
# measured to work (venustest 68/68, vktest 0 failures, both arches), and any
# drift here would silently break it. hostmem= backs the host-visible blob
# window Mesa's Venus ring maps.
VENUS_GPU_DEV = "virtio-gpu-gl-pci,venus=on,blob=on,hostmem=4G,id=venusgpu"

# egl-headless is NOT a pixel sink on its own: its dpy_gl_update handler
# (ui/egl-headless.c:egl_scanout_flush) does the GL->CPU readback with
# `egl_fb_read(edpy->ds, &edpy->blit_fb)`, i.e. it blits the guest's GL scanout
# into the *2D console surface* and then calls dpy_gfx_update() so that a
# paired 2D DisplayChangeListener can consume it. Its own
# egl_is_compatible_dcl() says so outright ("egl-headless is compatible with
# all 2d listeners, as it blits the GL updates on the 2d console surface").
# With no 2D listener attached nothing ever reads that surface back out, which
# is why a --venus session used to be unphotographable.
#
# QMP/HMP `screendump` cannot be that consumer: qemu_console_surface()
# (ui/console.c) returns NULL unless console->scanout.kind == SCANOUT_SURFACE,
# and virgl_cmd_set_scanout() (hw/display/virtio-gpu-virgl.c) calls
# qemu_console_resize() — which creates a correctly sized surface — and then
# immediately dpy_gl_scanout_texture(), which flips the kind to
# SCANOUT_TEXTURE. So the pixels really are in con->surface, but screendump's
# accessor refuses to hand them over and reports "no surface".
#
# A VNC listener bound to the venusgpu console is that missing 2D consumer, and
# it reads the same con->surface the readback fills. Loopback-only; port 5909.
# Overridable so parallel --venus instances do not fight over one display.
# The listener and the port the photograph is taken from are derived from ONE
# value: they used to be separate (the listener hardcoded to :9), so a
# LEANDROS_VNC_PORT other than 5909 grabbed from a port nothing listened on.
# An explicit LEANDROS_VNC_PORT is always honoured. Without one, cmd_start picks
# the first free port from LEANDROS_VNC_BASE (default 5909) under a host-wide
# flock (_pick_vnc_port), so concurrent sessions never collide; every later
# consumer reads the chosen port from VNC_STATE_FILE.
VNC_EXPLICIT = "LEANDROS_VNC_PORT" in os.environ
VENUS_VNC_PORT = int(os.environ.get("LEANDROS_VNC_PORT",
                                    os.environ.get("LEANDROS_VNC_BASE", "5909")))
VENUS_VNC_ADDR = f"127.0.0.1:{VENUS_VNC_PORT - 5900}"
_VNC_PICK_LOCK = None


def _vnc_port_free(p):
    import socket
    for host in ("127.0.0.1", "0.0.0.0"):
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            s.bind((host, p))
        except OSError:
            return False
        finally:
            s.close()
    return True


def _listening(p):
    """Whether a program listens on TCP port `p` of this host. Never binds the
    port to find out: a bind at the moment QEMU binds it makes QEMU exit with
    "Address already in use"."""
    try:
        rows = []
        for t in ("/proc/net/tcp", "/proc/net/tcp6"):
            if os.path.exists(t):
                with open(t) as f:
                    rows += [l.split() for l in f.readlines()[1:]]
        if rows:
            return any(r[3] == "0A" and int(r[1].rsplit(":", 1)[1], 16) == p for r in rows)
    except (OSError, ValueError, IndexError):
        pass
    import socket
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(1)
        return s.connect_ex(("127.0.0.1", p)) == 0


def _pick_vnc_port():
    """Pick a free VNC port (>= base) and keep the host-wide pick lock until
    _release_vnc_pick() (after QEMU has bound it), so two starts cannot choose
    the same port."""
    global VENUS_VNC_PORT, VENUS_VNC_ADDR, _VNC_PICK_LOCK
    import fcntl
    # Taken even with an explicit VNC port: the same host-wide lock also serializes the
    # ssh hostfwd port pick (_ssh_host_port probes "free", QEMU binds later), so two
    # starts on this box cannot choose one port and have the second QEMU die at once.
    _VNC_PICK_LOCK = open("/tmp/leandros-vnc-pick.lock", "w")
    fcntl.flock(_VNC_PICK_LOCK, fcntl.LOCK_EX)
    if VNC_EXPLICIT:
        return
    for p in range(VENUS_VNC_PORT, VENUS_VNC_PORT + 200):
        if _vnc_port_free(p):
            VENUS_VNC_PORT = p
            VENUS_VNC_ADDR = f"127.0.0.1:{p - 5900}"
            return
    sys.exit("no free VNC port found")


def _release_vnc_pick(wait_bind=True):
    """Drop the pick lock. With `wait_bind` (QEMU has a -vnc listener), first
    give QEMU up to 5 s to bind the chosen port. Without a listener nothing
    ever binds it, and waiting there delayed the serial connect by 5 s: the
    socket chardev drops output while no client is attached, so a guest that
    reached "login: " within 5 s left `start` waiting 120 s for a prompt it
    had already printed ("boot failed", openbugs L12 #68)."""
    global _VNC_PICK_LOCK
    if _VNC_PICK_LOCK is not None:
        deadline = time.time() + 5
        while wait_bind and not _listening(VENUS_VNC_PORT) and time.time() < deadline:
            time.sleep(0.1)
        try:  # the ssh hostfwd listener must exist before the next start probes ports
            with open(SSH_STATE_FILE) as f:
                h, sp = f.read().split()[:2]
            deadline = time.time() + 5
            while h == "127.0.0.1" and not _listening(int(sp)) and time.time() < deadline:
                time.sleep(0.1)
        except (OSError, ValueError):
            pass
        _VNC_PICK_LOCK.close()
        _VNC_PICK_LOCK = None


# Written at `start` when this run has a VNC listener on a GL console, so a
# later `screenshot` (a separate process) knows to photograph over VNC.
VNC_STATE_FILE = f"/tmp/leandros{_TAG}-vnc-port"
VIRGL_GPU_DEV_AARCH64 = "virtio-gpu-gl-pci,id=virglgpu"


def _venus_vnc_args(venus):
    """Pair -display egl-headless with a 2D pixel consumer on the GL console."""
    if not venus:
        return []
    return ["-vnc", f"{VENUS_VNC_ADDR},display=venusgpu"]


def _gpu_request(args):
    """'venus' | 'virgl' | None from start flags, else LEANDROS_GPU."""
    if "--venus" in args:
        return "venus"
    if "--virgl" in args:
        return "virgl"
    env = os.environ.get("LEANDROS_GPU", "")
    if env in ("venus", "virgl"):
        return env
    if env == "auto":
        return "virgl" if _gl_capable_qemu("qemu-system-aarch64") else None
    return None


def _venus_capable_qemu(name):
    try:
        out = subprocess.run([_qemu_bin(name), "-device", "virtio-gpu-gl-pci,help"],
                             capture_output=True, text=True, errors="replace", timeout=20)
        return "venus=" in out.stdout + out.stderr
    except Exception:
        return False


def _gl_capable_qemu(name):
    """This host's QEMU has a virgl device and an egl-headless display."""
    try:
        exe = _qemu_bin(name)
        devs = subprocess.run([exe, "-device", "help"], capture_output=True, text=True, errors="replace", timeout=20)
        disp = subprocess.run([exe, "-display", "help"], capture_output=True, text=True, errors="replace", timeout=20)
        return ("virtio-gpu-gl-pci" in devs.stdout + devs.stderr
                and "egl-headless" in disp.stdout + disp.stderr)
    except Exception:
        return False


def _virgl_usable():
    """True when this host's QEMU can give the x86_64 guest a virgl 3D context.

    Requires `virtio-vga-gl` (a QEMU built against virglrenderer) *and* an
    `egl-headless` display, since the device is inert without a host GL context.
    Both are absent on macOS, which has no native EGL — see the Venus notes.

    `LEANDROS_VIRGL=0` forces the plain virtio-vga path back; it is the first
    thing to try when a display problem appears and you need to know whether 3D
    is implicated. Mirrors `run-qemu.sh --no-virgl`.
    """
    # OPT-IN: cosmic-comp still SIGSEGVs on the virgl path even though
    # kmscube proves real host-GPU GL works. Default off so the desktop keeps
    # working; LEANDROS_VIRGL=1 selects it. Mirrors `run-qemu.sh --virgl`.
    if os.environ.get("LEANDROS_VIRGL", "0") != "1":
        return False
    try:
        devs = subprocess.run([_qemu_bin("qemu-system-x86_64"), "-device", "help"],
                              capture_output=True, text=True, errors="replace", timeout=20)
        if "virtio-vga-gl" not in (devs.stdout + devs.stderr):
            return False
        disp = subprocess.run([_qemu_bin("qemu-system-x86_64"), "-display", "help"],
                              capture_output=True, text=True, errors="replace", timeout=20)
        return "egl-headless" in (disp.stdout + disp.stderr)
    except Exception:
        return False


def _host_arch():
    """uname -m spelling normalised so arm64/aarch64 and x86_64/amd64 compare."""
    m = platform.machine().lower()
    if m in ("arm64", "aarch64"):
        return "aarch64"
    if m in ("x86_64", "amd64"):
        return "x86_64"
    return m


def _kvm_usable(guest_arch: str) -> bool:
    """KVM virtualises, it does not translate — the guest arch must match the
    host's, and /dev/kvm must be usable by this user."""
    return (
        platform.system() == "Linux"
        and _host_arch() == guest_arch
        and os.access("/dev/kvm", os.R_OK | os.W_OK)
    )


def _gic_version(accel_flags) -> str:
    """virt GIC: 3 everywhere (HVF refuses v2), except KVM, where the host's own
    GIC must be mirrored (Pi 5 is GICv2; KVM cannot emulate v3 there)."""
    if os.environ.get("LEANDROS_VIRT") == "1" and os.environ.get("LEANDROS_GIC") and "kvm" not in accel_flags:
        return os.environ["LEANDROS_GIC"]  # kvmv2 suite: GICv2 virt machine
    return "host" if "kvm" in accel_flags else "3"


def _virt_on(flags=None) -> bool:
    """LEANDROS_VIRT=1: aarch64 QEMU `virt` with virtualization=on (EL2 + VHE; the
    kvm-vhe boot check, plan kvm-plan.md section 6 item 1). TCG only: under HVF/KVM
    there is no nested EL2 (A76 has no FEAT_NV), so the knob is inert and its test SKIPs."""
    if os.environ.get("LEANDROS_VIRT") != "1":
        return False
    return flags is None or "tcg" in " ".join(flags)


def _virt_mte() -> bool:
    """LEANDROS_VIRT_MTE=1 (suite kvmmte): the virtualization=on machine gets tag memory (`mte=on`) and a CPU
    with MTE (`max` minus the features the kernel does not take), for guest-MTE tests (KVM_CAP_ARM_MTE)."""
    return _virt_on() and os.environ.get("LEANDROS_VIRT_MTE") == "1"


def _virt_machine() -> str:
    return (",virtualization=on" + (",mte=on" if _virt_mte() else "")) if _virt_on() else ""


def _virt_cpu(default: str) -> str:
    """Pi-like core (no SVE/SME/MTE/PAuth/LPA2) when LEANDROS_VIRT=1; the fallback
    `max,lpa2=off,sve=off,sme=off,pauth=off,mte=off` is LEANDROS_VIRT_CPU."""
    if not _virt_on():
        return default
    if _virt_mte():
        return os.environ.get("LEANDROS_VIRT_CPU", "max,lpa2=off,sve=off,sme=off,pauth=off")
    return os.environ.get("LEANDROS_VIRT_CPU", "cortex-a76")


def _accel_flags(guest_arch: str, mode: str):
    """Best available accelerator for this host/guest pair.

    -cpu host is required for hypervisor passthrough (real host ID registers);
    -cpu max is a synthesised model that only TCG can implement.
    """
    # lpa2=off on the aarch64 TCG model: `max` otherwise advertises FEAT_LPA2
    # (52-bit physical addresses), and Limine 11.4.1 wedges on it during its
    # final handoff — it spins forever on a single instruction in its
    # higher-half map with our kernel's entry already in x0, so the kernel
    # never prints a byte and the hang looks like a kernel fault. Nothing in
    # LeandrOS uses 52-bit PAs. Only reproduces where TCG is the accelerator
    # for an aarch64 guest (i.e. off Apple Silicon).
    tcg_cpu = "max,lpa2=off" if guest_arch == "aarch64" else os.environ.get("LEANDROS_X86_CPU", "max")
    # LEANDROS_TCG_THREAD=single|multi: TCG threading, to tell a guest SMP
    # race from an MTTCG artefact (x86 TSO emulated on a weakly ordered host).
    tcg = "tcg" + (f",thread={os.environ['LEANDROS_TCG_THREAD']}" if os.environ.get("LEANDROS_TCG_THREAD") else "")
    if guest_arch == "aarch64" and os.environ.get("LEANDROS_VIRT") == "1" \
            and mode != "uefi-hvf" and not _is_apple_silicon() and not _kvm_usable(guest_arch):
        return ["-cpu", _virt_cpu(tcg_cpu), "-accel", tcg]
    if mode == "uefi-tcg":
        return ["-cpu", _virt_cpu(tcg_cpu), "-accel", tcg]
    if mode == "uefi-hvf" or (guest_arch == "aarch64" and _is_apple_silicon()):
        return ["-cpu", "host", "-accel", "hvf"]
    if _kvm_usable(guest_arch):
        # LEANDROS_X86_KVM_LEVEL=0xd caps the max basic CPUID leaf (hides 0x15/0x16: EC2-like, no stated TSC frequency).
        lvl = os.environ.get("LEANDROS_X86_KVM_LEVEL")
        svm = ",+svm" if os.environ.get("LEANDROS_X86_SVM") and guest_arch == "x86_64" else ""  # lane svmrun: nested SVM for kvmx86
        return ["-cpu", "host" + svm + (f",level={lvl}" if lvl and guest_arch == "x86_64" else ""), "-accel", "kvm"]
    return ["-cpu", tcg_cpu, "-accel", tcg]

# VT100/ANSI escape sequence pattern — strips monitor line-editing noise
_ANSI_RE = re.compile(rb"\x1b\[[^a-zA-Z]*[a-zA-Z]|[\x08]|\x1b=|\x1b>")


def _strip_ansi(data: bytes) -> bytes:
    # Also strip [K (erase-to-EOL without ESC prefix, sent by QEMU monitor)
    data = re.sub(rb"\[[0-9;]*[A-Za-z]", b"", data)
    return _ANSI_RE.sub(b"", data)


# Escape sequences the GUEST's own line editor emits (brush drives reedline,
# which repaints the whole prompt line on every keystroke). This is a separate
# job from _strip_ansi above and must not be merged with it: that one begins by
# deleting bare "[...]" runs with no ESC in front — correct for QEMU monitor
# echo, corrupting for real command output.
#
# What actually shows up on the wire, in order of how much damage it did:
#   ESC[?2004l / ESC[?2004h  bracketed-paste toggles — CSI with a PRIVATE "?"
#                            parameter, which several naive patterns miss
#   ESC[38;5;14m, ESC[0m     256-colour SGR with ";"-separated parameters
#   ESC 7 / ESC 8            DECSC/DECRC — two-byte, no "[" at all
#   ESC[?25l / ESC[?25h      cursor hide/show
#   ESC[44;1H, ESC[J         absolute cursor position + erase (the repaint)
# plus OSC title strings, and the ESC[row;colR cursor-position REPLY the kernel
# writes back onto the serial line when a program asks with ESC[6n (a plain CSI
# ending in "R", covered by the CSI branch).
_GUEST_ANSI_RE = re.compile(
    rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"   # OSC ... BEL / ST
    rb"|\x1b\[[0-?]*[ -/]*[@-~]"            # CSI, private params included
    rb"|\x1b[()#][0-9A-Za-z]"               # charset designators
    rb"|\x1b[0-9A-Za-z=><]"                 # two-byte ESC: ESC 7, ESC 8, ESC =
    rb"|\x1b"                               # stray/truncated ESC
    rb"|[\x00\x07\x08]"
)


def _strip_guest_ansi(data: bytes) -> bytes:
    return _GUEST_ANSI_RE.sub(b"", data)


# brush brackets every command run with its bracketed-paste toggles: ESC[?2004l
# goes out immediately BEFORE the line runs and ESC[?2004h immediately AFTER it,
# with no newline on either side. They are therefore an exact delimiter for the
# command's own stdout.
_PASTE_OFF = b"\x1b[?2004l"
_PASTE_ON  = b"\x1b[?2004h"


# A shell prompt sitting at the very END of what we have received so far: a
# line of its own, a run of non-space characters, then "#", "$" or ">" and one
# space. brush's is "brush-0.5# ".
#
# Do NOT go back to "'> ' appears anywhere in the stream". Test programs print
# "-> " diagnostics by the dozen (scmtest emits one per subtest, e.g.
# "read via received fd -> 5 bytes"), so that heuristic cut a 25-subtest run
# off after the first one and the truncation read as a hang.
#
# "## " is not a prompt but the start of a line of init's banners, and a read of
# the serial line can end right there: `start` then said "Shell ready." before
# there was a login, and the name typed next was dropped with all input that
# comes before the login.
_PROMPT_TAIL_RE = re.compile(r"\n(?!##+ )\S*[#$>] \Z")

# Kernel diagnostics the BSP timer tick writes straight to the UART, e.g.
# "[TLBSTAT] t=10 flush=172 ...\n" every 10 s after a period with an exec.
# They are not synchronised with the guest's tty output, so one routinely lands
# glued to the END of a freshly painted prompt ("brush-0.5# ...ESC[?25h[TLBSTAT]
# ...\n"). The prompt is then no longer the tail of the stream and a caller
# waiting for it times out: that is the "brush never prints its prompt after
# pthreadtest" hang (wave 2026-09-24, lane epollwake) — the shell was idle at
# its prompt in reedline's blocking key read the whole time. Drop whole
# trailing kernel lines (raw bytes, before _strip_ansi, which would eat the
# "[T" of "[TLBSTAT]") so the prompt underneath is seen.
# A kernel line starts with its printk timestamp ("[   26.096999] [USB-MSC] ...",
# any tag, any case) or, untimestamped, with an upper-case tag ("[TLBSTAT]",
# "[USB-MSC]"). The timestamp form was missing until lane usbstall6: every
# timestamped line glued to a prompt hid it, so serial_run waited out its 3 s
# post-command prompt pump and _type_line its 10 s prompt waits (usbstalltest's
# "3.5 s" / "20.5 s" echoes: the ladder's "attempt N failed" line).
_KLOG_START = rb"(?:\[ *[0-9]+\.[0-9]{6}\] |\[[A-Z][A-Z0-9_-]*\])"
_KLOG_TAIL_RE = re.compile(rb"(?:" + _KLOG_START + rb"[^\n\x1b]*\n+)+\Z")


_KLOG_LINE_RE = re.compile(_KLOG_START + rb"[^\n\x1b]*(?:\n|\Z)")


def _login_prompt_seen(buf: bytes) -> bool:
    """True once a shell prompt appears anywhere in `buf` (output after a
    login's password), with kernel diagnostic lines and escapes removed."""
    text = _strip_ansi(_KLOG_LINE_RE.sub(b"", buf)).decode("utf-8", errors="replace")
    text = re.sub(r"\x1b[=>78]", "", text).replace("\x1b", "")
    return bool(re.search(r"[^\s#][#$] ", text))


# What /bin/login prints when it starts, and nothing after it. The banner belongs to it: a program under test may ask
# "login: " too.
_LOGIN_TAIL_RE = re.compile(r"\nLeandrOS\n\n+login: \Z")


LOGIN_QUIET = 3.0  # a login counts as the end of a command when nothing has come after it for so many seconds


def _at_login(buf: bytes) -> bool:
    """True iff `buf` ends at a login that nobody has answered: the session on the console is over."""
    text = _strip_ansi(_KLOG_LINE_RE.sub(b"", buf[-4096:])).decode("utf-8", errors="replace")
    return bool(_LOGIN_TAIL_RE.search(text.replace("\r", "")))


# How the report of a panic or of a fatal fault in the kernel begins (kernel/src/main.rs), on a line of its own. The console log
# that a kernel saved has a time in front of it, so a program that prints one is no panic.
_PANIC_RE = re.compile(rb"(?:^|\n)\r?(--- KERNEL PANIC ---\r?\n)")


def panic_at(buf: bytes) -> int:
    """Where the first panic report in the last 64 KiB of `buf` begins, -1 without one."""
    low = max(0, len(buf) - 65536)
    m = _PANIC_RE.search(buf, low) if buf.find(b"--- KERNEL PANIC ---", low) != -1 else None
    return m.start(1) if m else -1


def panic_lines(text, most=12):
    """The first lines of the panic report in `text`, without the empty ones."""
    raw = text if isinstance(text, bytes) else text.encode(errors="replace")
    at = panic_at(raw)
    return [l.rstrip() for l in raw[at:].decode(errors="replace").splitlines() if l.strip()][:most] if at >= 0 else []


def console_at_login() -> bool:
    """The same for the console as it is now, from QEMU's own log of it (complete without a client, too)."""
    try:
        with open(SERIAL_FULL_LOG, "rb") as f:
            f.seek(max(0, f.seek(0, os.SEEK_END) - 4096))
            return _at_login(f.read())
    except OSError:
        return False


def _at_prompt(buf: bytes) -> bool:
    """True iff `buf` ends at an interactive shell prompt."""
    # Only the tail can match, and this runs per received chunk, so never
    # rescan a megabyte of `mame` output to answer it.
    tail = _KLOG_TAIL_RE.sub(b"", buf[-2048:])
    text = _strip_ansi(tail[-512:]).decode("utf-8", errors="replace")
    # reedline's cursor save/restore (ESC 7 / ESC 8) and keypad-mode toggles
    # sit between the prompt and end-of-buffer; _strip_ansi drops the CSI body
    # but leaves the ESC that introduced it, so clear both before matching.
    text = re.sub(r"\x1b[=>78]", "", text).replace("\x1b", "")
    return bool(_PROMPT_TAIL_RE.search(text))


def _find_fw(paths):
    for p in paths:
        if os.path.exists(p):
            return p
    return None


SOCKET_VMNET_PREFIXES = ["/opt/homebrew", "/usr/local"]


def _socket_vmnet_prefix():
    """Find socket_vmnet_client + its daemon socket, or None (see run-qemu.sh's
    matching comment for why the uefi path's -netdev socket,...,fd=3 needs this
    wrapper: vmnet.framework networking requires root, and socket_vmnet is the
    properly signed/notarized helper that holds that privilege so QEMU doesn't
    have to). Both the client AND a live daemon socket are required — the fd=3
    backend only exists when QEMU is exec'd *through* the client.

    socket_vmnet is macOS-only, so returning None is the normal case on Linux
    (and on a Mac whose daemon isn't running); the caller falls back to
    user-mode SLIRP, exactly as run-qemu.sh does.

    LEANDROS_NET=user forces SLIRP even when the daemon is up (the gateway is
    then 10.0.2.2, as on Linux; under vmnet it is 192.168.105.1 and 10.0.2.2
    does not exist, so `ping 10.0.2.2` gets no reply on such a Mac)."""
    if os.environ.get("LEANDROS_NET", "auto") == "user":
        return None
    for prefix in SOCKET_VMNET_PREFIXES:
        client = os.path.join(prefix, "opt/socket_vmnet/bin/socket_vmnet_client")
        sock = os.path.join(prefix, "var/run/socket_vmnet")
        if os.path.exists(client) and os.path.exists(sock):
            if not _vmnet_flows(sock):
                return None
            return client, sock
    return None


_VMNET_VERDICT = {}


def _vmnet_flows(sock):
    """False when the shared socket_vmnet bridge is wedged (see
    vmnethealth.py: one VM that stops reading its socket stalls the daemon for
    every VM, so a guest booted then never gets a DHCP lease — openbugs L5.13).
    Probed once per process; the run then falls back to SLIRP with a warning
    instead of failing every network suite. LEANDROS_VMNET_PROBE=0 skips it."""
    if os.environ.get("LEANDROS_VMNET_PROBE", "1") == "0":
        return True
    if sock not in _VMNET_VERDICT:
        sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
        import vmnethealth
        ok = vmnethealth.probe(sock) is not False
        if not ok:
            print("WARNING: socket_vmnet bridge is wedged (no frame relayed in 1.5 s); "
                  "using SLIRP for this run. A stalled VM is holding it:", file=sys.stderr)
            for l in vmnethealth.stopped_qemus() or ["(no stopped qemu found; a hung guest "
                                                     "with a full RX ring also does it)"]:
                print("  " + l, file=sys.stderr)
        _VMNET_VERDICT[sock] = ok
    return _VMNET_VERDICT[sock]


def _nic_mac(arch):
    """A MAC address for this instance's NIC, stable per (tree, arch, run id).

    QEMU gives every virtio-net the same default MAC, 52:54:00:12:34:56. On
    SLIRP that is harmless, but socket_vmnet puts every VM on one shared
    bridge: concurrent LeandrOS guests (other worktrees, other run ids) then
    all DHCP the same 192.168.105.2, each receives the others' TCP segments,
    and the guests with no matching socket answer them with RSTs. A remote
    that honors the RST tears our connection down right after the handshake
    (seen 2026-10-01: connect, then EOF with 0 bytes, to every LAN host).
    LEANDROS_MAC overrides it."""
    mac = os.environ.get("LEANDROS_MAC")
    if mac:
        return mac
    h = hashlib.sha256(f"{os.path.realpath(REPO_ROOT)}|{arch}|{RUN_ID}".encode()).digest()
    return "52:54:00:%02x:%02x:%02x" % (h[0], h[1], h[2])


def _root_image(arch):
    """The root filesystem image (vdb). LEANDROS_ROOT_IMAGE boots another
    copy of it, e.g. an APFS clone a test may dirty (saved Wi-Fi profiles,
    /etc/group edits) without touching the build's f2fs-data0-<arch>.img.
    LEANDROS_DISK_IMAGE only replaces the boot (ESP) image."""
    return os.environ.get("LEANDROS_ROOT_IMAGE") or os.path.join(REPO_ROOT, f"f2fs-data0-{arch}.img")


def _nic_device(arch, virtio_extra=""):
    """The -device for eth0 (and eth1 with LEANDROS_NIC2=1). LEANDROS_NIC picks the model: unset or
    "virtio-net-pci" = the default; "e1000e" = QEMU's 82574L, which the
    kernel's e1000e driver binds when no virtio-net exists (lane e1000e: the
    I219 driver's data path, proven in QEMU); any other QEMU NIC model name is
    passed through as is."""
    model = os.environ.get("LEANDROS_NIC", "virtio-net-pci")
    if model == "none":
        return []   # LEANDROS_NIC=none: no NIC at all (netwatch test)
    extra = virtio_extra if model == "virtio-net-pci" else ""
    mac = _nic_mac(arch)
    args = ["-device", f"{model},netdev=net0{extra},mac={mac}"]
    # LEANDROS_NIC2=1: a second virtio-net (the guest's eth1) on its own
    # user-mode subnet 10.0.3.0/24 (gateway 10.0.3.2 = the host, DNS
    # 10.0.3.3), as run-qemu.sh does. Monitor: `set_link net1 off|on`.
    # LEANDROS_NIC2_SSH_PORT=<p> also forwards host 127.0.0.1:<p> to the
    # guest's port 22 through eth1.
    if os.environ.get("LEANDROS_NIC2", "0") not in ("", "0"):
        mac2 = mac[:-2] + "%02x" % ((int(mac[-2:], 16) + 1) & 0xff)
        # LEANDROS_NIC2=wifisim: the simulated Wi-Fi's data path (wifi0).
        if os.environ.get("LEANDROS_NIC2") == "wifisim":
            mac2 = "02:57:53:00:00:01"
        fwd = os.environ.get("LEANDROS_NIC2_SSH_PORT")
        fwd = f",hostfwd=tcp:127.0.0.1:{int(fwd)}-:22" if fwd else ""
        # LEANDROS_NIC2_HOSTFWD: more hostfwd rules (comma separated), e.g.
        # "udp:127.0.0.1:5001-:7777".
        fwd += "".join(f",hostfwd={r}" for r in os.environ.get("LEANDROS_NIC2_HOSTFWD", "").split(",") if r)
        args += ["-netdev", f"user,id=net1,net=10.0.3.0/24{fwd}",
                 "-device", f"virtio-net-pci,netdev=net1{virtio_extra},mac={mac2}"]
    # LEANDROS_NIC3=wifisim: a second data path of the simulated Wi-Fi
    # (MAC 02:57:53:00:00:02, path 2) on its own subnet 10.0.4.0/24: APs with
    # flag `2` in wifisim.aps are on that network, so roaming between them
    # changes the station's lease. LEANDROS_NIC3_SSH_PORT=<p> forwards host
    # 127.0.0.1:<p> to the guest's port 22 through it. Monitor: net2.
    if os.environ.get("LEANDROS_NIC3", "0") == "wifisim":
        fwd3 = os.environ.get("LEANDROS_NIC3_SSH_PORT")
        fwd3 = f",hostfwd=tcp:127.0.0.1:{int(fwd3)}-:22" if fwd3 else ""
        fwd3 += "".join(f",hostfwd={r}" for r in os.environ.get("LEANDROS_NIC3_HOSTFWD", "").split(",") if r)
        args += ["-netdev", f"user,id=net2,net=10.0.4.0/24{fwd3}",
                 "-device", f"virtio-net-pci,netdev=net2{virtio_extra},mac=02:57:53:00:00:02"]
    # LEANDROS_NIC_DUMP=<dir>: the frames of the second and third card go to <dir>/net1.pcap, net2.pcap.
    dump = os.environ.get("LEANDROS_NIC_DUMP")
    if dump:
        for a in [a for a in args if ",id=net" in a]:
            nd = a.split(",id=", 1)[1].split(",", 1)[0]
            args += ["-object", f"filter-dump,id=dump-{nd},netdev={nd},file={os.path.join(dump, nd)}.pcap"]
    return args


# Where the guest's sshd (port 22) is reachable from the host for this run:
# "127.0.0.1 <port>" on SLIRP (a hostfwd), "vmnet" under socket_vmnet (the
# guest's own DHCP address, see `driver.py ssh-target`). Written at `start`.
SSH_STATE_FILE = f"/tmp/leandros{_TAG}-ssh"


def _port_free(port):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.bind(("127.0.0.1", port))
        return True
    except OSError:
        return False
    finally:
        s.close()


_taken_ports = set()   # ports that _ssh_host_port chose and QEMU could not have: somebody took them in between


def _ssh_port_was_taken(proc):
    """Did QEMU end because the port chosen for the guest's sshd was no longer free? Not for a port that LEANDROS_SSH_PORT
    pins, and not for the other forwards: whoever set those goes by their number."""
    if os.environ.get("LEANDROS_SSH_PORT") or len(_taken_ports) >= 5:
        return False
    try:
        with open(SSH_STATE_FILE) as f:
            host, port = f.read().split()[:2]
        with open(QEMU_STDERR_LOG, encoding="utf-8", errors="replace") as f:
            if f"Could not set up host forwarding rule 'tcp:{host}:{port}-:22'" not in f.read():
                return False
        proc.wait(timeout=10)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return False
    _taken_ports.add(int(port))
    print(f"Port {port} was taken before QEMU had it: starting again with another one.", flush=True)
    return True


def _ssh_host_port(arch):
    """Host port forwarded to the guest's port 22 on SLIRP.

    LEANDROS_SSH_PORT pins it. Otherwise 2222 for a run without a run id, and
    for one with a run id a port in 2223..2999 derived from (tree, arch, run
    id), so concurrent lanes do not collide; the first free port from there
    on is used (QEMU refuses to start when a hostfwd cannot bind). run-qemu.sh
    uses the same rule."""
    pinned = os.environ.get("LEANDROS_SSH_PORT")
    if pinned:
        return int(pinned)
    if not RUN_ID:
        base = 2222
    else:
        h = hashlib.sha256(f"{os.path.realpath(REPO_ROOT)}|{arch}|{RUN_ID}".encode()).digest()
        base = 2223 + int.from_bytes(h[:2], "big") % 777
    for port in list(range(base, 3000)) + list(range(2222, base)):
        if port not in _taken_ports and _port_free(port):
            return port
    return base


def _netdev_args(arch="aarch64"):
    """The -netdev backend matching whatever _socket_vmnet_prefix() found.
    vmnet is reachable from the host; SLIRP needs -netdev user hostfwd for
    inbound connections (guest sshd: 127.0.0.1:<_ssh_host_port> -> :22), but
    outbound guest traffic works either way."""
    if os.environ.get("LEANDROS_NIC") == "none":
        return ["-nic", "none"]   # else QEMU adds a default NIC
    if _socket_vmnet_prefix():
        with open(SSH_STATE_FILE, "w") as f:
            f.write("vmnet\n")
        return ["-netdev", "socket,id=net0,fd=3"]
    port = _ssh_host_port(arch)
    with open(SSH_STATE_FILE, "w") as f:
        f.write(f"127.0.0.1 {port}\n")
    # LEANDROS_HOSTFWD: more net0 hostfwd rules (comma separated), e.g.
    # "tcp:127.0.0.1:18581-:18081" (podbridgetest: published port reached from the host).
    extra = "".join(f",hostfwd={r}" for r in os.environ.get("LEANDROS_HOSTFWD", "").split(",") if r)
    # LEANDROS_GUESTFWD: guestfwd rules separated by ';' (their commands may hold
    # spaces), e.g. "tcp:10.0.2.100:80-cmd:python3 -I scripts/fake-imds.py /tmp/imds"
    # (ec2inittest: a fake EC2 metadata service behind a slirp address).
    extra += "".join(f",guestfwd={r}" for r in os.environ.get("LEANDROS_GUESTFWD", "").split(";") if r)
    return ["-netdev", f"user,id=net0,hostfwd=tcp:127.0.0.1:{port}-:22{extra}"]


def eth0_lease(log_bytes):
    """The guest's eth0 address from its serial log: the last
    `[NET] DHCP configured, address: X (eth0)` line. Every interface prints
    one (wifi0, eth1 ...), and the vmnet NIC is eth0, so the last line of any
    interface is the wrong pick. Kernels before per-interface netifs print no
    `(ifname)`; such a line counts as eth0."""
    addr = None
    for m in re.finditer(rb"DHCP configured, address: ([0-9.]+)(?: \(([A-Za-z0-9_.-]+)\))?", log_bytes):
        if m.group(2) in (None, b"eth0"):
            addr = m.group(1).decode()
    return addr


def cmd_ssh_target():
    """Print `<host> <port>` where this run's guest sshd is reachable."""
    try:
        with open(SSH_STATE_FILE) as f:
            state = f.read().strip()
    except FileNotFoundError:
        sys.exit("no ssh state: start the VM first")
    if state != "vmnet":
        print(state)
        return
    # vmnet: the guest's own address from its DHCP lease line.
    addr = None
    try:
        with open(SERIAL_FULL_LOG, "rb") as f:
            addr = eth0_lease(f.read())
    except FileNotFoundError:
        pass
    if not addr:
        sys.exit("vmnet: no DHCP lease seen in the serial log yet")
    print(f"{addr} 22")


def _cleanup_socks():
    for p in [SERIAL_SOCK, MONITOR_SOCK]:
        try:
            os.unlink(p)
        except OSError:
            pass
    qmp_sock = _qmp_sock_path()
    if qmp_sock:
        try:
            os.unlink(qmp_sock)
        except OSError:
            pass
    try:
        os.unlink(QMP_SOCK_FILE)
    except OSError:
        pass


def _is_apple_silicon():
    return sys.platform == "darwin" and platform.machine() == "arm64"


def _prepare_qmp(arch, extra_tokens):
    """Return the extra QEMU args (a list, possibly empty) needed to give
    this run a QMP socket, and record its path in QMP_SOCK_FILE for later
    `driver.py` invocations (cmd/screenshot/chord/qmp) to find.

    Unique per run: derived from `arch` + this process's pid, so two QEMUs
    (e.g. aarch64 and x86_64 launched back to back) never collide on one
    socket file.

    If `extra_tokens` (from LEANDROS_QEMU_EXTRA) already sets -qmp — the ad
    hoc way this was obtained before this fix — don't add a second one;
    instead point QMP_SOCK_FILE at THAT socket (parsed out of its unix:...
    value) so the helpers below still work against whatever the caller set
    up. A non-unix backend (tcp:, etc.) is left unresolved: this driver's QMP
    helpers only speak unix sockets, so leave QMP_SOCK_FILE absent rather
    than pointing at something they can't connect to.
    """
    if "-qmp" in extra_tokens:
        idx = extra_tokens.index("-qmp")
        value = extra_tokens[idx + 1] if idx + 1 < len(extra_tokens) else ""
        m = re.match(r"unix:([^,]+)", value)
        try:
            if m:
                with open(QMP_SOCK_FILE, "w") as f:
                    f.write(m.group(1))
            else:
                os.unlink(QMP_SOCK_FILE)
        except OSError:
            pass
        return []
    qmp_sock = f"/tmp/leandros-qmp-{arch}-{os.getpid()}.sock"
    try:
        os.unlink(qmp_sock)
    except OSError:
        pass
    with open(QMP_SOCK_FILE, "w") as f:
        f.write(qmp_sock)
    return ["-qmp", f"unix:{qmp_sock},server=on,wait=off"]


def _audiodev_args():
    """Guest audio backend. Default discards audio (headless). Set
    LEANDROS_AUDIO_WAV=/path/out.wav to capture everything the guest plays
    through virtio-sound into a wav file — the only way to verify audio
    output headlessly."""
    wav = os.environ.get("LEANDROS_AUDIO_WAV")
    if wav:
        return ["-audiodev", f"wav,id=snd0,path={wav}"]
    return ["-audiodev", "none,id=snd0"]


def _sound_device_args():
    """Guest sound device. virtio-sound by default; LEANDROS_SND=hda attaches
    an Intel HD Audio controller (ich9-intel-hda + QEMU's hda-output codec)
    instead, LEANDROS_SND=hda-duplex / hda-micro another codec model — the
    real-PC driver path (drivers/src/hda.rs, lane hda)."""
    snd = os.environ.get("LEANDROS_SND", "")
    if snd.startswith("hda"):
        model = "hda-output" if snd == "hda" else snd
        return ["-device", "ich9-intel-hda,id=hda0",
                "-device", f"{model},audiodev=snd0,bus=hda0.0"]
    return ["-device", "virtio-sound-pci,audiodev=snd0,streams=1,disable-legacy=on"]


def _guest_mem():
    """Guest RAM, overridable with LEANDROS_QEMU_MEM (the name run-qemu.sh uses too).

    4G by default (2G ran out with Firefox on real websites: init's
    memory-pressure guard killed it). The size is not a neutral choice. A COSMIC session runs a softpipe compositor and
    five iced applications inside it, and an allocation failure there does not
    surface as an allocation failure: libxkbcommon's xkb_context_new returns
    NULL on a failed calloc, the xkbcommon crate wraps the pointer without
    checking it, and the process dies on a null dereference at the next
    wl_keyboard bind. Being able to raise this from outside the guest is what
    makes that attributable rather than merely plausible.
    """
    return os.environ.get("LEANDROS_QEMU_MEM", "4G")


def _host_has_amdgpu():
    """True when a host render node is driven by amdgpu (Linux only)."""
    import glob
    for d in glob.glob("/sys/class/drm/renderD*/device/driver"):
        if os.path.basename(os.path.realpath(d)) == "amdgpu":
            return True
    return False


def _qemu_env(qemu_cmd):
    """QEMU's environment. On an amdgpu host with a GL display (virgl or Venus),
    GALLIUM_THREAD=0 unless the caller set it: radeonsi's threaded context made
    virgl COSMIC sessions fault the HOST GPU (SQC (data) page faults at garbage
    addresses, ring reset, QEMU exits "context is lost"). Same workaround and
    evidence as scripts/run-qemu.sh (lane hostgpufault, 2026-09-27)."""
    env = os.environ.copy()
    if MOLTENVK_ICD and not env.get("VK_DRIVER_FILES") and not env.get("VK_ICD_FILENAMES"):
        env["VK_DRIVER_FILES"] = MOLTENVK_ICD
    if MOLTENVK_ICD and "ANGLE_FEATURE_OVERRIDES_DISABLED" not in env:
        # No VkEvent barriers in ANGLE: through MoltenVK each is a GPU-side
        # MTLSharedEvent wait, and an unsatisfied one trips the Metal watchdog;
        # two trips and IOGPU refuses QEMU's GPU work for good (EGL_CONTEXT_LOST).
        # Same as run-qemu.sh's setup_moltenvk_env (lane ytfreeze).
        env["ANGLE_FEATURE_OVERRIDES_DISABLED"] = "useVkEventForImageBarrier:useVkEventForBufferBarrier"
    if (sys.platform.startswith("linux") and "egl-headless" in qemu_cmd
            and "GALLIUM_THREAD" not in env and _host_has_amdgpu()):
        env["GALLIUM_THREAD"] = "0"
    return env


def _build_cmd(arch, mode="uefi", venus=False, virgl=False):
    if virgl:
        if mode not in ("uefi", "uefi-hvf", "uefi-tcg"):
            sys.exit(f"ERROR: --virgl only supports UEFI boot modes (got mode={mode!r})")
        if not _gl_capable_qemu(f"qemu-system-{arch}"):
            sys.exit(f"ERROR: --virgl: {_qemu_bin('qemu-system-' + arch)} has no virgl device "
                     "or no egl-headless display. On macOS build it with "
                     "scripts/mac-qemu-gpu/build.sh.")
    if venus:
        # Mirrors run-qemu.sh's --venus guards: it never autodetects and never
        # degrades, because every way of getting this wrong (wrong boot mode,
        # wrong host) fails silently rather than loudly downstream (a guest
        # that merely reports "no Venus capset", or a screendump that comes
        # back blank).
        if mode not in ("uefi", "uefi-hvf", "uefi-tcg"):
            sys.exit(f"ERROR: --venus only supports UEFI boot modes (got mode={mode!r})")
        if sys.platform == "darwin" and not _venus_capable_qemu(f"qemu-system-{arch}"):
            sys.exit("ERROR: --venus: this macOS QEMU has no venus= property (stock "
                      "virglrenderer has no macOS Venus); use --virgl, or the Linux box.")
    if mode == "direct":
        return _build_direct_cmd(arch)
    if mode == "raspi4b":
        return _build_raspi4b_cmd()
    if arch == "aarch64":
        fw = _find_fw(AARCH64_FW_PATHS)
        if not fw:
            sys.exit("ERROR: AArch64 UEFI firmware not found")
        # HVF passthrough requires `-cpu host` (real Apple Silicon ID registers) and
        # `-accel hvf`; this is now the default for the UEFI/Limine boot path on an
        # Apple Silicon host (fixed 2026-07-15, see drivers/src/virtio_gpu.rs's
        # volatile-MMIO fix) since it's a large (order-of-magnitude class) speedup
        # over TCG for CPU-bound guest workloads. "uefi-tcg" forces software
        # emulation back on (for comparison/debugging); "uefi-hvf" forces HVF on
        # even on a non-Apple-Silicon host, where it will simply fail to launch.
        # The direct-kernel-boot path stays TCG-only regardless — it hits a
        # separate, still-unfixed QEMU PL011-timer hang under HVF.
        cpu_flags = _accel_flags("aarch64", mode)
        # Auto-create the writable VARS pflash the same way the x86_64 branch
        # below does. Without this file QEMU fails to open the pflash drive
        # and exits within the first second, before the serial chardev socket
        # ever binds — which used to make `start` report a launched guest
        # against a 0-byte serial log instead of failing (see cmd_start's
        # poll() check).
        # LEANDROS_VARS_FD: a private NVRAM copy (runtests' host: suites; QEMU write-locks
        # the file, so two VMs of one tree cannot share aarch64_vars.fd).
        vars_fd = os.environ.get("LEANDROS_VARS_FD") or os.path.join(REPO_ROOT, "aarch64_vars.fd")
        if not os.path.exists(vars_fd):
            vars_tpl = _find_fw(AARCH64_VARS_PATHS)
            if not vars_tpl:
                sys.exit("ERROR: AArch64 UEFI vars template not found "
                          "(and aarch64_vars.fd missing)")
            shutil.copyfile(vars_tpl, vars_fd)
        # LEANDROS_DISK_IMAGE boots another copy of the boot image (e.g. one
        # with a test kernel command line, scripts/set-image-cmdline.sh).
        disk    = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO_ROOT, "leandros-limine-aarch64.img")
        data0   = _root_image("aarch64")
        data1   = _home_image("aarch64")
        # venus=False (the default) is byte-identical to the pre-venus command:
        # virtio-gpu-pci under -display none.
        gpu_dev = VENUS_GPU_DEV if venus else (VIRGL_GPU_DEV_AARCH64 if virgl else "virtio-gpu-pci")
        display_arg = "egl-headless" if (venus or virgl) else "none"
        return [
            _qemu_bin("qemu-system-aarch64"),
            # gic-version=3: QEMU >= 11.1 HVF refuses a GICv2 machine outright;
            # the kernel detects v2/v3 at boot, so TCG uses the same line.
            # KVM on an aarch64 Linux host (Pi 5 = GICv2) needs gic-version=host.
            "-machine", "virt,gic-version=" + _gic_version(cpu_flags) + (_virt_machine() if _virt_on(cpu_flags) else ""), "-smp", os.environ.get("LEANDROS_SMP", "4"), *cpu_flags, "-m", _guest_mem(),
            "-boot", "menu=on,splash-time=0",
            "-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={fw}",
            "-drive", f"if=pflash,unit=1,format=raw,file={vars_fd}",
            *_disk_args([
                "-drive", f"if=none,id=drive0,format=raw,file={disk}",
                "-device", "virtio-blk-pci,drive=drive0,bootindex=0,disable-legacy=on",
                "-drive", f"if=none,id=data0,format=raw,file={data0}",
                "-device", "virtio-blk-pci,drive=data0,disable-legacy=on",
                "-drive", f"if=none,id=data1,format=raw,file={data1}",
                "-device", "virtio-blk-pci,drive=data1,disable-legacy=on",
            ]),
            "-device", gpu_dev,
            *_input_args(),
            *_audiodev_args(),
            *_sound_device_args(),
            *_nic_device(arch, ",disable-legacy=on"),
            # Paravirtual entropy for the kernel CSPRNG (no RNDR under HVF).
            "-device", "virtio-rng-pci,disable-legacy=on",
            *_netdev_args(arch),
            *_no_reboot_args(), "-parallel", "none",
            "-display", display_arg,
            *_venus_vnc_args(venus),
            *(["-vnc", f"{VENUS_VNC_ADDR},display=virglgpu"] if virgl else []),
            "-chardev", f"socket,id=serial0,path={SERIAL_SOCK},server=on,wait=off,logfile={SERIAL_FULL_LOG}",
            "-serial", "chardev:serial0",
            "-monitor", f"unix:{MONITOR_SOCK},server,nowait",
        ]
    elif arch == "x86_64":
        if mode == "uefi-hvf":
            sys.exit("ERROR: uefi-hvf is aarch64-only (Hypervisor.framework can't "
                      "virtualize an x86_64 guest on Apple Silicon)")
        fw = _find_fw(X86_64_FW_PATHS)
        if not fw:
            sys.exit("ERROR: x86_64 UEFI firmware not found")
        disk  = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO_ROOT, "leandros-limine-x86_64.img")
        data0 = _root_image("x86_64")
        data1 = _home_image("x86_64")
        cpu_flags = _accel_flags("x86_64", mode)
        # A split firmware (OVMF_CODE*) is read-only and needs its writable VARS
        # half as a second pflash unit; a combined OVMF.fd carries its own.
        vars_args = []
        if "CODE" in os.path.basename(fw):
            vars_tpl = _find_fw(X86_64_VARS_PATHS)
            if vars_tpl:
                vars_fd = os.environ.get("LEANDROS_VARS_FD") or os.path.join(REPO_ROOT, "x86_64_vars.fd")
                if not os.path.exists(vars_fd):
                    shutil.copyfile(vars_tpl, vars_fd)
                vars_args = ["-drive", f"if=pflash,unit=1,format=raw,file={vars_fd}"]
        # venus=False (the default) is byte-identical to the pre-venus command:
        # -vga none + virtio-vga under -display none. In venus mode, drop -vga
        # none and let q35's implicit std-VGA back in — screendump's bare form
        # (no device=) captures THAT surface, since the GL device has none of
        # its own to dump (see VENUS_GPU_DEV above, and the module docstring's
        # `--venus` section for why `device=` isn't used instead). Matches
        # run-qemu.sh's --venus resetting X86_UEFI_VGA_ARGS to empty.
        vga_args = [] if venus else ["-vga", "none"]
        use_virgl = False
        if venus:
            gpu_args = ["-device", VENUS_GPU_DEV]
            display_arg = "egl-headless"
        elif virgl or _virgl_usable():
            use_virgl = True
            # virtio-vga-gl = virtio-vga + virglrenderer: it keeps the VGA
            # registers OVMF needs for a GOP, so unlike virtio-gpu-gl-pci it is
            # a legal x86_64 primary display. egl-headless rather than none —
            # `none` would drop the host GL context the device needs, silently
            # degrading it back to a plain virtio-vga.
            #
            # It needs the same `-vnc` 2D consumer the venus path uses. Once the
            # guest scans out through GL, QEMU keeps the framebuffer as a host
            # texture and the console has no DisplaySurface, so a bare
            # `screendump` fails outright with "no surface" — the device having
            # VGA registers does NOT mean it keeps a dumpable 2D surface. An
            # attached VNC client forces QEMU to maintain one.
            gpu_args = ["-device", "virtio-vga-gl,id=virglgpu"]
            display_arg = "egl-headless"
        else:
            gpu_args = ["-device", "virtio-vga"]
            display_arg = "none"
        return [
            _qemu_bin("qemu-system-x86_64"),
            # LEANDROS_SMP overrides the topology (e.g. 1 to rule out SMP races).
            "-machine", ("q35,i8042=off,pit=off,hpet=off" if os.environ.get("LEANDROS_NITRO") == "1"
                         else "q35,i8042=off" if os.environ.get("LEANDROS_NO_I8042") == "1" else "q35"),
            "-smp", os.environ.get("LEANDROS_SMP", "4,sockets=1,cores=2,threads=2"), *cpu_flags, "-m", _guest_mem(),
            "-boot", "menu=on,splash-time=0",
            "-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={fw}",
            *vars_args,
            *_disk_args([
                "-drive", f"if=none,id=drive0,format=raw,file={disk}",
                "-device", "virtio-blk-pci,drive=drive0,bootindex=0",
                "-drive", f"if=none,id=data0,format=raw,file={data0}",
                "-device", "virtio-blk-pci,drive=data0",
                "-drive", f"if=none,id=data1,format=raw,file={data1}",
                "-device", "virtio-blk-pci,drive=data1",
            ]),
            *([] if os.environ.get("LEANDROS_NITRO") == "1" else [*vga_args, *gpu_args]),
            *_input_args(),
            *_audiodev_args(),
            *_sound_device_args(),
            *_nic_device(arch),
            "-device", "virtio-rng-pci,disable-legacy=on",
            *_netdev_args(arch),
            *_no_reboot_args(), "-parallel", "none",
            "-display", display_arg,
            *_venus_vnc_args(venus),
            *(["-vnc", VENUS_VNC_ADDR] if use_virgl else []),
            "-chardev", f"socket,id=serial0,path={SERIAL_SOCK},server=on,wait=off,logfile={SERIAL_FULL_LOG}",
            "-serial", "chardev:serial0",
            "-monitor", f"unix:{MONITOR_SOCK},server,nowait",
        ]
    else:
        sys.exit(f"ERROR: unknown arch '{arch}'")


def _root_bus_args(virtio_args):
    """LEANDROS_ROOT_BUS=virtio|nvme|usb|ahci (default virtio): attach the ROOT disk (drive0) as an
    NVMe namespace, a usb-storage device on qemu-xhci or a SATA disk on an ich9-ahci of its own
    (id ahciroot) instead of virtio-blk; the data disks stay virtio. Exercises the boot-path
    drivers (NVME, USB_STORAGE, AHCI) in QEMU."""
    # LEANDROS_ROOTFS_BPS_WRITE=<bytes/s>: throttle the root FILESYSTEM disk's writes
    # (QEMU throttling.bps-write on data0), a slow-flash stand-in (lane f2fsatomic).
    bps = os.environ.get("LEANDROS_ROOTFS_BPS_WRITE", "")
    if bps:
        virtio_args = [a + f",throttling.bps-write={bps}" if a.startswith("if=none,id=data0,") else a
                       for a in virtio_args]
    bus = os.environ.get("LEANDROS_ROOT_BUS", "virtio") or "virtio"
    # LEANDROS_ROOTFS_BUS=nvme|usb|ahci moves the root FILESYSTEM disk (data0, LABEL=leandros-root) instead
    # of the boot disk: the kernel must then mount root through the nvme / usb_storage driver
    # (the root-on-module gate, scripts/kmod/rootmodtest.sh).
    fsbus = os.environ.get("LEANDROS_ROOTFS_BUS", "virtio") or "virtio"
    if bus == "virtio" and fsbus == "virtio":
        return virtio_args
    if bus not in ("virtio", "nvme", "usb", "ahci") or fsbus not in ("virtio", "nvme", "usb", "ahci"):
        sys.exit(f"ERROR: LEANDROS_ROOT_BUS / LEANDROS_ROOTFS_BUS must be virtio, nvme, usb or ahci (got {bus}/{fsbus})")
    out, hit = [], False
    for i, a in enumerate(virtio_args):
        if bus != "virtio" and a.startswith("virtio-blk-pci,drive=drive0"):
            hit = True
            if bus == "nvme":
                out.append("nvme,drive=drive0,serial=leandros-root,bootindex=0")
            elif bus == "ahci":
                out.append("ide-hd,drive=drive0,bus=ahciroot.0,serial=leandros-root,bootindex=0")
            else:
                out.append("usb-storage,bus=xhci.0,drive=drive0,id=usbroot,bootindex=0")
        elif fsbus != "virtio" and a.startswith("virtio-blk-pci,drive=data0"):
            hit = True
            if fsbus == "nvme":
                out.append("nvme,drive=data0,serial=leandros-rootfs")
            elif fsbus == "ahci":
                out.append("ide-hd,drive=data0,bus=ahciroot.1,serial=leandros-rootfs")
            else:
                out.append("usb-storage,bus=xhci.0,drive=data0,id=usbrootfs")
        else:
            out.append(a)
    if not hit:
        return virtio_args
    if "ahci" in (bus, fsbus):
        # the controller must exist before its disks
        j = min(k for k, a in enumerate(out) if a.startswith("ide-hd,drive=")) - 1
        out[j:j] = ["-device", "ich9-ahci,id=ahciroot"]
    if "usb" in (bus, fsbus):
        # the controller must exist before the usb-storage device
        j = min(k for k, a in enumerate(out) if a.startswith("usb-storage,bus=xhci.0")) - 1
        out[j:j] = ["-device", "qemu-xhci,id=xhci"]
    return out


def _disk_args(virtio_args):
    """The virtio-blk boot + data disks, or — with
    LEANDROS_USB_STICK=<img>[,<img2>...] — USB mass-storage sticks on one
    qemu-xhci controller INSTEAD of every virtio disk, the first one the boot
    device (run-qemu.sh --usb-stick's layout; build an image with
    `scripts/write-usb.sh <arch> --image <img> [--gpt] [--no-cmdline]`).
    Guest writes go straight into the image files. The sticks' device ids
    are usbstick0, usbstick1... (surprise removal:
    `driver.py qmp device_del '{"id": "usbstick1"}'`).

    LEANDROS_DISK_CACHE=<mode> sets QEMU's cache mode of the virtio disks. runtests.py sets `unsafe`: a flush of the
    guest then does not wait for the host's disk. The data still survives a killed QEMU, only not a crash of the host."""
    cache = os.environ.get("LEANDROS_DISK_CACHE", "")
    if cache:
        virtio_args = [a + f",cache={cache}" if a.startswith("if=none,") and "cache=" not in a else a for a in virtio_args]
    sticks = [x for x in os.environ.get("LEANDROS_USB_STICK", "").split(",") if x]
    if not sticks:
        return _root_bus_args(virtio_args)
    args = ["-device", "qemu-xhci,id=xhci"]
    for i, img in enumerate(sticks):
        img = os.path.abspath(img)
        if not os.path.exists(img):
            sys.exit(f"ERROR: LEANDROS_USB_STICK: no such image: {img}")
        boot = ",bootindex=0" if i == 0 else ""
        args += ["-drive", f"if=none,id=stick{i},format=raw,file={img}",
                 "-device", f"usb-storage,bus=xhci.0,drive=stick{i},id=usbstick{i}{boot}"]
    return args


def _input_args():
    """virtio-keyboard + virtio-tablet, or - with LEANDROS_USB_INPUT=1 (=
    kbd,mouse) or a comma list of kbd/mouse/tablet - USB HID devices on the
    xHCI controller instead (the sticks' controller when LEANDROS_USB_STICK
    is set, else a new one). Device ids usbkbd/usbmouse/usbtablet.
    LEANDROS_USB_INPUT=ps2 (x86_64): no keyboard but the PS/2 one, which then
    gets the keys sent through the monitor.
    LEANDROS_NO_I8042=1 (x86_64) also removes q35's PS/2 controller.
    LEANDROS_NITRO=1 (x86_64) = EC2 Nitro-like platform: no PIT, HPET, i8042
    and no display device at all (serial console only)."""
    spec = os.environ.get("LEANDROS_USB_INPUT", "")
    if not spec:
        return ["-device", "virtio-keyboard-pci", "-device", "virtio-tablet-pci"]
    if spec == "ps2":
        return ["-device", "virtio-tablet-pci"]
    if spec == "1":
        spec = "kbd,mouse"
    args = [] if os.environ.get("LEANDROS_USB_STICK") else ["-device", "qemu-xhci,id=xhci"]
    names = {"kbd": "usb-kbd", "keyboard": "usb-kbd", "mouse": "usb-mouse", "tablet": "usb-tablet"}
    for d in [x for x in spec.split(",") if x]:
        if d not in names:
            sys.exit(f"ERROR: LEANDROS_USB_INPUT: unknown device '{d}' (kbd, mouse, tablet)")
        args += ["-device", f"{names[d]},bus=xhci.0,id=usb{names[d][4:]}"]
    return args


def _no_reboot_args():
    """UEFI boots: a guest reboot (reboot(2) -> ACPI RESET_REG / PSCI
    SYSTEM_RESET) restarts the VM through the firmware, as on real hardware,
    and the serial/monitor sockets stay up across it; a guest power-off ends
    QEMU. LEANDROS_NO_REBOOT=1 brings back -no-reboot (QEMU exits on any guest
    reset, a triple fault included)."""
    return ["-no-reboot"] if os.environ.get("LEANDROS_NO_REBOOT") == "1" else []


def _build_direct_cmd(arch):
    """Direct-boot (bare ELF, no Limine/UEFI) headless variant of run-qemu.sh's
    --direct path: same -kernel/-device loader placement, but with the
    chardev-socket serial/monitor/display setup used everywhere else in this
    driver instead of run-qemu.sh's `-serial mon:stdio` + graphical window.
    virtio-keyboard-pci is dropped (documented QEMU 10.x hang on this host)."""
    data0 = _root_image(arch)
    data1 = _home_image(arch)
    if arch == "aarch64":
        kernel = os.path.join(REPO_ROOT, "target/final-aarch64/kernel-direct")
        initrd = os.path.join(REPO_ROOT, "initrd-aarch64.cpio")
        if not os.path.exists(kernel):
            sys.exit(f"ERROR: direct-boot kernel not found: {kernel}")
        return [
            _qemu_bin("qemu-system-aarch64"),
            "-machine", "virt,gic-version=" + _gic_version(["-accel", "tcg"]) + _virt_machine(), "-smp", "4", "-cpu", _virt_cpu("max"), "-m", _guest_mem(), "-accel", "tcg",
            "-kernel", kernel,
            "-device", f"loader,file={initrd},addr=0x48000000,force-raw=on",
            # Stand-in for the Limine disk (vda in the UEFI layout): a bare
            # ELF gets no command line on aarch64, so root=/dev/vda is not an
            # option and the root image must stay vdb.
            "-drive", "if=none,id=boot0,driver=null-co,size=1048576",
            "-device", "virtio-blk-pci,drive=boot0,disable-legacy=on",
            "-drive", f"if=none,id=data0,format=raw,file={data0}",
            "-device", "virtio-blk-pci,drive=data0,disable-legacy=on",
            "-drive", f"if=none,id=data1,format=raw,file={data1}",
            "-device", "virtio-blk-pci,drive=data1,disable-legacy=on",
            "-device", "virtio-gpu-pci",
            *_audiodev_args(),
            *_sound_device_args(),
            "-device", "virtio-rng-pci,disable-legacy=on",
            "-net", "none", "-parallel", "none", "-no-reboot",
            "-display", "none",
            "-chardev", f"socket,id=serial0,path={SERIAL_SOCK},server=on,wait=off,logfile={SERIAL_FULL_LOG}",
            "-serial", "chardev:serial0",
            "-monitor", f"unix:{MONITOR_SOCK},server,nowait",
        ]
    elif arch == "x86_64":
        kernel = os.path.join(REPO_ROOT, "target/final-x86_64/kernel-direct-32.elf")
        if not os.path.exists(kernel):
            kernel = os.path.join(REPO_ROOT, "target/final-x86_64/kernel-direct")
        initrd = os.path.join(REPO_ROOT, "initrd-x86_64.cpio")
        if not os.path.exists(kernel):
            sys.exit(f"ERROR: direct-boot kernel not found: {kernel}")
        return [
            "qemu-system-x86_64",
            "-machine", "q35", "-smp", "4,sockets=1,cores=2,threads=2", "-cpu", "max", "-m", _guest_mem(), "-accel", "tcg",
            "-kernel", kernel,
            "-append", "root=/dev/vda leandros.vmimage=1",
            "-device", f"loader,file={initrd},addr=0x10000000,force-raw=on",
            "-drive", f"if=none,id=data0,format=raw,file={data0}",
            "-device", "virtio-blk-pci,drive=data0",
            "-drive", f"if=none,id=data1,format=raw,file={data1}",
            "-device", "virtio-blk-pci,drive=data1",
            "-vga", "none", "-device", "virtio-vga",
            *_audiodev_args(),
            *_sound_device_args(),
            "-device", "virtio-rng-pci,disable-legacy=on",
            # Default: no NIC. LEANDROS_NIC=<model> (e.g. e1000e, the kmod autoload test) adds one.
            *(["-net", "none"] if "LEANDROS_NIC" not in os.environ else
              ["-netdev", "user,id=net0", *_nic_device("x86_64")]),
            "-no-reboot",
            "-display", "none",
            "-chardev", f"socket,id=serial0,path={SERIAL_SOCK},server=on,wait=off,logfile={SERIAL_FULL_LOG}",
            "-serial", "chardev:serial0",
            "-monitor", f"unix:{MONITOR_SOCK},server,nowait",
        ]
    else:
        sys.exit(f"ERROR: unknown arch '{arch}'")


def _build_raspi4b_cmd():
    """QEMU -M raspi4b headless variant of run-qemu.sh's --raspi4b path —
    testable stepping stone for the sdhci driver (drivers/src/sdhci.rs), not
    a hardware target. aarch64-only. No PCI bus exists on this board
    (confirmed via QMP `info mtree`), so the F2FS test image attaches
    through the SD card slot (`-drive if=sd`, routed by QEMU to the second
    of two generic-sdhci instances at 0xfe340000 — matching SDHCI_BASE for
    this feature) instead of virtio-blk-pci. No GPU/sound/keyboard devices
    exist on this board — serial log only, same chardev-socket setup as
    every other mode here."""
    kernel = os.path.join(REPO_ROOT, "target/final-aarch64/kernel-direct")
    initrd = os.path.join(REPO_ROOT, "initrd-aarch64.cpio")
    data0 = _root_image("aarch64")
    if not os.path.exists(kernel):
        sys.exit(f"ERROR: direct-boot kernel not found: {kernel} "
                  "(build with: ./scripts/build-all.sh --arch aarch64 --raspi4b)")
    return [
        "qemu-system-aarch64",
        "-machine", "raspi4b", "-m", "2G", "-smp", "4", "-accel", "tcg",
        "-kernel", kernel,
        "-device", f"loader,file={initrd},addr=0x48000000,force-raw=on",
        "-drive", f"if=sd,format=raw,file={data0}",
        "-net", "none", "-parallel", "none", "-no-reboot",
        "-display", "none",
        "-chardev", f"socket,id=serial0,path={SERIAL_SOCK},server=on,wait=off,logfile={SERIAL_FULL_LOG}",
        "-serial", "chardev:serial0",
        "-monitor", f"unix:{MONITOR_SOCK},server,nowait",
    ]


def _pid_alive(pid):
    """True while pid is a live process; a zombie (killed, parent not yet reaped it) is gone for our purposes,
    but only when its other threads are gone too: the first thread of a killed QEMU can be a zombie while the
    others still exit, and the disk images stay locked until the last one has closed them."""
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    try:
        with open(f"/proc/{pid}/stat") as f:
            if f.read().rsplit(")", 1)[1].split()[0] != "Z":
                return True
        return len(os.listdir(f"/proc/{pid}/task")) > 1
    except (OSError, IndexError):
        return True


_started = {}   # pid -> Popen of every QEMU this process started


def _exit_code(pid):
    """Exit code of a QEMU that this process started and that has ended (negative: the signal), else None. Asking reaps
    it: without /proc (macOS) a dead child looks alive until then."""
    return _started[pid].poll() if pid in _started else None


def _ended(pid):
    return _exit_code(pid) is not None or not _pid_alive(pid)


def _qemu_pid():
    try:
        with open(PID_FILE) as f:
            pid = int(f.read().strip())
        return None if _ended(pid) else pid
    except (FileNotFoundError, ProcessLookupError, ValueError, PermissionError):
        return None


def _connect_with_retry(sock_path, retries=40, delay=0.15):
    """Connect to a Unix socket with retries to handle server startup lag."""
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    for _ in range(retries):
        try:
            s.connect(sock_path)
            return s
        except (ConnectionRefusedError, FileNotFoundError):
            time.sleep(delay)
    s.close()
    return None


class _Progress:
    """Is a boot still getting on? Counts lines never seen before, numbers left out: a hung kernel goes on printing its
    counters and watchdog lines, but nothing new."""

    def __init__(self, now):
        self.seen, self.rest, self.last = set(), b"", now

    def feed(self, chunk, now):
        *lines, self.rest = (self.rest + chunk).split(b"\n")
        new = {re.sub(rb"0x[0-9a-fA-F]+|[0-9]+", b"#", l.strip()) for l in lines} - self.seen
        if new:
            self.seen |= new
            self.last = now


def _read_serial_until(sentinel, timeout=120, at_prompt=False, limit=0, quiet=30):
    """
    Connect to serial socket and read until any sentinel appears or timeout.
    `sentinel` is a str/bytes or a list of them. With `at_prompt`, a shell
    prompt ending the stream also ends the read. With `limit`, the read goes
    on after `timeout` for as long as something new was printed in the last
    `quiet` seconds, up to `limit` seconds. Returns accumulated text, or None
    on failure.
    """
    if not isinstance(sentinel, (list, tuple)):
        sentinel = [sentinel]
    sentinels = [s.encode() if isinstance(s, str) else s for s in sentinel]
    s = _connect_with_retry(SERIAL_SOCK)
    if s is None:
        return None

    s.setblocking(False)
    buf = b""
    lf  = open(SERIAL_LOG, "ab")
    start = time.time()
    progress = _Progress(start)

    try:
        while (now := time.time()) < start + timeout or now < min(start + limit, progress.last + quiet):
            ready = select.select([s], [], [], 0.5)[0]
            if ready:
                try:
                    chunk = s.recv(4096)
                    if not chunk:
                        print("serial EOF (QEMU closed the socket)", file=sys.stderr)
                        break
                    buf += chunk
                    progress.feed(chunk, time.time())
                    lf.write(chunk)
                    lf.flush()
                    if any(sb in buf for sb in sentinels):
                        return buf.decode("utf-8", errors="replace")
                    if at_prompt and _at_prompt(buf):
                        return buf.decode("utf-8", errors="replace")
                except BlockingIOError:
                    pass
                except ConnectionResetError:
                    print("serial connection reset (QEMU exited)", file=sys.stderr)
                    break
            elif _qemu_pid() is None:
                print("ERROR: QEMU died during boot", file=sys.stderr)
                return None
    finally:
        s.close()
        lf.close()

    return None


def _hold_host_awake(qemu_pid):
    """macOS: hold off host idle sleep for as long as QEMU `qemu_pid` lives.

    A MacBook on battery idle-sleeps a few minutes after the last user input,
    whatever the CPU load, and a sleeping host freezes the guest, its serial
    line and its display together. To a harness that is indistinguishable
    from a guest wedge: the 6 and 8 minute "stalls" of wave 2026-09-24 were
    the host's Idle Sleep periods in `pmset -g log` (2026-09-27 11:57:26 for
    320 s plus maintenance sleeps, and 12:27:39 for 368 s). `caffeinate -i
    -w PID` takes PreventUserIdleSystemSleep (honoured on battery) and drops
    it when QEMU exits. Display sleep stays allowed.
    LEANDROS_ALLOW_HOST_SLEEP=1 opts out."""
    if platform.system() != "Darwin" or os.environ.get("LEANDROS_ALLOW_HOST_SLEEP"):
        return
    if shutil.which("caffeinate") is None:
        return
    try:
        subprocess.Popen(["caffeinate", "-i", "-w", str(qemu_pid)],
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL, start_new_session=True)
    except OSError:
        pass


def _emit(data: bytes):
    """Print guest bytes as valid UTF-8. A tail cut inside a character (the
    boot output is full of box drawing) used to go out raw, and a caller that
    read this driver's output with text=True died of UnicodeDecodeError."""
    sys.stdout.write(data.decode("utf-8", errors="replace"))
    sys.stdout.flush()


def cmd_start(arch="aarch64", mode="uefi", venus=False, virgl=False):
    note_lockdep()   # the log of the boot before this one is begun anew below
    note = os.environ.get(SHARED_VM_NOTE)
    if note:
        with open(note, "w") as f:
            f.write(f"{sys.argv}\n")
        sys.exit("ERROR: this test starts its own VM while the shared VM of runtests is up. Put SELF_BOOTS = True into the test script.")
    if _qemu_pid() is not None:
        print("QEMU already running. Run 'stop' first.")
        try:   # a start that failed can leave its VM running; a caller that tries again shows only this second error
            with open(START_ERROR, encoding="utf-8", errors="replace") as f:
                print("The start of this VM had failed:\n" + f.read())
        except OSError:
            pass
        sys.exit(1)

    _cleanup_socks()
    try:
        os.unlink(START_ERROR)
    except FileNotFoundError:
        pass
    _pick_vnc_port()
    open(SERIAL_LOG, "wb").close()

    qemu_cmd = _build_cmd(arch, mode, venus=venus, virgl=virgl)
    try:
        os.unlink(VNC_STATE_FILE)
    except FileNotFoundError:
        pass
    if "-vnc" in qemu_cmd:
        with open(VNC_STATE_FILE, "w") as f:
            f.write(str(VENUS_VNC_PORT))
    # Debug escape hatch: extra QEMU args, e.g.
    #   LEANDROS_QEMU_EXTRA='-trace enable=virtio_snd_*,file=/tmp/t.log'
    extra = os.environ.get("LEANDROS_QEMU_EXTRA")
    extra_tokens = shlex.split(extra) if extra else []
    # Permanent QMP socket (TODO item 18 gap 1). Skips adding a second -qmp
    # if extra_tokens already has one (see _prepare_qmp).
    qemu_cmd += _prepare_qmp(arch, extra_tokens)
    qemu_cmd += ensure_trace_log(qemu_cmd + extra_tokens)[len(qemu_cmd):]
    if mode in ("uefi", "uefi-hvf", "uefi-tcg"):
        vmnet = _socket_vmnet_prefix()
        if vmnet:
            client, sock = vmnet
            qemu_cmd = [client, sock] + qemu_cmd
    # stderr goes to a file, not a pipe: the pipe's read end vanishes when
    # this process exits, so a chatty QEMU (audio warnings, tracing) would
    # eventually block on a full pipe. The file also survives for post-mortem.
    stderr_f = open(QEMU_STDERR_LOG, "wb")
    proc = subprocess.Popen(
        qemu_cmd,
        stdout=subprocess.DEVNULL,
        stderr=stderr_f,
        close_fds=True,
        env=_qemu_env(qemu_cmd),
    )
    _started[proc.pid] = proc
    with open(PID_FILE, "w") as f:
        f.write(str(proc.pid))
    _hold_host_awake(proc.pid)

    print(f"Launching QEMU (PID {proc.pid}, arch={arch}{', venus' if venus else ''})...")

    # Wait for socket file. Report failure loudly rather than a started
    # guest: a missing/broken pflash file (the aarch64_vars.fd gap this fixes)
    # makes QEMU exit within the first second, before the serial chardev ever
    # binds its socket. Poll the process too, so that case is caught
    # immediately with QEMU's own exit code and stderr instead of silently
    # waiting out the full 15 s timeout and only then failing.
    deadline = time.time() + 15
    while not os.path.exists(SERIAL_SOCK):
        ret = proc.poll()
        if ret is not None:
            with open(QEMU_STDERR_LOG, "rb") as ef:
                err = ef.read(4096).decode(errors="replace")
            try:
                os.unlink(PID_FILE)
            except FileNotFoundError:
                pass
            if _ssh_port_was_taken(proc):
                _release_vnc_pick(wait_bind=False)
                return cmd_start(arch, mode, venus, virgl)
            sys.exit(f"ERROR: QEMU exited immediately (code {ret}) before the "
                      f"serial socket appeared.\nQEMU stderr:\n{err}")
        if time.time() > deadline:
            with open(QEMU_STDERR_LOG, "rb") as ef:
                err = ef.read(2048).decode(errors="replace")
            try:
                os.unlink(PID_FILE)
            except FileNotFoundError:
                pass
            sys.exit(f"ERROR: serial socket did not appear.\nQEMU stderr:\n{err}")
        time.sleep(0.1)

    _release_vnc_pick(wait_bind="-vnc" in qemu_cmd)
    # Only now is it true that a guest actually started.
    print(f"QEMU started (PID {proc.pid}, arch={arch}{', venus' if venus else ''})")
    print("Serial socket up. Waiting for login/shell prompt (120 s; on a busy host up to 280 s while the boot gets on)...")
    # "> " used to be a sentinel here; it matched the boot log's own
    # "[INPUT] -> keyboard (event0)" and declared the guest ready ~40 s into a
    # boot that had not yet mounted its root. Only a real prompt counts now.
    # limit: the callers give a start 300 s or more.
    text = _read_serial_until(["login: "], timeout=120, at_prompt=True, limit=280)
    if text is None:
        # The serial client may have attached after the prompt went by (the
        # socket chardev drops unread output); QEMU's own logfile has it all.
        try:
            with open(SERIAL_FULL_LOG, "rb") as ff:
                if b"login: " in ff.read():
                    text = "login: "
        except OSError:
            pass

    if text is None and _ssh_port_was_taken(proc):
        return cmd_start(arch, mode, venus, virgl)

    if text is None:
        # Try to report what QEMU said
        try:
            with open(SERIAL_LOG, "rb") as lf:
                tail = lf.read()[-4096:].decode(errors="replace")
        except Exception:
            tail = "(no log)"
        print("WARNING: shell prompt not seen. Serial tail:", file=sys.stderr)
        print(tail, file=sys.stderr)
        with open(START_ERROR, "w", encoding="utf-8") as f:
            f.write("shell prompt not seen. Serial tail:\n" + tail[-500:])
        # proc.poll() reaps a dead child; _qemu_pid()'s kill(pid, 0) succeeds
        # on an unreaped zombie and would hide the exit.
        rc = proc.poll()
        if rc is not None or _qemu_pid() is None:
            # QEMU itself exited (e.g. another VM holds the image's write lock).
            try:
                with open(QEMU_STDERR_LOG, "rb") as ef:
                    err = ef.read()[-1024:].decode(errors="replace")
            except Exception:
                err = "(no stderr log)"
            print(f"QEMU exited (code {rc}). QEMU stderr:\n{err}", file=sys.stderr)
        sys.exit(1)

    if "login: " in text:
        print("Login prompt ready (use: driver.py login <user> <password>).")
    else:
        print("Shell ready.")
    # Print last 1 KB of boot output so the caller can see the prompt
    try:
        with open(SERIAL_LOG, "rb") as lf:
            _emit(lf.read()[-1024:] + b"\n")
    except Exception:
        pass


_REBOOT_MARKS = (b"System is going down", b"reboot: Restarting system")
_BOOT_MARK = b"[MAIN] Limine boot info parsed"


def _wait_login_after_reboot(deadline):
    """If the guest is rebooting (QEMU's full serial log shows a reboot with
    no `login: ` prompt after it), wait until the new boot prints one.

    `cmd_login` types the username at once. Called right after a guest
    reboot was requested (powerctltest's `boot2`/`boot3`), that username
    reached the PL011 while the old kernel was still shutting down: it drained
    the FIFO and the bytes died with it (QEMU trace: pl011_receive 5 chars,
    five RX FIFO reads, then the reset's CR writes). The new login then never
    got a username, `Password: ` never came, and the password typed 120 s
    later was taken as the username: the "console RX stall after a guest
    reboot" (`[uart] ... irqs 1 tick 0` = the first byte the new kernel ever
    saw). The full log is QEMU's own logfile, written with or without a
    client, so it shows the prompt even if no one was connected then."""
    def tail():
        try:
            with open(SERIAL_FULL_LOG, "rb") as f:
                f.seek(0, os.SEEK_END)
                f.seek(max(0, f.tell() - (4 << 20)))
                return f.read()
        except OSError:
            return b""
    while time.time() < deadline:
        t = tail()
        r = max(t.rfind(m) for m in _REBOOT_MARKS)
        if r < 0:
            return
        # A getty respawned during the shutdown can print `login: ` too: only
        # a prompt after the next kernel's first boot line counts.
        b = t.find(_BOOT_MARK, r)
        if b >= 0 and t.find(b"login: ", b) >= 0:
            return
        time.sleep(0.25)


def cmd_login(user, password, timeout=20):
    """Answer the login:/Password: prompts, wait for the shell prompt."""
    deadline = time.time() + timeout
    # Before connecting: a held connection nobody reads stalls QEMU (_Serial).
    _wait_login_after_reboot(deadline)
    s = _connect_with_retry(SERIAL_SOCK)
    if s is None:
        sys.exit("ERROR: cannot connect to serial socket")
    s.setblocking(False)

    def send_line(line):
        payload = (line + "\n").encode()
        s.setblocking(True)
        for i in range(0, len(payload), 8):
            s.sendall(payload[i:i + 8])
            time.sleep(0.02)
        s.setblocking(False)

    def read_until(markers, deadline, at_prompt=False):
        buf = b""
        while time.time() < deadline:
            if select.select([s], [], [], 0.2)[0]:
                try:
                    chunk = s.recv(4096)
                except BlockingIOError:
                    continue
                if not chunk:
                    break
                buf += chunk
                if b"\x1b[6n" in chunk:
                    s.setblocking(True)
                    s.sendall(b"\x1b[24;1R" * chunk.count(b"\x1b[6n"))
                    s.setblocking(False)
                try:
                    with open(SERIAL_LOG, "ab") as lf:
                        lf.write(chunk)
                except Exception:
                    pass
                if any(m in buf for m in markers):
                    return buf
                if at_prompt and _login_prompt_seen(buf):
                    return buf
        return buf

    send_line(user)
    read_until([b"Password: "], deadline)
    send_line(password)
    # Done only at a real shell prompt (kernel log lines removed first —
    # they keep streaming right after the prompt while the graphical session
    # starts, so "prompt at the end of the stream" may never hold). Bare
    # "> "/"# " markers matched those kernel lines themselves
    # ("[GPU] MSI-X armed: control queue -> vector ..."), so `login` returned
    # before brush was up and the caller's first `cmd` raced the shell's
    # startup and came back without its output (6 of 30 x86_64/KVM boots,
    # lane seriallogin 2026-10-01).
    out = read_until([b"Login incorrect"], deadline, at_prompt=True)
    s.close()
    text = out.decode("utf-8", errors="replace")
    print(text)
    if "Login incorrect" in text:
        sys.exit(1)
    if not _login_prompt_seen(out):
        print(f"ERROR: no shell prompt within {timeout}s of the password", file=sys.stderr)
        sys.exit(2)


def _echo_end(buf, needle):
    """Where the echo of the sent line `needle` ends in `buf`, or -1. Kernel lines do not count: a short command is part of many
    of them ("dir" in "(dirty 0 KiB"), and one that came between the send and the echo ended the read at the prompt that was
    painted before the command ran, with no output."""
    pos = _KLOG_LINE_RE.sub(lambda m: bytes(len(m.group())), buf).find(needle)
    return -1 if pos == -1 else pos + len(needle)


def _serial_send(command, timeout=8):
    """Send one command to the shell, return output up to next prompt."""
    s = _connect_with_retry(SERIAL_SOCK)
    if s is None:
        sys.exit("ERROR: cannot connect to serial socket")

    # Drain stale output
    s.setblocking(False)
    time.sleep(0.05)
    try:
        while select.select([s], [], [], 0.1)[0]:
            s.recv(4096)
    except Exception:
        pass

    s.setblocking(True)
    # Sync on the shell prompt before sending. The brush/reedline line editor
    # only consumes RX once it is redrawing at its prompt; if we start writing
    # while it is still busy (right after a long-running command, a screenshot,
    # or QMP input) the first 8-byte chunk is silently dropped and the command
    # head is eaten ("export XDG..." -> "DG..."). Send a bare CR, wait until the
    # prompt "# " comes back, and only then write the real command.
    try:
        s.sendall(b"\r")
        sync = b""
        sync_deadline = time.time() + 2.0
        while time.time() < sync_deadline:
            if select.select([s], [], [], 0.1)[0]:
                c = s.recv(4096)
                if not c:
                    break
                if b"\x1b[6n" in c:
                    s.sendall(b"\x1b[24;1R" * c.count(b"\x1b[6n"))
                sync += c
                if b"#" in _strip_ansi(sync)[-24:]:
                    break
    except Exception:
        pass
    time.sleep(0.05)
    # Pace the write: the guest PL011 RX FIFO is 16 bytes and the shell polls
    # it, so a single burst longer than ~16 bytes silently drops the head of
    # the command. 8-byte chunks with a small gap keep long command lines
    # intact. A leading space is insurance: if a head chunk is still dropped it
    # eats whitespace, not the command (brush ignores leading spaces).
    payload = ("  " + command + "\n").encode()
    for i in range(0, len(payload), 8):
        s.sendall(payload[i:i + 8])
        time.sleep(0.02)
    s.setblocking(False)

    buf = b""
    # The bare CR sent above to sync leaves brush repainting a FRESH prompt,
    # and whatever of that repaint the sync loop did not consume is the first
    # thing this loop reads. It ends in "brush-0.5# ", so _at_prompt() matched
    # it and the read returned before the command had even been submitted —
    # yielding nothing but prompt escapes. Which chunk boundary the repaint
    # lands on decides whether that happens, so it looked intermittent. Arm the
    # prompt check only once the echoed command line has appeared.
    armed = False
    echo_end = 0
    echo_needle = command.strip().encode()
    deadline = time.time() + timeout
    while time.time() < deadline:
        if select.select([s], [], [], 0.1)[0]:
            try:
                chunk = s.recv(4096)
                if not chunk:
                    break
                buf += chunk
                # Minimal VT emulation: full-screen/interactive programs
                # (reedline/crossterm — e.g. /bin/brush) probe the terminal
                # with a cursor-position report request (ESC[6n) and hang
                # or bail if nothing answers. Reply like a real terminal.
                if b"\x1b[6n" in chunk:
                    try:
                        s.setblocking(True)
                        s.sendall(b"\x1b[24;1R" * chunk.count(b"\x1b[6n"))
                        s.setblocking(False)
                    except Exception:
                        pass
                try:
                    with open(SERIAL_LOG, "ab") as lf:
                        lf.write(chunk)
                except Exception:
                    pass
                # Stop once the shell is back at its prompt — and only at the
                # END of the stream, never on a "-> " in the middle of a line.
                #
                # The chunk that arms the check must ALSO be tested: a fast
                # command's echo, its whole output and the next prompt can all
                # arrive in ONE recv (aarch64/HVF, `pthreadtest; echo RC=$?`:
                # 4 chunks instead of ~30, about 4 runs in 10). Arming without
                # testing then waited for a further chunk that never came, and
                # the read ran to its full timeout although the guest had
                # already printed RC=0 and redrawn its prompt. Only bytes after
                # the echo count, so the pre-command repaint cannot match.
                if not armed:
                    end = _echo_end(buf, echo_needle)
                    if end != -1:
                        armed = True
                        echo_end = end
                if armed and _at_prompt(buf[max(echo_end, len(buf) - 4096):]):
                    break
            except BlockingIOError:
                pass
    s.close()
    if os.environ.get("LEANDROS_SERIAL_RAW"):
        with open(os.environ["LEANDROS_SERIAL_RAW"], "a") as f:
            f.write(repr(buf) + "\n")

    # Slice the command's own stdout out on the bracketed-paste toggles. This
    # is what a line-based slice could not do: brush writes ESC[?2004l with no
    # newline after it, so the first byte of stdout is GLUED to that escape
    # ("ESC[?2004lhi"), and for output with no trailing newline the following
    # prompt repaint is glued to the last byte. Splitting into lines and
    # dropping the ones that "look like" prompt noise therefore ate the first
    # line of every command's real output.
    start = buf.rfind(_PASTE_OFF)
    if start != -1:
        body = buf[start + len(_PASTE_OFF):]
        end = body.find(_PASTE_ON)
        if end != -1:
            body = body[:end]
        text = _strip_guest_ansi(body).decode("utf-8", errors="replace")
        return text.replace("\r\n", "\n").strip("\n")

    # Fallback for a shell that never enables bracketed paste: the old
    # echo-line heuristic, but on ANSI-stripped text so the match can succeed.
    text = _strip_guest_ansi(buf).decode("utf-8", errors="replace")
    out = []
    skip_echo = True
    for line in text.replace("\r\n", "\n").split("\n"):
        if skip_echo and command.rstrip() in line:
            skip_echo = False
            continue
        stripped = line.strip()
        if stripped.endswith("> ") or stripped == ">":
            continue
        out.append(line)
    return "\n".join(out)


def cmd_cmd(command, timeout=8):
    if _qemu_pid() is None:
        sys.exit("ERROR: QEMU not running. Run 'start' first.")
    result = _serial_send(command, timeout=timeout)
    print(result)


# ── serial_run: a command with a trustworthy exit status ────────────────────
#
# `cmd` + "; echo RC=$?" + "find a line starting with RC=" reported `RC=?` for
# runs that had in fact finished, three ways (lane harness, 2026-10-02):
#   1. Kernel diagnostics ([FORK], [MMAP-BIG], [GPU] ...) go straight to the
#      UART, unsynchronised with tty output, and are written in pieces
#      (`serial_debug("[DRM] fb "); serial_debug_hex(..)`), so one lands inside
#      the RC line and it no longer starts with "RC=".
#   2. The read ended at the first "prompt-looking" tail: scmtest prints
#      "... -> " and pauses, `\n\S*[#$>] \Z` matched "\n-> ", and the read
#      stopped mid-test. The next command was then typed into the running
#      test, and the RC that did come back belonged to a different command.
#   3. A command typed before brush was back at its prompt lost its head.
# What replaces it:
#   * the command runs as `<cmd>; __r=$?; echo $__r >/tmp/.lrc-N; echo;
#     echo "<<LRC:N:"$__r">>"` with a fresh nonce N. The echoed command line
#     reads `<<LRC:N:"$__r">>`, which the sentinel regex cannot match, so
#     only the shell's own output can end the read;
#   * the read ends ONLY on that sentinel (or the timeout), never on a
#     prompt-shaped tail, and the sentinel is searched both in the
#     ANSI-stripped stream and with whole kernel lines removed from it;
#   * if it is still missing and the shell is back at its prompt, the status
#     is read back from /tmp/.lrc-N with a second sentinel-framed command;
#   * the command is only submitted (Enter) once its echo is seen intact
#     (whitespace-insensitive, kernel lines removed); a mangled line is
#     cancelled with ^C and retyped.
_LRC_FILE = "/tmp/.lrc-"


def _lrc_clean(buf: bytes, drop_klog: bool) -> str:
    b = _strip_guest_ansi(buf)
    if drop_klog:
        b = _KLOG_LINE_RE.sub(b"", b)
    return b.decode("utf-8", errors="replace").replace("\r", "")


def _lrc_find(buf: bytes, tag: str, nonce: str):
    """Exit status in a `<<TAG:nonce:N>>` sentinel anywhere in `buf`, or None.
    Tried on the plain stream and with whole kernel lines cut out of it (a
    kernel line that landed inside the sentinel)."""
    rx = re.compile(r"<<" + tag + ":" + nonce + r":(-?\d*)>>")
    for drop in (False, True):
        m = rx.search(_lrc_clean(buf, drop))
        if m:
            return m
    return None


def accel_kind(arch: str, mode: str = "uefi") -> str:
    """'hvf', 'kvm' or 'tcg': what `start <arch> <mode>` will run on here."""
    flags = _accel_flags(arch, mode)
    return flags[flags.index("-accel") + 1].split(",")[0] if "-accel" in flags else "tcg"


def wait_scale(arch: str, mode: str = "uefi") -> float:
    """Multiplier for every guest-paced wait. TCG (x86_64 on the Mac, aarch64
    on the linux boxes) runs the guest several times slower than HVF/KVM.
    LEANDROS_WAIT_SCALE overrides."""
    env = os.environ.get("LEANDROS_WAIT_SCALE")
    if env:
        return float(env)
    return 3.0 if accel_kind(arch, mode) == "tcg" else 1.0


class _Serial:
    """One held serial connection that answers CPR probes and logs to
    SERIAL_LOG.

    A reader thread drains the socket for as long as the connection is held,
    also while its owner does something else (a --hostpost subprocess, a
    sleep). QEMU's socket chardev writes guest output with the big QEMU lock
    held and retries until the client takes it: a held connection nobody
    reads fills the socket buffer, and then the vCPU printing on the PL011
    keeps the lock forever. The whole machine stalls on it (the main loop,
    hence SLIRP: new hostfwd connects hang, the monitor, serial input) while
    the guest itself is fine. pump() only waits on what the reader took."""

    def __init__(self):
        self.s = _connect_with_retry(SERIAL_SOCK)
        if self.s is None:
            raise RuntimeError("cannot connect to serial socket")
        self.s.setblocking(False)
        self.buf = b""
        self.cpr = 0
        self.submit_at = 0
        self.eof = False
        self.cv = threading.Condition()
        self.tx = threading.Lock()
        self.reader = threading.Thread(target=self._drain, name="serial-drain", daemon=True)
        self.reader.start()

    def close(self):
        self.eof = True
        try:
            self.s.close()
        except Exception:
            pass

    def _drain(self):
        while not self.eof:
            try:
                if not select.select([self.s], [], [], 0.2)[0]:
                    continue
                chunk = self.s.recv(65536)
            except (BlockingIOError, InterruptedError):
                continue
            except (OSError, ValueError):
                chunk = b""
            if not chunk:
                with self.cv:
                    self.eof = True
                    self.cv.notify_all()
                return
            try:
                with open(SERIAL_LOG, "ab") as lf:
                    lf.write(chunk)
            except Exception:
                pass
            with self.cv:
                self.buf += chunk
                # The 4-byte probe can straddle chunks: count over the buffer.
                total = self.buf.count(b"\x1b[6n")
                owed = total - self.cpr
                self.cpr = max(self.cpr, total)
                self.cv.notify_all()
            if owed > 0:
                try:
                    self._sendall(b"\x1b[24;1R" * owed)
                except OSError:
                    pass

    def _sendall(self, data: bytes):
        # The socket stays non-blocking (the reader shares it): wait for room.
        with self.tx:
            while data:
                try:
                    n = self.s.send(data)
                    data = data[n:]
                except (BlockingIOError, InterruptedError):
                    select.select([], [self.s], [], 0.2)

    def send(self, data: bytes, pace=True):
        if not pace:
            self._sendall(data)
        else:
            # PL011 RX FIFO is 16 bytes; see _serial_send.
            for i in range(0, len(data), 8):
                self._sendall(data[i:i + 8])
                time.sleep(0.02)

    def pump(self, timeout, until=None):
        """Wait up to `timeout` s for output; stop early once until(self.buf)
        is true. Returns True if `until` fired."""
        end = time.time() + timeout
        with self.cv:
            while True:
                if until is not None and until(self.buf):
                    return True
                left = end - time.time()
                if left <= 0 or self.eof:
                    return False
                self.cv.wait(min(0.2, left))


def _echo_seen(buf: bytes, line: str) -> bool:
    want = re.sub(r"\s", "", line)
    tail = buf[-(8 * len(line) + 8192):]
    # Without kernel lines first; then with them, as the line itself may hold
    # what looks like one ("grep '[I]D ...'").
    return any(want in re.sub(r"\s", "", _lrc_clean(tail, k)) for k in (True, False))


def _type_line(ser, line, echo_timeout, attempts=3, pace=True, watch_login=False):
    """Type `line` at the prompt and submit it once its echo is intact.
    Returns True when submitted after a verified echo. `watch_login`: None,
    with nothing typed, when there is a login in place of the prompt, or the
    kernel has panicked."""
    gone = lambda b: watch_login and (_at_login(b) or panic_at(b) >= 0)
    for attempt in range(attempts):
        # At a prompt first: CR on an empty line repaints it.
        mark = len(ser.buf)
        ser.send(b"\r")
        if not ser.pump(echo_timeout, until=lambda b: _at_prompt(b[mark:]) or gone(b)):
            ser.send(b"\x03")           # something is still running/typed
            mark = len(ser.buf)
            ser.pump(echo_timeout, until=lambda b: _at_prompt(b[mark:]) or gone(b))
        if gone(ser.buf):
            ser.submit_at = len(ser.buf)
            return None
        mark = len(ser.buf)
        ser.send(("  " + line).encode(), pace=pace)
        if ser.pump(echo_timeout, until=lambda b: _echo_seen(b[mark:], line) or watch_login and panic_at(b) >= 0) and not (watch_login and panic_at(ser.buf) >= 0):
            ser.submit_at = len(ser.buf)
            ser.send(b"\r")
            return True
        ser.send(b"\x03")               # cancel the mangled line, retry
        ser.pump(1.0)
    # Last resort: submit whatever is there; the sentinel decides.
    ser.submit_at = len(ser.buf)
    ser.send(b"\r")
    return False


def _paste_body(raw: bytes) -> str:
    """Display text of a command's output: from brush's pre-exec
    bracketed-paste-off toggle on, ANSI removed (kernel lines kept)."""
    i = raw.find(_PASTE_OFF)
    if i != -1:
        raw = raw[i + len(_PASTE_OFF):]
    return _lrc_clean(raw, False)


# brush repaints the WHOLE edit line for every input burst, so typing an N-char
# line costs O(N^2) serial output (a 3.7 KB line is ~2 MB of repaint): on a
# loaded KVM box the echo does not catch up within echo_timeout, the line is
# cancelled and retried, and the command never runs. Lines longer than this
# are staged into a guest file in short typed pieces and run with `.`.
_LONG_LINE = int(os.environ.get("LEANDROS_LONG_LINE", "600"))
_STAGE_PIECE = 300


def _stage_long(ser, text, nonce, echo_timeout):
    """Write `text` to a guest file via short typed lines; return the short
    command line that sources it."""
    import shlex
    path = f"/tmp/.lrline-{nonce}"
    pieces = [text[i:i + _STAGE_PIECE] for i in range(0, len(text), _STAGE_PIECE)]
    for n, piece in enumerate(pieces):
        redir = ">" if n == 0 else ">>"
        _type_line(ser, f"printf %s {shlex.quote(piece)} {redir}{path}", echo_timeout)
        start = ser.submit_at
        ser.pump(echo_timeout, until=lambda b: _at_prompt(b[start:]))
    return f". {path}; rm -f {path}"


def print_abi_answers(ser, arch=None):
    """Print the guest's `abi <call> <name|-> <level> <number> <count>` lines
    (/proc/kmemstat): every option number the programs of this boot asked for
    that has no implementation. `-` is a number no table knows. Called at the
    end of a suite; it never changes the suite's result."""
    try:
        r = serial_run("grep '^abi ' /proc/kmemstat", timeout=30, arch=arch, ser=ser)
        ls = [l.strip() for l in r.get("output", "").splitlines() if l.startswith("abi ")]
        print("\n".join(ls) if ls else f"abi: no answers counted (rc={r.get('rc')})", flush=True)
    except Exception as e:  # noqa: BLE001
        print(f"abi: not read: {e!r}", flush=True)


def serial_run(command, timeout=120, echo_timeout=None, arch=None, ser=None, raw=False, watch_login=False):
    """Run `command` in the serial shell; return a dict
    {rc, status, output, secs}. status: 'ok' (sentinel seen), 'rc-file'
    (status read back from the guest file), 'timeout' (still running at the
    deadline; it was interrupted with ^C), 'lost' (no status anywhere).
    `ser`: a held `_Serial` to run over (left open); default: a fresh one.
    `raw`: type the line as one unpaced burst and never stage it through a
    guest file, however long (the rawline suite: serial input throughput).
    `watch_login`: also stop, with status 'hangup', when the command has ended
    the session on the console and a new login waits there. Its shell is gone,
    so no exit status can come any more; the caller has to log in again.
    The same with status 'panic' when the kernel has panicked and stands still:
    it says nothing more, and without this the whole time limit goes by.
    `echo_ok` is None if the login was there before the command was typed."""
    if echo_timeout is None:
        echo_timeout = 10.0 * (wait_scale(arch) if arch else 1.0)
    nonce = os.urandom(4).hex()
    wrapped = (f'{command}; __r=$?; echo $__r >{_LRC_FILE}{nonce}; echo; '
               f'echo "<<LRC:{nonce}:"$__r">>"')
    t0 = time.time()
    own = ser is None
    if own:
        ser = _Serial()
    try:
        if len(wrapped) > _LONG_LINE and not raw:
            wrapped = _stage_long(ser, wrapped, nonce, echo_timeout)
        ser.pump(0.2)
        echo_ok = _type_line(ser, wrapped, echo_timeout, attempts=1 if raw else 3, pace=not raw, watch_login=watch_login)
        if echo_ok is None:
            at = panic_at(ser.buf)
            if at >= 0:
                ser.pump(LOGIN_QUIET)  # the rest of the report
            return {"rc": None, "status": "panic" if at >= 0 else "hangup", "output": _lrc_clean(ser.buf[at:], False) if at >= 0 else "", "secs": round(time.time() - t0, 1), "echo_ok": None}
        # The drain thread may already hold a fast command's output: count
        # from the submit, not from now.
        start = ser.submit_at
        quiet, login = LOGIN_QUIET * (wait_scale(arch) if arch else 1.0), [0, 0.0]  # bytes seen, since when no more came

        def over(b):
            if _lrc_find(b[start:][-65536:], "LRC", nonce) is not None:
                return True
            if not watch_login or not (_at_login(b[start:]) or panic_at(b[start:]) >= 0):
                return False
            if len(b) != login[0]:
                login[:] = [len(b), time.time()]
            return time.time() - login[1] >= quiet

        got = ser.pump(timeout, until=over)
        raw = ser.buf[start:]
        out = _paste_body(raw)
        cut = out.rfind("<<LRC:")
        if cut != -1:
            out = out[:cut]
        res = {"rc": None, "status": "lost", "output": out.strip("\n"),
               "secs": round(time.time() - t0, 1), "echo_ok": echo_ok}
        if got:
            m = _lrc_find(raw[-65536:], "LRC", nonce)
            if m is None:
                res["status"] = "hangup" if _at_login(raw) else "panic"
                return res
            res["rc"] = int(m.group(1)) if m.group(1) else None
            res["status"] = "ok" if res["rc"] is not None else "lost"
            ser.pump(3.0 * (wait_scale(arch) if arch else 1.0),
                     until=lambda b: _at_prompt(b[start:]) or watch_login and _at_login(b[start:]))
            return res
        if not _at_prompt(raw):
            # Still running: interrupt it so the shell is usable again, and
            # record the timeout (any status the wrapper now writes is ^C's).
            ser.send(b"\x03")
            ser.pump(echo_timeout, until=lambda b: _at_prompt(b[start:]))
            res["status"] = "timeout"
            return res
        # Finished but its sentinel is unreadable: ask the file.
        for _ in range(3):
            pnonce = os.urandom(4).hex()
            probe = (f'echo "<<LRF:{pnonce}:"$(cat {_LRC_FILE}{nonce} 2>/dev/null)">>"')
            _type_line(ser, probe, echo_timeout)
            pstart = ser.submit_at
            if ser.pump(echo_timeout * 2, until=lambda b: _lrc_find(b[pstart:], "LRF", pnonce) is not None):
                m = _lrc_find(ser.buf[pstart:], "LRF", pnonce)
                if m.group(1):
                    res["rc"] = int(m.group(1))
                    res["status"] = "rc-file"
                break
        return res
    finally:
        if own:
            ser.close()


def cmd_run(command, timeout=120, arch=None):
    if _qemu_pid() is None:
        sys.exit("ERROR: QEMU not running. Run 'start' first.")
    r = serial_run(command, timeout=timeout, arch=arch)
    print(r["output"])
    print(f"RC={r['rc'] if r['rc'] is not None else '?'} status={r['status']} secs={r['secs']}")
    if r["rc"] is not None and r["status"] in ("ok", "rc-file"):
        sys.exit(min(r["rc"], 255))
    sys.exit(124 if r["status"] == "timeout" else 125)


class MonitorLost(ConnectionError):
    """QEMU closed its monitor. `sent`: the command had been handed over before that."""
    def __init__(self, command, sent):
        super().__init__(f"QEMU closed its monitor {'during' if sent else 'before'} the command {command!r}")
        self.sent = sent


MONITOR_SENT_AT = 0.0  # when _monitor_send wrote its last command: most of a second after the call


def _monitor_send(command, timeout=10):
    """Send a QEMU monitor command, return stripped response. MonitorLost when QEMU closes the connection before the
    answer is complete."""
    global MONITOR_SENT_AT
    s = _connect_with_retry(MONITOR_SOCK)
    if s is None:
        return "ERROR: cannot connect to monitor"

    s.setblocking(False)
    # Drain banner
    time.sleep(0.4)
    try:
        while select.select([s], [], [], 0.2)[0]:
            if not s.recv(4096):
                raise MonitorLost(command, False)
        s.setblocking(True)
        MONITOR_SENT_AT = time.time()
        s.sendall((command + "\n").encode())
    except (BrokenPipeError, ConnectionResetError, MonitorLost):
        s.close()
        raise MonitorLost(command, False) from None
    s.setblocking(False)

    buf = b""
    deadline = time.time() + timeout
    while time.time() < deadline:
        if select.select([s], [], [], 0.2)[0]:
            try:
                chunk = s.recv(4096)
                if not chunk:
                    raise ConnectionResetError
                buf += chunk
                if b"(qemu)" in _strip_ansi(buf):
                    break
            except BlockingIOError:
                pass
            except ConnectionResetError:
                s.close()
                raise MonitorLost(command, True) from None
    s.close()
    cleaned = _strip_ansi(buf).decode("utf-8", errors="replace")
    # Remove the echoed command from the response
    lines = [l for l in cleaned.splitlines()
             if l.strip() and l.strip() != "(qemu)" and command.strip() not in l]
    return "\n".join(lines)


# ────────────────────────────────────────────────────────────────────────────
# QMP (former work-tracker item 18 gap 1). Unlike the line-oriented HMP monitor above,
# QMP speaks one JSON object per line and requires a greeting +
# qmp_capabilities handshake before any real command. This is what makes
# pointer injection correct (input-send-event with ABSOLUTE axes — HMP
# `mouse_move` is relative and our virtio-tablet is absolute-only, so it is
# silently dropped) and chord injection possible at all (HMP `sendkey`
# releases the key it just sent; it cannot hold multiple keys down at once,
# so Ctrl+Alt+Fn — the VT-switch combo — has no HMP equivalent).
# ────────────────────────────────────────────────────────────────────────────

def _qmp_sock_path():
    """This run's QMP socket path, written by _prepare_qmp() at `start` time
    (or parsed out of a caller-supplied LEANDROS_QEMU_EXTRA that already set
    -qmp). None if no run has ever set one up."""
    try:
        with open(QMP_SOCK_FILE) as f:
            path = f.read().strip()
            return path or None
    except FileNotFoundError:
        return None


class _QMPSession:
    """A connected-but-not-yet-handshaken QMP socket, plus the bytes read
    past the most recently parsed JSON object (asynchronous events can land
    between a command and its response, or between commands)."""
    def __init__(self, sock):
        self.sock = sock
        self.buf = b""
        self.closed = False   # the other end has closed the connection

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


def _qmp_recv(session, timeout):
    """Read one complete QMP JSON object (QMP is line-delimited: one object
    per line). Returns the parsed dict, or None on a timeout and, with
    `session.closed` set, on EOF or a reset."""
    deadline = time.monotonic() + timeout
    while True:
        while b"\n" not in session.buf:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return None
            if select.select([session.sock], [], [], min(0.2, remaining))[0]:
                try:
                    chunk = session.sock.recv(4096)
                except ConnectionResetError:
                    chunk = b""
                if not chunk:
                    session.closed = True
                    return None
                session.buf += chunk
        line, _, session.buf = session.buf.partition(b"\n")
        line = line.strip()
        if not line:
            continue
        try:
            return json.loads(line)
        except json.JSONDecodeError:
            continue


def _qmp_command(session, execute, arguments=None, timeout=10):
    """Send one QMP command on an already-handshaken session, skip past any
    asynchronous events (e.g. RESUME), and return the 'return'/'error'
    payload dict (or None on timeout)."""
    payload = {"execute": execute}
    if arguments is not None:
        payload["arguments"] = arguments
    session.sock.setblocking(True)
    session.sock.sendall(json.dumps(payload).encode() + b"\n")
    session.sock.setblocking(False)
    while True:
        msg = _qmp_recv(session, timeout)
        if msg is None or "event" not in msg:
            return msg


QMP_GREETING_S = 60   # the greeting comes from QEMU alone, so a longer wait hides no fault of the guest
QMP_LATE_S = 3        # from here on it is late, and what QEMU's threads do is recorded


def _qemu_state():
    """What this run's QEMU does, for a monitor that does not answer: that it has ended, or (Linux) name, state and
    kernel wait of each thread."""
    try:
        with open(PID_FILE) as f:
            pid = int(f.read().strip())
    except (OSError, ValueError):
        return "QEMU's pid is not known"
    if _ended(pid):
        code = _exit_code(pid)
        return "QEMU has ended" + ("" if code is None else f" with exit code {code}")
    threads = []
    for tid in sorted(os.listdir(f"/proc/{pid}/task"), key=int) if os.path.isdir(f"/proc/{pid}/task") else []:
        def read(name):
            try:
                with open(f"/proc/{pid}/task/{tid}/{name}") as f:
                    return f.read().strip()
            except OSError:
                return "?"
        state = read("stat").rpartition(")")[2].split()
        threads.append(f"{read('comm')} {state[0] if state else '?'} {read('wchan')}")
    return "QEMU runs" + (": " + ", ".join(threads) if threads else "")


def _qmp_failed(session, what, waited):
    """End the program: `what` did not come. Says whether QEMU has ended, closed the connection or kept silent."""
    session.close()
    how = "the connection was closed" if session.closed else "timeout, the connection is open"
    sys.exit(f"ERROR: no {what} from QEMU's QMP socket after {waited:.1f} s: {how}; {_qemu_state()}")


def _qmp_open(timeout=10):
    """Connect to this run's QMP socket and complete the greeting +
    qmp_capabilities handshake. Caller must .close() the returned session.
    `timeout` is for the answer to qmp_capabilities; the greeting has
    QMP_GREETING_S."""
    sock_path = _qmp_sock_path()
    if not sock_path:
        sys.exit("ERROR: no QMP socket for this run (start QEMU first, or set "
                  "LEANDROS_QEMU_EXTRA with a unix:-backed -qmp)")
    s = _connect_with_retry(sock_path)
    if s is None:
        sys.exit(f"ERROR: cannot connect to QMP socket {sock_path}")
    s.setblocking(False)
    session = _QMPSession(s)
    t0 = time.monotonic()
    late = None
    greeting = _qmp_recv(session, min(QMP_LATE_S, QMP_GREETING_S))
    if greeting is None and not session.closed:
        late = _qemu_state()
        greeting = _qmp_recv(session, QMP_GREETING_S - (time.monotonic() - t0))
    if late:
        print(f"[qmp] greeting {'came' if greeting else 'missing'} after {time.monotonic() - t0:.1f} s; after {QMP_LATE_S} s: {late}",
              file=sys.stderr, flush=True)
    if greeting is None:
        _qmp_failed(session, "greeting", time.monotonic() - t0)
    if "QMP" not in greeting:
        session.close()
        sys.exit(f"ERROR: no QMP greeting from {sock_path}, but {greeting!r}")
    t0 = time.monotonic()
    resp = _qmp_command(session, "qmp_capabilities", timeout=timeout)
    if resp is None:
        _qmp_failed(session, "answer to qmp_capabilities", time.monotonic() - t0)
    if "return" not in resp:
        session.close()
        sys.exit(f"ERROR: qmp_capabilities failed: {resp!r}")
    return session


def qmp_inject_chord(qcodes, hold_s=0.15, timeout=10):
    """Hold a key combination via QMP input-send-event: key-down for every
    code in `qcodes` in order, a brief hold, then key-up in reverse order —
    e.g. qcodes=["ctrl","alt","f2"] sends Ctrl down, Alt down, F2 down, [held
    hold_s], F2 up, Alt up, Ctrl up. This is the ONLY way to hold multiple
    keys at once: HMP `sendkey` sends one scancode and releases it
    immediately, so Ctrl+Alt+Fn (the VT-switch chord) cannot be injected
    through it at all. `qcodes` are QEMU qcode names (see qapi/ui.json)."""
    session = _qmp_open(timeout=timeout)
    try:
        down = [{"type": "key", "data": {"down": True,
                                          "key": {"type": "qcode", "data": q}}}
                for q in qcodes]
        resp = _qmp_command(session, "input-send-event", {"events": down}, timeout=timeout)
        if resp is None or "return" not in resp:
            sys.exit(f"ERROR: QMP key-down failed: {resp!r}")
        time.sleep(hold_s)
        up = [{"type": "key", "data": {"down": False,
                                        "key": {"type": "qcode", "data": q}}}
              for q in reversed(qcodes)]
        resp = _qmp_command(session, "input-send-event", {"events": up}, timeout=timeout)
        if resp is None or "return" not in resp:
            sys.exit(f"ERROR: QMP key-up failed: {resp!r}")
    finally:
        session.close()


def qmp_pointer_abs(x, y, timeout=10):
    """Move the absolute pointer via QMP input-send-event. Landmine (TODO
    item 16/18): HMP `mouse_move` is RELATIVE and our virtio-tablet is
    absolute-only, so HMP silently drops every injected move — this is the
    only correct path. x/y are QEMU's abs axis range, 0..32767."""
    session = _qmp_open(timeout=timeout)
    try:
        events = [
            {"type": "abs", "data": {"axis": "x", "value": x}},
            {"type": "abs", "data": {"axis": "y", "value": y}},
        ]
        resp = _qmp_command(session, "input-send-event", {"events": events}, timeout=timeout)
        if resp is None or "return" not in resp:
            sys.exit(f"ERROR: QMP pointer move failed: {resp!r}")
    finally:
        session.close()


def qmp_wheel(direction, count=1, x=None, y=None, gap_s=0.05, timeout=10):
    """Scroll the wheel via QMP: `count` detents of `direction` (up, down,
    left, right). Each detent is a btn wheel-<dir> press+release, which QEMU's
    virtio-tablet turns into EV_REL REL_WHEEL +1/-1 (REL_HWHEEL for left/
    right). With x/y (0..32767) the pointer moves there first, since the
    compositor scrolls whatever surface is under the pointer."""
    session = _qmp_open(timeout=timeout)
    try:
        if x is not None and y is not None:
            _qmp_command(session, "input-send-event", {"events": [
                {"type": "abs", "data": {"axis": "x", "value": int(x)}},
                {"type": "abs", "data": {"axis": "y", "value": int(y)}},
            ]}, timeout=timeout)
            time.sleep(0.1)
        for _ in range(int(count)):
            for down in (True, False):
                resp = _qmp_command(session, "input-send-event", {"events": [
                    {"type": "btn", "data": {"down": down, "button": f"wheel-{direction}"}},
                ]}, timeout=timeout)
                if resp is None or "return" not in resp:
                    sys.exit(f"ERROR: QMP wheel failed: {resp!r}")
            time.sleep(gap_s)
    finally:
        session.close()


def cmd_screenshot(outfile=None):
    if _qemu_pid() is None:
        sys.exit("ERROR: QEMU not running.")
    if outfile is None:
        outfile = f"/tmp/leandros{_TAG}-screen.ppm"
    # Deliberately bare (no device=): under a --venus session this captures
    # the primary console (q35's implicit std-VGA, since venus mode drops -vga
    # none) and gives a valid non-blank PPM. Passing device=venusgpu now
    # resolves (the device line carries id=venusgpu), but still fails once a
    # frame is presented — "no surface", because a virgl-backed scanout has
    # no DisplaySurface for QMP to dump — see the module docstring's `--venus`
    # section. This is already correct for the non-venus default path too, so
    # no branching here.
    vnc_port = None
    try:
        with open(VNC_STATE_FILE) as f:
            vnc_port = int(f.read().strip())
    except (FileNotFoundError, ValueError):
        pass
    if vnc_port is not None and os.environ.get("LEANDROS_SCREENSHOT", "vnc") == "vnc":
        # GL scanout (virgl/venus): screendump has no surface, VNC does.
        try:
            _vnc_grab_ppm(vnc_port, outfile)
        except Exception as e:
            print(f"WARNING: VNC grab on port {vnc_port} failed ({e}); trying screendump")
            _monitor_send(f"screendump {outfile}", timeout=15)
    else:
        _monitor_send(f"screendump {outfile}", timeout=15)
    if os.path.exists(outfile):
        sz = os.path.getsize(outfile)
        print(f"Screenshot: {outfile} ({sz} bytes)")
        # Offer PNG conversion on macOS
        png = outfile.replace(".ppm", ".png")
        if os.system(f"sips -s format png {outfile} --out {png} 2>/dev/null") == 0:
            print(f"PNG:        {png}")
    else:
        print(f"WARNING: screendump did not create {outfile}")


def _vnc_grab_ppm(port, path, timeout=30):
    """One full-frame RFB 3.8 raw-encoding grab from a no-auth QEMU VNC
    listener, written as a binary PPM (P6). No third-party modules."""
    import struct
    so = socket.create_connection(("127.0.0.1", port), timeout=10)
    so.settimeout(timeout)

    def rd(n):
        b = b""
        while len(b) < n:
            c = so.recv(n - len(b))
            if not c:
                raise IOError("vnc eof")
            b += c
        return b
    try:
        rd(12)
        so.sendall(b"RFB 003.008\n")
        types = rd(rd(1)[0])
        if 1 not in types:
            raise IOError(f"vnc security types {types!r}")
        so.sendall(b"\x01")
        if struct.unpack(">I", rd(4))[0] != 0:
            raise IOError("vnc security failed")
        so.sendall(b"\x01")  # shared
        w, h = struct.unpack(">HH", rd(4))
        rd(16)
        rd(struct.unpack(">I", rd(4))[0])
        # SetPixelFormat: 32bpp little-endian BGRX, then raw encoding only
        so.sendall(struct.pack(">BxxxBBBBHHHBBBxxx", 0, 32, 24, 0, 1, 255, 255, 255, 16, 8, 0))
        so.sendall(struct.pack(">BxHi", 2, 1, 0))
        so.sendall(struct.pack(">BBHHHH", 3, 0, 0, 0, w, h))
        fb = bytearray(w * h * 3)
        got = 0
        deadline = time.time() + timeout
        while got < w * h and time.time() < deadline:
            mt = rd(1)[0]
            if mt == 2:          # bell
                continue
            if mt == 1:          # colour map
                rd(1); _, nc = struct.unpack(">HH", rd(4)); rd(6 * nc); continue
            if mt == 3:          # cut text
                rd(3); rd(struct.unpack(">I", rd(4))[0]); continue
            if mt != 0:
                raise IOError(f"vnc message {mt}")
            rd(1)
            for _ in range(struct.unpack(">H", rd(2))[0]):
                x, y, rw, rh, enc = struct.unpack(">HHHHi", rd(12))
                if enc == -223:  # DesktopSize pseudo-encoding
                    continue
                if enc != 0:
                    raise IOError(f"vnc encoding {enc}")
                data = rd(rw * rh * 4)
                for j in range(rh):
                    row = data[j * rw * 4:(j + 1) * rw * 4]
                    o = ((y + j) * w + x) * 3
                    fb[o:o + rw * 3:3] = row[2::4]
                    fb[o + 1:o + rw * 3:3] = row[1::4]
                    fb[o + 2:o + rw * 3:3] = row[0::4]
                got += rw * rh
    finally:
        so.close()
    with open(path, "wb") as f:
        f.write(b"P6\n%d %d\n255\n" % (w, h))
        f.write(fb)


def _wait_ended(pid, secs):
    end = time.time() + secs
    while not _ended(pid):
        if time.time() > end:
            return False
        time.sleep(0.1)
    return True


def _own_end(pid):
    """What is known about a QEMU that ended without being told to."""
    code = _exit_code(pid)
    how = "" if code is None else f", {'signal ' + str(-code) if code < 0 else 'exit code ' + str(code)}"
    try:
        with open(QEMU_STDERR_LOG, "rb") as f:
            err = f.read()[-600:].decode(errors="replace").strip()
    except OSError:
        err = ""
    return f"QEMU (PID {pid}) ended by itself{how}" + (f"; its stderr: {err}" if err else "")


def hard_kill(meanwhile=None):
    """Cut the power: SIGKILL, then wait until QEMU has ended (it holds the locks on the images until its last thread is
    done, which takes seconds on a host with a slow disk). meanwhile: called right after the kill.
    Returns None, or the reason why this was no power cut: QEMU had ended by itself before. The caller has to fail then.

    Not followed by cmd_stop(): the monitor of a killed QEMU still accepts a connection while the last threads end, and
    then drops it (BrokenPipeError, ConnectionResetError on the Pis)."""
    try:
        with open(PID_FILE) as f:
            pid = int(f.read().strip())
    except (FileNotFoundError, ValueError):
        return "no QEMU to kill: none was started, or it was stopped before"
    ours = False
    if not _ended(pid):
        try:
            os.kill(pid, signal.SIGKILL)
            ours = True
        except ProcessLookupError:
            pass
    if meanwhile:
        meanwhile()
    if not _wait_ended(pid, 60):
        raise RuntimeError(f"QEMU (PID {pid}) still runs 60 s after SIGKILL")
    try:
        os.unlink(PID_FILE)
    except FileNotFoundError:
        pass
    # A QEMU that was already on its way out keeps its own exit code, also when the SIGKILL still reached it.
    return None if ours and _exit_code(pid) in (None, -signal.SIGKILL) else _own_end(pid)


def _end_gl(pid):
    """End a QEMU with a host GL display without its clean-up; True if it was told to end.

    `quit` ends in eglTerminate, where Mesa's radeonsi crashes (egl_cleanup in the traces of hundreds of crash records a
    day), after the disks are closed. So the guest is stopped, which writes out and flushes all disk requests, and QEMU
    is killed then. A crash record of QEMU is again one of a crash during a run.
    Not with a wav audio device: QEMU completes the file's header in its clean-up."""
    if not sys.platform.startswith("linux"):
        return False
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            args = f.read().decode(errors="replace").split("\0")
    except OSError:
        return False
    if not any(a.startswith("egl-headless") for a in args) or any(a.startswith(("wav,", "driver=wav")) for a in args):
        return False
    try:
        _monitor_send("stop", timeout=30)
        # The monitor answers in order: with this answer the stop, and its flush, is complete.
        if "paused" not in _monitor_send("info status"):
            return False
        os.kill(pid, signal.SIGKILL)
    except (MonitorLost, OSError):
        return False    # cmd_stop finds out how it ended
    return True


def keep_session_log():
    """LEANDROS_SESSION_LOG_OUT=<file> (the session suites set it): before the VM ends, keep the end of the desktop
    session's log there, as evidence. Best effort: a serial line that another program holds gives nothing."""
    path = os.environ.get("LEANDROS_SESSION_LOG_OUT")
    if not path or _qemu_pid() is None:
        return
    try:
        r = serial_run('for f in /run/user/*/cosmic-session.log; do echo "== $f"; tail -c 40000 "$f"; done',
                       timeout=40, echo_timeout=5)
        if "== /run/user/" in r["output"]:
            with open(path, "w", errors="replace") as out:
                out.write(r["output"] + "\n")
    except Exception as e:  # the stop must go on
        print(f"session log not kept: {e}")


def cmd_stop():
    keep_session_log()
    pid = _qemu_pid()
    if pid is None:
        print("QEMU not running.")
        return
    try:
        told = _end_gl(pid) or not _monitor_send("quit").startswith("ERROR: cannot connect")
    except MonitorLost as e:
        told = e.sent   # a connection closed after `quit` is the answer to it
    # Wait for QEMU to really exit: it holds the write lock on the disk images
    # until then, and the next boot of the same image fails with 'Failed to get
    # "write" lock'.
    for sig, wait in ((None, 10), (15, 10), (9, 10)):
        if sig:
            told = True
            try:
                os.kill(pid, sig)
            except ProcessLookupError:
                break
        if _wait_ended(pid, wait):
            break
    for f in [PID_FILE, _scratch_home("aarch64"), _scratch_home("x86_64")]:
        try:
            os.unlink(f)
        except FileNotFoundError:
            pass
    _cleanup_socks()
    note_lockdep()
    if not told:
        raise RuntimeError(_own_end(pid) + ", before it was told to quit")
    print("QEMU stopped.")


def cmd_status():
    pid = _qemu_pid()
    if pid:
        print(f"QEMU running (PID {pid})")
        print(f"  Serial socket : {'exists' if os.path.exists(SERIAL_SOCK) else 'MISSING'}")
        print(f"  Monitor socket: {'exists' if os.path.exists(MONITOR_SOCK) else 'MISSING'}")
        print(f"  Serial log    : {SERIAL_LOG}")
    else:
        print("QEMU not running.")


def cmd_session(cmds, step_timeout=6):
    """Interactive session: send each command in sequence over ONE socket,
    answering terminal probes (cursor-position ESC[6n) like a real terminal
    the whole time. Needed for full-screen/line-editor programs (brush,
    reedline/crossterm) that bail out when the CPR query goes unanswered.
    Prints the full raw transcript.

    former work-tracker item 18 gap 2: `pump()` used to burn the FULL step_timeout for
    EVERY command regardless of how fast it finished, so `session 45 "pwd"
    "evsplit 60"` sent "evsplit 60" ~45s into the session while an injector
    timed to fire at +4s had already come and gone — a silent `STARVED`
    result indistinguishable from a genuinely broken pointer/chord path.
    Fixed at the root rather than by detecting the hazard: `pump()` now
    returns as soon as the shell is back at its prompt (mirroring
    `_serial_send`'s `_at_prompt` check), so a fast command like "pwd" no
    longer delays the next command's send time. `step_timeout` remains the
    CAP for commands that don't return a prompt within it (a genuinely
    long-running one, or the last command in the session, e.g. `evsplit 60`
    itself, which is expected to still be running when the transcript ends)."""
    s = _connect_with_retry(SERIAL_SOCK)
    if s is None:
        sys.exit("ERROR: cannot connect to serial socket")
    s.setblocking(False)
    transcript = b""
    answered = 0  # CPR probes already replied to

    def pump(duration, stop_at_prompt=False):
        nonlocal transcript, answered
        end = time.time() + duration
        start_len = len(transcript)  # only match a prompt in THIS command's
        # own new output, never a stale prompt already sitting in the
        # transcript from a previous command (that would return instantly,
        # before the new command even executes)
        while time.time() < end:
            if select.select([s], [], [], 0.1)[0]:
                try:
                    chunk = s.recv(4096)
                except BlockingIOError:
                    continue
                if not chunk:
                    return
                transcript += chunk
                try:
                    with open(SERIAL_LOG, "ab") as lf:
                        lf.write(chunk)
                except Exception:
                    pass
                # Match against the whole transcript: the 4-byte ESC[6n probe
                # routinely arrives split across serial chunks.
                total = transcript.count(b"\x1b[6n")
                if total > answered:
                    try:
                        s.setblocking(True)
                        # Send the 7-byte cursor-position report as ONE burst:
                        # it fits the guest PL011's 16-byte RX FIFO, and a
                        # terminal escape sequence MUST arrive contiguously —
                        # crossterm times a lone ESC out as an Escape keypress
                        # and never assembles a byte-trickled CPR reply.
                        for _ in range(total - answered):
                            s.sendall(b"\x1b[24;1R")
                            time.sleep(0.02)
                        s.setblocking(False)
                    except Exception:
                        pass
                    answered = total
                if stop_at_prompt and _at_prompt(transcript[start_len:]):
                    return

    pump(0.3)  # drain stale output, answer any pending probe
    for c in cmds:
        payload = (c + "\n").encode()
        s.setblocking(True)
        for i in range(0, len(payload), 8):
            s.sendall(payload[i:i + 8])
            time.sleep(0.02)
        s.setblocking(False)
        pump(step_timeout, stop_at_prompt=True)
    s.close()
    sys.stdout.write(transcript.decode("utf-8", errors="replace"))


def cmd_state(path):
    """Write to `path` what a guest that stopped answering is doing, and print one line per CPU with its PC.
    The registers are read twice, 2 s apart: a CPU whose PC stays the same hangs or idles, one that moves works."""
    try:
        mark = os.path.getsize(SERIAL_FULL_LOG)
    except OSError:
        mark = 0
    regs = []
    for i in range(2):
        regs.append(_monitor_send("info registers -a", timeout=20))
        time.sleep(2 if i == 0 else 0)
    s = _connect_with_retry(SERIAL_SOCK)
    if s is not None:
        s.sendall(b"\x14")
        end = time.time() + 8
        while time.time() < end:       # keep reading: an unread socket stalls the guest's UART
            if select.select([s], [], [], 0.2)[0] and not s.recv(65536):
                break
        s.close()
    try:
        with open(SERIAL_FULL_LOG, "rb") as f:
            f.seek(mark)
            tasks = f.read().decode("utf-8", errors="replace")
    except OSError:
        tasks = "(no serial log)"
    with open(path, "w") as f:
        f.write(f"=== registers\n{regs[0]}\n=== registers 2 s later\n{regs[1]}\n=== serial output after Ctrl-T\n{tasks}\n")
    pcs = [re.findall(r"\b(?:PC|RIP)\s*=\s*([0-9a-fA-F]+)", r) for r in regs]
    for i, pc in enumerate(pcs[0]):
        print(f"cpu{i} pc {pc} -> {pcs[1][i] if i < len(pcs[1]) else '?'}")
    busy = [ln.strip() for ln in tasks.splitlines() if "[TASKS] pid=" in ln and (" Running" in ln or " Ready" in ln)]
    print(f"{tasks.count('[TASKS] pid=')} tasks, running or ready: {len(busy)}")
    for ln in busy[:6]:
        print(ln[:200])


def cmd_log():
    try:
        with open(SERIAL_LOG, "rb") as f:
            _emit(f.read())
    except FileNotFoundError:
        print("No log file yet.")


if __name__ == "__main__":
    args = sys.argv[1:]
    if not args:
        print(__doc__)
        sys.exit(0)

    sub = args[0]
    if sub == "start":
        # --venus is a flag, not positional, so it can land anywhere after
        # "start" (e.g. "start x86_64 --venus" or "start --venus x86_64
        # uefi-tcg") without disturbing the arch/mode positions.
        gpu = _gpu_request(args[1:])
        positional = [a for a in args[1:] if not a.startswith("--")]
        arch = positional[0] if len(positional) > 0 else "aarch64"
        mode = positional[1] if len(positional) > 1 else "uefi"
        if "--no-desktop" in args[1:] or os.environ.get("LEANDROS_NO_DESKTOP") == "1":
            # GPU-accounting tests (venustest, drmsmoke) must be the only GPU
            # client: boot a private copy of the image with nvrm.desktop=0
            # (what runtests does for them) so greetd starts no COSMIC.
            import imgclone, shutil
            src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO_ROOT, f"leandros-limine-{arch}.img")
            img = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp"), f"nodesktop-{arch}.img")
            if os.path.exists(img):
                os.unlink(img)
            if subprocess.run([*imgclone.CPC, src, img]).returncode != 0:
                shutil.copyfile(src, img)
            subprocess.run([os.path.join(REPO_ROOT, "scripts", "set-image-cmdline.sh"), img, "nvrm.desktop=0"],
                           check=True, stdout=subprocess.DEVNULL)
            os.environ["LEANDROS_DISK_IMAGE"] = img
        cmd_start(arch, mode, venus=(gpu == "venus"), virgl=(gpu == "virgl"))
    elif sub == "cmd":
        if len(args) < 2:
            sys.exit("Usage: driver.py cmd <shell-command> [timeout_seconds]")
        timeout = int(args[2]) if len(args) > 2 else 8
        cmd_cmd(args[1], timeout=timeout)
    elif sub == "run":
        if len(args) < 2:
            sys.exit("Usage: driver.py run <shell-command> [timeout_seconds] [arch]")
        cmd_run(args[1], timeout=float(args[2]) if len(args) > 2 else 120,
                arch=args[3] if len(args) > 3 else None)
    elif sub == "login":
        if len(args) < 3:
            sys.exit("Usage: driver.py login <user> <password> [timeout_seconds]")
        cmd_login(args[1], args[2], timeout=int(args[3]) if len(args) > 3 else 20)
    elif sub == "screenshot":
        cmd_screenshot(args[1] if len(args) > 1 else None)
    elif sub == "stop":
        cmd_stop()
    elif sub == "status":
        cmd_status()
    elif sub == "ssh-target":
        cmd_ssh_target()
    elif sub == "log":
        cmd_log()
    elif sub == "state":
        if len(args) < 2:
            sys.exit("Usage: driver.py state <file>")
        cmd_state(args[1])
    elif sub == "session":
        # driver.py session <step_timeout_s> <cmd1> [<cmd2> ...]
        if len(args) < 3:
            sys.exit("Usage: driver.py session <step_timeout_s> <cmd> [<cmd> ...]")
        cmd_session(args[2:], step_timeout=int(args[1]))
    elif sub == "chord":
        # driver.py chord <qcode> [<qcode> ...], e.g. `chord ctrl alt f2`
        if len(args) < 2:
            sys.exit("Usage: driver.py chord <qcode> [<qcode> ...]  (e.g. chord ctrl alt f2)")
        qmp_inject_chord(args[1:])
        print(f"Injected chord: {'+'.join(args[1:])}")
    elif sub == "wheel":
        # driver.py wheel <up|down|left|right> [count] [x y]
        if len(args) < 2 or args[1] not in ("up", "down", "left", "right"):
            sys.exit("Usage: driver.py wheel <up|down|left|right> [count] [x y]")
        cnt = int(args[2]) if len(args) > 2 else 1
        wx, wy = (args[3], args[4]) if len(args) > 4 else (None, None)
        qmp_wheel(args[1], cnt, wx, wy)
        print(f"Injected wheel {args[1]} x{cnt}")
    elif sub == "qmp":
        # driver.py qmp <command> [json-arguments], e.g. `qmp query-status`
        if len(args) < 2:
            sys.exit("Usage: driver.py qmp <command> [json-arguments]")
        qmp_arguments = json.loads(args[2]) if len(args) > 2 else None
        qmp_session = _qmp_open()
        try:
            qmp_resp = _qmp_command(qmp_session, args[1], qmp_arguments)
        finally:
            qmp_session.close()
        print(json.dumps(qmp_resp))
    else:
        print(f"Unknown subcommand: {sub}")
        print(__doc__)
        sys.exit(1)
