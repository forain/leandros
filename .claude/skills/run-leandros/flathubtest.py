#!/usr/bin/env python3
"""flathubtest.py -- a REAL Flathub app (Flatseal, GTK4/libadwaita/GJS) installed and run in the flatpak sandbox
inside a virgl COSMIC session (lane flatpakgaps; needs the host GPU QEMU and network: dl.flathub.org only).

Drives flatsession.py (boot --virgl, apk add flatpak, `flatpak install --user flathub com.github.tchx84.Flatseal`,
sandboxed command run, greeter login, GUI run with WAYLAND_DEBUG=1 for 100 s) and gates on its flat.out:
  install rc=0, in-sandbox command ran as uid 1000, the app created an xdg_toplevel and committed surfaces,
  it attached dmabuf (GPU) buffers and no wl_shm pool, it was still running at the end (no EXIT), and the sandbox had /dev/dri.
    LEANDROS_TEST_ARCH=x86_64 python3 flathubtest.py [outdir]
"""
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
arch = os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"flathub-{arch}")
os.makedirs(out, exist_ok=True)
env = dict(os.environ, LEANDROS_TEST_ARCH=arch)
subprocess.run([sys.executable, f"{HERE}/flatsession.py", arch, out, "gui"], env=env)
try:
    txt = open(f"{out}/flat.out", errors="replace").read()
except OSError:
    txt = ""


def cnt(k):
    m = re.search(rf"^{k}=(\d+)n?\s*$", txt, re.M)
    return int(m.group(1)) if m else 0


checks = {
    "install_rc0": re.search(r"^(inst rc=0|already-installed)\s*$", txt, re.M) is not None,
    "sandbox_cmd": "inside" in txt and "uid=1000" in txt,
    "toplevel": cnt("get_toplevel") > 0,
    "surface_commits": cnt("commit") > 0,
    "gpu_buffers_only": cnt("zwp_linux_dmabuf_v1") > 0 and cnt("wl_shm.create_pool") == 0,
    "still_running": re.search(r"^EXIT=\S", txt, re.M) is None and "APPLINES" in txt,
    "dri_in_sandbox": "card" in txt.split("SANDBOX", 1)[-1][:600] or "renderD" in txt.split("SANDBOX", 1)[-1][:600],
}
for k, v in checks.items():
    print(f"flathub-{k}: {'PASS' if v else 'FAIL'}")
print("flathub", "PASS" if all(checks.values()) else "FAIL")
sys.exit(0 if all(checks.values()) else 1)
