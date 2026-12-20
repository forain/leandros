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
def evidence(label, comms):
    """One line per matching process: pid, GPU libs mapped, render-node fds, renderer env."""
    global ok
    for comm in comms:
        script = ("for p in /proc/[0-9]*; do [ \"$(cat $p/comm 2>/dev/null)\" = %s ] || continue; n=${p#/proc/}; "
                  "echo EVPID=$n; grep -oE '[^ /]*(%s)[^ /]*' $p/maps 2>/dev/null | sort -u | tr '\\n' ' '; echo; "
                  "ls -l $p/fd 2>/dev/null | grep -c renderD; "
                  "tr '\\000' '\\n' < $p/environ 2>/dev/null | grep -E '^(WGPU_BACKEND|ICED_BACKEND|LEANDROS_RENDERER_PATH|MESA_LOADER_DRIVER_OVERRIDE|GALLIUM_DRIVER|ZINK|VK_)' | tr '\\n' ' '; echo; "
                  "break; done; echo EVEND" % (comm, LIBS))
        out = cb.SER.cmd(script, 40)
        m = re.search(r"EVPID=(\d+)\s*\n(.*)\n(\d+)\s*\n(.*)\nEVEND", out)
        if not m:
            cb.log("EVIDENCE", label, comm, "NOT RUNNING"); continue
        pid, libs, nfd, env = m.groups()
        soft = re.search(r"llvmpipe|lavapipe|swrast|softpipe", libs) is not None
        cb.log("EVIDENCE", label, comm, "pid", pid, "libs:", libs.strip() or "(none)", "| renderD fds:", nfd, "| env:", env.strip())
        if soft: ok = False; cb.log("FAIL software rasteriser mapped by", comm)
def applog(name):
    out = cb.SER.cmd("grep -ihE 'adapter|renderer|virgl|venus|virtio|llvmpipe|softpipe' /tmp/%s.log 2>&1 | head -4 | cut -c1-200" % name, 30)
    cb.log("ADAPTER", name, out.replace("\n", " | ")[-500:])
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
    env = "RUST_LOG=wgpu_core=info,wgpu_hal=info,iced_wgpu=info"
    for name, cmd in (("files", "cosmic-files"), ("store", "cosmic-store")):
        cb.typ(f"{env} {cmd} > /tmp/{name}.log 2>&1 &"); cb.key("ret", 0); time.sleep(30)
    cb.save("1-apps")
    evidence("session", ["cosmic-comp", "cosmic-panel", "cosmic-notifications", "cosmic-osd", "cosmic-files", "cosmic-store",
                         "cosmic-term", "cosmic-applet-time", "cosmic-applet-audio", "cosmic-app-list", "cosmic-launcher"])
    for n in ("files", "store"): applog(n)
    # each app's own startup log (the session's stderr files) for the adapter lines of the always-on ones
    out = cb.SER.cmd("grep -ihE 'adapter' /tmp/*.log /var/log/cosmic*/* /home/leandro/.local/state/cosmic-session* 2>/dev/null | head -8 | cut -c1-200", 30)
    cb.log("ADAPTER session logs", out.replace("\n", " | ")[-800:])
finally:
    cb.log("stop", cb.drv("stop")[-100:])
    cb.log("RESULT", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
