#!/usr/bin/env python3
"""Static checks of the apk-based COSMIC image set (lane cosmicapkfix).

    cosmicapk_check.py <arch>        icons + machine-id over the locked packages, the generated tar
                                     and the files mkfs stages itself (MKFS_STAGED)
    mkfs imports unresolved_icons() / machine_id_paths() and fails the build on the same findings.

A: every Icon= of every packaged .desktop file resolves through an *indexed* theme (a theme directory
   with an index.theme listing the directory the icon file sits in), as freedesktop-icons does.
B: no /etc/machine-id (or /var/lib/dbus/machine-id) in the image: the dbus service creates one on the
   first boot, a shared one would give every installation the same id.
"""
import os
import re
import sys

ICON_EXT = (".svg", ".png", ".xpm")
THEMES = "/usr/share/icons/"
MACHINE_IDS = ("/etc/machine-id", "/var/lib/dbus/machine-id")

# hicolor's index.theme: nothing in the locked set ships it (hicolor-icon-theme is not in world), but
# per-component app icons land in hicolor/<size>/apps and hicolor/scalable/{apps,status,actions}.
HICOLOR_INDEX = (
    b"[Icon Theme]\n"
    b"Name=Hicolor\n"
    b"Comment=Fallback icon theme\n"
    b"Hidden=true\n"
    b"Directories=16x16/apps,22x22/apps,24x24/apps,32x32/apps,48x48/apps,64x64/apps,"
    b"128x128/apps,192x192/apps,256x256/apps,384x384/apps,512x512/apps,scalable/apps,scalable/status,scalable/actions\n"
    b"\n"
    b"[16x16/apps]\nSize=16\nContext=Applications\nType=Fixed\n\n"
    b"[22x22/apps]\nSize=22\nContext=Applications\nType=Fixed\n\n"
    b"[24x24/apps]\nSize=24\nContext=Applications\nType=Fixed\n\n"
    b"[32x32/apps]\nSize=32\nContext=Applications\nType=Fixed\n\n"
    b"[48x48/apps]\nSize=48\nContext=Applications\nType=Fixed\n\n"
    b"[64x64/apps]\nSize=64\nContext=Applications\nType=Fixed\n\n"
    b"[128x128/apps]\nSize=128\nContext=Applications\nType=Fixed\n\n"
    b"[192x192/apps]\nSize=192\nContext=Applications\nType=Fixed\n\n"
    b"[256x256/apps]\nSize=256\nContext=Applications\nType=Fixed\n\n"
    b"[384x384/apps]\nSize=384\nContext=Applications\nType=Fixed\n\n"
    b"[512x512/apps]\nSize=512\nContext=Applications\nType=Fixed\n\n"
    b"[scalable/apps]\nSize=48\nMinSize=8\nMaxSize=512\nContext=Applications\nType=Scalable\n\n"
    b"[scalable/status]\nSize=48\nMinSize=8\nMaxSize=512\nContext=Status\nType=Scalable\n\n"
    b"[scalable/actions]\nSize=48\nMinSize=8\nMaxSize=512\nContext=Actions\nType=Scalable\n"
)

# Files mkfs itself always stages (unconditionally, not only for a from-source COSMIC build).
MKFS_STAGED = {"/usr/share/icons/hicolor/index.theme": HICOLOR_INDEX}


def _read(src):
    if isinstance(src, (bytes, bytearray)):
        return bytes(src)
    with open(src, "rb") as f:
        return f.read()


def _theme_dirs(index_bytes):
    m = re.search(r"^Directories=(.*)$", index_bytes.decode("utf-8", "replace"), re.M)
    dirs = [d.strip() for d in m.group(1).split(",")] if m else []
    m = re.search(r"^ScaledDirectories=(.*)$", index_bytes.decode("utf-8", "replace"), re.M)
    return dirs + ([d.strip() for d in m.group(1).split(",")] if m else [])


def unresolved_icons(files):
    """files: {absolute image path: host path or bytes} of regular files. Returns {icon: [desktop files]}."""
    indexed = set()      # (theme, dir) pairs an index.theme lists
    for p, src in files.items():
        if p.startswith(THEMES) and p.endswith("/index.theme") and p.count("/") == 5:
            theme = p[len(THEMES):].split("/")[0]
            for d in _theme_dirs(_read(src)):
                indexed.add((theme, d))
    stems = set()        # (theme, dir, stem)
    for p in files:
        if p.startswith(THEMES) and p.endswith(ICON_EXT):
            parts = p[len(THEMES):].split("/")
            stems.add((parts[0], "/".join(parts[1:-1]), os.path.splitext(parts[-1])[0]))
    resolvable = {s for (t, d, s) in stems if (t, d) in indexed}
    pix = {os.path.splitext(os.path.basename(p))[0] for p in files if p.startswith("/usr/share/pixmaps/")}
    out = {}
    for p, src in files.items():
        if not (p.startswith("/usr/share/applications/") and p.endswith(".desktop")):
            continue
        lines = _read(src).decode("utf-8", "replace").splitlines()
        if "NoDisplay=true" in lines:
            continue                 # never shown in a menu or panel (geoclue demos)
        for line in lines:
            if line.startswith("Icon="):
                icon = line[5:].strip()
                if not icon:
                    break
                if icon.startswith("/"):
                    ok = icon in files
                else:
                    ok = icon in resolvable or icon in pix
                if not ok:
                    out.setdefault(icon, []).append(os.path.basename(p))
                break
    return out


def machine_id_paths(paths):
    return sorted(p for p in paths if p in MACHINE_IDS)


def main(argv):
    arch = argv[1] if len(argv) > 1 else "x86_64"
    if len(argv) > 2 and argv[2] == "upgrade":
        return upgrade_check(arch)
    here = os.path.dirname(os.path.abspath(__file__))
    sys.path.insert(0, here)
    import alpinepkgs
    ent, _, _ = alpinepkgs.stage(arch)
    gen, _ = alpinepkgs.generated_entries(arch)
    files = {e["path"]: e["host"] for e in ent + gen if e["kind"] == "file"}
    paths = {e["path"] for e in ent + gen if e["kind"] != "dir"}
    for p, b in MKFS_STAGED.items():
        files[p] = b
        paths.add(p)
    rc = 0
    miss = unresolved_icons(files)
    if miss:
        rc = 1
        print("FAIL icons: %d Icon= name(s) do not resolve through an indexed theme:" % len(miss))
        for i in sorted(miss)[:40]:
            print("   %s  (%s)" % (i, ", ".join(sorted(set(miss[i]))[:3])))
    else:
        print("PASS icons: every Icon= resolves through an indexed theme")
    mid = machine_id_paths(paths)
    if mid:
        rc = 1
        print("FAIL machine-id: shipped in the image set: %s" % ", ".join(mid))
    else:
        print("PASS machine-id: none shipped")
    return rc



def upgrade_check(arch):
    """C: in a scratch apk root holding exactly the locked packages, `apk upgrade --simulate` against the live repos
    must keep every package of ours (repo `leandros` in the lock) and the portal at their locked versions."""
    import glob
    import shutil
    import subprocess
    import tempfile
    here = os.path.dirname(os.path.abspath(__file__))
    sys.path.insert(0, here)
    import importlib.util
    sp = importlib.util.spec_from_file_location("alock", os.path.join(here, "alpine-lock.py"))
    lk = importlib.util.module_from_spec(sp)
    sp.loader.exec_module(lk)
    pkgs = lk.read_lock(arch)[0]
    ours = {n: p["ver"] for n, p in pkgs.items() if p["repo"] == "leandros"}
    static = glob.glob(os.path.join(lk.adir(arch), "*", "apk-tools-static-*.apk"))
    tmp = tempfile.mkdtemp(prefix="cosmicapk-up-")
    try:
        subprocess.run(["tar", "xzf", static[0], "-C", tmp, "sbin/apk.static"], check=True, stderr=subprocess.DEVNULL)
        apk = os.path.join(tmp, "sbin/apk.static")
        root = os.path.join(tmp, "R")
        os.makedirs(root)
        files = [lk.apk_path(arch, p) for _, p in sorted(pkgs.items())]
        held = os.path.join(tmp, "held.apk")
        lk.make_stub_apk(held, lk._held_provides(arch))
        repos = os.path.join(tmp, "repositories")
        with open(repos, "w") as f:
            for r_ in ("main", "community"):
                f.write("https://dl-cdn.alpinelinux.org/alpine/edge/%s\n" % r_)
            f.write("https://forain.github.io/leandros-apk/edge/leandros\n")
        base = [apk, "--root", root, "--usermode", "--allow-untrusted", "--no-scripts", "--force-non-repository"]
        # busybox first (the base provides /bin/sh in the image; the scratch root needs a provider for the packages' deps)
        r = subprocess.run(base + ["--initdb", "--repositories-file", repos, "add", "busybox", "busybox-binsh"],
                           capture_output=True, text=True)
        if r.returncode:
            print("FAIL upgrade: scratch busybox: " + (r.stdout + r.stderr)[-300:])
            return 1
        r = subprocess.run(base + ["--repositories-file", "/dev/null", "add"] + files + [held],
                           capture_output=True, text=True)
        if r.returncode:
            print("FAIL upgrade: scratch install: " + (r.stdout + r.stderr)[-500:])
            return 1
        b2 = [apk, "--root", root, "--allow-untrusted", "--force-broken-world"]
        r = subprocess.run(b2 + ["--repositories-file", repos, "update"], capture_output=True, text=True)
        if r.returncode:
            print("FAIL upgrade: update: " + (r.stdout + r.stderr)[-300:])
            return 1
        r = subprocess.run(b2 + ["--repositories-file", repos, "upgrade", "--simulate"], capture_output=True, text=True)
        out = r.stdout + r.stderr
        bad = []
        for line in out.splitlines():
            m = re.match(r"\((\d+/\d+)\) (Upgrading|Installing|Purging|Replacing) (\S+) \((.*)\)", line)
            if m and m.group(3) in ours:
                bad.append(line.strip())
        if "xdg-desktop-portal-leandros (1.22.2" in out:
            bad.append("portal moved to 1.22.2")
        if bad or r.returncode:
            print("FAIL upgrade: rc=%d, our packages touched:\n   %s\n%s" % (r.returncode, "\n   ".join(bad), out[-600:]))
            return 1
        print("PASS upgrade: apk upgrade --simulate leaves our %d packages (portal %s) alone; %d line(s) of output"
              % (len(ours), ours.get("xdg-desktop-portal-leandros"), len(out.splitlines())))
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
