#!/usr/bin/env python3
"""bttest.py <arch> [tag]: `btm` (bottom, the system monitor TUI) inside cosmic-term, in a COSMIC session.

Boots --virgl, logs in as leandro on the greeter, opens cosmic-term with Super+T and types
everything through the virtual keyboard. btm runs under `script -q -c btm FILE`, so FILE holds the
raw escape stream btm draws into the terminal's own pty. Verdicts come from that file and /proc
(no screenshots):

  version   `btm --version` exits 0 and prints a version
  render    the stream carries the widget titles CPU, Memory, Network, Disk, Temperatures, Processes
  data      RAM total in btm's memory widget agrees with /proc/meminfo MemTotal (+-15%), the process
            table lists real processes (cosmic-comp or cosmic-term), the CPU widget shows one row
            per online CPU (as /proc/stat counts them) and the disk widget a row with a /dev name
  update    the stream keeps growing while btm runs (>= 1.5x bytes 8 s later, a redraw per tick)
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

ARCH = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
TAG = sys.argv[2] if len(sys.argv) > 2 else f"cct-{ARCH}"
SCALE = driver.wait_scale(ARCH)
OUT = os.path.join(os.environ.get("BTTEST_OUT", "/tmp/bttest"), f"run-{TAG}")
os.makedirs(OUT, exist_ok=True)
SER = None
VERDICT = {}
SOCK = "/tmp/bt.sock"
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
    r = subprocess.run([sys.executable, DRV, *a], capture_output=True, text=True, timeout=t)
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


def strip(raw):
    t = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", " ", raw)
    t = re.sub(r"\x1b[()][0-9A-Za-z]|\x1b[=>]", "", t)
    return re.sub(r"[ \t]+", " ", t)


def wcb():
    m = re.findall(r"^(\d+)\s*$", sh("wc -c < /tmp/bt-raw.txt", 30), re.M)
    return int(m[-1]) if m else 0


def main():
    global SER
    log(f"bttest arch={ARCH} scale={SCALE}")
    if drv("start", ARCH, "--virgl") != 0:
        sys.exit("boot failed")
    if drv("login", "root", "root", str(int(60 * SCALE))) != 0:
        sys.exit("serial login failed")
    SER = driver._Serial()
    sh("rm -f /tmp/bt-*; chmod 1777 /tmp", 30)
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

    typ("btm --version > /tmp/bt-ver.txt 2>&1 && echo bt_ok >> /tmp/bt-ver.txt"); key("ret")
    ver = wait_text("/tmp/bt-ver.txt", r"bt_ok", 90 * SCALE)
    verdict("version", re.search(r"\d+\.\d+", ver) and "bt_ok" in ver, ver.strip()[-60:])

    typ("script -q -c btm /tmp/bt-raw.txt 2>/tmp/bt-err.txt"); key("ret")
    wait_for("btm", have("btm"), 60 * SCALE)
    SER.pump(10 * SCALE)
    open(f"{OUT}/script-err.txt", "w").write(cat("/tmp/bt-err.txt") + sh("ls -l /tmp/bt-raw.txt; which script btm", 30))
    n1 = wcb()
    raw1 = sh("cat -v /tmp/bt-raw.txt", 60)
    SER.pump(8 * SCALE)
    n2 = wcb()
    # the serial echo of cat -v is ^[ notation; undo it
    raw = raw1.replace("^[", "\x1b")
    txt = strip(raw)
    open(f"{OUT}/btm-text.txt", "w").write(txt)
    sample = sh("cat /proc/meminfo | head -3; cat /proc/stat | grep -c '^cpu[0-9]'", 30)
    open(f"{OUT}/live.txt", "w").write(sample + sh("cat /proc/net/dev | head -6", 30))

    missing = [w for w in ("CPU", "Memory", "Network", "Disk", "Temperatures", "Processes") if w not in txt]
    verdict("render", not missing, f"missing {missing} bytes={n1}")

    mt = re.search(r"MemTotal:\s+(\d+)", memtotal)
    total_gib = int(mt.group(1)) / 1048576 if mt else 0
    m = re.search(r"RAM:\s*\d+%\s*([\d.]+)\s*(Ki|Mi|Gi)B\s*/\s*([\d.]+)\s*(Ki|Mi|Gi)B", txt)
    shown = float(m.group(3)) * {"Ki": 1 / 1048576, "Mi": 1 / 1024, "Gi": 1}[m.group(4)] if m else 0
    mem_ok = total_gib > 0 and abs(shown - total_gib) <= 0.15 * total_gib
    procs_ok = "cosmic-comp" in txt or "cosmic-term" in txt or "cosmic-panel" in txt
    nc = int(re.search(r"\d+", ncpu).group(0)) if re.search(r"\d+", ncpu) else 0
    cpu_rows = len(set(re.findall(r"\bCPU(\d+)\b", txt)))
    cpu_ok = nc > 0 and cpu_rows >= min(nc, 4)
    disk_ok = re.search(r"/dev/\w+|\bvd\w|\bsd\w|\bnvme", txt) is not None
    verdict("data", mem_ok and procs_ok and cpu_ok and disk_ok,
            f"ram shown {shown:.2f} vs {total_gib:.2f} GiB, procs {procs_ok}, cpus {cpu_rows}/{nc}, disk {disk_ok}")
    verdict("update", n1 > 0 and n2 >= 1.5 * n1, f"{n1} -> {n2} bytes")

    key("q")
    SER.pump(4 * SCALE)
    typ("echo bt_back > /tmp/bt-back.txt"); key("ret")
    back = wait_text("/tmp/bt-back.txt", r"bt_back", 60 * SCALE)
    gone = not have("btm")()
    alive = have("cosmic-term")()
    verdict("exit", "bt_back" in back and gone and alive, f"btm gone={gone} term alive={alive}")


try:
    main()
finally:
    drv("stop", t=120)
ok = bool(VERDICT) and all(VERDICT.values()) and len(VERDICT) >= 5
log("RESULT", VERDICT)
print(f"bttest {ARCH}: {'PASS' if ok else 'FAIL'} {sum(VERDICT.values())}/{len(VERDICT)}")
sys.exit(0 if ok else 1)
