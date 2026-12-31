#!/usr/bin/env python3
"""cctermtest.py <arch> [tag]: the in-guest coding CLI inside cosmic-term, in a COSMIC session.

Boots --virgl, installs the CLI (/usr/sbin/claude-code-install + tmux in the Alpine root,
needs the VM's user-mode network), logs in as leandro on the greeter, opens cosmic-term with
Super+T and types everything through the virtual keyboard, exactly as a user does. Verdicts
come from files the typed commands write and from tmux capture-pane text (no screenshots):

  version   `claude --version` run in the terminal exits 0 and prints a version
  help      `claude --help` prints its usage text
  size      `stty size` in the terminal reports a real window (rows>=10, cols>=40)
  tui       the interactive startup screen renders (theme picker) in the terminal's pty,
            tmux client size (minus its status row) equals the terminal's `stty size` (TIOCGWINSZ reached the app)
  tui-key   Down (typed in cosmic-term) moves the selection cursor, Enter advances to the
            login-method screen (keys reach the app through the terminal's pty)
  exit      after killing the TUI the shell in cosmic-term answers again, and cosmic-term
            is still running (no panic/segv/wdog in the serial log)

Exit 0 iff every verdict passes. Output: $CCTERM_OUT (default /tmp/ccterm)/run-<tag>/.
"""
import os
import re
import subprocess
import sys
import time

os.environ.setdefault("LEANDROS_RUN_ID", "ccterm")
os.environ.setdefault("LEANDROS_QEMU_MEM", "8G")
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
DRV = os.path.join(HERE, "driver.py")
sys.path.insert(0, HERE)
os.chdir(REPO)
import driver  # noqa: E402

ARCH = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
TAG = sys.argv[2] if len(sys.argv) > 2 else f"cct-{ARCH}"
SCALE = driver.wait_scale(ARCH)
OUT = os.path.join(os.environ.get("CCTERM_OUT", "/tmp/ccterm"), f"run-{TAG}")
os.makedirs(OUT, exist_ok=True)
SER = None
VERDICT = {}
SOCK = "/tmp/cct.sock"
KEYMAP = {" ": "spc", "/": "slash", ".": "dot", "-": "minus", ">": "shift-dot",
          "&": "shift-7", "_": "shift-minus", "=": "equal"}


def log(*a):
    print(time.strftime("%H:%M:%S"), *a, flush=True)


def key(k):
    driver._monitor_send(f"sendkey {k}")
    time.sleep(0.25)


def typ(s):
    for ch in s:
        key(f"shift-{ch.lower()}" if ch.isupper() else KEYMAP.get(ch, ch))


def drv(*a, t=900):
    r = subprocess.run([sys.executable, DRV, *a], capture_output=True, text=True, errors="replace", timeout=t)
    log("driver", a[0], "rc", r.returncode, (r.stdout + r.stderr)[-200:])
    return r.returncode


def sh(c, t=60):
    r = driver.serial_run(c, timeout=t * SCALE, arch=ARCH, ser=SER)
    return r["output"]


def have(prefix):
    cmd = 'cat /proc/[0-9]*/cmdline 2>/dev/null | tr "\\0" "\\n"'
    return lambda: any(os.path.basename(l.strip()).startswith(prefix) for l in sh(cmd, 90).splitlines())


def wait_for(name, pred, timeout, every=5.0):
    t = time.time()
    while time.time() - t <= timeout:
        try:
            if pred():
                log(f"{name}: ready after {time.time() - t:.0f}s")
                return True
        except Exception as e:  # noqa: BLE001
            log(f"{name}: poll error {e}")
        SER.pump(every)
    log(f"{name}: NOT ready after {timeout:.0f}s")
    return False


def cat(path):
    return sh(f"cat {path} 2>/dev/null", 30)


def wait_text(path, pat, timeout):
    box = {}

    def f():
        box["t"] = cat(path)
        return re.search(pat, box["t"]) is not None
    wait_for(path, f, timeout)
    return box.get("t", "")


def verdict(name, ok, detail=""):
    VERDICT[name] = bool(ok)
    log(f"VERDICT {name}: {'PASS' if ok else 'FAIL'} {detail}")


def tmux(args):
    return sh(f"alpine-run tmux -S {SOCK} {args}", 60)


def screen():
    # the serial console shares the output: drop kernel log lines
    return "\n".join(l for l in tmux("capture-pane -p -t cc").splitlines()
                     if not re.match(r"\s*\[\s*\d+\.\d+\]", l))


def cursor(s):
    m = re.search(r"^\s*❯\s*(?:✔\s*)?(.+?)\s*$", s, re.M)
    return m.group(1) if m else None


def main():
    global SER
    log(f"cctermtest arch={ARCH} scale={SCALE}")
    if drv("start", ARCH, "--virgl") != 0:
        sys.exit("boot failed")
    if drv("login", "root", "root", str(int(60 * SCALE))) != 0:
        sys.exit("serial login failed")
    SER = driver._Serial()
    inst = sh("/usr/sbin/claude-code-install > /tmp/cci.log 2>&1; echo install_rc=$?; "
              "/usr/sbin/alpine-sysroot /opt/alpine tmux > /dev/null 2>&1; echo tmux_rc=$?", 1200)
    log(inst[-200:])
    if "install_rc=0" not in inst or "tmux_rc=0" not in inst:
        open(f"{OUT}/install.log", "w").write(inst + sh("tail -20 /tmp/cci.log", 30))
        sys.exit("install failed")
    sh("rm -f /tmp/cct-*", 30)

    wait_for("greeter", have("cosmic-greeter"), 120 * SCALE)
    SER.pump(3 * SCALE)
    typ("leandro"); key("ret")
    wait_for("desktop", have("cosmic-panel"), 180 * SCALE)
    SER.pump(5 * SCALE)
    key("meta_l-t")
    if not wait_for("terminal", have("cosmic-term"), 90 * SCALE):
        verdict("terminal", False)
        return
    SER.pump(6 * SCALE)

    # one typed command per line; each writes its evidence to /tmp
    typ("claude --version > /tmp/cct-ver.txt 2>&1 && echo cct_ok >> /tmp/cct-ver.txt"); key("ret")
    ver = wait_text("/tmp/cct-ver.txt", r"cct_ok", 90 * SCALE)
    verdict("version", re.search(r"\d+\.\d+\.\d+", ver) and "cct_ok" in ver, ver.strip()[-60:])
    typ("claude --help > /tmp/cct-help.txt 2>&1 && echo cct_ok >> /tmp/cct-help.txt"); key("ret")
    hlp = wait_text("/tmp/cct-help.txt", r"cct_ok", 90 * SCALE)
    verdict("help", re.search(r"Usage: claude", hlp) and "cct_ok" in hlp)
    typ("stty size > /tmp/cct-size.txt"); key("ret")
    sz = wait_text("/tmp/cct-size.txt", r"\d+ \d+", 60 * SCALE)
    m = re.search(r"(\d+) (\d+)", sz)
    rows, cols = (int(m.group(1)), int(m.group(2))) if m else (0, 0)
    verdict("size", rows >= 10 and cols >= 40, f"{rows}x{cols}")

    # the interactive screen, in the terminal's own pty (tmux hosts the CLI; its client is
    # the terminal's tty, so size and keys go cosmic-term pty -> tmux -> CLI)
    typ(f"alpine-run tmux -S {SOCK} new-session -s cc claude"); key("ret")
    ok = wait_for("tui", lambda: "Choose the text style" in screen(), 120 * SCALE)
    s1 = screen()
    open(f"{OUT}/screen1.txt", "w").write(s1)
    dm = re.findall(r"^(\d+) (\d+)$", tmux("display -p -t cc '#{window_width} #{window_height}'"), re.M)
    wh = dm[-1] if dm else ("0", "0")
    # tmux keeps one row of the client for its status line
    same = (int(wh[0]), int(wh[1]) + 1) == (cols, rows)
    verdict("tui", ok and "Dark mode" in s1 and same, f"tmux {wh} vs stty {cols}x{rows}")
    key("down")
    SER.pump(4 * SCALE)
    s2 = screen()
    open(f"{OUT}/screen2.txt", "w").write(s2)
    c1, c2 = cursor(s1), cursor(s2)
    moved = c1 is not None and c2 is not None and c1 != c2
    key("ret")
    t = time.time()
    s3 = ""
    while time.time() - t < 60 * SCALE and "Select login method" not in s3:
        SER.pump(3 * SCALE)
        s3 = screen()
    open(f"{OUT}/screen3.txt", "w").write(s3)
    verdict("tui-key", moved and "Select login method" in s3, f"cursor {c1!r} -> {c2!r}")

    tmux("kill-server")
    SER.pump(3 * SCALE)
    typ("echo cct_back > /tmp/cct-back.txt"); key("ret")
    back = wait_text("/tmp/cct-back.txt", r"cct_back", 60 * SCALE)
    alive = have("cosmic-term")()
    verdict("exit", "cct_back" in back and alive, f"term alive={alive}")


try:
    main()
finally:
    if SER:
        SER.close()  # `stop` reads the session log over the serial line
    drv("stop", t=120)
ok = bool(VERDICT) and all(VERDICT.values()) and len(VERDICT) >= 6
log("RESULT", VERDICT)
print(f"cctermtest {ARCH}: {'PASS' if ok else 'FAIL'} {sum(VERDICT.values())}/{len(VERDICT)}")
sys.exit(0 if ok else 1)
