#!/usr/bin/env python3
"""gpuevtest.py -- GPU evidence per COSMIC app on the virgl session: for the greeter (before login) and, after login,
notifications, osd, the panel applets, cosmic-files, cosmic-store and cosmic-term, print what each process actually maps
(Mesa gallium/virtio dri, Vulkan Venus ICD, EGL/GBM), whether it holds the render node, its renderer env, and the wgpu
adapter line from the app's own log (RUST_LOG=wgpu_core/wgpu_hal=info). Red when an app shows no GPU userspace at all
or a software rasteriser (llvmpipe/softpipe/lavapipe). GPUEV_NEGATIVE=1 adds a cosmic-files forced onto tiny-skia
and passes only if the suite goes red (negative control). Vanilla cosmic-applet-* (tiny-skia only) are listed, not failed.
    CS_REPO=<repo> CS_OUT=<dir> LEANDROS_RUN_ID=x LEANDROS_VNC_PORT=59xx python3 gpuevtest.py
"""
import os, re, sys, time
R = os.environ["CS_REPO"]
sys.path.insert(0, R + "/.claude/skills/run-leandros")
import importlib.util
spec = importlib.util.spec_from_file_location("cb", R + "/.claude/skills/run-leandros/coldstart-bench.py")
cb = importlib.util.module_from_spec(spec); spec.loader.exec_module(cb)
ok = True
LIBS = "virtio_gpu_dri|libgallium|vulkan_virtio|libvulkan|libEGL|libGLESv2|libgbm|zink|swrast|llvmpipe|lavapipe"
NEG = os.environ.get("GPUEV_NEGATIVE") == "1"   # negative control: one extra cosmic-files forced onto tiny-skia must turn the suite red
# Processes that draw. Every one needs: ICED_BACKEND=wgpu (not tiny-skia), a mapped GPU userspace (Mesa gallium/Venus/EGL/GBM),
# an open render node, and no software rasteriser. Known exception, listed and not failed: the vanilla cosmic-applet-* binaries
# (cosmic-applets builds libcosmic with tiny-skia only, same as main; docs/limitations.md).
DRAW = ["cosmic-comp", "cosmic-panel", "cosmic-notifications", "cosmic-osd", "cosmic-files", "cosmic-store", "cosmic-term"]
APPLET_EXC = re.compile(r"cosmic-applet|cosmic-app-list|cosmic-toplevel|cosmic-panel-button|status-area")
def evidence(label, want):
    """One line per cosmic process (matched on the full /proc/<pid>/cmdline, comm is cut at 15 chars; cmdline is read BEFORE
    maps so the scan stays well inside the serial timeout): pid, name, GPU libs mapped, render-node fds, renderer env."""
    global ok
    script = ("for p in /proc/[0-9]*; do n=${p#/proc/}; c=$(tr '\\000' ' ' < $p/cmdline 2>/dev/null | cut -c1-70); "
              "case $c in *cosmic*|*portal*) ;; *) continue;; esac; "
              "l=$(grep -oE '[^ /]*(%s)[^ /]*' $p/maps 2>/dev/null | sort -u | tr '\\n' ' '); "
              "r=$(ls -l $p/fd 2>/dev/null | grep -c 'dri/renderD'); "
              "e=$(tr '\\000' '\\n' < $p/environ 2>/dev/null | grep -e ^WGPU_BACKEND= -e ^ICED_BACKEND= -e ^LEANDROS_RENDERER_PATH= | tr '\\n' ' '); "
              "echo \"EV $n [$c] LIBS: ${l:-none} RN: $r ENV: $e\"; done; echo EVEND" % LIBS)
    out = cb.SER.cmd(script, 150)
    if "EVEND" not in out: ok = False; cb.log("FAIL process scan did not finish (serial timeout)", label)
    procs = []
    for line in out.splitlines():
        m = re.match(r"\s*EV (\d+) \[(.*?)\] LIBS: (.*?) RN: (\d+) ENV: (.*)", line)
        if not m: continue
        pid, cmd, libs, rn, env = m.groups()
        procs.append((pid, cmd.strip(), libs.strip(), int(rn), env))
        cb.log("EVIDENCE", label, "pid", pid, cmd.strip(), "| libs:", libs.strip(), "| render-node fds:", rn, "| env:", env.strip())
        if re.search(r"llvmpipe|lavapipe|swrast|softpipe", libs): ok = False; cb.log("FAIL software rasteriser mapped by", cmd)
    for w in want:
        # the real binary: its cmdline starts with the name (or /usr/bin/<name>, /bin/<name>), not a /bin/sh -c wrapper
        hits = [p for p in procs if re.match(r"(/\S*/)?%s(\s|$)" % re.escape(w), p[1])]
        if not hits: ok = False; cb.log("FAIL process not found for", label, w); continue
        for pid, cmd, libs, rn, env in hits:
            if "ICED_BACKEND=wgpu" not in env and w != "cosmic-comp": ok = False; cb.log("FAIL not on the wgpu backend:", w, pid, env)
            if not re.search(r"libgallium|virtio_gpu_dri|vulkan_virtio", libs): ok = False; cb.log("FAIL no GPU driver library mapped:", w, pid)
            if rn < 1: ok = False; cb.log("FAIL no render node open:", w, pid)
    for pid, cmd, libs, rn, env in procs:
        if APPLET_EXC.search(cmd) and not re.search(r"libgallium", libs):
            cb.log("KNOWN-EXCEPTION cpu-rendered applet (vanilla libcosmic tiny-skia):", cmd)
def applog(path):
    """The app's own wgpu/EGL log: adapter line must name a hardware stack, nothing may name tiny-skia/llvmpipe/softpipe."""
    global ok
    out = cb.SER.cmd("grep -iE 'adapter|renderer|llvmpipe|softpipe|lavapipe|tiny.skia|software' %s | head -8 | cut -c1-200; echo APPEND" % path, 30)
    lines = [l for l in out.splitlines() if l.strip() and "APPEND" not in l and "grep" not in l]
    for l in lines: cb.log("APPLOG", path, l.strip())
    blob = " ".join(lines)
    if re.search(r"llvmpipe|softpipe|lavapipe|tiny.skia|software", blob, re.I): ok = False; cb.log("FAIL software renderer named in", path)
    if not re.search(r"virgl|virtio|venus|zink|adapter", blob, re.I): ok = False; cb.log("FAIL no hardware adapter line in", path)
try:
    cb.log("start", cb.drv("start", os.environ.get("LEANDROS_TEST_ARCH", "aarch64"), "--virgl")[-200:].replace("\n", " | "))
    cb.log("login", cb.drv("login", "root", "root", timeout=240)[-80:].replace("\n", " | "))
    cb.SER = cb.Serial()
    time.sleep(100); cb.log("quiet", cb.settle_quiet(120))
    evidence("greeter", ["cosmic-greeter", "cosmic-comp"])
    for t in range(4):
        cb.click(830, 309); cb.key("ctrl-a"); cb.key("backspace")
        cb.typ("leandro"); time.sleep(2); cb.click(948, 309); time.sleep(2)
        cb.key("ret", 0); time.sleep(40)
        up = "cosmic-panel" in cb.SER.cmd("cat /proc/[0-9]*/comm", 30)
        cb.log("LOGIN try", t, up)
        if up: break
    if not up: ok = False
    cb.key("meta_l-t", 0); time.sleep(25)
    LOGENV = "RUST_LOG=info,wgpu_core=info,wgpu_hal=info"
    for cmd in ("cosmic-files", "cosmic-store"):
        cb.typ(f"{LOGENV} {cmd} > /tmp/gpuev-{cmd}.log 2>&1 &"); cb.key("ret", 0); time.sleep(35)
    if NEG:
        cb.typ(f"{LOGENV} ICED_BACKEND=tiny-skia cosmic-files > /tmp/gpuev-neg.log 2>&1 &"); cb.key("ret", 0); time.sleep(30)
    cb.save("1-apps")
    evidence("session", DRAW)
    applog("/tmp/gpuev-cosmic-files.log"); applog("/tmp/gpuev-cosmic-store.log")
    if NEG:
        # the forced-software cosmic-files is a second cosmic-files without ICED_BACKEND=wgpu: the per-process check must have flagged it
        cb.log("NEGATIVE CONTROL", "suite is", "RED as required" if not ok else "GREEN (control failed to trip)")
        ok = (not ok)
finally:
    cb.log("stop", cb.drv("stop")[-100:])
    cb.log("RESULT", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
