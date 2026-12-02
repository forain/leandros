#!/usr/bin/env python3
"""guiwalk.py [arch]: the installer GUI's setup pages in a live COSMIC session (GPU), against the fake backend.

A runtests `host:` suite:  host:../../../ports/leandros-installer/test/guiwalk.py <arch>
1. boots a GPU session (ffsession.py --nofirefox --noterm), puts test/fake-backend.sh in the guest;
2. as leandro runs `leandros-installer --self-test-setup` (the pages driven through the real update logic,
   exact backend argv asserted) and requires "self-test-setup: N/N passed";
3. launches the GUI on the session compositor and, keyboard only (Enter = Continue), walks
   Keyboard -> Unlock -> Disk -> Mode -> Size -> Time zone -> Account -> Confirm, taking one screenshot
   per new page into $GUIWALK_SHOTS (default <ffsession out>/run-<tag>/shots).
Exit 0 iff the self-test passed and every screenshot was written.
"""
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
SK = os.path.join(REPO, ".claude", "skills", "run-leandros")
sys.path.insert(0, SK)
import driver  # noqa: E402

PAGES = ["keyboard", "unlock", "timezone", "account", "confirm"]
KEYMAP = {" ": "spc"}


def key(k, wait=0.3):
    driver._monitor_send(f"sendkey {k}")
    time.sleep(wait)


def typ(s):
    for ch in s:
        if ch.isupper():
            key("shift-" + ch.lower())
        else:
            key(KEYMAP.get(ch, ch))


def walk(shots):
    arch = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    sc = driver.wait_scale(arch)
    os.makedirs(shots, exist_ok=True)
    n = [0]

    def shot(name):
        n[0] += 1
        out = os.path.join(shots, f"{n[0]}-{name}.png")
        driver.cmd_screenshot(out)
        try:   # the VNC grab is a PPM; store a real PNG
            from PIL import Image
            Image.open(out).save(out, "PNG")
        except Exception as e:  # noqa: BLE001
            print("PNG convert failed:", e, flush=True)
        print("SHOT", out, os.path.getsize(out) if os.path.exists(out) else "MISSING", flush=True)

    time.sleep(25 * sc)                       # window up, keyboard search focused
    typ("german")                             # search the layouts
    time.sleep(2 * sc)
    shot("keyboard")
    key("ret"); time.sleep(3 * sc)            # -> Unlock
    shot("unlock")
    typ("leandro"); key("ret"); time.sleep(8 * sc)   # -> Disk (preselected by LEANDROS_INSTALLER_AUTOSELECT)
    key("ret"); time.sleep(2 * sc)            # -> Mode
    key("ret"); time.sleep(2 * sc)            # -> Size
    key("ret"); time.sleep(4 * sc)            # -> Time zone
    shot("timezone")
    key("ret"); time.sleep(3 * sc)            # -> Account (name field focused)
    typ("Alice Test"); key("ret"); key("ret") # username derived, then password field
    typ("correct horse"); key("ret")
    typ("correct horse"); time.sleep(3 * sc)
    shot("account")
    key("ret"); time.sleep(12 * sc)           # -> Confirm (dry run with the setup flags)
    shot("confirm")
    return 0


def main():
    if len(sys.argv) > 2 and sys.argv[1] == "--walk":
        sys.exit(walk(sys.argv[2]))
    import ffsdiag
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    tag = f"guiwalk-{arch}"
    out = os.environ.setdefault("FFSESSION_OUT", "/tmp/ffsession")
    os.environ.setdefault("LEANDROS_RUN_ID", "guiwalk")
    shots = os.environ.get("GUIWALK_SHOTS", f"{out}/run-{tag}/shots")
    fake = os.path.join(HERE, "fake-backend.sh")
    genv = "XDG_RUNTIME_DIR=/run/user/1000 HOME=/home/leandro LEANDROS_INSTALL_BIN=/tmp/fake-backend.sh LEANDROS_INSTALL_NOSUDO=1"
    post = (f"chmod 755 /tmp/fake-backend.sh; cd /tmp; "
            f"su leandro -c '{genv} /bin/leandros-installer --self-test-setup' > /tmp/gw-selftest.txt 2>&1; "
            "echo GW_SELFTEST_RC=$?; cat /tmp/gw-selftest.txt; "
            f"su leandro -c '{genv} WAYLAND_DISPLAY=wayland-1 FAKE_DELAY=0.2 LEANDROS_INSTALLER_AUTOSELECT=/dev/nvme0n1 "
            "/bin/leandros-installer > /tmp/gw-gui.log 2>&1 &'; sleep 1; echo GW_GUI_LAUNCHED")
    hostpost = f"{sys.executable} {os.path.abspath(__file__)} --walk {shots}"
    budget = float(os.environ.get("GUIWALK_BUDGET", 900 * driver.wait_scale(arch) - 30))
    rc, flines, secs = ffsdiag.run(arch, tag, ["--nofirefox", "--noterm", "--put", f"{fake}:/tmp/fake-backend.sh",
                                               "--post", post, "--post-timeout", "240", "--hostpost", hostpost], budget)
    try:
        text = open(f"{out}/run-{tag}/post.txt").read()
    except OSError:
        text = ""
    print("\n".join(l for l in text.splitlines() if l.startswith(("FAIL", "self-test-setup", "GW_"))))
    ok = "GW_SELFTEST_RC=0" in text and "self-test-setup:" in text
    have = [p for p in PAGES if any(f.endswith(f"-{p}.png") and os.path.getsize(os.path.join(shots, f)) > 5000
                                    for f in (os.listdir(shots) if os.path.isdir(shots) else []))]
    ok = ok and len(have) == len(PAGES)
    ffsdiag.diag(flines, f"{out}/run-{tag}", ok)
    print(f"guiwalk.py {arch}: {'PASS' if ok else 'FAIL'} (selftest ok={'GW_SELFTEST_RC=0' in text}, shots {len(have)}/{len(PAGES)} in {shots})")
    sys.exit(0 if ok else 1)


main()
