#!/usr/bin/env python3
# nsexec.py MNT SCRIPT -- run lib/xfs-log/tests/ns-script.txt on a mounted Linux XFS (below MNT/w) and print
# one line per operation "N ERRNAME|OK" and, at "dump", the tree below /w as "T <line>" in the format of
# tests/common/nsmodel.rs (no times). Lines "R:" are ours-only and skipped. Run as root, umask 022.
import os, sys, re, errno, stat, ctypes, subprocess, struct

mnt, script = sys.argv[1], sys.argv[2]
FULL = len(sys.argv) > 3 and sys.argv[3] == "full"   # also size, blocks, mtime and ctime (for the image we wrote ourselves)
os.umask(0o022)
W = os.path.join(mnt, "w")
libc = ctypes.CDLL(None, use_errno=True)

def exp(s):
    return re.sub(r"~(\d+)", lambda m: "n" * int(m.group(1)), s)

def P(p):
    return W + exp(p)

def renameat2(a, b, flags):
    r = libc.renameat2(-100, a.encode(), -100, b.encode(), flags)
    if r != 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e))

def fill(spec):
    spec = exp(spec)
    if spec.startswith("@"):
        return bytes(ord('a') + (i % 23) for i in range(int(spec[1:])))
    return spec.encode()

def parse_acl(spec):
    out = []
    for e in spec.split(","):
        p = e.split(":")
        tag = {("u", True): 1, ("u", False): 2, ("g", True): 4, ("g", False): 8}.get((p[0], p[1] == ""), 0x10 if p[0] == "m" else 0x20)
        perm = ("r" in p[2]) * 4 + ("w" in p[2]) * 2 + ("x" in p[2])
        out.append((tag, perm, int(p[1]) if p[1] else 0xffffffff))
    return out

def acl_xattr(ents):
    return struct.pack("<I", 2) + b"".join(struct.pack("<HHI", t, p, i) for t, p, i in ents)

def hexs(b):
    return "-" if not b else b.hex()

def tree_lines():
    ents = {}
    def one(path, rel):
        st = os.lstat(path)
        ft = stat.S_IFMT(st.st_mode)
        tgt = os.readlink(path).encode() if ft == stat.S_IFLNK else b""
        rd = (os.major(st.st_rdev), os.minor(st.st_rdev)) if ft in (stat.S_IFCHR, stat.S_IFBLK) else (0, 0)
        xa = []
        for n in os.listxattr(path, follow_symlinks=False):
            xa.append((n, os.getxattr(path, n, follow_symlinks=False)))
        xa.sort()
        xs = ",".join("%s=%s" % (n, hexs(v)) for n, v in xa) or "-"
        ents[rel] = "%s ino=%d mode=%o nlink=%d uid=%d gid=%d rdev=%d:%d tgt=%s xa=%s" % (rel, st.st_ino, st.st_mode, st.st_nlink, st.st_uid, st.st_gid, rd[0], rd[1], hexs(tgt), xs)
        if FULL:
            ents[rel] += " size=%d blocks=%d mt=%d.%09d ct=%d.%09d" % (st.st_size, st.st_blocks, st.st_mtime_ns // 10**9, st.st_mtime_ns % 10**9, st.st_ctime_ns // 10**9, st.st_ctime_ns % 10**9)
        if ft == stat.S_IFDIR:
            for n in os.listdir(path):
                one(path + "/" + n, rel + "/" + n)
    if os.path.lexists(W):
        one(W, "/w")
    return [ents[k] for k in sorted(ents)]

def run(w):
    c = w[0]
    if c == "mkdir": os.mkdir(P(w[1]), int(w[2], 8) if len(w) > 2 else 0o755)
    elif c == "create": os.close(os.open(P(w[1]), os.O_CREAT | os.O_EXCL | os.O_WRONLY, int(w[2], 8) if len(w) > 2 else 0o644))
    elif c == "symlink": os.symlink(exp(w[2]), P(w[1]))
    elif c == "symlinkn": os.symlink("x" * int(w[2]), P(w[1]))
    elif c == "mknod":
        k = w[2]
        if k == "c": os.mknod(P(w[1]), stat.S_IFCHR | 0o666, os.makedev(int(w[3]), int(w[4])))
        elif k == "b": os.mknod(P(w[1]), stat.S_IFBLK | 0o666, os.makedev(int(w[3]), int(w[4])))
        elif k == "p": os.mknod(P(w[1]), stat.S_IFIFO | 0o666)
        elif k == "s": os.mknod(P(w[1]), stat.S_IFSOCK | 0o666)
        elif k == "r": os.mknod(P(w[1]), stat.S_IFREG | 0o666)
        elif k == "d": os.mknod(P(w[1]), stat.S_IFDIR | 0o755)
        elif k == "l": os.mknod(P(w[1]), stat.S_IFLNK | 0o777)
        elif k == "w": os.mknod(P(w[1]), stat.S_IFCHR | 0o666, 0)
    elif c == "link": os.link(P(w[1]), P(w[2]), follow_symlinks=False)
    elif c == "unlink": os.unlink(P(w[1]))
    elif c == "rmdir": os.rmdir(P(w[1]))
    elif c == "rename":
        fl = {"noreplace": 1, "exchange": 2, "whiteout": 4}.get(w[3], 0) if len(w) > 3 else 0
        if fl: renameat2(P(w[1]), P(w[2]), fl)
        else: os.rename(P(w[1]), P(w[2]))
    elif c == "setxattr":
        fl = {"create": os.XATTR_CREATE, "replace": os.XATTR_REPLACE}.get(w[4], 0) if len(w) > 4 else 0
        os.setxattr(P(w[1]), exp(w[2]), fill(w[3]), fl, follow_symlinks=False)
    elif c == "removexattr": os.removexattr(P(w[1]), exp(w[2]), follow_symlinks=False)
    elif c == "chmod": os.chmod(P(w[1]), int(w[2], 8))
    elif c == "chown": os.chown(P(w[1]), int(w[2]), int(w[3])); 
    elif c == "utimes": os.utime(P(w[1]), ns=(int(w[2]) * 10**9 + int(w[3]),) * 2)
    elif c == "projinherit":
        # a no-op on a failing path: ENOENT first
        os.lstat(P(w[1]))
        r = subprocess.run(["xfs_io", "-c", "chattr %sP" % ("+" if w[2] == "on" else "-"), P(w[1])], capture_output=True, text=True)
        if "Invalid argument" in r.stderr + r.stdout: raise OSError(errno.EINVAL, "")
    elif c == "projid":
        os.lstat(P(w[1]))
        if int(w[2]) != 0: subprocess.run(["xfs_io", "-c", "chproj %s" % w[2], P(w[1])], capture_output=True)
    elif c in ("setacl", "setdacl"):
        os.lstat(P(w[1]))
        name = "system.posix_acl_" + ("default" if c == "setdacl" else "access")
        if w[2] == "-": os.removexattr(P(w[1]), name, follow_symlinks=False)  # Linux: nothing to remove is fine with an attribute fork
        else: os.setxattr(P(w[1]), name, acl_xattr(parse_acl(w[2])), 0, follow_symlinks=False)
    elif c == "tmplink":
        d = os.open(P(w[1].rsplit("/", 1)[0]) or W, os.O_TMPFILE | os.O_WRONLY, int(w[2], 8) if len(w) > 2 else 0o644)
        try:
            os.link("/proc/self/fd/%d" % d, P(w[1]), follow_symlinks=True)
        finally:
            os.close(d)
    elif c == "tmpdrop": os.close(os.open(P(w[1]), os.O_TMPFILE | os.O_WRONLY, 0o644))
    else: raise SystemExit("unknown command " + c)

if script == "-":
    for l in tree_lines(): print("T " + l)
    sys.exit(0)
n = 0
for line in open(script):
    line = line.rstrip("\n")
    if not line.strip() or line.startswith("#") or line.startswith("R:"):
        continue
    n += 1
    w = line.split("=>")[0].split()
    if w[0] == "dump":
        for l in tree_lines(): print("T " + l)
        continue
    try:
        run(w)
        print("%d OK" % n)
    except OSError as e:
        print("%d %s" % (n, "EOPNOTSUPP" if e.errno == 95 else errno.errorcode.get(e.errno, "E%d" % e.errno)))
