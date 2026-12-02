#!/usr/bin/env python3
"""e2fs-patched-lib.py <arch> <outdir> -- extract the LeandrOS-patched libext2fs.so.2 from the locked
e2fsprogs-leandros-libs APK (ports/alpine/<arch>.lock; fetched into the apk cache if missing) into <outdir>."""
import importlib.util, os, sys, tarfile

arch, out = sys.argv[1], sys.argv[2]
here = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("alpine_lock", os.path.join(here, "alpine-lock.py"))
lk = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lk)
pkgs = lk.read_lock(arch)[0]
p = pkgs.get("e2fsprogs-leandros-libs") or sys.exit("e2fsprogs-leandros-libs is not in ports/alpine/%s.lock" % arch)
path = lk.apk_path(arch, p)
if not os.path.exists(path):
    lk.cmd_fetch(arch)
os.makedirs(out, exist_ok=True)
with tarfile.open(path, "r:gz") as t:
    for m in t:
        if m.name == "usr/lib/libext2fs.so.2" or m.name.startswith("usr/lib/libext2fs.so.2."):
            if m.issym():
                continue
            f = t.extractfile(m)
            open(os.path.join(out, "libext2fs.so.2"), "wb").write(f.read())
            break
    else:
        sys.exit("libext2fs.so.2 not found in %s" % path)
