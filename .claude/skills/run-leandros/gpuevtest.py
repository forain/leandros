#!/usr/bin/env python3
"""gpuevtest.py -- proof, per process, that the COSMIC desktop is drawn by the GPU (virgl or Venus session).

Boots --virgl, checks the greeter, logs in as leandro, starts cosmic-files, cosmic-store and cosmic-term with the
session's own environment (taken from cosmic-panel), sends one notification (cosmic-notifications opens its GPU
context with its first window) and checks every process in DRAW. A process passes only if all of these hold:
  running   its command line is found (a missing process is a FAIL, with that reason)
  backend   ICED_BACKEND=wgpu in its environment (cosmic-comp and cosmic-panel draw with smithay: not asked)
  driver    a hardware-capable Mesa driver is mapped (libgallium / Venus ICD) and no software one (swrast, lavapipe)
  node      an open DRM node: a render node; for the compositor the card node counts too (KMS renders through it).
            Mesa's software path opens none, so this is what tells virgl from softpipe inside the same libgallium
  adapter   the renderer name the process itself logged is virgl/Venus/zink and no software rasteriser
            (all but cosmic-comp and cosmic-term, which log none; for the compositor gpu-env's probed GL_RENDERER is read)
The guest writes the scan to a file; it is read back in numbered lines and re-read until complete, because the serial
console loses and interleaves lines. cosmic-applet-* are tiny-skia only (as upstream builds them): listed, not failed.

GPUEV_NEGATIVE=1 adds one cosmic-files forced onto tiny-skia. The run then passes only if every check above is green
AND that one process is red for being on the CPU: a desktop that is red for another reason fails the control.
    CS_REPO=<repo> CS_OUT=<dir> LEANDROS_RUN_ID=x LEANDROS_VNC_PORT=59xx python3 gpuevtest.py
"""
import importlib.util
import os
import re
import sys
import time

R = os.environ["CS_REPO"]
SK = R + "/.claude/skills/run-leandros"
sys.path.insert(0, SK)
spec = importlib.util.spec_from_file_location("cb", SK + "/coldstart-bench.py")
cb = importlib.util.module_from_spec(spec); spec.loader.exec_module(cb)
driver, log = cb.driver, cb.log

ARCH = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
SCALE = driver.wait_scale(ARCH)
NEG = os.environ.get("GPUEV_NEGATIVE") == "1"
HW = re.compile(r"virgl|venus|zink", re.I)
SW = re.compile(r"llvmpipe|softpipe|lavapipe|libvulkan_lvp|swrast|tiny.?skia", re.I)
DRIVER_LIB = re.compile(r"libgallium|virtio_gpu_dri|vulkan_virtio")
SMITHAY = ("cosmic-comp", "cosmic-panel")           # no iced renderer of their own
NO_ADAPTER_LOG = ("cosmic-term",)
GREETER = ["cosmic-comp", "cosmic-greeter-login"]
SESSION = ["cosmic-comp", "cosmic-panel", "cosmic-notifications", "cosmic-osd", "cosmic-files", "cosmic-store", "cosmic-term"]
NEG_ARG = "/tmp/gpuev-neg"                          # tells the forced-software cosmic-files from the real one
APPLET = re.compile(r"cosmic-applet|cosmic-app-list|cosmic-panel-button")

# No sed/awk/setsid in the image: tr, cut, grep, ls and shell built-ins only.
GUEST = r"""
D=/tmp/gpuev; mkdir -p $D; chmod 1777 $D
case $1 in
up) for p in /proc/[0-9]*; do c=$(tr '\000' ' ' < $p/cmdline 2>/dev/null); c=${c%% *}; [ "${c##*/}" = "$2" ] && exit 0; done; exit 1;;
scan)
  { for p in /proc/[0-9]*; do
      c=$(tr '\000' ' ' < $p/cmdline 2>/dev/null | cut -c1-90)
      case $c in /bin/sh*|brush*|su\ *) continue;; *cosmic-*) ;; *) continue;; esac
      l=$(grep -oE '[^ /]*(libgallium|virtio_gpu_dri|libvulkan|libEGL|swrast|llvmpipe|lavapipe)[^ /]*' $p/maps 2>/dev/null | sort -u | tr '\n' ' ')
      n=$(ls -l $p/fd 2>/dev/null | grep -o '/dev/dri/.*' | sort | uniq -c | tr -s '\n ' ' ')
      b=$(tr '\000' '\n' < $p/environ 2>/dev/null | grep '^ICED_BACKEND=')
      echo "P|${p#/proc/}|$c|$l|$n|$b"
    done
    grep -a 'GL_RENDERER=' /var/log/greetd.log | tail -n 1 | while IFS= read -r x; do echo "L|cosmic-comp|$x"; done
    grep -a 'name: "' /var/log/greetd.log | cut -c1-330 | tail -n 40 | while IFS= read -r x; do echo "L|greetd|$x"; done
    grep -a cosmic-panel /var/log/greetd.log | grep -ao 'GL Renderer.*' | cut -c1-160 | tail -n 2 | while IFS= read -r x; do echo "L|cosmic-panel|$x"; done
    for a in files store; do [ -f $D/$a.log ] && grep -a 'name: "' $D/$a.log | cut -c1-200 | head -n 3 | while IFS= read -r x; do echo "L|cosmic-$a|$x"; done; done
  } > $D/raw 2>/dev/null
  i=0; while IFS= read -r x; do i=$((i+1)); echo "EV$i|$x|END"; done < $D/raw > $D/scan; echo "EVCOUNT=$i=";;
apps)
  for p in /proc/[0-9]*; do c=$(tr '\000' ' ' < $p/cmdline 2>/dev/null); case $c in "cosmic-panel ") P=$p;; esac; done
  [ -n "$P" ] || { echo "no cosmic-panel"; exit 1; }
  while IFS= read -r -d '' kv; do case $kv in [A-Za-z_]*=*) export "$kv";; esac; done < $P/environ
  export RUST_LOG=info
  cosmic-files > $D/files.log 2>&1 < /dev/null &
  cosmic-store > $D/store.log 2>&1 < /dev/null &
  cosmic-term > $D/term.log 2>&1 < /dev/null &
  [ "$2" = neg ] && { mkdir -p /tmp/gpuev-neg; ICED_BACKEND=tiny-skia cosmic-files /tmp/gpuev-neg > $D/neg.log 2>&1 < /dev/null & }
  notify-send gpuev 'GPU evidence'; echo "notify rc=$?";;
esac
"""

ser = None
results = []       # (label, process, [reasons it is red])


def sh(c, t=60):
    return driver.serial_run(c, timeout=t * SCALE, arch=ARCH, ser=ser)


def wait_up(name, t):
    t0 = time.time()
    while time.time() - t0 < t * SCALE:
        if sh(f"brush /tmp/gpuev.sh up {name}")["rc"] == 0:
            return round(time.time() - t0, 1)
        time.sleep(1)
    return None


def scan():
    """Run the guest scan and read it back complete: (processes, {process: [renderer lines]}), or None."""
    out = sh("brush /tmp/gpuev.sh scan", 150)["output"]
    m = re.search(r"EVCOUNT=(\d+)=", out)
    if not m:
        return None
    n, got = int(m.group(1)), {}
    for _ in range(6):
        miss = [i for i in range(1, n + 1) if i not in got]
        if not miss:
            break
        for a in sorted({(i - 1) // 10 for i in miss}):
            o = sh(f"head -n {a * 10 + 10} /tmp/gpuev/scan | tail -n +{a * 10 + 1}", 30)["output"]
            for g in re.finditer(r"EV(\d+)\|(.*?)\|END", o.replace("\r", "")):
                got[int(g.group(1))] = g.group(2)
    if len(got) < n:
        log(f"scan read back incomplete: {len(got)} of {n} lines")
        return None
    procs, lines = [], {}
    for i in range(1, n + 1):
        f = got[i].split("|")
        if f[0] == "P" and len(f) >= 6:
            procs.append(dict(pid=f[1], cmd=f[2].strip(), libs=f[3].strip(), nodes=f[4].strip(), env=f[5]))
        elif f[0] == "L":
            text = "|".join(f[2:])
            who = f[1]
            if who == "greetd":      # cosmic-session prefixes its children; the greeter's own lines carry no name
                w = re.search(r"cosmic-[a-z-]+", text)
                who = w.group(0) if w else "cosmic-greeter-login"
            lines.setdefault(who, []).append(text)
    return procs, lines


def is_neg(p):
    return NEG_ARG in p["cmd"]


def judge(name, p, lines):
    why = []
    if name not in SMITHAY and "ICED_BACKEND=wgpu" not in p["env"]:
        why.append("CPU backend (%s)" % (p["env"] or "ICED_BACKEND unset"))
    if not DRIVER_LIB.search(p["libs"]):
        why.append("no GPU driver mapped")
    if SW.search(p["libs"]):
        why.append("software rasteriser mapped")
    if not re.search(r"/dev/dri/(renderD|card)" if name == "cosmic-comp" else r"/dev/dri/renderD", p["nodes"]):
        why.append("no DRM node open")
    if not is_neg(p) and name not in NO_ADAPTER_LOG:
        ll = lines.get(name, [])
        if not any(HW.search(x) for x in ll):
            why.append("its log names no hardware renderer")
        if any(SW.search(x) for x in ll):
            why.append("its log names a software renderer")
    return why


def evaluate(want, data):
    """[(process, reasons, detail)] for every wanted process; a missing one is red."""
    procs, lines = data
    out = []
    for w in want:
        hits = [p for p in procs if os.path.basename(p["cmd"].split(" ")[0]) == w and not is_neg(p)]
        if not hits:
            out.append((w, ["process not running"], ""))
        for p in hits:
            rl = [x for x in lines.get(w, []) if HW.search(x) or SW.search(x)]
            m = re.search(r"(?:name: |GL_RENDERER=|GL Renderer).*", rl[-1]) if rl else None
            out.append((w, judge(w, p, lines),
                        f"pid {p['pid']} libs [{p['libs']}] nodes [{p['nodes']}] {p['env']} adapter [{m.group(0)[:90] if m else '-'}]"))
    return out


def check(label, want, t):
    """Scan until everything wanted is green or the time is up (a context opens a moment after the process starts)."""
    t0, ev, data = time.time(), None, None
    while True:
        data = scan() or data
        if data:
            ev = evaluate(want, data)
            if not any(why for _, why, _ in ev):
                break
        if time.time() - t0 > t * SCALE:
            break
        time.sleep(3)
    if ev is None:
        results.append((label, "scan", ["the process scan never came back complete"]))
        log("FAIL", label, "the process scan never came back complete")
        return None
    for w, why, detail in ev:
        results.append((label, w, why))
        log("FAIL" if why else "PASS", label, w, "| " + "; ".join(why) if why else "", detail)
    for p in data[0]:
        if APPLET.search(p["cmd"]) and not DRIVER_LIB.search(p["libs"]):
            log("KNOWN-EXCEPTION tiny-skia-only applet:", p["cmd"])
    return data


def host_reason(text):
    """gpu-env's own verdict when the host GL cannot carry wgpu (GLES below 3.1 or no storage buffers), or None: it then starts
    the apps on the CPU and every one of them is red for that single reason."""
    m = re.findall(r"gpu-env: \S+ GLES (\S+) SSBO blocks (vs=\d+ fs=\d+) wgpu=0\b", text)
    return m and ("host GL is GLES %s, SSBO blocks %s: wgpu needs GLES 3.1 with storage buffers, so gpu-env put the apps on the CPU. "
                  "This host needs another QEMU (macOS: scripts/mac-qemu-gpu/build.sh --angle-vulkan)" % m[-1]) or None


ok, reason = False, None
try:
    log("start", cb.drv("start", ARCH, "--virgl")[-120:].replace("\n", " | "))
    log("login", cb.drv("login", "root", "root", timeout=900)[-60:].replace("\n", " | "))
    ser = driver._Serial()
    import base64
    b = base64.b64encode(GUEST.encode()).decode()
    r = sh(f"echo {b} | base64 -d > /tmp/gpuev.sh; chmod 644 /tmp/gpuev.sh; wc -c < /tmp/gpuev.sh", 60)
    if str(len(GUEST.encode())) not in r["output"]:
        raise RuntimeError("guest script did not arrive: " + r["output"][-200:])
    log("greeter up after", wait_up("cosmic-greeter-login", 180))
    check("greeter", GREETER, 90)
    up = None
    for t in range(4):
        cb.click(830, 309); cb.key("ctrl-a"); cb.key("backspace")
        cb.typ("leandro"); time.sleep(1); cb.click(948, 309); time.sleep(1)
        cb.key("ret", 0)
        up = wait_up("cosmic-panel", 60)
        log("LOGIN try", t, "panel after", up)
        if up is not None:
            break
    wait_up("cosmic-osd", 60)
    r = sh(f"su leandro -c 'brush /tmp/gpuev.sh apps {'neg' if NEG else ''}'", 60)
    log("apps rc", r["rc"], r["output"].strip()[-120:])
    data = check("session", SESSION, 120)
    cb.save("1-apps")
    red = [x for x in results if x[2]]
    if red:
        reason = host_reason(sh("grep -a 'wgpu=' /var/log/greetd.log", 30)["output"])
    ok = not red and bool(results)
    if NEG:
        neg = [p for p in (data or ([], {}))[0] if is_neg(p)]
        why = judge("cosmic-files", neg[0], {}) if neg else []
        # red for the right reason: the CPU backend, and nothing of the GPU open
        tripped = any(w.startswith("CPU backend") for w in why) and "no DRM node open" in why
        log("NEGATIVE CONTROL forced tiny-skia cosmic-files:", "; ".join(why) if neg else "not running")
        log("NEGATIVE CONTROL", "red only because of it" if ok and tripped else
            "FAILED: " + ("not caught" if ok else "other checks are red too: " + ", ".join(f"{a} {b}" for a, b, _ in red)))
        ok = ok and tripped
except Exception as e:  # noqa: BLE001
    ok = False
    log("FAIL exception", repr(e))
finally:
    if ser:
        ser.close()  # `stop` reads the session log over the serial line
    log("stop", cb.drv("stop")[-60:].strip())
    if reason and not ok:
        log("REASON", reason)
    log("RESULT", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
