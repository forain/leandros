"""textrootimage - the text root out of a finished whole root image, for a machine that has the images and no build.

It reads the image with fsck-f2fs.py's reader, lets scripts/imageprofile.py choose (the same function and the same rules as in
the image builder), and writes the rest with the builder's own f2fs writer. So the choice of files, their contents and the volume
format are the builder's; the apk records are cut out of the whole image's records here.
"""
import base64
import gzip
import importlib.util
import io
import os
import stat
import sys
import tarfile

BLOCK = 4096


def _script(repo, name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), os.path.join(repo, "scripts", name + ".py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def _unpack(fsck, dest):
    """Every file of the image as a host file, one for each inode. -> ({path: (host file | link target, mode, uid, gid)},
    {directory: (mode, uid, gid)})"""
    v, files, dirs = fsck.v, {}, {}
    todo = [("/", v.root)]
    while todo:
        path, ino = todo.pop()
        ib = v.blk(v.nat(ino))
        mode, _links, size, blocks = fsck.inodes[ino]
        uid, gid = int.from_bytes(ib[4:8], "little"), int.from_bytes(ib[8:12], "little")
        if stat.S_ISDIR(mode):
            dirs[path] = (mode, uid, gid)
            todo += [(path.rstrip("/") + "/" + n.decode(), c) for n, c, _ft in fsck.dir_children.get(ino, []) if n not in (b".", b"..")]
        elif stat.S_ISLNK(mode):
            files[path] = (fsck.read_file(ino), mode, uid, gid)
        elif stat.S_ISREG(mode):
            host = os.path.join(dest, str(ino))
            if not os.path.exists(host):
                with open(host, "wb") as f:
                    for i in range(-(-size // BLOCK)):
                        f.write(v.blk(blocks[i]) if i < len(blocks) and blocks[i] not in (0, 0xFFFFFFFF) else bytes(BLOCK))
                    f.truncate(size)
            files[path] = (host, mode, uid, gid)
        else:
            sys.exit(f"textrootimage: {path}: neither file, link nor directory")
    return files, dirs


def _records(files, stanzas, keep, names, left, apkdb, parse_dep):
    """The files of /lib/apk/db and /etc/apk/world for the packages that stay. stanzas: [(name, bytes)] of the whole image."""
    def get(p):
        with open(files[p][0], "rb") as f:
            return f.read()
    kept = [(n, b) for n, b in stanzas if n in keep]
    parsed = [apkdb.parse_db(b)[0] for _n, b in kept]
    asked = {parse_dep(d)[1] for s in parsed for d in s["D"]}
    sonames = {"so:" + p.rsplit("/", 1)[1] for p in left if ".so" in p}
    out, folder, rows = [], None, []
    for line in dict(stanzas)["leandros-base"].decode().rstrip("\n").split("\n"):
        if line[:2] == "p:":
            line = "p:" + " ".join(p for p in line[2:].split() if p.split("=")[0] in asked or p in apkdb.STATIC_PROVIDES
                                   or p.split("=")[0] in sonames)
        if line[:2] == "r:":
            line = "r:" + " ".join(p for p in line[2:].split() if p in keep)
        if line[:2] == "F:":
            folder, rows = line[2:], [line]
            continue
        if folder is None:
            out.append(line)
        elif line[:2] != "R:":
            rows.append(line)
        elif f"/{folder}/{line[2:]}" in left:
            out += rows + [line]
            rows = []
    out += ["F:etc/leandros", "M:0:0:755", "R:ask-new-password"]
    base = ("\n".join(out) + "\n\n").encode()
    ids = {s["C"] for s in parsed}
    x1 = {"X1" + base64.b64decode(c[2:]).hex() for c in ids}
    trig = b"".join(ln for ln in get("/lib/apk/db/triggers").splitlines(True) if ln.split()[0].decode() in ids)
    buf = io.BytesIO()
    with tarfile.open(fileobj=io.BytesIO(gzip.decompress(get("/lib/apk/db/scripts.tar.gz")))) as t, \
            tarfile.open(fileobj=buf, mode="w", format=tarfile.GNU_FORMAT) as n:
        for m in t:
            if m.name.rsplit(".", 2)[1] in x1:
                n.addfile(m, t.extractfile(m))
    installed = base + b"".join(b for _n, b in kept)
    bad = apkdb.check_deps(apkdb.parse_db(installed), [])
    if bad:
        sys.exit("textrootimage: unsatisfied dependencies: " + "; ".join(f"{a} -> {b}" for a, b in bad[:20]))
    world = get("/etc/apk/world").decode().split()[:2] + names
    record = [f"w {w}" for w in world] + [f"p {s['P']}" for s in apkdb.parse_db(installed)]
    return {"/lib/apk/db/installed": installed, "/lib/apk/db/triggers": trig,
            "/lib/apk/db/scripts.tar.gz": gzip.compress(buf.getvalue(), mtime=0),
            "/lib/apk/db/leandros-image": ("\n".join(record) + "\n").encode(),
            "/etc/apk/world": ("\n".join(world) + "\n").encode()}


def make(repo, whole, dest, work, arch="aarch64", listing=False):
    """Write the text root of the image `whole` to `dest`; `work` is an empty directory for its files."""
    sys.path.insert(0, os.path.join(repo, "scripts"))
    import alpinepkgs
    import apkdb
    import f2fslxpop
    import imageprofile
    fsck = _script(repo, "fsck-f2fs")
    fsck = fsck.Fsck(fsck.Vol(whole))
    fsck.run()
    if fsck.errors:
        sys.exit(f"textrootimage: {whole} is damaged: {fsck.errors[:3]}")
    files, dirs = _unpack(fsck, work)

    with open(files["/lib/apk/db/installed"][0], "rb") as f:
        stanzas = [(apkdb.parse_db(b)[0]["P"], b + b"\n\n") for b in f.read().split(b"\n\n") if b.strip()]
    vanilla = [x for x in stanzas if x[0] != "leandros-base"]
    entries = []
    for name, b in vanilla:
        for d, members in apkdb.parse_db(b)[0]["F"].items():
            if d:
                entries.append({"path": "/" + d, "pkg": name, "kind": "dir"})
            entries += [{"path": ("/" + d if d else "") + "/" + n, "pkg": name, "kind": "file"} for n in members]
    table = [(os.path.dirname(p), os.path.basename(p), src, mode) for p, (src, mode, _u, _g) in files.items()]
    stay = set(dirs) - {"/"}
    # In the builder's lists a file can stand twice, from a package and from the tree; here only once, as the package's.
    # So a "remove" line may have nothing left to match: "?" lets it.
    rules = os.path.join(work, "rules")
    with open(imageprofile.RULES) as f, open(rules, "w") as g:
        g.writelines("remove ?" + ln[7:].lstrip("?") if ln.startswith("remove ") else ln for ln in f)
    keep, names, left_out = imageprofile.apply_text(
        alpinepkgs, apkdb, arch, entries, list(vanilla), [{"name": n} for n, _b in vanilla], [], table, [], [], stay, {}, rules)
    left = {d.rstrip("/") + "/" + n for d, n, _s, _m in table}
    new = _records(files, stanzas, keep, names, left, apkdb, alpinepkgs.lk.parse_dep)
    for p, data in new.items():
        files[p] = (data, *files[p][1:])
    files["/etc/leandros/ask-new-password"] = (b"", 0o100644, 0, 0)
    left.add("/etc/leandros/ask-new-password")

    inos = {"/": 3}
    subdirs = {}
    for d in sorted(stay):
        inos[d] = len(inos) + 3
        subdirs.setdefault(inos[os.path.dirname(d)], []).append((os.path.basename(d), inos[d]))
    owner = {inos[d]: dirs[d] for d in inos}
    nodes = {i: d for d, i in inos.items()}
    pop = f2fslxpop.Pop(max(nodes) + 1)
    for p in sorted(left):
        src, mode, uid, gid = files[p]
        pop.add(inos[os.path.dirname(p)], [(os.path.basename(p), src, mode, (uid, gid))])
    need = sum(2 + -(-(len(s) if isinstance(s, bytes) else os.path.getsize(s)) // BLOCK) for s in {files[p][0] for p in left})
    segs = max(512, 2 * -(-need // 512))
    pop.finish(dest, segs, nodes, owner, subdirs, int(os.environ.get("SOURCE_DATE_EPOCH", "1700000000")), label="leandros-root")
    if listing:
        import imgmanifest
        imgmanifest.write_list(pop, nodes, owner, dest + ".files")
    return f"{len(keep)} of {len(vanilla)} packages, {len(left)} of {len(files)} files, {len(left_out)} files of no package left out"


if __name__ == "__main__":      # <tree> <whole image> <new image> <empty directory>
    print(make(*sys.argv[1:5]))
