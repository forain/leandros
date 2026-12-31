"""Image profiles: which part of a finished build goes into an image.

LEANDROS_IMAGE_PROFILE=text makes scripts/mkfs-f2fs-populated.py write a root without the graphical system. The list
is derived, not written down: scripts/release/text-profile.txt names the packages that ARE the graphics stack, and
every package of ports/alpine/world whose dependencies lead to one of them stays out. What a kept package needs
stays. Files that belong to no package follow the same rule: a program or library that needs a library which stayed
out stays out too, and so does a library that nothing kept needs any more, and a static program that speaks Wayland.

The file has one rule on each line:
  graphical <package>   a part of the graphics stack: no package that leads here is in a text image
  drop <package>        out although it leads to no such package (a library or data that only the desktop uses)
  add <package>         in although ports/alpine/world names it only through the desktop
  keep-lib <pattern>    a library that is opened by name at run time, so no program shows the need for it
  remove [?]<pattern>   files that belong to no package and that the rules above cannot see (data, scripts, static
                        programs). A pattern that matches nothing stops the build, except with `?`
A package that the lock no longer has stops the build too, so the file cannot go stale unseen."""
import collections
import fnmatch
import os
import re
import struct
import sys

RULES = os.path.join(os.path.dirname(os.path.abspath(__file__)), "release", "text-profile.txt")
KINDS = ("graphical", "drop", "add", "keep-lib", "remove")
LIB_DIRS = ("/lib/", "/usr/lib/")
# Names in a static program that only a Wayland client or server has.
WAYLAND = (b"wl_compositor", b"wl_registry")

# musl's loader takes these for itself and looks for no file (ldso/dynlink.c, load_library).
LIBC_ITSELF = re.compile(r"lib(c|pthread|rt|m|dl|util|xnet)\.")


def die(msg):
    sys.exit("imageprofile: " + msg)


def active():
    """The profile of this run, "" for the whole system."""
    p = os.environ.get("LEANDROS_IMAGE_PROFILE", "")
    if p not in ("", "text"):
        die("unknown LEANDROS_IMAGE_PROFILE=%s (text, or unset)" % p)
    return p


def read_rules(path=RULES):
    rules = {k: [] for k in KINDS}
    for n, line in enumerate(open(path), 1):
        w = line.split("#", 1)[0].split()
        if not w:
            continue
        if len(w) != 2 or w[0] not in KINDS:
            die("%s:%d: not a rule: %s" % (path, n, line.strip()))
        rules[w[0]].append(w[1])
    return rules


# ---- packages ----------------------------------------------------------------------------------------------------

def package_closure(st, parse_dep, roots, prefer=()):
    """st: name -> parsed stanza. The packages that `roots` need, themselves included. A name that no package
    provides is leandros-base's; apkdb.check_deps looks at those. Among several providers one that is already in
    the set or in `prefer` wins, else the first by name."""
    prov = collections.defaultdict(set)
    for n, s in st.items():
        for p in s["p"]:
            prov[p.partition("=")[0]].add(n)
    keep, queue = set(), collections.deque(roots)
    while queue:
        r = queue.popleft()
        if r in keep:
            continue
        keep.add(r)
        for dep in st[r]["D"]:
            neg, n, _op, _ver = parse_dep(dep)
            if neg:
                continue
            if n in st:
                queue.append(n)
                continue
            c = prov.get(n)
            if c and not c & keep:
                queue.append(min(c & set(prefer) or c))
    return keep


def text_packages(st, parse_dep, world, rules):
    """-> (kept packages, world names of the text image in order)."""
    for k in ("graphical", "drop", "add"):
        for n in rules[k]:
            if n not in st:
                die("%s %s: no such package in the lock (%s)" % (k, n, RULES))
    gfx, out = set(rules["graphical"]), set(rules["drop"])
    for n in rules["drop"]:
        if n not in world:
            die("drop %s: not in ports/alpine/world, so nothing would change" % n)
    names = [n for n in world if n not in out and not package_closure(st, parse_dep, [n], world) & gfx]
    names += [n for n in rules["add"] if n not in names]
    keep = package_closure(st, parse_dep, names, world)
    bad = sorted(keep & (gfx | out))
    if bad:
        die("%s would be in the text image: `add` or a kept package needs it" % " ".join(bad))
    return keep, names


# ---- files that belong to no package -------------------------------------------------------------------------------

def elf_info(data):
    """-> None (no 64-bit ELF), or {"needed": [...], "soname": str|None, "dynamic": bool}."""
    if data[:4] != b"\x7fELF" or len(data) < 64 or data[4] != 2:
        return None
    phoff, = struct.unpack_from("<Q", data, 32)
    phentsize, phnum = struct.unpack_from("<HH", data, 54)
    loads, dyn = [], None
    for i in range(phnum):
        t, _f, off, va, _pa, fsz, _msz, _al = struct.unpack_from("<IIQQQQQQ", data, phoff + i * phentsize)
        if t == 1:
            loads.append((va, off, fsz))
        elif t == 2:
            dyn = (off, fsz)
    if dyn is None:
        return {"needed": [], "soname": None, "dynamic": False}
    ents = []
    for o in range(dyn[0], dyn[0] + dyn[1], 16):
        tag, val = struct.unpack_from("<QQ", data, o)
        if tag == 0:
            break
        ents.append((tag, val))
    strva = dict(ents).get(5)
    stroff = next((strva - va + off for va, off, fsz in loads if strva is not None and va <= strva < va + fsz), None)
    if stroff is None:
        return {"needed": [], "soname": None, "dynamic": True}

    def s(v):
        return data[stroff + v:data.index(b"\0", stroff + v)].decode("utf-8", "replace")
    return {"needed": [s(v) for t, v in ents if t == 1], "soname": next((s(v) for t, v in ents if t == 14), None),
            "dynamic": True}


def read(src):
    if isinstance(src, (bytes, bytearray)):
        return bytes(src)
    with open(src, "rb") as f:
        return f.read()


def _is_lib(path):
    return path.startswith(LIB_DIRS) and path.count("/") <= 3 and ".so" in path.rsplit("/", 1)[1]


def drop_base_files(base, packaged, rules):
    """base: image path -> source of every file and symlink that belongs to no package (bytes, a host path, or None
    for a link); packaged: the same of the kept packages. -> {path: reason} of what stays out."""
    out = {}
    used = collections.Counter()
    for p in base:
        for pat in rules["remove"]:
            if fnmatch.fnmatchcase(p, pat.lstrip("?")):
                used[pat] += 1
                out[p] = "remove " + pat.lstrip("?")
                break
    unused = [p for p in rules["remove"] if not p.startswith("?") and not used[p]]
    if unused:
        die("remove: no file matches %s (%s)" % (" ".join(unused), RULES))

    info = {}
    for path, src in list(base.items()) + list(packaged.items()):
        if src is None:
            continue
        data = read(src) if isinstance(src, (bytes, bytearray)) or open(src, "rb").read(4) == b"\x7fELF" else b""
        i = elf_info(data)
        if i is None:
            continue
        info[path] = i
        if path in base and path not in out and not i["dynamic"] and all(w in data for w in WAYLAND):
            out[path] = "a static Wayland program"

    names = collections.defaultdict(set)    # library name -> paths, for the loader's search by name
    for path, i in info.items():
        if ".so" in path:
            names[path.rsplit("/", 1)[1]].add(path)
            if i["soname"]:
                names[i["soname"]].add(path)
    while True:                             # a file whose library stays out stays out
        more = {}
        for path in base:
            if path in out or path not in info:
                continue
            for n in info[path]["needed"]:
                if not LIBC_ITSELF.match(n) and not any(q not in out for q in names.get(n, ())):
                    more[path] = "needs " + n
                    break
        if not more:
            break
        out.update(more)
    while True:                             # a library that no kept file needs stays out
        need = {n for path, i in info.items() if path not in out for n in i["needed"]}
        more = {}
        for path in base:
            if path in out or path not in info or not _is_lib(path):
                continue
            file = path.rsplit("/", 1)[1]
            if file in need or info[path]["soname"] in need:
                continue
            if any(fnmatch.fnmatchcase(path, k) for k in rules["keep-lib"]):
                continue
            more[path] = "a library that nothing needs"
        if not more:
            break
        out.update(more)
    return out


def missing_libraries(files):
    """files: image path -> source of every file, None for a link. -> [(path, library)] the loader would not find."""
    info = {p: elf_info(read(s)) for p, s in files.items() if s is not None}
    have = {p.rsplit("/", 1)[1] for p in files if ".so" in p}
    have.update(i["soname"] for i in info.values() if i and i["soname"])
    return [(p, n) for p, i in sorted(info.items()) if i for n in i["needed"]
            if n not in have and not LIBC_ITSELF.match(n)]


def _link_target(path, target):
    return os.path.normpath(os.path.join(os.path.dirname(path), target))


def _ancestors(path):
    d = os.path.dirname(path)
    while d not in ("/", ""):
        yield d
        d = os.path.dirname(d)


# ---- the packer's side ---------------------------------------------------------------------------------------------

def apply_text(alpinepkgs, apkdb, arch, entries, stanzas, pkgs, gen, alpine_files, fixed, placed, dirs, modes,
               rules_path=RULES):
    """Take out of the packer's lists, in place, what a text image does not have.

    entries, stanzas, pkgs, gen: scripts/alpinepkgs.py's; alpine_files: [(dir, name, source | link target, mode)];
    fixed: [(dir, [(name, source | link target, mode)])]; placed: [[(dir, name, source)]]; dirs: the set of directories
    to make; modes: directory -> mode of the packages' ones. -> (names of the kept packages, the image's world without
    leandros-base and musl, {path: reason} of the other files left out)."""
    rules = read_rules(rules_path)
    st = {n: apkdb.parse_db(b)[0] for n, b in stanzas}
    world = [n for n in alpinepkgs.world_names(arch) if n != "musl"]
    keep, names = text_packages(st, alpinepkgs.lk.parse_dep, ["musl"] + world, rules)
    names = [n for n in names if n != "musl"]

    pkg_of = {e["path"]: e["pkg"] for e in entries if e["kind"] != "dir"}
    before = {d for d, _n, _s, _m in alpine_files}
    kept_alpine = [t for t in alpine_files if t[0].rstrip("/") + "/" + t[1] not in pkg_of
                   or pkg_of[t[0].rstrip("/") + "/" + t[1]] in keep]
    base, packaged, links = {}, {}, {}

    def put(path, src, mode, table):
        if mode & 0o170000 == 0o120000:
            links[path] = src.decode()
            src = None
        table[path] = src
    for d, lst in fixed:
        before.add(d)
        for n, src, mode in lst:
            put(d.rstrip("/") + "/" + n, src, mode, base)
    for lst in placed:
        for d, n, src in lst:
            before.add(d)
            put(d.rstrip("/") + "/" + n, src, 0o100000, base)
    for d, n, src, mode in kept_alpine:
        path = d.rstrip("/") + "/" + n
        put(path, src, mode, packaged if path in pkg_of else base)
    out = drop_base_files(base, packaged, rules)
    while True:                             # a link to what stays out stays out
        have = {p for p in list(base) + list(packaged) if p not in out}
        have |= {a for p in have for a in _ancestors(p)}
        full = have | set(out) | set(pkg_of) | {a for p in list(out) + list(pkg_of) for a in _ancestors(p)}
        more = {p: "a link to " + t for p, t in links.items() if p in base and p not in out
                and _link_target(p, t) not in have and _link_target(p, t) in full}
        if not more:
            break
        out.update(more)
    left = {p: s for p, s in list(base.items()) + list(packaged.items()) if p not in out}
    bad = missing_libraries(left)
    if bad:
        die("libraries that are not in the image: " + "; ".join("%s needs %s" % b for b in bad[:20]))

    stays = lambda d, n: d.rstrip("/") + "/" + n not in out
    alpine_files[:] = [t for t in kept_alpine if stays(t[0], t[1])]
    for d, lst in fixed:
        lst[:] = [t for t in lst if stays(d, t[0])]
    for lst in placed:
        lst[:] = [t for t in lst if stays(t[0], t[1])]
    gone_dirs = {e["path"] for e in entries if e["kind"] == "dir" and e["pkg"] not in keep}
    gone_dirs |= {e["path"] for e in gen if e["kind"] == "dir"}
    entries[:] = [e for e in entries if e["pkg"] in keep]
    gen[:] = [e for e in gen if e["kind"] == "dir" or e["path"] not in out]
    stanzas[:] = [x for x in stanzas if x[0] in keep]
    pkgs[:] = [x for x in pkgs if x["name"] in keep]
    # Directories that had files, or belonged to a package that stays out, and have nothing left.
    wanted = {a for p in left for a in _ancestors(p)}
    for e in entries:
        if e["kind"] == "dir":
            wanted.add(e["path"])
            wanted.update(_ancestors(e["path"]))
    empty = (before | {a for d in before | gone_dirs for a in _ancestors(d)} | gone_dirs) - wanted
    empty = {d for d in empty if not any(k.startswith(d + "/") for k in dirs - empty)}
    dirs -= empty
    for d in empty:
        modes.pop(d, None)
    return keep, names, out
