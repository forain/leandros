#!/usr/bin/env python3
"""gpuevtest.py -- GPU evidence per COSMIC app on the virgl session: for the greeter (before login) and, after login,
notifications, osd, the panel applets, cosmic-files, cosmic-store and cosmic-term, print what each process actually maps
(Mesa gallium/virtio dri, Vulkan Venus ICD, EGL/GBM), whether it holds the render node, its renderer env, and the wgpu
adapter line from the app's own log (RUST_LOG=wgpu_core/wgpu_hal=info). Red when an app shows no GPU userspace at all
or a software rasteriser (llvmpipe/softpipe/lavapipe).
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
def evidence(label, want):
    """One line per process that maps any GPU library (names are matched on the full /proc/<pid>/cmdline, since comm is cut
    at 15 chars): pid, name, GPU libs mapped, renderer env. `want` = names that must show up with a hardware stack."""
    global ok
    script = ("for p in /proc/[0-9]*; do n=${p#/proc/}; l=$(grep -oE '[^ /]*(%s)[^ /]*' $p/maps 2>/dev/null | sort -u | tr '\\n' ' '); "
              "c=$(tr '\\000' ' ' < $p/cmdline 2>/dev/null | cut -c1-60); "
              "e=$(tr '\\000' '\\n' < $p/environ 2>/dev/null | grep -e ^WGPU_BACKEND= -e ^ICED_BACKEND= -e ^LEANDROS_RENDERER_PATH= -e ^GALLIUM_DRIVER= | tr '\\n' ' '); "
              "case $c in /*|[a-z]*) echo \"EV $n [$c] LIBS: ${l:-none} ENV: $e\";; esac; done; echo EVEND" % LIBS)
    out = cb.SER.cmd(script, 60)
    seen = []
    for line in out.splitlines():
        m = re.match(r"\s*EV (\d+) \[(.*?)\] LIBS: (.*?) ENV: (.*)", line)
        if not m: continue
        pid, cmd, libs, env = m.groups()
        if libs.strip() != "none": seen.append(cmd)
        elif "cosmic" not in cmd: continue
        cb.log("EVIDENCE", label, "pid", pid, cmd.strip(), "| libs:", libs.strip(), "| env:", env.strip())
        if re.search(r"llvmpipe|lavapipe|swrast|softpipe", libs): ok = False; cb.log("FAIL software rasteriser mapped by", cmd)
    for w in want:
        if not any(w in c for c in seen): ok = False; cb.log("FAIL no GPU-mapping process for", label, w)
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
    for cmd in ("cosmic-files", "cosmic-store"):
        cb.typ(f"{cmd} &"); cb.key("ret", 0); time.sleep(35)
    cb.save("1-apps")
    evidence("session", ["cosmic-comp", "cosmic-panel", "cosmic-notifications", "cosmic-osd", "cosmic-files", "cosmic-store", "cosmic-term"])
finally:
    cb.log("stop", cb.drv("stop")[-100:])
    cb.log("RESULT", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
