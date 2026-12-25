#!/usr/bin/env python3
"""Pinned Alpine package set (latest-stable by default) for the LeandrOS image (stdlib only, no container).

  alpine-lock.py refresh <arch> [--cached] [--generated] [--keep [name ...]]
  alpine-lock.py fetch   <arch>
  alpine-lock.py verify  <arch>
  alpine-lock.py generated <arch>   make the generated tar of the current lock again (container) and record its hash
  alpine-lock.py genlock <arch>     pin the tools of that container (ports/alpine/genworld) in ports/alpine/<arch>.genlock
  alpine-lock.py private <arch>     pin the packages of ports/alpine/private.list in ports/alpine/<arch>.privlock
  alpine-lock.py portlock <arch>    pin what the container ports install (ports/alpine/portworld) in ports/alpine/<arch>.portlock
  alpine-lock.py portpkgs <arch> <group> <dir>   put the locked packages of one container port into <dir>
  alpine-lock.py match   <arch>     COSMIC set version-match rule over the lock (exit 1 when mixed)
  alpine-lock.py check   <arch>     exit 1 when latest-stable or any locked package is newer, or when a locked package
                                    of the leandros repository stands in for an older version than Alpine has
  alpine-lock.py mirror  <arch>     copy the leandros index + locked leandros .apk files to
                                    $LEANDROS_APK_MIRROR/edge/leandros/<arch>/ (a file:// LEANDROS_APK_URL)

ports/alpine/world lists the wanted packages (ports/alpine/world.<arch> adds per-arch ones), ports/alpine/held what
leandros-base satisfies itself, ports/alpine/scriptallow the maintainer scripts
(other than .trigger) that are accepted. refresh resolves them against the
Alpine APKINDEX (main + community) and writes ports/alpine/<arch>.lock:

  pkg <name> <ver> <repo> <C:Q1...> <sha256 of the .apk> <scripts,comma|->
  held <dep> <requirer>
  generated <sha256 of the generated tar>

The generated tar holds what the packages' install triggers write. It is made in a container without network from
locked files only, so any machine gets the bytes the lock names; a build makes it when its cache does not have it.

refresh --keep changes nothing that is locked already: packages new in world come with the dependencies the lock does not
have yet, a package taken out of world goes; only the names after --keep move to what the index has.

fetch (offline when the cache is warm) downloads cache misses (fetch_pinned: cache, then the package repository;
scripts/alpine-pins.py check lists the pins Alpine no longer serves, follow moves every lock to what it serves), verifies the sha256 and the control checksum, and unpacks each .apk once into
<cache>/<arch>/x/<sha256>/. The cache is ~/.cache/leandros/apk
($LEANDROS_APK_CACHE). At refresh time the signed index vouches for a package
(C: hashes its control segment, whose datahash hashes the data segment);
afterwards the lock's sha256 is the pin.
"""
import contextlib
import fcntl
import functools
import hashlib
import io
import os
import re
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import urllib.request
import zlib

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import netretry  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import apkdb  # noqa: E402

ROOT = os.path.dirname(HERE)
ADIR = os.path.join(ROOT, "ports", "alpine")
MIRROR = os.environ.get("ALPINE_MIRROR", "https://dl-cdn.alpinelinux.org/alpine")
REL = os.environ.get("LEANDROS_ALPINE_RELEASE", "")   # set by resolve_latest() / read_lock()
PIN = os.environ.get("LEANDROS_ALPINE_PIN") == "1"      # 1: never move the lock to a newer release
REPOS = ("main", "community", "leandros")
# leandros: LeandrOS' own signed repository (forain/leandros-apk on GitHub Pages). LEANDROS_APK_URL may be file://
# (offline builds, packages from a PR build); its index signature is verified against ports/apk/keys/*.rsa.pub
# (or the single key LEANDROS_APK_KEY). Alpine's own indexes are verified against ports/alpine/keys/<arch>/*.rsa.pub.
LEANDROS_PUBLIC_URL = "https://forain.github.io/leandros-apk/edge/leandros"   # the line written to /etc/apk/repositories
LEANDROS_URL = os.environ.get("LEANDROS_APK_URL", LEANDROS_PUBLIC_URL).rstrip("/")
KEYDIR = os.path.join(ROOT, "ports", "apk", "keys")
ALPINE_KEYDIR = os.path.join(ADIR, "keys")   # <arch>/<key>.rsa.pub: what Alpine signs that architecture's indexes with (README there)
MIRROR_DIR = os.environ.get("LEANDROS_APK_MIRROR") or os.path.join(
    os.environ.get("LEANDROS_ARTIFACTS") or os.path.expanduser("~/code/leandros-artifacts"), "apk-mirror")
CACHE = os.environ.get("LEANDROS_APK_CACHE", os.path.expanduser(os.path.join(os.environ.get("XDG_CACHE_HOME", "~/.cache"), "leandros/apk")))
SCRIPT_NAMES = (".pre-install", ".post-install", ".pre-upgrade", ".post-upgrade",
                ".pre-deinstall", ".post-deinstall", ".trigger")
ARCHS = ("aarch64", "x86_64")


def die(msg):
    sys.exit("alpine-lock: " + msg)


def latest_stable(arch):
    """Branch name (v3.24) the mirror's latest-stable points at."""
    p = os.path.join(adir(arch), "latest-releases.yaml")
    download("%s/latest-stable/releases/%s/latest-releases.yaml" % (MIRROR, arch), p)
    m = re.search(r"^\s*branch:\s*(v\d+\.\d+)\s*$", open(p).read(), re.M)
    if not m:
        die("no branch in latest-releases.yaml")
    return m.group(1)


def sha256_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def repo_url(repo, arch):
    """Directory URL holding <arch>/ for a repository: Alpine's <mirror>/<rel>/<repo>, or the leandros repo."""
    if repo == "leandros":
        return "%s/%s" % (LEANDROS_URL, arch)
    return "%s/%s/%s/%s" % (MIRROR, REL, repo, arch)


def adir(arch):
    d = os.path.join(CACHE, arch)
    os.makedirs(d, exist_ok=True)
    return d


def try_download(url, dest):
    """Fetch url into dest (atomic); returns None, or the last exception."""
    last = None
    part = "%s.part.%d" % (dest, os.getpid())   # parallel builds share the cache

    def fetch():
        with urllib.request.urlopen(url, timeout=60) as r, open(part, "wb") as f:
            shutil.copyfileobj(r, f)
            want = r.headers.get("Content-Length")
            if want is not None and f.tell() != int(want):
                raise OSError("short read: %d of %s bytes" % (f.tell(), want))
        os.replace(part, dest)

    # netretry retries only transient failures (DNS, connect, timeout, 429/5xx) with backoff;
    # other failures (incl. 404) get the original 3 plain attempts, as before.
    for _ in range(3):
        try:
            netretry.retry(fetch, url)
            return None
        except Exception as e:  # noqa: BLE001
            last = e
            if getattr(e, "code", 0) == 404 or netretry.is_transient(e) or _no_file(e):
                break               # gone, or netretry already used its attempts
    if os.path.exists(part):
        os.unlink(part)
    return last


def _no_file(e):
    return isinstance(getattr(e, "reason", None), FileNotFoundError)   # file:// URL


def download(url, dest):
    """Unpinned files (indexes) and refresh; a pinned .apk goes through fetch_pinned()."""
    last = try_download(url, dest)
    if last is not None:
        die("cannot fetch %s (%s)%s" % (url, last, "; rerun refresh" if getattr(last, "code", 0) == 404 else ""))


# ---- pinned packages ------------------------------------------------------------------------
class NoProvider(SystemExit):
    """resolve(): `req` depends on `dep` and no package of the index provides it (a plain exit message otherwise)."""
    def __init__(self, req, dep):
        super().__init__("alpine-lock: %s: dependency %s has no provider (add to ports/alpine/held if the base provides it)" % (req, dep))
        self.req, self.dep = req, dep


class PinGone(SystemExit):
    """No source has the pinned bytes. Uncaught it ends the build with its message, like die()."""


def fetch_pinned(arch, p, lock=None):
    """Path of the cached .apk of a lock entry. The lock's sha256 decides: the cache, then the package repository; a file
    with another hash is never used and never reaches the cache. Raises PinGone when nobody has it."""
    f, want = apk_path(arch, p), p["sha256"]
    tried = []
    if os.path.exists(f):
        got = sha256_file(f)
        if got == want:
            return f
        tried.append(("cache", "sha256 %s" % got))
        print("alpine-lock: cached %s has sha256 %s, the lock wants %s; fetching it again" % (apk_name(p), got, want), file=sys.stderr)
    tmp = "%s.new.%d" % (f, os.getpid())
    url = "%s/%s" % (repo_url(p["repo"], arch), apk_name(p))
    err = try_download(url, tmp)
    if err is None:
        got = sha256_file(tmp)
        if got == want:
            os.replace(tmp, f)
            return f
        os.unlink(tmp)
        err = "wrong file: sha256 %s" % got
    tried.append((url, err))
    if os.path.exists(f) and sha256_file(f) != want:
        os.unlink(f)
    lock = lock or "%s.lock" % arch
    raise PinGone("""alpine-lock: %s (%s, %s) cannot be fetched with the pinned sha256 %s
%s
  Alpine edge deletes a version when the next one is published, and the cache does not have it.
  Run `scripts/alpine-pins.py follow` to move every lock to what Alpine serves now (a normal build-all.sh does that by
  itself; LEANDROS_APK_LOCKED=1, used by the farm and the merge queue, builds the committed lock as it is and stops here).
  `scripts/alpine-pins.py check` lists every pin Alpine no longer serves.""" % (
        apk_name(p), arch, lock, want, "\n".join("  - %s: %s" % t for t in tried)))


def index_entry(arch, p):
    """An index-style record ({name, ver, repo, C, deps, prov, iif, k}) of a LOCKED package, read from its cached .apk
    (its own .PKGINFO): follow keeps such a package when the index offers nothing that fits."""
    info = pkginfo(fetch_pinned(arch, p))
    return {"name": p["name"], "ver": p["ver"], "repo": p["repo"], "C": p["C"], "deps": info.get("depend", []),
            "prov": info.get("provides", []), "iif": info.get("install_if", []),
            "k": int((info.get("provider_priority") or ["0"])[0]), "kept": True}


# ---- versions (apk order, close enough) -------------------------------------
_SUF = {"alpha": -4, "beta": -3, "pre": -2, "rc": -1, "cvs": 1, "svn": 2, "git": 3, "hg": 4, "p": 5}


def vkey(v):
    rev = 0
    m = re.match(r"^(.*)-r(\d+)$", v)
    if m:
        v, rev = m.group(1), int(m.group(2))
    parts = v.split("_")
    comps = re.findall(r"\d+|[A-Za-z]", parts[0])
    suf = []
    for s in parts[1:]:
        m = re.match(r"([a-z]+)(\d*)", s)
        suf.append((_SUF.get(m.group(1), 0), int(m.group(2) or 0)) if m else (0, 0))
    return comps, suf, rev


def _comp_cmp(x, y, first):
    """One component each, as apk orders them: end of version < letter < number; behind a dot a number with a leading
    zero compares as text (1.09 < 1.1)."""
    rank = [0 if c is None else 2 if c.isdigit() else 1 for c in (x, y)]
    if rank[0] == rank[1] == 2 and (first or not (x[0] == "0" or y[0] == "0")):
        x, y = int(x), int(y)
    elif rank[0] != rank[1]:
        x, y = rank
    return (x > y) - (x < y) if x is not None else 0


def vcmp(a, b):
    ka, kb = vkey(a), vkey(b)
    for i in range(max(len(ka[0]), len(kb[0]))):
        c = _comp_cmp(ka[0][i] if i < len(ka[0]) else None, kb[0][i] if i < len(kb[0]) else None, i == 0)
        if c:
            return c
    sa, sb = ka[1], kb[1]
    for i in range(max(len(sa), len(sb))):
        p = sa[i] if i < len(sa) else (0, 0)
        q = sb[i] if i < len(sb) else (0, 0)
        if p != q:
            return -1 if p < q else 1
    return (ka[2] > kb[2]) - (ka[2] < kb[2])


_DEP = re.compile(r"^(!?)([^<>=~]+?)(?:(>=|<=|=~|~=|>|<|=|~)(.+))?$")


def parse_dep(d):
    m = _DEP.match(d)
    if not m:
        die("unparsable dependency %r" % d)
    return m.group(1) == "!", m.group(2), m.group(3), m.group(4)


def satisfies(have, op, want):
    if op is None or have is None:
        return True
    if op in ("=~", "~=", "~"):
        return have == want or have.startswith(want)
    c = vcmp(have, want)
    return {">=": c >= 0, "<=": c <= 0, ">": c > 0, "<": c < 0, "=": c == 0}[op]


# ---- APKINDEX ---------------------------------------------------------------------------
class BadSignature(SystemExit):
    """An index or package that is not what its signer published. Uncaught it ends the build with its message."""


def signed_index(path, repo, arch, name=None):
    """Text of the APKINDEX at `path`, taken from the signed bytes only. An .apk index is two gzip members: a tar holding
    .SIGN.RSA[256].<key>.rsa.pub, and the raw member it signs. The keys are the repository's own: ports/alpine/keys/<arch>
    for Alpine, ports/apk/keys (or LEANDROS_APK_KEY) for `leandros`."""
    name = name or path

    def bad(why):
        raise BadSignature("alpine-lock: %s: %s; the index is not used" % (name, why))
    try:
        segs = apkdb._apk_segments(open(path, "rb").read())
        if len(segs) != 2:
            bad("not a signed APKINDEX (%d gzip members)" % len(segs))
        with tarfile.open(fileobj=io.BytesIO(segs[0][1])) as t:
            sigs = [(m.name, t.extractfile(m).read()) for m in t if m.name.startswith(".SIGN.RSA") and m.isreg()]
    except (zlib.error, tarfile.TarError) as e:
        bad("not a signed APKINDEX (%s)" % e)
    if not sigs:
        bad("no .SIGN.RSA member")
    sname, sigbytes = sigs[0]
    digest = "sha256" if sname.startswith(".SIGN.RSA256.") else "sha1"
    keyname = sname.split(".", 3)[3] if sname.count(".") >= 3 else ""
    keydir = KEYDIR if repo == "leandros" else os.path.join(ALPINE_KEYDIR, arch)
    key = (os.environ.get("LEANDROS_APK_KEY") if repo == "leandros" else None) or os.path.join(keydir, keyname)
    if not keyname or "/" in keyname or not os.path.isfile(key):
        bad("signed by %r, which is not a trusted key (%s)" % (keyname, keydir))
    with tempfile.TemporaryDirectory() as td:
        sf, df = os.path.join(td, "sig"), os.path.join(td, "data")
        with open(sf, "wb") as f:
            f.write(sigbytes)
        with open(df, "wb") as f:
            f.write(segs[1][0])
        r = subprocess.run(["openssl", "dgst", "-" + digest, "-verify", key, "-signature", sf, df],
                           capture_output=True, text=True)
    if r.returncode != 0:
        bad("the signature does not verify against %s (%s)" % (key, (r.stdout + r.stderr).strip()))
    with tarfile.open(fileobj=io.BytesIO(segs[1][1])) as t:
        return t.extractfile("APKINDEX").read().decode()


def index_path(repo, arch):
    return os.path.join(adir(arch), "APKINDEX-%s-%s.tar.gz" % (REL, repo))


def read_pins():
    """ports/alpine/pins: `<name> <ver>` caps the highest index version considered for that name
    (the leandros repo keeps superseded and withdrawn builds in its index)."""
    out = {}
    for l in read_list(os.path.join(ADIR, "pins")):
        f = l.split()
        if len(f) == 2:
            out[f[0]] = f[1]
    return out


def load_index(arch, cached):
    pkgs = {}
    pins = read_pins()
    for repo in REPOS:
        p = index_path(repo, arch)
        if cached and os.path.exists(p):
            text = signed_index(p, repo, arch)
        else:
            url, tmp = "%s/APKINDEX.tar.gz" % repo_url(repo, arch), "%s.new.%d" % (p, os.getpid())
            download(url, tmp)
            try:
                text = signed_index(tmp, repo, arch, url)   # checked before it replaces the cached one
                os.replace(tmp, p)
            finally:
                if os.path.exists(tmp):
                    os.unlink(tmp)
        for st in text.split("\n\n"):
            if not st.strip():
                continue
            d = {"deps": [], "prov": [], "iif": [], "repo": repo, "k": 0}
            for line in st.split("\n"):
                k, _, v = line.partition(":")
                if k == "P": d["name"] = v
                elif k == "V": d["ver"] = v
                elif k == "C": d["C"] = v
                elif k == "D": d["deps"] = v.split()
                elif k == "p": d["prov"] = v.split()
                elif k == "i": d["iif"] = v.split()
                elif k == "k": d["k"] = int(v)
            cap = pins.get(d["name"])
            if cap is not None and vcmp(d["ver"], cap) > 0:
                continue
            old = pkgs.get(d["name"])
            if old is None or vcmp(d["ver"], old["ver"]) > 0:
                pkgs[d["name"]] = d
    return pkgs


def read_list(path):
    out = []
    try:
        for line in open(path):
            line = line.split("#")[0].strip()
            if line:
                out.append(line)
    except OSError:
        pass
    return out


def best_provider(cands):
    """Name of the best of [(package, provided version)], as apk orders them: provider_priority, provided version; then by name."""
    def cmp(a, b):
        return a[0]["k"] - b[0]["k"] or vcmp(a[1] or "0", b[1] or "0") or (a[0]["name"] > b[0]["name"]) - (a[0]["name"] < b[0]["name"])
    return max(cands, key=functools.cmp_to_key(cmp))[0]["name"]


def resolve(idx, world, held, choose=False):
    """choose: several equal providers and none in world is no error, the best one is taken (build tools, never the image)."""
    provmap = {}
    for p in idx.values():
        provmap.setdefault(p["name"], []).append((p, p["ver"]))
        for pr in p["prov"]:
            n, _, v = pr.partition("=")
            provmap.setdefault(n, []).append((p, v or None))
    chosen, heldrec, todo = {}, [], []
    for w in world:
        if w not in idx:
            die("world package %s is not in the index" % w)
        chosen[w] = idx[w]
        todo.append(w)

    def is_held(name, cands):
        return name in held or (cands and all(p["name"] in held for p, _ in cands))

    def handle(dep, req):
        neg, name, op, ver = parse_dep(dep)
        if neg:
            return
        cands = [(p, v) for p, v in provmap.get(name, []) if satisfies(v, op, ver)]
        if is_held(name, cands):
            heldrec.append((dep, req))
            return
        if not cands:
            raise NoProvider(req, dep)
        names = sorted({p["name"] for p, _ in cands})
        pick = None
        have = [n for n in names if n in chosen]
        if have:
            pick = have[0]
        elif len(names) == 1:
            pick = names[0]
        elif name in names:
            pick = name
        else:
            top = max(idx[n]["k"] for n in names)
            best = [n for n in names if idx[n]["k"] == top]
            if len(best) == 1 and top > 0:
                pick = best[0]
        if pick is None and choose:
            pick = best_provider(cands)
        if pick is None:
            die("%s: dependency %s has several providers %s and none is in world" % (req, dep, names))
        if pick not in chosen:
            chosen[pick] = idx[pick]
            todo.append(pick)

    while True:
        while todo:
            n = todo.pop(0)
            for dep in chosen[n]["deps"]:
                handle(dep, n)
        added = False
        for p in sorted(idx.values(), key=lambda x: x["name"]):
            if p["name"] in chosen or not p["iif"]:
                continue
            ok = True
            for c in p["iif"]:
                _, n, op, v = parse_dep(c)
                if n not in chosen or not satisfies(chosen[n]["ver"], op, v):
                    ok = False
                    break
            if ok:
                chosen[p["name"]] = p
                todo.append(p["name"])
                added = True
        if not added:
            break
    return chosen, heldrec


# ---- lock file ----------------------------------------------------------------------------
def lock_path(arch):
    return os.path.join(ADIR, arch + ".lock")


def lock_release(arch):
    try:
        for line in open(lock_path(arch)):
            if line.startswith("# release "):
                return line.split()[2]
    except OSError:
        pass
    return ""


def read_lock(arch):
    global REL
    pkgs, held, gen = {}, [], None
    REL = lock_release(arch) or REL
    p = lock_path(arch)
    if not os.path.exists(p):
        die("%s missing; run: alpine-lock.py refresh %s" % (p, arch))
    for line in open(p):
        t = line.split()
        if not t or t[0].startswith("#"):
            continue
        if t[0] == "pkg":
            pkgs[t[1]] = {"name": t[1], "ver": t[2], "repo": t[3], "C": t[4], "sha256": t[5],
                          "scripts": [] if t[6] == "-" else t[6].split(",")}
        elif t[0] == "held":
            held.append((t[1], t[2]))
        elif t[0] == "generated":
            gen = t[1]
    return pkgs, held, gen


def write_atomic(path, data):
    tmp = "%s.tmp.%d" % (path, os.getpid())
    with open(tmp, "wb") as f:
        f.write(data)
    os.replace(tmp, path)


@contextlib.contextmanager
def kill_raises():
    """Ctrl-C is an exception already; make a plain kill and a closed terminal one as well, so that `finally` and `with` clean
    up. A signal that is ignored (nohup) stays ignored."""
    def stop(sig, _frame):
        raise SystemExit(128 + sig)
    old = {}
    if threading.current_thread() is threading.main_thread():
        for sig in (signal.SIGTERM, signal.SIGHUP):
            if signal.getsignal(sig) != signal.SIG_IGN:
                old[sig] = signal.signal(sig, stop)
    try:
        yield old
    finally:
        for sig, h in old.items():
            signal.signal(sig, h)


@contextlib.contextmanager
def locks_kept(paths, always=False):
    """Put the lock files back as they were when the block fails (always: also when it succeeds, a dry run)."""
    saved = {}
    for p in paths:
        try:
            with open(p, "rb") as f:
                saved[p] = f.read()
        except FileNotFoundError:
            saved[p] = None
    done = False
    with kill_raises() as caught:
        try:
            yield saved
            done = True
        finally:
            for sig in caught:
                signal.signal(sig, signal.SIG_IGN)     # nothing interrupts the restore
            if always or not done:
                for p, b in saved.items():
                    if b is None:
                        if os.path.exists(p):
                            os.unlink(p)
                        continue
                    with open(p, "rb") as f:
                        same = f.read() == b
                    if not same:
                        write_atomic(p, b)


def write_lock(arch, pkgs, held, gen):
    """gen None: no `generated` line, so that a build of this lock stops until cmd_generated() has recorded the new hash."""
    with io.StringIO() as f:
        f.write("# release %s\n# Alpine %s lock; generated by scripts/alpine-lock.py refresh\n" % (REL, arch))
        for n in sorted(pkgs):
            p = pkgs[n]
            f.write("pkg %s %s %s %s %s %s\n" % (n, p["ver"], p["repo"], p["C"], p["sha256"],
                                                ",".join(p["scripts"]) or "-"))
        for d, r in sorted(set(held)):
            f.write("held %s %s\n" % (d, r))
        if gen:
            f.write("generated %s\n" % gen)
        write_atomic(lock_path(arch), f.getvalue().encode())


def apk_name(p):
    return "%s-%s.apk" % (p["name"], p["ver"])


def apk_path(arch, p):
    """Same name-version can be a different build in another release: one dir each."""
    d = os.path.join(adir(arch), REL)
    os.makedirs(d, exist_ok=True)
    return os.path.join(d, apk_name(p))


def control_info(path):
    """(C:, scripts) of an .apk whose data segment is the one its control segment names (datahash)."""
    try:
        with open(path, "rb") as f:
            # the data stays packed: the control segment names the hash of its packed bytes, which is compared below
            segs = apkdb._apk_segments(f.read(), 2)
        if len(segs) != 3:
            raise BadSignature("alpine-lock: %s: unexpected segment count %d" % (path, len(segs)))
        info = _pkginfo(segs)
        with tarfile.open(fileobj=io.BytesIO(segs[1][1])) as t:
            scripts = sorted(m.name[1:] for m in t if m.name in SCRIPT_NAMES)
    except (zlib.error, tarfile.TarError, KeyError) as e:
        raise BadSignature("alpine-lock: %s: not an .apk (%s)" % (path, e))
    if info.get("datahash") != [hashlib.sha256(segs[2][0]).hexdigest()]:
        raise BadSignature("alpine-lock: %s: the data segment is not the one the package was built with (datahash)" % path)
    return apkdb._b64sha1(segs[1][0]), scripts


def fetch_listed(arch, p):
    """(path, scripts) of a package the signed index lists, for a new lock entry: control checksum and data hash are
    checked, and a file that fails never stays in the cache (a bad cached one is downloaded again)."""
    f = apk_path(arch, p)
    cached = os.path.exists(f)
    while True:
        if not cached:
            download("%s/%s" % (repo_url(p["repo"], arch), apk_name(p)), f)
        try:
            c, scripts = control_info(f)
            if c != p["C"]:
                raise BadSignature("alpine-lock: %s: control checksum %s != index %s" % (apk_name(p), c, p["C"]))
            return f, scripts
        except BadSignature:
            os.unlink(f)
            if not cached:
                raise
            cached = False


def refuse_downgrades(rows):
    """rows: (name, old version, new version, where). A package below its locked version means a stale or rolled-back
    mirror; only a cap in ports/alpine/pins (a withdrawn build) may bring it down, and not below the cap."""
    caps = read_pins()
    low = [r for r in rows if vcmp(r[2], r[1]) < 0 and not (r[0] in caps and vcmp(r[2], caps[r[0]]) >= 0)]
    if low:
        die("the package repository offers OLDER versions than the locks have, so its state is stale or rolled back:\n%s\n"
            "  Alpine: %s   leandros: %s\n"
            "  The locks were not changed. Try again later or with another mirror (ALPINE_MIRROR); a downgrade that is meant "
            "goes into ports/alpine/pins." % ("\n".join("  %s: locked %s, offered %s (%s)" % r for r in low), MIRROR, LEANDROS_URL))


def policy_violations(pkgs):
    allow = {tuple(l.split()[:2]) for l in read_list(os.path.join(ADIR, "scriptallow"))}
    bad = []
    for n, p in sorted(pkgs.items()):
        for s in p["scripts"]:
            if s in ("pre-install", "post-install") and (n, s) not in allow:
                bad.append("%s %s" % (n, s))
    return bad


def world_for(arch):
    """Shared world plus the optional per-arch ports/alpine/world.<arch>."""
    w = read_list(os.path.join(ADIR, "world"))
    pa = os.path.join(ADIR, "world." + arch)
    if os.path.exists(pa):
        w += [n for n in read_list(pa) if n not in w]
    return w


def keep_locked(arch, idx, move):
    """refresh --keep: the index with every locked package at its locked version, except the names in `move`."""
    pkgs = read_lock(arch)[0]
    unknown = [n for n in move if n not in pkgs and n not in idx]
    if unknown:
        die("--keep: unknown package %s" % " ".join(unknown))
    return {**idx, **{n: index_entry(arch, p) for n, p in pkgs.items() if n not in move}}


def cmd_refresh(arch, cached, generated, keep=None):
    global REL
    if not REL:
        old_rel = lock_release(arch)
        # edge is sticky (LEANDROS_ALPINE_RELEASE=edge selects it the first time); PIN keeps any release
        REL = old_rel if ((PIN or old_rel == "edge") and old_rel) else latest_stable(arch)
    world = world_for(arch)
    held = set(read_list(os.path.join(ADIR, "held")))
    idx = load_index(arch, cached)
    if keep is not None:
        if lock_release(arch) != REL:
            die("--keep: the lock is of release %s, not %s" % (lock_release(arch), REL))
        idx = keep_locked(arch, idx, keep)
    chosen, heldrec = resolve(idx, world, held)
    _rel = REL
    old, _, gen = read_lock(arch) if os.path.exists(lock_path(arch)) else ({}, [], None)
    old_rel, REL = REL, _rel   # read_lock() adopts the OLD lock's release; the refresh keeps the one it resolved against
    if old_rel == _rel:
        refuse_downgrades([(n, old[n]["ver"], p["ver"], arch) for n, p in sorted(chosen.items()) if n in old])
    pkgs = {}
    for n, p in sorted(chosen.items()):
        if p.get("kept"):
            pkgs[n] = old[n]
            continue
        e = {"name": n, "ver": p["ver"], "repo": p["repo"], "C": p["C"], "sha256": "", "scripts": []}
        f, e["scripts"] = fetch_listed(arch, e)
        e["sha256"] = sha256_file(f)
        pkgs[n] = e
    bad = policy_violations(pkgs)
    if bad:
        die("maintainer scripts not allowed (ports/alpine/scriptallow): " + "; ".join(bad))
    same = gen if old_rel == _rel and pkgs == old and not generated else None
    with locks_kept([lock_path(arch), genlock_path(arch)]):
        write_lock(arch, pkgs, [(d, r) for d, r in heldrec], same)
        print("%s: %d packages, %d held references" % (arch, len(pkgs), len(heldrec)))
        if generated:
            write_genlock(arch, gen_tools(arch, idx))
            cmd_generated(arch)
        elif not same:
            print("%s: the packages changed, so the lock names no generated tar now; run alpine-lock.py generated %s" % (arch, arch))


COSMIC_META = "cosmic-leandros"


def pkginfo(path):
    """{key: [values]} of the .PKGINFO of a .apk (depend, provides, ...)."""
    with open(path, "rb") as f:
        return _pkginfo(apkdb._apk_segments(f.read(), 2))


def _pkginfo(segs):
    with tarfile.open(fileobj=io.BytesIO(segs[1][1])) as t:
        text = t.extractfile(".PKGINFO").read().decode()
    out = {}
    for line in text.splitlines():
        if line.startswith("#") or " = " not in line:
            continue
        k, _, v = line.partition(" = ")
        out.setdefault(k, []).append(v)
    return out


def cmd_match(arch):
    """Version-match rule for the COSMIC set (design cosmicapk section 5).

    Over the LOCK (the locked .apk files' own metadata, no network): every package the cosmic-leandros meta depends
    on is locked at exactly the pinned version, and a -leandros member provides the pinned Alpine version of the name it
    replaces without that vanilla name also being locked. Mixed -> exit 1. Consistent, but the cached Alpine index
    carries a newer vanilla version -> one WARNING (set held, leandros-apk rebuild pending) and the build continues."""
    global REL
    pkgs = read_lock(arch)[0]
    if not REL:
        REL = lock_release(arch)
    meta = pkgs.get(COSMIC_META)
    if meta is None:
        print("alpine-lock match: %s not in the %s lock, nothing to check" % (COSMIC_META, arch))
        return
    members = {}
    for dep in pkginfo(apk_path(arch, meta)).get("depend", []):
        _, n, op, v = parse_dep(dep)
        members[n] = (op, v)
    if not members:
        die("match: %s has no depends" % COSMIC_META)
    bad, held = [], {}
    for n, (op, v) in sorted(members.items()):
        have = pkgs.get(n)
        if have is None:
            bad.append("%s: pinned %s but absent from the lock" % (n, v))
            continue
        if op == "=" and have["ver"] != v:
            bad.append("%s: lock has %s, %s pins %s" % (n, have["ver"], COSMIC_META, v))
        held[n] = v
        if n.endswith("-leandros"):
            base = n[:-len("-leandros")]
            for pr in pkginfo(apk_path(arch, have)).get("provides", []):
                pn, _, pv = pr.partition("=")
                if pn != base:
                    continue
                held[n] = pv
                if base in pkgs:
                    bad.append("%s provides %s but the lock also carries the vanilla %s %s" % (n, pr, base, pkgs[base]["ver"]))
                elif base in members and members[base][1] != pv:
                    bad.append("%s provides %s but %s pins %s %s" % (n, pr, COSMIC_META, base, members[base][1]))
    if bad:
        die("COSMIC set is mixed in the %s lock (%s):\n  %s" % (arch, COSMIC_META, "\n  ".join(bad)))
    warn = []
    try:
        idx = load_index(arch, True)
    except (Exception, SystemExit):   # only feeds the warning; die() raises SystemExit
        idx = {}
    for n, v in sorted(held.items()):
        base = n[:-len("-leandros")] if n.endswith("-leandros") else n
        newest = idx.get(base)
        if newest is not None and newest["repo"] != "leandros" and vcmp(newest["ver"], v) > 0:
            warn.append("%s: held %s, Alpine has %s" % (base, v, newest["ver"]))
    if warn:
        print("alpine-lock match WARNING: cosmic set held at %s, Alpine has newer (%s); leandros-apk rebuild pending"
              % (meta["ver"], "; ".join(warn)))
    print("%s: cosmic set consistent (%d members at %s)" % (arch, len(members), meta["ver"]))


def extract_one(arch, p):
    f = apk_path(arch, p)
    d = os.path.join(adir(arch), "x", p["sha256"])
    if os.path.exists(os.path.join(d, ".done")):
        return d
    # extract into a per-pid dir and rename: concurrent builds never see or wipe each other's half-extracted tree
    final, d = d, "%s.tmp.%d" % (d, os.getpid())
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    segs = apkdb._apk_segments(open(f, "rb").read())
    t = tarfile.open(fileobj=io.BytesIO(segs[2][1]))
    for m in t:
        dst = os.path.join(d, m.name)
        if m.isdir():
            os.makedirs(dst, exist_ok=True)
            continue
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        if m.issym():
            os.symlink(m.linkname, dst)
        elif m.islnk():
            os.link(os.path.join(d, m.linkname), dst)
        elif m.isreg():
            with open(dst, "wb") as o:
                shutil.copyfileobj(t.extractfile(m), o)
            os.chmod(dst, m.mode & 0o7777 | 0o200)
        else:
            die("%s: unsupported member type %r" % (p["name"], m.name))
    open(os.path.join(d, ".done"), "w").close()
    if os.path.isdir(final) and not os.path.exists(os.path.join(final, ".done")):
        shutil.rmtree(final, ignore_errors=True)   # leftover of an interrupted extraction
    try:
        os.rename(d, final)
    except OSError:   # another process finished first (non-empty dir): use theirs
        shutil.rmtree(d, ignore_errors=True)
        if not os.path.exists(os.path.join(final, ".done")):
            raise
    return final


def overtaken(idx, name):
    """[(name, version ours provides, Alpine's version)]: the Alpine packages that the leandros package `name` stands
    in for (`provides: ffmpeg-libavcodec=9.1-r1`) and that Alpine has in a newer version. A refresh does not help
    then: the package has to be rebuilt in leandros-apk."""
    p, out = idx.get(name), []
    if p is None or p["repo"] != "leandros":
        return out
    for pr in p["prov"]:
        base, eq, ver = pr.partition("=")
        q = idx.get(base)
        if eq and ":" not in base and q is not None and q["repo"] != "leandros" and vcmp(q["ver"], ver) > 0:
            out.append((base, ver, q["ver"]))
    return sorted(out)


def cmd_check(arch):
    """Exit 1 (and say why) when latest-stable or a locked package moved on."""
    global REL
    pkgs, _, _ = read_lock(arch)
    cur = REL
    new = cur if cur == "edge" else latest_stable(arch)
    stale = []
    if new != cur:
        print("%s: latest-stable is %s, lock is %s" % (arch, new, cur))
        stale.append("release")
    REL = cur
    idx = load_index(arch, False)
    for n, p in sorted(pkgs.items()):
        q = idx.get(n)
        if q is None:
            print("%s: %s no longer in %s" % (arch, n, cur))
            stale.append(n)
        elif vcmp(q["ver"], p["ver"]) > 0:
            print("%s: %s %s -> %s" % (arch, n, p["ver"], q["ver"]))
            stale.append(n)
        old = overtaken(idx, n)
        if old:
            print("%s: %s needs a rebuild in leandros-apk: Alpine has newer %s"
                  % (arch, n, ", ".join("%s %s -> %s" % t for t in old)))
            stale.append(n + " rebuild")
    print("%s: lock %s is %s" % (arch, cur, "STALE (%d changes)" % len(stale) if stale else "current"))
    sys.exit(1 if stale else 0)


def cmd_fetch(arch, verify_only=False):
    pkgs, _, _ = read_lock(arch)
    for n, p in sorted(pkgs.items()):
        f = apk_path(arch, p)
        if verify_only:
            if not os.path.exists(f):
                die("%s missing from the cache" % apk_name(p))
            if sha256_file(f) != p["sha256"]:
                die("%s: sha256 in the cache differs from the lock %s; run fetch" % (apk_name(p), p["sha256"]))
        else:
            fetch_pinned(arch, p)
        c, scripts = control_info(f)
        if c != p["C"] or scripts != p["scripts"]:
            die("%s: control data differs from the lock" % apk_name(p))
        if not verify_only:
            extract_one(arch, p)
    bad = policy_violations(pkgs)
    if bad:
        die("maintainer scripts not allowed: " + "; ".join(bad))
    print("%s: %d packages ok" % (arch, len(pkgs)))


def cmd_mirror(arch):
    """Offline copy of the leandros repository: LEANDROS_APK_URL=file://$MIRROR_DIR/edge/leandros then works."""
    pkgs, _, _ = read_lock(arch)
    d = os.path.join(MIRROR_DIR, "edge", "leandros", arch)
    os.makedirs(d, exist_ok=True)
    idx = os.path.join(adir(arch), "APKINDEX-%s-leandros.tar.gz" % REL)
    if not os.path.exists(idx):
        download("%s/APKINDEX.tar.gz" % repo_url("leandros", arch), idx)
    signed_index(idx, "leandros", arch)
    shutil.copyfile(idx, os.path.join(d, "APKINDEX.tar.gz"))
    n = 0
    for name, p in sorted(pkgs.items()):
        if p["repo"] != "leandros":
            continue
        f = fetch_pinned(arch, p)
        shutil.copyfile(f, os.path.join(d, apk_name(p)))
        n += 1
    print("%s: leandros index + %d package(s) mirrored to %s" % (arch, n, d))


# ---- generated tar (container) ------------------------------------------------------------
def _held_provides(arch):
    out = []
    pkgs = read_lock(arch)[0]
    # the held file plus every dependency the lock recorded as held (some are
    # held only because all their providers are, e.g. so:libEGL.so.1)
    names = sorted(set(read_list(os.path.join(ADIR, "held"))) | {d for d, _ in read_lock(arch)[1]})
    for h in names:
        if h.startswith("so:"):
            if h[3:].split(".so")[0] in pkgs:
                continue             # the lock carries the real package (libdrm: libdrm_amdgpu.so.1 is not held); a stub provide would conflict with it
            out.append(h + "=0")
        elif h.startswith("/") or h.startswith("cmd:"):
            continue                 # busybox-binsh in the scaffolding provides these
        else:
            out.append(h + "=0-r99")
    return out


def make_stub_apk(path, provides):
    """A dependency-only .apk (leandros-held) so apk can install the lock packages
    whose held dependencies are normally provided by leandros-base."""
    data = io.BytesIO()
    tarfile.open(fileobj=data, mode="w").close()
    dgz = apkdb_gzip(data.getvalue())
    pi = "\n".join(["pkgname = leandros-held", "pkgver = 1-r0", "pkgdesc = held stub", "url = https://leandros.invalid",
                    "builddate = 0", "packager = leandros", "size = 0", "arch = noarch",
                    "origin = leandros-held", "license = custom",
                    ] + ["provides = " + x for x in provides] + [
                    "datahash = " + hashlib.sha256(dgz).hexdigest()]) + "\n"
    ctl = io.BytesIO()
    with tarfile.open(fileobj=ctl, mode="w") as t:
        ti = tarfile.TarInfo(".PKGINFO")
        b = pi.encode()
        ti.size = len(b)
        t.addfile(ti, io.BytesIO(b))
    open(path, "wb").write(apkdb_gzip(ctl.getvalue()) + dgz)


def apkdb_gzip(b):
    import gzip
    return gzip.compress(b, mtime=0)


# Tools and packages are locked files; the container has no network. pipefail: a failed install must not make a tar.
CONTAINER_SH = r"""
set -euo pipefail
cd /pkgs
apk add --allow-untrusted --repositories-file /dev/null $(cat /out/tools.txt) >/out/tools.log 2>&1 || { tail -n 20 /out/tools.log; exit 1; }
mkdir -p /R /G
apk add --root /R --initdb --allow-untrusted --keys-dir /etc/apk/keys --repositories-file /dev/null $(cat /out/scaffold.txt) >/dev/null
apk add --root /R --allow-untrusted --keys-dir /etc/apk/keys --repositories-file /dev/null \
  $(cat /out/apklist.txt) /out/leandros-held-1-r0.apk 2>&1 | tail -n 5
mkdir -m 777 /out/db
cp /R/lib/apk/db/installed /out/db/installed
cp /R/lib/apk/db/triggers /out/db/triggers 2>/dev/null || :
cp /R/lib/apk/db/scripts.tar* /out/db/ 2>/dev/null || :   # apk-tools 3 writes scripts.tar.gz
python3 /s/alpine-lock.py _unowned /R /G
python3 /s/alpine-lock.py _icons /icons.txt /G
python3 /s/alpine-lock.py _tar /G /out/generated.tar
"""
SCAFFOLD = ("musl", "busybox", "busybox-binsh")   # the scratch root's /bin/sh, for the packages' scripts


def genlock_path(arch):
    return os.path.join(ADIR, arch + ".genlock")


def read_genlock(arch):
    out = {}
    try:
        lines = open(genlock_path(arch)).read().splitlines()
    except FileNotFoundError:
        die("%s missing; run: alpine-lock.py genlock %s" % (genlock_path(arch), arch))
    for line in lines:
        t = line.split()
        if t and t[0] == "pkg":
            out[t[1]] = {"name": t[1], "ver": t[2], "repo": t[3], "C": t[4], "sha256": t[5], "scripts": []}
    return out


def closure_pins(arch, idx, world, old, choose=False):
    """Pins of the packages `world` and their dependencies; a package with the same version and checksum keeps its `old` pin."""
    chosen, _ = resolve(idx, world, set(), choose)
    refuse_downgrades([(n, old[n]["ver"], p["ver"], arch) for n, p in sorted(chosen.items()) if n in old])
    out = {}
    for n, p in sorted(chosen.items()):
        if n in old and old[n]["ver"] == p["ver"] and old[n]["C"] == p["C"]:
            out[n] = old[n]
            continue
        e = {"name": n, "ver": p["ver"], "repo": p["repo"], "C": p["C"], "sha256": "", "scripts": []}
        e["sha256"] = sha256_file(fetch_listed(arch, e)[0])
        out[n] = e
    return out


def gen_tools(arch, idx):
    """Pins of ports/alpine/genworld and its dependencies, from Alpine's own packages only; an unchanged package keeps its pin."""
    old = read_genlock(arch) if os.path.exists(genlock_path(arch)) else {}
    return closure_pins(arch, vanilla(idx), read_list(os.path.join(ADIR, "genworld")), old)


def world_names(idx, names):
    """`names` with a virtual one (clang) replaced by the package that provides it."""
    out = []
    for n in names:
        if n not in idx:
            prov = [(p, v) for p in idx.values() for b, _, v in (x.partition("=") for x in p["prov"]) if b == n]
            if not prov:
                die("package %s is not in the index" % n)
            n = best_provider(prov)
        out.append(n)
    return out


def vanilla(idx):
    return {n: p for n, p in idx.items() if p["repo"] != "leandros"}


def write_genlock(arch, pkgs):
    text = "# release %s\n# tools of the container that makes the generated tar (genworld); scripts/alpine-lock.py genlock\n" % REL
    for n, p in sorted(pkgs.items()):
        text += "pkg %s %s %s %s %s -\n" % (n, p["ver"], p["repo"], p["C"], p["sha256"])
    write_atomic(genlock_path(arch), text.encode())


def cmd_genlock(arch):
    global REL
    REL = lock_release(arch)
    pkgs = gen_tools(arch, load_index(arch, True))
    write_genlock(arch, pkgs)
    print("%s: %d generator tool packages" % (arch, len(pkgs)))


def private_list():
    """[(package, member path, path in the image)] of ports/alpine/private.list: files taken out of a package that is not installed."""
    p = os.path.join(ADIR, "private.list")
    out = [tuple(line.split()) for line in read_list(p)] if os.path.exists(p) else []
    for t in out:
        if len(t) != 3 or not t[2].startswith("/"):
            die("private.list: a line needs <package> <member path> </path in the image>: %r" % (t,))
    return out


def privlock_path(arch):
    return os.path.join(ADIR, arch + ".privlock")


def read_privlock(arch):
    out = {}
    if os.path.exists(privlock_path(arch)):
        for line in open(privlock_path(arch)):
            t = line.split()
            if t and t[0] == "pkg":
                out[t[1]] = {"name": t[1], "ver": t[2], "repo": t[3], "C": t[4], "sha256": t[5], "scripts": []}
    return out


def follow_private(arch, idx):
    """Pin the packages of private.list at the version the index has; an unchanged one keeps its pin."""
    old, out = read_privlock(arch), {}
    for n in sorted({t[0] for t in private_list()}):
        if n not in idx:
            die("private.list: no package %s for %s" % (n, arch))
        p = idx[n]
        if n in old and old[n]["ver"] == p["ver"] and old[n]["C"] == p["C"]:
            out[n] = old[n]
            continue
        if n in old:
            refuse_downgrades([(n, old[n]["ver"], p["ver"], arch)])
        e = {"name": n, "ver": p["ver"], "repo": p["repo"], "C": p["C"], "sha256": "", "scripts": []}
        e["sha256"] = sha256_file(fetch_listed(arch, e)[0])
        out[n] = e
    if out != old:
        text = "# release %s\n# packages of private.list; scripts/alpine-lock.py private\n" % REL
        for n, p in sorted(out.items()):
            text += "pkg %s %s %s %s %s -\n" % (n, p["ver"], p["repo"], p["C"], p["sha256"])
        write_atomic(privlock_path(arch), text.encode())
    return out


def private_files(arch):
    """[(path in the image, unpacked file in the cache)] of private.list, from the pinned packages."""
    global REL
    REL = lock_release(arch) or REL
    pins, out, members = read_privlock(arch), [], {}
    for name, member, dest in private_list():
        if name not in pins:
            die("private.list: %s is not in %s; run alpine-lock.py private %s" % (name, privlock_path(arch), arch))
        if name not in members:
            with open(fetch_pinned(arch, pins[name], arch + ".privlock"), "rb") as f:
                tf = tarfile.open(fileobj=io.BytesIO(apkdb._apk_segments(f.read())[2][1]))
            members[name] = tf, {m.name: m for m in tf}
        tf, ms = members[name]
        for _ in range(8):
            m = ms.get(member)
            if m is None or not m.issym():
                break
            member = os.path.normpath(os.path.join(os.path.dirname(member), m.linkname))
        if m is None or not m.isreg():
            die("private.list: %s has no file %s" % (apk_name(pins[name]), member))
        data = tf.extractfile(m).read()
        f = os.path.join(adir(arch), "private-" + hashlib.sha256(data).hexdigest())
        if not os.path.exists(f) or sha256_file(f) != f.rsplit("-", 1)[1]:
            write_atomic(f, data)
        out.append((dest, f))
    return out


def cmd_private(arch):
    global REL
    REL = lock_release(arch)
    pins = follow_private(arch, load_index(arch, True))
    print("%s: %s" % (arch, ", ".join("%s %s" % (n, p["ver"]) for n, p in sorted(pins.items())) or "no private packages"))


# ---- packages of the container ports (ports/alpine/portworld -> <arch>.portlock) --------------------------------------
def portlock_path(arch):
    return os.path.join(ADIR, arch + ".portlock")


def port_world():
    """{group: [packages]} of ports/alpine/portworld."""
    out = {}
    for line in read_list(os.path.join(ADIR, "portworld")):
        t = line.split()
        out.setdefault(t[0], []).extend(t[1:])
    return out


def read_portlock(arch):
    """({package: pin}, {group: [package names]})"""
    pkgs, groups = {}, {}
    try:
        lines = open(portlock_path(arch)).read().splitlines()
    except FileNotFoundError:
        die("%s missing; run: alpine-lock.py portlock %s" % (portlock_path(arch), arch))
    if lines[0] != "# release " + lock_release(arch):
        die("%s is for another release than the lock; run alpine-lock.py portlock %s" % (portlock_path(arch), arch))
    for line in lines:
        t = line.split()
        if t and t[0] == "pkg":
            pkgs[t[2]] = {"name": t[2], "ver": t[3], "repo": t[4], "C": t[5], "sha256": t[6], "scripts": []}
            for g in t[1].split(","):
                groups.setdefault(g, []).append(t[2])
    return pkgs, groups


def port_pins(arch, idx):
    """({package: pin}, {group: [names]}) for ports/alpine/portworld. What the image's lock has too is taken at the image's
    version: mkfs refuses a port's file that differs from the image package's copy. Vanilla Alpine only."""
    try:
        old = read_portlock(arch)[0]
    except SystemExit:                       # none yet, or of another release
        old = {}
    use = vanilla(idx)
    image = {n: p for n, p in read_lock(arch)[0].items() if p["repo"] != "leandros"}
    for n, p in image.items():
        q = use.get(n)
        if q is None or q["ver"] != p["ver"] or q["C"] != p["C"]:
            use[n] = index_entry(arch, p)
    pkgs, groups = {}, {}
    for g, names in sorted(port_world().items()):
        got = closure_pins(arch, use, world_names(use, names), dict(old, **image), True)
        pkgs.update(got)
        groups[g] = sorted(got)
    return pkgs, groups


def write_portlock(arch, pkgs, groups):
    """One line per package, with the groups that install it: the lines of one group are its part of the port's source hash."""
    text = "# release %s\n# packages the container ports install (portworld); scripts/alpine-lock.py portlock\n" % REL
    for n, p in sorted(pkgs.items()):
        text += "pkg %s %s %s %s %s %s\n" % (",".join(sorted(g for g in groups if n in groups[g])), n, p["ver"], p["repo"], p["C"], p["sha256"])
    if not os.path.exists(portlock_path(arch)) or open(portlock_path(arch)).read() != text:
        write_atomic(portlock_path(arch), text.encode())


def cmd_portlock(arch):
    global REL
    REL = lock_release(arch)
    pkgs, groups = port_pins(arch, load_index(arch, True))
    write_portlock(arch, pkgs, groups)
    print("%s: %d packages for the container ports %s" % (arch, len(pkgs), " ".join("%s(%d)" % (g, len(v)) for g, v in sorted(groups.items()))))


def cmd_portpkgs(arch, group, dest):
    """Put the locked .apk files of one port into <dest> (hash checked): its container installs exactly these, without network."""
    global REL
    REL = lock_release(arch)
    pkgs, groups = read_portlock(arch)
    if group not in groups:
        die("%s has no group %s; run alpine-lock.py portlock %s" % (portlock_path(arch), group, arch))
    os.makedirs(dest, exist_ok=True)
    for n in groups[group]:
        f = fetch_pinned(arch, pkgs[n], arch + ".portlock")
        d = os.path.join(dest, os.path.basename(f))
        try:
            os.link(f, d)
        except OSError:                      # another file system
            shutil.copyfile(f, d)
    print("%s: %d locked packages for %s" % (arch, len(groups[group]), group))


def container_tool(arch):
    """(podman|docker, image tag of the release for arch), chosen as the container ports do (scripts/container-lib.sh)."""
    sh = 'ROOT=$1; . "$1/scripts/container-lib.sh" >&2 && { leandros_pick_container >&2 || { echo "$CT_WHY"; exit 9; }; } && ' \
         'i=$(leandros_alpine_image "$2") && printf "%s\\n%s\\n" "$CT" "$i"'
    r = subprocess.run(["bash", "-c", sh, "bash", ROOT, arch], stdout=subprocess.PIPE, text=True)
    if r.returncode == 9:
        die("%s: the generated tar (what the packages' install triggers write) is not in the cache, and making it needs a container "
            "tool: %s. Install podman (on macOS also `podman machine init` and `podman machine start`), or docker, and build again; "
            "nothing has to be copied from another machine." % (arch, r.stdout.strip() or "none found"))
    if r.returncode:
        die("%s: no Alpine %s container image (see above)" % (arch, REL))
    return r.stdout.split()


@contextlib.contextmanager
def gen_dir():
    """The container's /out. Removed also when this process is killed. What a rootful docker leaves there belongs to root: the
    container opens its directory for everybody, and a rest that cannot be removed is no reason to fail."""
    with kill_raises():
        td = tempfile.TemporaryDirectory(prefix="alpgen-", ignore_cleanup_errors=True)
        try:
            yield td.name
        finally:
            try:
                td.cleanup()
            except OSError:   # older Pythons fail in spite of ignore_cleanup_errors where they may not change the mode
                shutil.rmtree(td.name, ignore_errors=True)


def make_generated(arch, out):
    """Make <out>/generated.tar from the locked packages and tools; -> its sha256."""
    pkgs, tools = read_lock(arch)[0], read_genlock(arch)
    missing = [n for n in SCAFFOLD if n not in tools]
    if missing:
        die("%s: %s not in %s; run alpine-lock.py genlock %s" % (arch, ", ".join(missing), genlock_path(arch), arch))
    ct, image = container_tool(arch)
    for name, ps in (("apklist.txt", pkgs.values()), ("tools.txt", tools.values()), ("scaffold.txt", [tools[n] for n in SCAFFOLD])):
        with open(os.path.join(out, name), "w") as f:
            f.write("\n".join(sorted(apk_name(p) for p in ps)) + "\n")
    make_stub_apk(os.path.join(out, "leandros-held-1-r0.apk"), _held_provides(arch))
    cmd_fetch(arch)
    for p in tools.values():
        fetch_pinned(arch, p, arch + ".genlock")
    print("%s: making the generated tar (%s, no network)" % (arch, os.path.basename(ct)), flush=True)
    name = "apkpkgs-gen-%s-%d" % (arch, os.getpid())
    try:
        r = subprocess.run(
            [ct, "run", "--rm", "--name", name, "--network", "none", "--pids-limit", "512",
             "-v", os.path.join(adir(arch), REL) + ":/pkgs:ro", "-v", out + ":/out", "-v", HERE + ":/s:ro",
             "-v", os.path.join(ROOT, "ports", "firefox", "icons.txt") + ":/icons.txt:ro", image, "sh", "-c", CONTAINER_SH])
    except BaseException:       # interrupted: the container would go on without its client
        subprocess.run([ct, "rm", "-f", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        raise
    if r.returncode:
        die("container run failed (%d)" % r.returncode)
    return sha256_file(os.path.join(out, "generated.tar"))


def store_generated(arch, out, sha):
    dst = os.path.join(adir(arch), "generated-%s.tar" % sha)
    tmp = "%s.tmp.%d" % (dst, os.getpid())
    shutil.copy(os.path.join(out, "generated.tar"), tmp)
    os.replace(tmp, dst)
    return dst


def generated_tar(arch):
    """Path of the generated tar the lock names. Not in the cache: made here, and used only when it has the locked hash."""
    want = read_lock(arch)[2]
    if not want:
        die("%s.lock names no generated tar; run alpine-lock.py generated %s and commit the lock" % (arch, arch))
    dst = os.path.join(adir(arch), "generated-%s.tar" % want)

    def good():
        return os.path.exists(dst) and sha256_file(dst) == want
    if good():
        return dst
    with open(os.path.join(adir(arch), ".generated.lock"), "w") as lf:
        fcntl.flock(lf, fcntl.LOCK_EX)       # parallel builds: one makes it, the others use it
        if good():
            return dst
        with gen_dir() as out:
            sha = make_generated(arch, out)
            if sha != want:
                die("%s: the generated tar made here has sha256 %s, the lock wants %s; it is not used. The lock, its .genlock or the "
                    "scripts that make it do not belong together: run alpine-lock.py generated %s and commit the lock." % (arch, sha, want, arch))
            return store_generated(arch, out, sha)


def cmd_generated(arch):
    with gen_dir() as out:
        sha = make_generated(arch, out)
        f = store_generated(arch, out, sha)
        pkgs, held, _ = read_lock(arch)
        write_lock(arch, pkgs, held, sha)
        print("%s: generated-%s.tar (%d bytes)" % (arch, sha[:12], os.path.getsize(f)))
        import alpinepkgs
        alpinepkgs.crosscheck(arch, os.path.join(out, "db"))


# ---- container-side helpers (run inside alpine:<release> with python3) -------------------------
def _owned(R):
    files, dirs = set(), set()
    cur = None
    for line in open(os.path.join(R, "lib/apk/db/installed")):
        line = line.rstrip("\n")
        if line.startswith("F:"):
            cur = line[2:]
            dirs.add(cur)
        elif line.startswith("R:") and cur is not None:
            files.add(cur + "/" + line[2:])
        elif not line:
            cur = None
    return files, dirs


# per-machine state a package post-install made in the scratch root: never part of an image
UNOWNED_NEVER = ("etc/machine-id", "var/lib/dbus/machine-id")
UNOWNED_SKIP = ("lib/apk", "etc/apk", "var", "proc", "sys", "dev", "run", "tmp")


def _unowned(R, G, cap=None):
    """Copy files the packages did not own (trigger output) from R into G.
    Safe by construction: regular files and symlinks only (never followed),
    pseudo/host trees skipped, G must be outside R, other filesystems skipped,
    and the total copied is capped (LEANDROS_UNOWNED_CAP_MB, default 2048)."""
    if cap is None:
        cap = int(os.environ.get("LEANDROS_UNOWNED_CAP_MB", "2048")) * 1048576
    R, G = os.path.realpath(R), os.path.realpath(G)
    if G == R or G.startswith(R + os.sep) or R.startswith(G + os.sep):
        die("_unowned: output %s must not overlap the walked tree %s" % (G, R))
    files, _ = _owned(R)
    root_dev = os.lstat(R).st_dev
    total = 0
    for dp, dn, fn in os.walk(R, followlinks=False):
        rel_d = os.path.relpath(dp, R)
        if rel_d == ".":
            rel_d = ""
        if rel_d.startswith(UNOWNED_SKIP):
            dn[:] = []
            continue
        dn[:] = [d for d in dn if not os.path.islink(os.path.join(dp, d))
                 and os.lstat(os.path.join(dp, d)).st_dev == root_dev
                 and (rel_d + "/" + d).lstrip("/") not in UNOWNED_SKIP]
        for n in fn + [d for d in os.listdir(dp) if os.path.islink(os.path.join(dp, d)) and d not in fn]:
            rel = (rel_d + "/" + n).lstrip("/")
            if rel in files or rel in UNOWNED_NEVER:
                continue
            src = os.path.join(dp, n)
            st = os.lstat(src)
            islnk = stat.S_ISLNK(st.st_mode)
            if not islnk and not stat.S_ISREG(st.st_mode):
                continue                       # devices, fifos, sockets
            if not islnk:
                total += st.st_size
                if total > cap:
                    die("_unowned: copied more than the %d MiB cap (at %s); aborting" % (cap >> 20, rel))
            dst = os.path.join(G, rel)
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            if islnk:
                os.symlink(os.readlink(src), dst)
            else:
                shutil.copy2(src, dst, follow_symlinks=False)
    print("_unowned: %d bytes copied" % total)


def _icons(listfile, G):
    import ctypes
    gtk = ctypes.CDLL("libgtk-3.so.0")
    gio = ctypes.CDLL("libgio-2.0.so.0")
    gio.g_resources_enumerate_children.restype = ctypes.POINTER(ctypes.c_char_p)
    gio.g_resources_lookup_data.restype = ctypes.c_void_p
    gio.g_bytes_get_data.restype = ctypes.c_void_p
    gio.g_bytes_get_data.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_size_t)]
    gtk.gtk_init_check(None, None)
    css = []

    def walk(path):
        kids = gio.g_resources_enumerate_children(path.encode(), 0, None)
        if not kids:
            return
        i = 0
        while kids[i]:
            k = kids[i].decode()
            p = path + k
            if k.endswith("/"):
                walk(p)
            elif k.endswith(".css"):
                b = gio.g_resources_lookup_data(p.encode(), 0, None)
                if b:
                    n = ctypes.c_size_t()
                    d = gio.g_bytes_get_data(b, ctypes.byref(n))
                    css.append(ctypes.string_at(d, n.value).decode("utf8", "replace"))
            i += 1
    walk("/org/gtk/libgtk/")
    names = set(re.findall(r"gtk-icontheme\([\"']([^\"']*)", "\n".join(css)))
    for l in read_list(listfile):
        names.add(l.split()[0])
    T = os.path.join(G, "usr/share/icons/Adwaita")
    dirs, log = set(), []
    for name in sorted(names):
        src = None
        for dp, _, fn in sorted(os.walk("/usr/share/icons/Adwaita")):
            if name + ".svg" in fn:
                src = os.path.join(dp, name + ".svg")
                break
        if not src:
            log.append("missing " + name)
            continue
        ctx = os.path.basename(os.path.dirname(src))
        for sz in (16, 24, 32, 48):
            d = "%dx%d/%s" % (sz, sz, ctx)
            os.makedirs(os.path.join(T, d), exist_ok=True)
            subprocess.check_call(["rsvg-convert", "-w", str(sz), "-h", str(sz), "-o",
                                   os.path.join(T, d, name + ".png"), src])
            dirs.add((d, sz, ctx))
        log.append("icon    %s  <- %s" % (name, os.path.relpath(src, "/usr/share/icons/Adwaita")))
    if not os.path.exists(os.path.join(T, "16x16/status/image-missing.png")):
        die("no image-missing rendered")
    dirs = sorted(dirs)
    with open(os.path.join(T, "index.theme"), "w") as f:
        f.write("[Icon Theme]\nName=Adwaita\nComment=LeandrOS subset of Adwaita, pre-rendered to PNG (ports/firefox)\n"
                "Inherits=hicolor\nHidden=true\nDirectories=%s\n" % "".join(d + "," for d, _, _ in dirs))
        for d, sz, ctx in dirs:
            f.write("\n[%s]\nSize=%d\nType=Fixed\nContext=%s\n" % (d, sz, ctx[:1].upper() + ctx[1:]))
    subprocess.check_call(["gtk-update-icon-cache", "-f", "-t", T])
    open(os.path.join(G, "usr/share/icons/Adwaita", "ICONS.txt"), "w").write("\n".join(log) + "\n")


def _tar(G, out):
    with tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as t:
        for dp, dn, fn in sorted(os.walk(G)):
            dn.sort()
            for n in sorted(fn + [d for d in dn if os.path.islink(os.path.join(dp, d))]):
                p = os.path.join(dp, n)
                ti = t.gettarinfo(p, os.path.relpath(p, G))
                ti.uid = ti.gid = 0
                ti.uname = ti.gname = ""
                ti.mtime = 0
                ti.pax_headers = {}
                if ti.isreg():
                    with open(p, "rb") as f:
                        t.addfile(ti, f)
                else:
                    t.addfile(ti)


def main(argv):
    if len(argv) < 2:
        die(__doc__)
    c = argv[1]
    if c == "_unowned":
        return _unowned(argv[2], argv[3])
    if c == "_icons":
        return _icons(argv[2], argv[3])
    if c == "_tar":
        return _tar(argv[2], argv[3])
    if len(argv) < 3 or argv[2] not in ARCHS:
        die("usage: alpine-lock.py refresh|fetch|verify|generated|genlock|private|portlock|portpkgs|match|check|mirror <aarch64|x86_64> [--cached] [--generated] [--keep [name ...]]")
    arch, flags = argv[2], argv[3:]
    if c == "refresh":
        keep = flags[flags.index("--keep") + 1:] if "--keep" in flags else None
        cmd_refresh(arch, "--cached" in flags, "--generated" in flags, keep and [n for n in keep if not n.startswith("--")])
    elif c == "fetch":
        cmd_fetch(arch)
        private_files(arch)
        # Unpacked here and not first by the packer: a step whose inputs are written while it runs is not recorded, so the
        # build after a change of the lock made the image, and the next build made it again.
        import alpinepkgs
        alpinepkgs.generated_tree(arch)
    elif c == "check":
        cmd_check(arch)
    elif c == "match":
        cmd_match(arch)
    elif c == "mirror":
        cmd_mirror(arch)
    elif c == "generated":
        cmd_generated(arch)
    elif c == "genlock":
        cmd_genlock(arch)
    elif c == "private":
        cmd_private(arch)
    elif c == "portlock":
        cmd_portlock(arch)
    elif c == "portpkgs" and len(flags) == 2:
        cmd_portpkgs(arch, *flags)
    elif c == "verify":
        cmd_fetch(arch, verify_only=True)
    else:
        die("unknown command " + c)


if __name__ == "__main__":
    main(sys.argv)
