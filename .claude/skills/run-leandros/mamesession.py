#!/usr/bin/env python3
"""mamesession.py <arch> <tag> [--gpu virgl|venus] [--scale X] [--rom captcomm] [--secs 30]

MAME the way a user runs it inside COSMIC: greeter login as leandro, Super+T,
`mame <rom> -rompath / -str <secs>` typed in cosmic-term (MAME inherits the
session's WAYLAND_DISPLAY and opens a window). Waits for MAME to exit, saves
its log and checks it:

  mame-wayland   the log says MAME drew in a Wayland window (not KMS)
  mame-speed     MAME's "Average speed: N%" >= MAME_MIN_SPEED (default 90)
  mame-audio     the QEMU-captured audio device output (LEANDROS_AUDIO_WAV, the
                 end of the PipeWire sink chain) has loud seconds while MAME runs
                 (the desktop's PipeWire holds the device; MAME must go through
                 pw-cat -- openbugs #56). With --vt, the same on the text VT:
                 root runs `vttest chvt 2` and starts MAME while the desktop
                 runs on VT1 (mame-vt-audio).

With --wltrace the compositor logs the protocol and its warnings, and a run whose
window never got the keyboard saves the lines about it from MAME's start on to
focus-trace.txt, names the last ones in the result and says at which step the
keyboard was lost ("lost_at"). Opt-in: it adds load.

With --repeat N MAME is started up to N times in the same session, which finds a
rare lost focus without a boot for each try: the first run whose window gets no
keyboard ends the series and is the one judged, else the last one is.
"focus_runs" says how many runs there were.

Exit code != 0 when either fails. Output: $MAMESESSION_OUT
(default /tmp/mamesession)/run-<tag>/{mame.log,analysis.json}.
"""
import json
import os
import re
import sys
import time

os.environ.setdefault("LEANDROS_RUN_ID", "mame")
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402
import doomsession as ds  # noqa: E402  (key/typ/sh/wait_for helpers)

A = sys.argv
ARCH, TAG = A[1], A[2]


def opt(name, default, conv=str):
    return conv(A[A.index(name) + 1]) if name in A else default


ROM = opt("--rom", "captcomm")
SECS = opt("--secs", 30, int)
# The keyboard stays ON by default: the evdev reader once took the harness's
# serial bytes (EV_KEY value 2 on event0) as held keys, and MAME hard-reset the
# machine on every serial poll and never reached -str (openbugs L12 #65).
EXTRA = opt("--args", "")
REPEAT = opt("--repeat", 1, int)
MIN_SPEED = float(os.environ.get("MAME_MIN_SPEED", "90"))
OUT = os.path.join(os.environ.get("MAMESESSION_OUT", "/tmp/mamesession"), f"run-{TAG}")
os.makedirs(OUT, exist_ok=True)


FOCUS = "[mame] key src=wayland enter focused=1"


# --wltrace: what the compositor and its protocol log say about the keyboard's focus. The packaged compositor is built with tracing's
# release_max_level_info: its own focus lines (trace, debug) are not in it, so the protocol and the warnings have to tell the story.
# RUST_LOG still asks for them, for a compositor built without that limit.
WLTRACE = "--wltrace" in A
COMP_LOG = "/tmp/cosmic-comp-1000.log"
COMP_WRAP = ("#!/bin/sh\n"
             "export RUST_LOG=info,cosmic_comp::shell::focus=trace,smithay::input::keyboard=trace WAYLAND_DEBUG=server\n"
             "exec /usr/libexec/lrf/cosmic-comp \"$@\" >>/tmp/cosmic-comp-$(id -u).log 2>&1\n")
WRITE_WRAP = "printf %b '" + COMP_WRAP.replace("\n", "\\n") + "'"  # one line: it is typed at the serial shell
# One pattern for grep -E in the guest and for re.
GUEST_FILTER = ("Focus set|Focusing window|focus fixup|Restoring focus|popup grab|No client|set_keyboard_interactivity|get_keyboard|set_app_id"
                "|wl_keyboard[#@][0-9]+[.](enter|leave|keymap)|[Ff]ailed write keymap|sealed keymap|xdg_toplevel[#@][0-9]+[.]configure|(xdg|zwlr_layer)_[a-z0-9_]+[#@][0-9]+[.]destroy")
FOCUS_LINE = re.compile(GUEST_FILTER)


def install_trace():
    """Put a wrapper in front of the compositor (root shell, before the login). The real program keeps its name."""
    ds.sh("mkdir -p /usr/libexec/lrf; [ -e /usr/libexec/lrf/cosmic-comp ] || mv /bin/cosmic-comp /usr/libexec/lrf/cosmic-comp")
    ds.sh(WRITE_WRAP + " > /bin/cosmic-comp; chmod 755 /bin/cosmic-comp")
    ds.log(ds.sh("ls -l /bin/cosmic-comp /usr/libexec/lrf/cosmic-comp"))


def focus_trace(text):
    """The lines of a compositor log that say who has the keyboard; the keys themselves are left out."""
    return [l.strip()[:300] for l in text.splitlines() if FOCUS_LINE.search(l)]


def lost_at(trace):
    """Where the way of the keyboard to MAME's window ends, from the lines of focus_trace of a run without focus. The log has all
    clients of the compositor and does not name them, so this is a pointer into focus-trace.txt and no proof."""
    def has(pattern):
        return any(re.search(pattern, l) for l in trace)
    if has("[Ff]ailed write keymap|sealed keymap"):
        return "keymap: the compositor could not hand it over and forgets that client's keyboard"
    if not has("get_keyboard"):
        return "get_keyboard: no client asked for a keyboard"
    if not has(r"wl_keyboard[#@]\d+\.keymap"):
        return "keymap: a keyboard was asked for, no keymap was sent"
    if not has(r"xdg_toplevel[#@]\d+\.configure"):
        return "configure: no window was configured"
    if not has(r"wl_keyboard[#@]\d+\.enter"):
        return "enter: the keyboard was set up, no window got it"
    return "after enter: some window got the keyboard, MAME did not report it"


def check(text):
    """Pure log check (unit-testable): returns the analysis dict."""
    m = re.findall(r"Average speed:\s*([0-9.]+)%", text)
    speed = float(m[-1]) if m else None
    res = {
        "mame-wayland": {"pass": "[mame] drawing in a Wayland window" in text},
        "mame-speed": {"speed": speed, "min": MIN_SPEED,
                       "pass": speed is not None and speed >= MIN_SPEED},
        "fps_lines": [l for l in text.splitlines() if l.startswith("[mame] wl fps=")][-4:],
        # One machine, one exit at -str: a hard reset recreates the window and
        # prints another "Average speed" line.
        "mame-single-run": {"runs": len(m),
                            "windows": text.count("[mame] drawing in a Wayland window"),
                            "pass": len(m) == 1 and text.count("[mame] drawing in a Wayland window") == 1},
        # Keys come from the compositor while MAME's window has focus: the
        # session presses "5" (KEY_5 = 6) once MAME runs.
        # "focus" tells a key that got lost (True) from a window that the
        # compositor never gave the keyboard to (False).
        "mame-wl-key": {"pass": "[mame] key src=wayland code=6 value=1" in text, "focus": FOCUS in text},
        "pipewire-route": {"pass": "PipeWire stream via pw-cat" in text},
        "keys": [l for l in text.splitlines() if l.startswith("[mame] key ")][:12],
    }
    return res


def main():
    if "--check" in A:  # mamesession.py - - --check <logfile>: offline check
        res = check(open(opt("--check", "")).read())
        print(json.dumps(res))
        sys.exit(0 if all(res[k]["pass"] for k in ("mame-wayland", "mame-speed", "mame-single-run", "mame-wl-key")) else 1)
    ds.log(f"mamesession arch={ARCH} gpu={ds.GPU} scale={ds.SCALE} rom={ROM}")
    if ds.drv("start", ARCH, f"--{ds.GPU}", t=900) != 0:
        sys.exit("boot failed")
    if ds.drv("login", "root", "root", str(int(60 * ds.SCALE)), t=900) != 0:
        sys.exit("serial login failed")
    ds.SER = driver._Serial()
    trace = None
    ds.log(ds.sh(f"ls -l /bin/mame /{ROM}.zip"))
    ds.wait_for("greeter", ds.have("cosmic-greeter"), 120 * ds.SCALE)
    if WLTRACE:
        install_trace()  # the greeter's compositor runs already; the session starts the wrapper
    ds.SER.pump(3 * ds.SCALE)
    ds.typ("leandro"); ds.key("ret")
    ds.wait_for("desktop", ds.have("cosmic-panel"), 120 * ds.SCALE)
    ds.SER.pump(5 * ds.SCALE)
    ds.key("meta_l-t")
    ds.wait_for("terminal", ds.have("cosmic-term"), 60 * ds.SCALE)
    ds.SER.pump(4 * ds.SCALE)
    for run in range(1, max(1, REPEAT) + 1):
        if WLTRACE:
            ds.sh(f"wc -c < {COMP_LOG} > /tmp/comp-mark")
        ds.sh("rm -f /tmp/mame.log")  # an earlier run's lines must not answer for this one
        a0 = ds.wav_mark()
        ds.typ(f"LEANDROS_MAME_KEYLOG=1 {os.environ.get("MAME_ENV", "")} mame {ROM} -rompath / -str {SECS}{' ' + EXTRA if EXTRA else ''} 2>&1 | tee /tmp/mame.log"); ds.key("ret")
        ds.wait_for("mame-start", lambda: ds.count("mame") >= 1, 60 * ds.SCALE)
        # MAME's output is unbuffered, so the log shows wl_keyboard.enter at once. A key sent before it goes to the terminal.
        focus = ds.wait_for("mame-focus", lambda: FOCUS in ds.sh("cat /tmp/mame.log", 30), min(SECS, 20) * ds.SCALE, every=1)
        if not focus or run >= REPEAT:
            break
        ds.log(f"focus run {run}: the window got the keyboard")
        if not ds.wait_for("mame-exit", lambda: ds.count("mame") == 0, (SECS + 120) * ds.SCALE, every=5):
            break
        ds.SER.pump(2 * ds.SCALE)  # the terminal gets the keyboard back
    if not focus:
        ds.shot("mame-no-focus")  # which window is in front?
        if WLTRACE:  # the filter runs in the guest too: the serial line is slow
            raw = ds.sh(f"tail -c +$(($(cat /tmp/comp-mark) + 1)) {COMP_LOG} | grep -aE '{GUEST_FILTER}' | tail -n 200 | cut -c1-300", 120)
            trace = focus_trace(raw)
            open(f"{OUT}/focus-trace.txt", "w").write("\n".join(trace) + "\n")
    ds.SER.pump(1 * ds.SCALE)
    ds.key("5")
    ds.wait_for("mame-exit", lambda: ds.count("mame") == 0, (SECS + 120) * ds.SCALE, every=10)
    ds.wav_rms("desktop-mame", a0, ds.wav_mark())
    text = ds.sh("cat /tmp/mame.log", 30)
    open(f"{OUT}/mame.log", "w").write(text)
    res = check(text)
    if trace is not None:
        res["mame-wl-key"].update(lost_at=lost_at(trace), trace=trace[-8:])
    res["mame-audio"] = {"pass": ds.AUDIO["desktop-mame"]["loud_seconds"] >= 3, **ds.AUDIO["desktop-mame"]}
    if "--vt" in A:
        vt = ds.sh("cat /proc/vtstat", 30)
        m = re.search(r"^active (\d+)", vt, re.M)
        desk = int(m.group(1)) if m else 1
        tvt = 2 if desk == 1 else 1
        ds.sh(f"/bin/vttest chvt {tvt}", 30)
        ds.SER.pump(3 * ds.SCALE)
        ds.sh(f"(cd /; exec env {os.environ.get("MAME_ENV", "")} /bin/mame {ROM} -rompath / -str {SECS} </dev/null >/tmp/mame2.log 2>&1 &)", 30)
        a1 = ds.wav_mark()
        ds.SER.pump(min(SECS, 25) * ds.SCALE)
        ds.wav_rms("textvt-mame", a1, ds.wav_mark())
        res["mame-vt-audio"] = {"pass": ds.AUDIO["textvt-mame"]["loud_seconds"] >= 3, **ds.AUDIO["textvt-mame"],
                                "log": ds.sh("tail -n 3 /tmp/mame2.log", 30)[-300:]}
        l2 = ds.sh("cat /tmp/mame2.log", 30)
        if os.environ.get("MAMESESSION_INJECT_SETMODE_FAIL"):  # gate self-test: fake failing line
            l2 += "\n[mame] SET_MODE failed (injected)\n"
        bad = [x for x in l2.splitlines() if "SET_MODE failed" in x]
        res["mame-vt-setmode"] = {"pass": not bad, "errors": bad[:3]}
        ds.sh("killall mame; true", 30)
        ds.sh(f"/bin/vttest chvt {desk}", 30)
    res["steps"] = ds.STEPS
    res["focus_runs"] = run
    res["mame-single-run"]["pass"] &= ds.STEPS.get("mame-exit") is not None
    json.dump(res, open(f"{OUT}/analysis.json", "w"), indent=1)
    gates = ["mame-wayland", "mame-speed", "mame-single-run", "mame-wl-key", "mame-audio"] + (["mame-vt-audio", "mame-vt-setmode"] if "--vt" in A else [])
    ds.log("RESULT", json.dumps({k: res[k] for k in gates + ["keys"]}))
    ds.drv("stop", t=120)
    sys.exit(0 if all(res[k]["pass"] for k in gates) else 1)


if __name__ == "__main__":
    main()
