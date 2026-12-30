#!/usr/bin/env python3
"""virglsessiontest.py <audio|ffaudio|video|clickmove|ccterm|bttest|udevhot|gpuev|gpuevneg|minimize|notifpanel|flathub|storeclick|seatdesk|lockscreen|coreutils>

Runs one of the virgl-COSMIC-session suites (or, for coreutils, the brush-guest
coreutils suite) as a `host:` script of runtests.py; arch from LEANDROS_TEST_ARCH
(default aarch64). Each one boots its own VM (`--virgl` needs a host GPU QEMU:
the Mac GPU QEMU, or the box). Exit 0 iff the underlying test passes.
  audio      audio-session-test.py: pw-play tone clean (0 holes of 50 ms, 0 dips of 10 ms after 200 ms start-up, <= 4 discontinuities),
             volume 0.30 applied (tone2 rms ratio 0.01..0.2 of tone1), no pf/segv/panic/wdog
  video      videotest.py: 1080p AV1 playback advances in Firefox
  clickmove  clickmovetest.py: clicks batched/interleaved with motion all reach a client
  ccterm     cctermtest.py: the in-guest coding CLI inside cosmic-term: --version/--help, tty size, TUI renders and takes keys (text checks)
  bttest     bttest.py: btm (bottom) inside cosmic-term: version, widgets render, RAM/CPU/process/disk data agree with /proc, redraws keep coming, q exits (text checks)
  udevhot    udevhottest.py: USB keyboard hot-add/removal in a COSMIC session
  minimize   minimizetest.py: cosmic-term minimized (zcosmic_toplevel_manager), un-hidden by clicking its
             dock minimize-applet entry (geometry from the panel wltrace), activated + takes keyboard input
  notifpanel notifpaneltest.py: cosmic-panel respawns the notifications applet after a non-zero exit code
             (gate); signal path, notifications<->panel handshake and socket latency are info
  flathub    flathubtest.py: a real Flathub app (Flatseal) installed from dl.flathub.org and run in the sandbox on virgl (network)
  storeclick storeclicktest.py: cosmic-store's own Install click installs a Flathub app (network)
  seatdesk   seatdesktest.py: the greeter and the desktop with `seat=1 greeter=user`: no compositor is root's, the seat
             process gives them their keyboard, no other program of the session gets it, a switch of the terminal and back
  lockscreen lockscreentest.py: Super+Escape, the menu's call, loginctl and idle lock; a wrong password is refused, the right one
             unlocks, a killed lock screen leaves the session locked, no lock at login
  coreutils  coreutils-test.py against a fresh brush guest (no GPU)
"""
import json, os, platform, shutil, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
name = sys.argv[1]
arch = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
rid = os.environ.get("LEANDROS_RUN_ID", "virglsess")
out = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"virgl-{name}-{arch}")
os.makedirs(out, exist_ok=True)
# The video suite makes its AV1 clip on the host. The aarch64 machines of the farm may lack ffmpeg: not applicable there
# (runtests counts this line as a skip on such a host alone), a failure on an x86_64 host.
if name == "video" and platform.machine() in ("aarch64", "arm64") and not shutil.which("ffmpeg"):
    print("virglsessiontest: SKIP (video: no ffmpeg on this aarch64 host to make the AV1 test clip)")
    sys.exit(0)
# The run-wide cmdline may carry nvrm.desktop=0 (added for drmsmoke/venustest in the same invocation); the
# session VMs need the desktop on, so boot a private image copy without that knob.
_rc = os.environ.get("LEANDROS_RUN_CMDLINE", "")
# seatdesk: the desktop with a seat process, both options are off by default.
_add = ["seat=1", "greeter=user"] if name == "seatdesk" else []
if "nvrm.desktop=0" in _rc.split() or _add:
    _src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    _img = os.path.join(out, f"session-{arch}.img")
    shutil.copyfile(_src, _img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), _img,
                    " ".join([t for t in _rc.split() if t != "nvrm.desktop=0"] + _add)],
                   check=True, stdout=subprocess.DEVNULL)
    os.environ["LEANDROS_DISK_IMAGE"] = _img
env = dict(os.environ, CS_REPO=REPO, CS_OUT=out, AV_REPO=REPO, AV_OUT=out, AV_ARCH=arch,
           LEANDROS_RUN_ID=f"{rid}-{name}", LEANDROS_TEST_ARCH=arch)
py = sys.executable
if name != "coreutils":   # every other suite has a desktop session: `driver.py stop` keeps the end of its log
    env["LEANDROS_SESSION_LOG_OUT"] = os.path.join(out, "cosmic-session.log")


def run(argv, **kw):
    r = subprocess.run(argv, env=env, **kw)
    return r


def drv(*a):
    return subprocess.run([py, f"{HERE}/driver.py", *a], env=env, capture_output=True, text=True, errors="replace")


if name == "audio":
    r = run([py, f"{HERE}/audio-session-test.py"])
    ok = r.returncode == 0
    try:
        res = json.load(open(f"{out}/results.json"))
        a = res.get("analysis") or {}
        t1, t2 = a.get("tone1", {}), a.get("tone2", {})
        ratio = t2["rms"] / t1["rms"]
        c = res.get("counts") or {}
        ok = ok and t1["holes_50ms"] == 0 and t2["holes_50ms"] == 0 and t1.get("dips_10ms", 0) == 0 and t2.get("dips_10ms", 0) == 0 and t1["discontinuities"] <= 4 \
            and t2["discontinuities"] == 0 and 0.01 < ratio < 0.2 and not any(c.get(k) for k in ("pf", "segv", "panic", "wdog"))
        print(f"audio {arch}: tone1 holes={t1['holes_50ms']} disc={t1['discontinuities']} tone2 ratio={ratio:.3f} counts={c}")
    except (OSError, KeyError, ValueError, ZeroDivisionError) as e:
        print(f"audio {arch}: results unreadable: {e!r}")
        ok = False
elif name == "ffaudio":
    # Firefox (launched by ffsession.py exactly as in the Firefox suites) plays the 440 Hz wav
    # as a media document; the QEMU wav capture is the host side of the guest sound device. It
    # must hold >= 8 s of tone at a real level (the wav is RMS ~5700 at source), and
    # the session must not log pf/segv/panic/wdog.
    import math
    import struct
    wavp = os.path.join(out, "capture.wav")
    env["LEANDROS_AUDIO_WAV"] = wavp
    env["FFSESSION_OUT"] = out
    page = os.path.join(out, "ffaudio.html")
    open(page, "w").write('<html><title>ffaudio</title><body><audio autoplay loop controls '
                          'src="file:///usr/share/sounds/leandros/tone-440-10s.wav"></audio></body></html>')
    r = run([py, f"{HERE}/ffsession.py", arch, "ffaudio", "--url", "file:///tmp/ffaudio.html", "--put", f"{page}:/tmp/ffaudio.html",
             "--wait", "40", "--prefs", "media.autoplay.default=0;media.autoplay.blocking_policy=0", "--post", "XDG_RUNTIME_DIR=/run/user/1000 /usr/bin/wpctl status"])
    ok = False
    try:
        raw = open(wavp, "rb").read()[44:]
        n = len(raw) // 4
        left = struct.unpack(f"<{n * 2}h", raw[:n * 4])[0::2]
        w = 44100 // 20
        rms = [math.sqrt(sum(v * v for v in left[i:i + w]) / w) for i in range(0, len(left) - w, w)]
        on = [x for x in rms if x > 200]
        secs = len(on) / 20
        mean = sum(on) / max(1, len(on))
        slp = os.path.join(out, "run-ffaudio", "serial.log")
        sl = open(slp, errors="replace").read() if os.path.exists(slp) else ""
        bad = sum(sl.count(k) for k in ("SEGV", "[WDOG]", "KERNEL PANIC", "panicked at"))
        ok = secs >= 8 and mean > 1000 and bad == 0
        print(f"ffaudio {arch}: firefox tone {secs:.2f} s above RMS 200, mean RMS {mean:.0f}, capture {n} frames, bad={bad}")
    except (OSError, ValueError, struct.error) as e:
        print(f"ffaudio {arch}: capture unreadable: {e!r}")
elif name == "video":
    r = run([py, f"{HERE}/videotest.py", arch, f"{rid}-vid"])
    ok = r.returncode == 0
elif name == "clickmove":
    ok = run([py, f"{HERE}/clickmovetest.py"]).returncode == 0
elif name == "ccterm":
    ok = run([py, f"{HERE}/cctermtest.py", arch, f"ccterm-{arch}"]).returncode == 0
elif name == "bttest":
    ok = run([py, f"{HERE}/bttest.py", arch, f"bttest-{arch}"]).returncode == 0
elif name == "udevhot":
    ok = run([py, f"{HERE}/udevhottest.py"]).returncode == 0
elif name == "gpuev":
    ok = run([py, f"{HERE}/gpuevtest.py"]).returncode == 0
elif name == "gpuevneg":
    env["GPUEV_NEGATIVE"] = "1"   # negative control: passes only when gpuev goes red on a tiny-skia cosmic-files
    ok = run([py, f"{HERE}/gpuevtest.py"]).returncode == 0
elif name == "hpdudev":
    ok = run([py, f"{HERE}/hpdudevtest.py", arch, f"hpdudev-{arch}"]).returncode == 0
elif name == "minimize":
    ok = run([py, f"{HERE}/minimizetest.py"]).returncode == 0
elif name == "notifpanel":
    ok = run([py, f"{HERE}/notifpaneltest.py"]).returncode == 0
elif name == "flathub":
    ok = run([py, f"{HERE}/flathubtest.py", out]).returncode == 0
elif name == "storeclick":
    ok = run([py, f"{HERE}/storeclicktest.py", arch, out]).returncode == 0
elif name == "seatdesk":
    ok = run([py, f"{HERE}/seatdesktest.py", arch, out]).returncode == 0
elif name == "lockscreen":
    env["LOCKSESSION_OUT"] = out
    ok = run([py, f"{HERE}/lockscreentest.py", arch, f"lockscreen-{arch}"]).returncode == 0
elif name == "coreutils":
    env["LEANDROS_GPU"] = "none"
    env["LEANDROS_SERIAL_RAW"] = os.path.join(out, "serial-raw.txt")
    ok = drv("start", arch).returncode == 0
    if ok:
        ok = drv("login", "root", "root").returncode == 0
    if ok:
        drv("cmd", "brush", "15")
        ok = run([py, f"{HERE}/coreutils-test.py", arch]).returncode == 0
    drv("stop")
else:
    sys.exit(f"unknown suite {name}")
print(f"virglsessiontest {name} {arch}: {'PASS' if ok else 'FAIL'}")
sys.exit(0 if ok else 1)
