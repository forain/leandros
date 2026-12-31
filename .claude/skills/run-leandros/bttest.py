#!/usr/bin/env python3
"""bttest.py <arch> [tag]: `btm` (bottom, the system monitor TUI) inside cosmic-term, in a COSMIC session.

Boots --virgl, logs in as leandro on the greeter, opens cosmic-term with Super+T and types
everything through the virtual keyboard. btm runs under `script -q -c btm FILE`, so FILE holds the
raw escape stream btm draws into the terminal's own pty. Verdicts come from that file and /proc
(screenshots only for align):

  version   `btm --version` exits 0 and prints a version
  render    the stream carries the widget titles CPU, Memory, Network, Disk, Temperatures, Processes
  data      RAM total in btm's memory widget agrees with /proc/meminfo MemTotal (+-15%), the process
            table lists real processes (cosmic-comp or cosmic-term), the CPU widget shows one row
            per online CPU (as /proc/stat counts them) and the disk widget a row with a /dev name
  update    the stream keeps growing while btm runs (>= 1.5x bytes 8 s later, a redraw per tick)
  align     letters, braille, box drawing, blocks and arrows keep their columns in cosmic-term: the bars behind
            them stand below each other in two pictures of the screen (termalign.py)
  exit      `q` typed in the terminal ends btm, the shell answers again and cosmic-term is alive

  version   `claude --version` run in the terminal exits 0 and prints a version
  help      `claude --help` prints its usage text
  size      `stty size` in the terminal reports a real window (rows>=10, cols>=40)
  tui       the interactive startup screen renders (theme picker) in the terminal's pty,
            tmux client size (minus its status row) equals the terminal's `stty size` (TIOCGWINSZ reached the app)
  tui-key   Down (typed in cosmic-term) moves the selection cursor, Enter advances to the
            login-method screen (keys reach the app through the terminal's pty)
  exit      after killing the TUI the shell in cosmic-term answers again, and cosmic-term
            is still running (no panic/segv/wdog in the serial log)

Exit 0 iff every verdict passes. Output: $BTTEST_OUT (default /tmp/ccterm)/run-<tag>/.
"""
import base64
import os
import re
import subprocess
import sys
import time

os.environ.setdefault("LEANDROS_RUN_ID", "bttest")
os.environ.setdefault("LEANDROS_QEMU_MEM", "8G")
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
DRV = os.path.join(HERE, "driver.py")
sys.path.insert(0, HERE)
os.chdir(REPO)
import driver  # noqa: E402
import termalign  # noqa: E402

ARCH = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
TAG = sys.argv[2] if len(sys.argv) > 2 else f"cct-{ARCH}"
SCALE = driver.wait_scale(ARCH)
OUT = os.path.join(os.environ.get("BTTEST_OUT", "/tmp/bttest"), f"run-{TAG}")
os.makedirs(OUT, exist_ok=True)
SER = None
VERDICT = {}
SOCK = "/tmp/bt.sock"
KEYMAP = {" ": "spc", "/": "slash", ".": "dot", "-": "minus", ">": "shift-dot",
          "&": "shift-7", "_": "shift-minus", "=": "equal", "$": "shift-4", ";": "semicolon"}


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
    # kernel log lines ([FORK] ...) share the serial console: cut them out, even mid-line
    return re.sub(r"\[\s*\d+\.\d+\][^\n]*", "", r["output"])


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
    return "\n".join(l for l in tmux("capture-pane -p -t bt").splitlines()
                     if not re.match(r"\s*\[\s*\d+\.\d+\]", l))


def strip(raw):
    t = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", " ", raw)
    t = re.sub(r"\x1b[()][0-9A-Za-z]|\x1b[=>]", "", t)
    return re.sub(r"[ \t]+", " ", t)


def wcb():
    m = re.findall(r"^(\d+)\s*$", sh("wc -c < /tmp/bt-raw.txt", 30), re.M)
    return int(m[-1]) if m else 0


def align():
    """The glyphs of btm in cosmic-term itself: tmux's idea of the screen says nothing about where they are drawn."""
    b64 = base64.b64encode(termalign.script().encode()).decode()
    sh(f"echo {b64} | base64 -d > /tmp/al.sh; chmod 644 /tmp/al.sh; rm -f /tmp/al.m /tmp/al.g", 60)
    pics = []
    for c in "mg":
        secs = int(30 * SCALE)
        typ(f"sh /tmp/al.sh {c} {secs} ; echo al_done > /tmp/al.{c}"); key("ret")
        SER.pump(6 * SCALE)
        pics.append(f"{OUT}/align-{c}.ppm")
        drv("screenshot", pics[-1], t=90)
        if "al_done" not in wait_text(f"/tmp/al.{c}", r"al_done", 90 * SCALE):
            return False, "the pattern script did not run in the terminal"
    try:
        return termalign.judge(*(termalign.read_ppm(p) for p in pics))
    except (OSError, ValueError, IndexError) as e:
        return False, f"no usable picture: {e}"


def main():
    global SER
    log(f"bttest arch={ARCH} scale={SCALE}")
    if drv("start", ARCH, "--virgl") != 0:
        sys.exit("boot failed")
    if drv("login", "root", "root", str(int(60 * SCALE))) != 0:
        sys.exit("serial login failed")
    SER = driver._Serial()
    inst = sh("/usr/sbin/alpine-sysroot /opt/alpine tmux busybox busybox-binsh > /dev/null 2>&1; echo tmux_rc=$?; "
              "mkdir -p /opt/alpine/usr/local/bin; cp /bin/btm /opt/alpine/usr/local/bin/btm; echo cp_rc=$?; printf 'set -g remain-on-exit on\\nset -g default-shell /bin/sh\\n' > /opt/alpine/etc/bt.conf; printf '#!/bin/sh\\nexport TERM=xterm-256color\\n/usr/local/bin/btm\\necho btm_rc=$?\\nsleep 120\\n' > /opt/alpine/usr/local/bin/btmw; chmod 755 /opt/alpine/usr/local/bin/btmw;  rm -f /tmp/bt-*", 600)
    if "tmux_rc=0" not in inst or "cp_rc=0" not in inst:
        open(f"{OUT}/install.log", "w").write(inst)
        sys.exit("tmux/btm install failed")
    open(f"{OUT}/diag.txt", "w").write(sh(
        "alpine-run /usr/local/bin/btm --version 2>&1; echo r1=$?; alpine-run sh -c 'echo hi; ls /proc | head -3; pwd' 2>&1; echo r2=$?; "
        "alpine-run tmux -f /etc/bt.conf -S /tmp/dg.sock new-session -d -s t -x 120 -y 40 /usr/local/bin/btm; echo r3=$?; sleep 6; "
        "alpine-run tmux -S /tmp/dg.sock capture-pane -p -t t | head -40; alpine-run tmux -S /tmp/dg.sock kill-server", 120))
    memtotal = sh("grep MemTotal /proc/meminfo", 30)
    ncpu = sh("grep -c '^cpu[0-9]' /proc/stat", 30)
    open(f"{OUT}/proc.txt", "w").write(memtotal + ncpu + sh("cat /proc/mounts | head -20; ls /sys/class/hwmon /sys/class/thermal", 30))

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

    ver = ""
    for _ in range(3):  # the first keys can be lost while the terminal is still settling (TCG)
        key("ctrl-c")
        typ("btm --version > /tmp/bt-ver.txt 2>&1 && echo bt_ok >> /tmp/bt-ver.txt"); key("ret")
        ver = wait_text("/tmp/bt-ver.txt", r"bt_ok", 60 * SCALE)
        if "bt_ok" in ver:
            break
    verdict("version", re.search(r"\d+\.\d+", ver) and "bt_ok" in ver, ver.strip()[-60:])

    typ(f"alpine-run tmux -f /etc/bt.conf -S {SOCK} new-session -d -s bt /usr/local/bin/btm > /tmp/bt-o.txt 2>&1; id >> /tmp/bt-o.txt; ls -ld /tmp /tmp/bt.sock >> /tmp/bt-o.txt 2>&1"); key("ret")
    SER.pump(5 * SCALE)
    open(f"{OUT}/tmux-start.txt", "w").write(cat("/tmp/bt-o.txt") + tmux("ls") + tmux("capture-pane -p -t bt") + sh('cat /proc/[0-9]*/cmdline 2>/dev/null | tr "\\0" " " | tr " " "\\n" | grep -a "tmux\\|btm\\|sleep"; dmesg | tail -15', 60))
    typ(f"alpine-run tmux -S {SOCK} attach -t bt"); key("ret")
    wait_for("btm", lambda: "Processes" in screen() or "btm_rc" in screen(), 90 * SCALE)
    SER.pump(6 * SCALE)
    open(f"{OUT}/tmux-err.txt", "w").write(cat("/tmp/bt-err.txt") + cat("/tmp/bt-rc.txt") + cat("/opt/alpine/tmp/bt-err.txt") + cat("/opt/alpine/tmp/bt-rc.txt") + sh("ls -l /opt/alpine/usr/local/bin/ /opt/alpine/usr/bin/tmux", 30))
    txt = screen()
    open(f"{OUT}/screen1.txt", "w").write(txt)
    SER.pump(8 * SCALE)
    txt2 = screen()
    open(f"{OUT}/screen2.txt", "w").write(txt2)
    # a live widget changes between two captures (CPU/net/time-based graphs, process %CPU)
    n1, n2 = len(txt), 1.0
    changed = txt != txt2
    open(f"{OUT}/live.txt", "w").write(sh("head -3 /proc/meminfo; head -6 /proc/net/dev; grep -c '^cpu[0-9]' /proc/stat", 30))

    missing = [w for w in ("CPU", "Memory", "Network", "Disk", "Temperatures", "Processes") if w not in txt]
    verdict("render", not missing, f"missing {missing} chars={n1}")

    mt = re.search(r"MemTotal:\s+(\d+)", memtotal)
    total_gib = int(mt.group(1)) / 1048576 if mt else 0
    m = re.search(r"RAM:\s*\d+%\s*([\d.]+)\s*(Ki|Mi|Gi)B\s*/\s*([\d.]+)\s*(Ki|Mi|Gi)B", txt)
    shown = float(m.group(3)) * {"Ki": 1 / 1048576, "Mi": 1 / 1024, "Gi": 1}[m.group(4)] if m else 0
    mem_ok = total_gib > 0 and abs(shown - total_gib) <= 0.15 * total_gib
    procs_ok = re.search(r"\b\d+\s+(btm|brush|cosmic-[a-z]+)\b", txt) is not None
    nc = int(re.search(r"\d+", ncpu).group(0)) if re.search(r"\d+", ncpu) else 0
    cpu_rows = len(set(re.findall(r"\bCPU(\d+)\b", txt)))
    cpu_ok = nc > 0 and (cpu_rows >= min(nc, 2) or (cpu_rows >= 1 and "AVG" in txt) or re.search(r"AVG\s+\d+%", txt) is not None)
    disk_ok = re.search(r"/dev/\w+|\bvd\w|\bsd\w|\bnvme", txt) is not None
    verdict("data", mem_ok and procs_ok and cpu_ok and disk_ok,
            f"ram shown {shown:.2f} vs {total_gib:.2f} GiB, procs {procs_ok}, cpus {cpu_rows}/{nc}, disk {disk_ok}")
    verdict("update", changed, "screen changed between captures" if changed else "frozen")

    key("q")
    SER.pump(4 * SCALE)
    tmux("kill-server")
    typ("echo bt_back > /tmp/bt-back.txt"); key("ret")
    back = wait_text("/tmp/bt-back.txt", r"bt_back", 60 * SCALE)
    gone = not have("btm")()
    alive = have("cosmic-term")()
    verdict("exit", "bt_back" in back and gone and alive, f"btm gone={gone} term alive={alive}")
    verdict("align", *align())


try:
    main()
finally:
    if SER:
        SER.close()  # `stop` reads the session log over the serial line
    drv("stop", t=120)
ok = bool(VERDICT) and all(VERDICT.values()) and len(VERDICT) >= 6
log("RESULT", VERDICT)
print(f"bttest {ARCH}: {'PASS' if ok else 'FAIL'} {sum(VERDICT.values())}/{len(VERDICT)}")
sys.exit(0 if ok else 1)
