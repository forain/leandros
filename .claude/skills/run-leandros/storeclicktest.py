#!/usr/bin/env python3
"""storeclicktest.py <arch> <outdir>   (the COSMIC store's own click-to-install path)

virgl boot, greeter login as leandro, flathub remote + appstream refresh (network: dl.flathub.org only), then
`cosmic-store appstream:com.github.tchx84.Flatseal` as the session user. The store opens that app's page by itself once
its catalog is loaded, which takes minutes on a slow guest; the store's log says when. Then a real pointer click (QMP
absolute pointer) on the page's Install button, found by its accent colour, and the gate: Flatseal appears in
`flatpak --user list` (installed by the store's own FlatpakTransaction), then it runs in the sandbox.
Env: STORE_PROBE=1 stops before the click and only saves the screenshot (page-0.ppm); STORE_CLICK=x,y clicks there
instead of looking for the button. Output: <outdir>/store.out. Exit 0 iff installed through the click."""
import imgclone
import os, re, subprocess, sys, time
os.environ.setdefault("LEANDROS_RUN_ID", "storeclick")
os.environ.setdefault("LEANDROS_VNC_BASE", "5983")
SK = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, SK)
import gstsession as g  # noqa: E402
driver, drv, log, key, typ = g.driver, g.drv, g.log, g.key, g.typ

arch, out = sys.argv[1], sys.argv[2]
os.makedirs(out, exist_ok=True)
FA = "com.github.tchx84.Flatseal"
scale = driver.wait_scale(arch)
for what, src, var in (("boot", f"leandros-limine-{arch}.img", "LEANDROS_DISK_IMAGE"),
                       ("root", f"f2fs-data0-{arch}.img", "LEANDROS_ROOT_IMAGE")):
    img = g.clone_path(arch, what)
    try: os.unlink(img)
    except OSError: pass
    s = os.path.join(g.REPO, src)
    if subprocess.run(["cp", "--reflink=auto", s, img], capture_output=True).returncode != 0 and \
       subprocess.run([*imgclone.CPC, s, img], capture_output=True).returncode != 0:
        subprocess.run(["cp", s, img], check=True)
    os.environ[var] = img
if drv("start", arch, "--virgl", t=900) != 0:
    drv("stop", t=60); sys.exit("boot failed")
if drv("login", "root", "root", str(int(60 * scale)), t=900) != 0:
    sys.exit("serial login failed")
ser = driver._Serial()
R = open(f"{out}/store.out", "w")
def sh(c, t=60):
    o = driver.serial_run(c, timeout=t * scale, arch=arch, ser=ser)["output"]
    o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[ *\d+\.\d+\]", l) and not re.search(r"\[(FORK|MMAP-BIG|fslock|pcache)\]", l))
    R.write(f"### {time.strftime('%T')} {c[:200]}\n{o[-20000:]}\n"); R.flush()
    return o
def put(path, lines):
    import base64
    b = base64.b64encode(("\n".join(lines) + "\n").encode()).decode()
    sh(f"echo {b} | base64 -d > {path}; chmod 755 {path}; wc -c < {path}", 30)
argv = 'cat /proc/[0-9]*/cmdline 2>/dev/null | tr "\\0" "\\n"'
def have(name):
    return any(os.path.basename(l.strip()).startswith(name) for l in sh(argv, 90).splitlines())
def wait_for(name, pred, timeout):
    t = time.time()
    while time.time() - t < timeout * scale:
        if pred(): log(f"{name}: after {time.time()-t:.0f} s"); return True
        ser.pump(4)
    log(f"{name}: NOT ready"); return False
def ok(): R.close(); drv("stop", t=60)

# remote + appstream, retrying until the guest resolver is up
sh("su leandro -c 'for i in 1 2 3 4 5 6 7 8; do flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo && flatpak --user update --appstream flathub > /tmp/as.out 2>&1 && break; sleep 10; done; flatpak --user remotes; tail -n 2 /tmp/as.out'", 600)
n = sh("grep -c '<component' /home/leandro/.local/share/flatpak/appstream/flathub/*/active/appstream.xml 2>/dev/null; echo done", 60)
wait_for("greeter", lambda: have("cosmic-greeter"), 150)
ser.pump(4 * scale); typ("leandro"); key("ret")
wait_for("panel", lambda: have("cosmic-panel"), 150)
ser.pump(10 * scale)
GPUENV = "" if os.environ.get("STORE_OLDENV") else "|WGPU_BACKEND|ICED_BACKEND|VK_ICD_FILENAMES|MESA_LOADER_DRIVER_OVERRIDE|GALLIUM_DRIVER|LEANDROS_[A-Z_]*|GBM_[A-Z_]*|LIBGL_[A-Z_]*"  # STORE_OLDENV=1: the pre-fix narrow copy, the GPU gate must go RED
put("/tmp/cap.sh", ["#!/bin/sh", ": > /tmp/env.txt",
    "for n in cosmic-session cosmic-comp cosmic-panel; do for c in /proc/[0-9]*/comm; do",
    "  [ \"$(cat $c 2>/dev/null)\" = \"$n\" ] || continue; d=${c%/comm}",
    "  if tr '\\0' '\\n' < $d/environ 2>/dev/null | grep -q '^DBUS_SESSION_BUS_ADDRESS=.'; then",
    "    tr '\\0' '\\n' < $d/environ | grep -E '^(XDG_RUNTIME_DIR|HOME|USER|DBUS_SESSION_BUS_ADDRESS|XDG_SESSION_[A-Z]*|XDG_CURRENT_DESKTOP|LANG|WAYLAND_DISPLAY" + GPUENV + ")=' | grep -v ' ' > /tmp/env.txt; break 2; fi",
    "done; done", "[ -s /tmp/env.txt ] && echo CAPTURED || echo CAPTURE-FAILED", "chmod 644 /tmp/env.txt"])
sh("/tmp/cap.sh 2>&1", 90)
put("/tmp/store.sh", ["#!/bin/sh", "export $(cat /tmp/env.txt)", "export WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-wayland-1}",
    "RUST_LOG=cosmic_store=debug,warn timeout 2400 /bin/cosmic-store appstream:" + FA + " > /tmp/store.log 2>&1; echo EXIT=$? >> /tmp/store.log"])
sh("chmod 1777 /tmp; su leandro -c '/tmp/store.sh &'; sleep 1; echo started", 30)
ser.pump(60 * scale)
# GPU-only gate: the store must be on the GL/wgpu path (no software/tiny-skia rendering; wgpu_hal::vulkan enumerate_adapters errors from the venus-less ICD are benign)
put("/tmp/gate.sh", ["#!/bin/sh", "for p in /proc/[0-9]*; do",
    "  tr '\\0' ' ' < $p/cmdline 2>/dev/null | grep -q 'cosmic-store appstream' || continue",
    "  echo STORE_ALIVE pid=${p#/proc/}; tr '\\0' '\\n' < $p/environ | grep -E '^(WGPU_BACKEND|ICED_BACKEND)='; break; done",
    "echo GATEVK=$(grep -ciE 'tiny.?skia|llvmpipe|softpipe|swrast' /tmp/store.log)"])
go = sh("/tmp/gate.sh 2>&1", 60)
gate = "STORE_ALIVE" in go and "\nWGPU_BACKEND=gl" in "\n" + go and "\nICED_BACKEND=wgpu" in "\n" + go and "GATEVK=0" in go
log("GPU gate:", "GREEN" if gate else "RED (store lacks WGPU_BACKEND=gl/ICED_BACKEND=wgpu or store.log names a software renderer)")
if not gate:
    sh("tail -n 12 /tmp/store.log | cut -c1-200; for p in /proc/[0-9]*; do echo $p $(cat $p/comm 2>&1) $(tr '\\0' ' ' < $p/cmdline 2>&1 | cut -c1-60); done | grep -i 'store\\|timeout\\|store.sh'; date; ls -la --time-style=full-iso /tmp/store.log; cut -c1-90 /tmp/env.txt", 30); ok()
    print("storeclick FAIL: GPU gate"); sys.exit(2)
def install_button(ppm):
    """Centre of the page's one filled accent button, or None. Accent also draws the window frame (thin, or longer than a
    button), the panel's workspace dot (above) and dock icons (below)."""
    w, h = g.ppm_size(ppm)
    px = memoryview(open(ppm, "rb").read())[-w * h * 3:]
    accent = lambda i: px[i] < 150 and px[i + 1] > 170 and px[i + 2] > 180
    last, rows = None, 0
    for y in range(h * 6 // 100, h * 90 // 100):
        run = start = 0
        for x in range(w + 1):
            if x < w and accent((y * w + x) * 3):
                run += 1
                continue
            if w // 32 <= run <= w // 4:
                break
            run, start = 0, x + 1
        else:
            last, rows = None, 0
            continue
        rows = rows + 1 if last and abs(start - last[0]) < 12 else 1
        last = (start, run)
        if rows == 4:   # four rows of the top edge, above the label: the button is about 32 px high
            return start + run // 2, y + 12
    return None


def store_log(pat):
    m = re.search(r"^N=(\d+)", sh(f"echo N=$(grep -cE '{pat}' /tmp/store.log)", 60), re.M)
    return int(m.group(1)) if m else 0


def fail(why):
    g.shot(f"{out}/fail.ppm")
    sh("grep -v 'preview fetch' /tmp/store.log | tail -n 40 | cut -c1-220", 60); ok()
    print("storeclick FAIL:", why); sys.exit(1)


# The search for the app id runs again each time a part of the catalog has loaded; one result opens the app's page.
if not wait_for("app found in the catalog", lambda: store_log("searched for ID .* found [1-9]"), 900):
    fail("the store did not find the app in its catalog")
STARTED = "installing flatpak .*" + FA
forced = [tuple(int(v) for v in c.split(",")) for c in os.environ.get("STORE_CLICK", "").split(";") if c]
for i in range(8):
    ser.pump(15 * scale)
    ppm = g.shot(f"{out}/page-{i}.ppm")
    w, h = g.ppm_size(ppm)
    if os.environ.get("STORE_PROBE"):
        log("button at", install_button(ppm)); ok(); sys.exit(0)
    at = forced[0] if forced else install_button(ppm)
    log("Install button at", at, "of", w, h)
    if at:
        g.click(*at, w, h)
        if wait_for("install started", lambda: store_log(STARTED), 90): break
else:
    fail("no click on Install started an installation")
done = wait_for("installed via the store", lambda: FA in sh("su leandro -c 'flatpak --user list --columns=application'", 60), 1500)
if not done:
    fail("the installation did not finish")
sh("su leandro -c 'flatpak run --command=sh " + FA + " -c \"echo STORE_APP_RUN_OK; id -u\" 2>&1 | tail -n 3'", 300)
ok()
print("storeclick", "PASS" if done else "FAIL"); sys.exit(0 if done else 1)
