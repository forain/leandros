#!/usr/bin/env python3
"""pigrow: capture the Pi-specific state of a mounted (read-only) LeandrOS root
into an overlay for scripts/mkfs-f2fs-populated.py (LEANDROS_OVERLAY=overlay.json).

Run as root (reads /etc/shadow, host keys). Never prints file contents, only names.
usage: capture-state.py MOUNTED_ROOT MANIFEST_DIR OUT_DIR OWNER_UID
Copies carried files to OUT_DIR/files/N (chowned to OWNER_UID, 0600) and writes
OUT_DIR/overlay.json: {dirs:[{path,mode,uid,gid}], files:[{path,mode,uid,gid,src|target}]}.
"""
import json, os, shutil, stat, sys

root, mdir, out, owner = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
man = json.load(open(os.path.join(mdir, "manifest.json")))
build_dirs = {d["path"] for d in man["dirs"]}
build_files = {}
for f in man["files"]:
    for p in f["paths"]:
        build_files[p] = f

# Same protections as pi-sync ("never touched"), plus Pi-only config the build lacks.
CARRY_FILES = ["/etc/shadow", "/etc/gshadow", "/etc/brcmf.ctl", "/etc/brcmf.ctl.n", "/etc/environment",
               "/etc/ssh/ssh_host_ed25519_key", "/etc/ssh/ssh_host_ed25519_key.pub"]
CARRY_TREES = ["/etc/leandros", "/etc/apk/keys", "/etc/security", "/root", "/home",
               "/var/lib/bluetooth", "/var/lib/containers", "/var/lib/nftables", "/var/lib/xfsprogs",
               "/boot/pi/good", "/boot/pi/prev", "/boot/pi/card-stage"]
SKIP = ("/root/soak", "/root/.cache", "/home/leandro/.cache", "/home/cosmic-greeter/.cache")
# build-provided files the Pi copy must not replace
KEEP_BUILD = {"/etc/leandros/network"}  # directory only; profiles.* ARE carried

files, dirs = [], {}
n = 0

def st(p):
    return os.lstat(root + p)

def add_dir(p):
    parts = p.strip("/").split("/")
    for i in range(1, len(parts) + 1):
        d = "/" + "/".join(parts[:i])
        if d in dirs:
            continue
        s = st(d)
        under = d.startswith(("/root", "/home"))
        if d not in build_dirs or (under and d not in ("/root", "/home")):
            dirs[d] = dict(path=d, mode=stat.S_IFDIR | (s.st_mode & 0o7777), uid=s.st_uid, gid=s.st_gid)

def add_file(p):
    global n
    s = st(p)
    if stat.S_ISLNK(s.st_mode):
        files.append(dict(path=p, mode=s.st_mode, uid=s.st_uid, gid=s.st_gid,
                          target=os.readlink(root + p)))
    elif stat.S_ISREG(s.st_mode):
        n += 1
        dst = os.path.join(out, "files", str(n))
        shutil.copyfile(root + p, dst)
        os.chown(dst, owner, -1); os.chmod(dst, 0o600)
        files.append(dict(path=p, mode=s.st_mode, uid=s.st_uid, gid=s.st_gid, src=dst))
    else:
        return
    add_dir(os.path.dirname(p))

out = os.path.abspath(out)
os.makedirs(os.path.join(out, "files"), exist_ok=True)
for p in CARRY_FILES:
    if os.path.lexists(root + p):
        add_file(p)
for t in CARRY_TREES:
    if not os.path.lexists(root + t):
        continue
    if os.path.isdir(root + t) and not os.path.islink(root + t):
        add_dir(t)
        for dp, dn, fn in os.walk(root + t):
            rel = dp[len(root):]
            if rel.startswith(SKIP):
                dn[:] = []; continue
            dn[:] = [x for x in dn if not (rel + "/" + x).startswith(SKIP)]
            for x in dn:
                add_dir(rel + "/" + x)
            for x in fn:
                add_file(rel + "/" + x)
    else:
        add_file(t)

def merge(name, keycol):
    pi = open(root + name).read().splitlines()
    bd = open(man_src(name)).read().splitlines()
    seen = {l.split(":")[0]: i for i, l in enumerate(pi)}
    res = list(pi)
    for l in bd:
        k = l.split(":")[0]
        if k not in seen:
            res.append(l)
        elif name == "/etc/group":
            a = res[seen[k]].split(":")
            b = l.split(":")
            have = [m for m in a[3].split(",") if m]
            for m in b[3].split(","):
                if m and m not in have:
                    have.append(m)
            a[3] = ",".join(have)
            res[seen[k]] = ":".join(a)
    return "\n".join(res) + "\n"

def man_src(name):
    return build_files[name]["src"]

for name in ("/etc/passwd", "/etc/group"):
    s = st(name)
    global_n = len(files)
    n += 1
    dst = os.path.join(out, "files", str(n))
    with open(dst, "w") as fh:
        fh.write(merge(name, 0))
    os.chown(dst, owner, -1); os.chmod(dst, 0o600)
    files.append(dict(path=name, mode=s.st_mode, uid=s.st_uid, gid=s.st_gid, src=dst))

json.dump(dict(dirs=[dirs[k] for k in sorted(dirs)], files=files), open(os.path.join(out, "overlay.json"), "w"))
os.chown(os.path.join(out, "overlay.json"), owner, -1); os.chmod(os.path.join(out, "overlay.json"), 0o600)
print(f"overlay: {len(files)} files, {len(dirs)} new/owned dirs")
roots = sorted({"/".join(f["path"].split("/")[:4]) for f in files})
print("carried (top names):", " ".join(roots)[:1500])
