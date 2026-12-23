#!/usr/bin/env python3
"""storeclicktest.py <arch> <outdir>   (lane flatpakgaps: the COSMIC store's own click-to-install path)

virgl boot, greeter login as leandro, flathub remote + appstream refresh (network: dl.flathub.org only), then
`cosmic-store appstream:com.github.tchx84.Flatseal` as the session user, a real pointer click on the page's
Install button (QMP absolute pointer), and the gate: Flatseal appears in
`flatpak --user list` (installed by the store's own FlatpakTransaction), then it runs in the sandbox.
The screen is 1920x1080 or 1280x800, by the QEMU, and the store's window sits elsewhere in each: the result card is
clicked relative to the search field, the Install button is looked up in the screenshot.
Env: STORE_CLICK=x,y;x,y;... replaces these clicks (result card, Install). STORE_PROBE=1 only saves screenshots (probe-1.ppm after the page opened, probe-2.ppm after the click).
Output: <outdir>/store.out. Exit 0 iff installed through the click."""
import imgclone
import os, re, subprocess, sys, time
os.environ.setdefault("LEANDROS_RUN_ID", "storeclick")
os.environ.setdefault("LEANDROS_VNC_BASE", "5983")
SK = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, SK)
import gstsession as g  # noqa: E402
import ppmfind  # noqa: E402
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
# the CLI argument is only a search string; wait for the appstream cache, then search by name through the UI
ser.pump(30 * scale)
ppm = g.shot(f"{out}/probe-0.ppm")
w, h = g.ppm_size(ppm)
sx, sy = w * 323 // 1000, h * 163 // 1000  # the search field
g.click(sx, sy, w, h)
g.key("ctrl-a"); g.typ("Flatseal"); g.key("ret")
ser.pump(20 * scale)
g.shot(f"{out}/probe-1.ppm")
def fail(why):
    sh("tail -n 25 /tmp/store.log | cut -c1-220", 30); ok()
    print("storeclick FAIL:", why); sys.exit(1)
def press(i, at):
    log("click at", *at, "of", w, h)
    g.click(*at, w, h)
    ser.pump(15 * scale)
    g.shot(f"{out}/probe-{i}.ppm")
clicks = [tuple(int(v) for v in c.split(",")) for c in os.environ.get("STORE_CLICK", "").split(";") if c]
if clicks:
    for i, at in enumerate(clicks, 2):
        press(i, at)
else:
    press(2, (sx + 300, sy + 62))  # the first result card: one row below the search field, in the right-hand column
    # the wrong card would install the wrong app and the wait below would only time out
    if FA not in sh("grep -a 'selected AppId' /tmp/store.log | tail -n 1", 30):
        fail(f"the click on the first search result did not open {FA}")
    at = ppmfind.filled_button(ppmfind.read_ppm(f"{out}/probe-2.ppm"), sx + 240, sy + 40)
    if at is None:
        fail("no Install button on the app's page (probe-2.ppm)")
    press(3, at)
if os.environ.get("STORE_PROBE"):
    sh("tail -n 20 /tmp/store.log | cut -c1-200", 30); ok(); sys.exit(0)
done = wait_for("installed via the store", lambda: FA in sh("su leandro -c 'flatpak --user list --columns=application'", 60), 1500)
sh("tail -n 25 /tmp/store.log | cut -c1-220", 30)
sh("su leandro -c 'flatpak run --command=sh " + FA + " -c \"echo STORE_APP_RUN_OK; id -u\" 2>&1 | tail -n 3'", 300)
ok()
print("storeclick", "PASS" if done else "FAIL"); sys.exit(0 if done else 1)
