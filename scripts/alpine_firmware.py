#!/usr/bin/env python3
"""Firmware blobs for the LeandrOS image come from Alpine's linux-firmware-* / bluez-firmware packages.

  alpine_firmware.py refresh [--cached]   resolve ports/alpine/firmware.list against the locked Alpine release
                                          and write ports/alpine/firmware.lock (apk sha256 pins)
  alpine_firmware.py fetch   <arch>       download + verify the locked apks (cache: ~/.cache/leandros/apk)
  alpine_firmware.py stage   <arch>       fetch, then materialise ONLY the listed files, decompressed, under
                                          <fwcache>/<arch>/lib/firmware/... (prints one line per file)
  alpine_firmware.py check                exit 1 when a locked firmware package has a newer version
  alpine_firmware.py selftest <arch>

ports/alpine/firmware.list: `<arch> <package> <member path in the apk> <dest under /lib/firmware, plain | - >`.
Alpine ships every blob zstd-compressed (`*.zst`) and uses symlinks (also across subpackages, e.g.
brcm/ -> ../cypress/); the member path is resolved through the symlinks of all listed packages and a
trailing `.zst` is decompressed at stage time, so the kernel (which has no zstd loader) sees the same
plain files it always requested. Only the listed files are staged: linux-firmware-intel alone is 120 MB.
These files are not tracked in the apk db of the image (they are not part of the world).

firmware.lock: `# release vX.Y`, then `fw <arch> <name> <ver> <repo> <sha256 of the .apk>`,
`file <arch> <dest> <sha256 of the plain file> <permanent URL | ->` and `lic <upstream tag> <file> <sha256>` lines (see below).

When nobody serves the pinned apk any more (Alpine edge deletes old versions), the listed files come one by one from the
`file` URLs instead: upstream linux-firmware at the package's tag, or the RPi-Distro commits Alpine builds the Pi files
from. git.kernel.org refuses some machines, so a linux-firmware file has two more sources: the GitLab mirror of the same
tree and the release archive on cdn.kernel.org. All stay available, so no copy of the firmware is kept anywhere in our repositories. The sha256 is checked on
both ways, so the image is the same whichever way was used.

Licences: Alpine's linux-firmware-* subpackages ship no licence text, but the redistribution terms of most blobs
require it to travel with them. So `stage` also materialises upstream linux-firmware's WHENCE and, for every
listed file, the LICENCE.* / LICENSE.* file its WHENCE block names (SPDX LicenseRef-<file>), from the upstream
tag equal to the locked package version (20261124-r1 -> tag 20261124), as /lib/firmware/WHENCE and
/lib/firmware/<LICENCE file>. Each is pinned by sha256 in firmware.lock (`refresh` writes the pins).
The release is the one of ports/alpine/<arch>.lock; stdlib only (zstd via compression.zstd or the zstd CLI).
"""
import hashlib
import importlib.util
import io
import lzma
import os
import posixpath
import re
import shutil
import subprocess
import sys
import tarfile
import urllib.error
import urllib.parse
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import apkdb  # noqa: E402

_spec = importlib.util.spec_from_file_location("alpine_lock", os.path.join(HERE, "alpine-lock.py"))
lk = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(lk)

LIST = os.path.join(lk.ADIR, "firmware.list")
LOCK = os.path.join(lk.ADIR, "firmware.lock")
FWCACHE = os.environ.get("LEANDROS_FW_CACHE", os.path.expanduser(
    os.path.join(os.environ.get("XDG_CACHE_HOME", "~/.cache"), "leandros/alpine-fw")))
die = lk.die


def read_list(arch=None):
    out = []
    for line in open(LIST):
        t = line.split("#")[0].split()
        if not t:
            continue
        if len(t) != 4:
            die("bad firmware.list line: " + line.strip())
        if arch is None or t[0] == arch:
            out.append(dict(zip(("arch", "pkg", "src", "dest"), t)))
    return out


def read_lock():
    rel, pkgs = "", {}
    read_lock.lics = {}
    read_lock.files = {}
    if not os.path.exists(LOCK):
        die("%s missing; run: alpine_firmware.py refresh" % LOCK)
    for line in open(LOCK):
        t = line.split()
        if not t:
            continue
        if t[0] == "#" and len(t) > 2 and t[1] == "release":
            rel = t[2]
        elif t[0] == "fw":
            pkgs[(t[1], t[2])] = {"name": t[2], "ver": t[3], "repo": t[4], "sha256": t[5]}
        elif t[0] == "lic":
            read_lock.lics[(t[1], t[2])] = t[3]
        elif t[0] == "file":
            read_lock.files[(t[1], t[2])] = (t[3], t[4])
    return rel, pkgs


def zstd_decompress(b):
    try:
        from compression import zstd
        return zstd.decompress(b)
    except ImportError:
        pass
    r = subprocess.run(["zstd", "-dc"], input=b, stdout=subprocess.PIPE, check=False)
    if r.returncode:
        die("zstd -d failed (need python >= 3.14 or the zstd CLI)")
    return r.stdout


UPSTREAM = "https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain"
MIRROR = "https://gitlab.com/kernel-firmware/linux-firmware/-/raw"          # the same tags; git.kernel.org refuses some machines (403)
ARCHIVE = "https://cdn.kernel.org/pub/linux/kernel/firmware/linux-firmware-%s.tar.xz"   # the release, 650 MB: only when both refuse
LICCACHE = os.path.join(FWCACHE, "upstream")


def upstream_tag(pkgs):
    tags = {p["ver"].rsplit("-r", 1)[0] for p in pkgs.values()}
    if len(tags) != 1:
        die("firmware packages span several linux-firmware versions: %s" % sorted(tags))
    return tags.pop()


def lock_paths(tag):
    """Paths in the linux-firmware tree that the lock names, of any tag: what one pass over the archive should keep."""
    read_lock()
    out = {"WHENCE"} | {"LICENSES/" + n for _, n in read_lock.lics}
    for _, url in read_lock.files.values():
        if url.startswith(UPSTREAM + "/"):
            out.add(urllib.parse.unquote(url[len(UPSTREAM) + 1:].split("?")[0]))
    return out


def from_archive(tag, path):
    """Bytes of `path` from the release archive, or None when it has no such file. One download serves every file the lock
    names: they are kept in the cache, the archive is not."""
    keep = os.path.join(LICCACHE, tag, ".archive")
    f = os.path.join(keep, path)
    if not os.path.exists(f):
        url = ARCHIVE % tag
        print("alpine_firmware: reading %s from %s (about 650 MB, once)" % (path, url), file=sys.stderr)
        want = lock_paths(tag) | {path}

        def go():
            with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "curl/8"}), timeout=60) as r, \
                    tarfile.open(fileobj=r, mode="r|xz") as t:
                for m in t:
                    rel = m.name.partition("/")[2]
                    if m.isreg() and rel in want:
                        out = os.path.join(keep, rel)
                        os.makedirs(os.path.dirname(out), exist_ok=True)
                        lk.write_atomic(out, t.extractfile(m).read())
        lk.netretry.retry(go, url)
    if not os.path.exists(f):
        return None
    with open(f, "rb") as fh:
        return fh.read()


def upstream_get(tag, path, want=None):
    """Bytes of a file of the linux-firmware tree at <tag>: git.kernel.org, its GitLab mirror, the release archive; None when
    the tree has no such file. With `want` only bytes of that sha256 count, wherever they come from."""
    q, tried = urllib.parse.quote(path), []
    for url in ("%s/%s?h=%s" % (UPSTREAM, q, tag), "%s/%s/%s" % (MIRROR, tag, q), None):
        try:
            data = fetch_url(url) if url else from_archive(tag, path)
        except (OSError, tarfile.TarError, lzma.LZMAError, EOFError) as ex:
            tried.append("%s: %s" % (url or ARCHIVE % tag, ex))
            continue
        if data is None and not tried:
            return None                  # the tree itself says so
        if data is not None and want in (None, hashlib.sha256(data).hexdigest()):
            return data
        tried.append("%s: %s" % (url or ARCHIVE % tag, "no such file" if data is None else "wrong file: sha256 " + hashlib.sha256(data).hexdigest()))
    die("cannot fetch linux-firmware %s %s%s\n%s" % (tag, path, " with sha256 " + want if want else "", "\n".join("  - " + t for t in tried)))


def upstream_fetch(tag, name, want=None):
    """Upstream file at <tag> (cached); with `want` the sha256 must match."""
    f = os.path.join(LICCACHE, tag, name)
    if os.path.exists(f) and (not want or lk.sha256_file(f) == want):
        return f
    data = upstream_get(tag, "WHENCE" if name == "WHENCE" else "LICENSES/" + name, want)
    if data is None:
        die("linux-firmware %s has no %s" % (tag, name))
    os.makedirs(os.path.dirname(f), exist_ok=True)
    lk.write_atomic(f, data)
    return f


def licence_names(whence, ents):
    """Licence file names WHENCE assigns to the listed files (blocks are split by dashed lines)."""
    blocks, cur = [], []
    for line in open(whence, encoding="utf-8", errors="replace").read().split("\n"):
        if line.startswith("-----"):
            blocks.append(cur)
            cur = []
        else:
            cur.append(line)
    blocks.append(cur)
    out = set()
    for e in ents:
        base = posixpath.basename(e["src"][:-4] if e["src"].endswith(".zst") else e["src"])
        terms = {base, posixpath.basename(e["dest"]) if e["dest"] != "-" else base}
        terms.add(base.replace("-standard", ""))   # Alpine's cyfmac43455-sdio-standard.bin is WHENCE's cyfmac43455-sdio.bin
        found = False
        for b in blocks:
            refs = [l.replace('"', "") for l in b if l.startswith(("File:", "Link:", "RawFile:"))]
            if any(t and ("/" + t in l or " " + t in l or "> " + t in l) for l in refs for t in terms):
                for l in b:
                    if l.startswith("SPDX-License-Identifier:"):
                        names = [m.rstrip(".") for m in re.findall(r"LicenseRef-([A-Za-z0-9_.\-]+)", l)]
                        out.update(names)
                        found = found or bool(names)
        if not found and "raspberrypi" in e["src"]:
            # Alpine's own Pi model links (.bin/.clm_blob/.hcd into cypress/) are not WHENCE names; they are the Cypress files
            out.add("LICENCE.cypress")
            found = True
        if not found:
            die("WHENCE names no LicenseRef licence for %s (%s)" % (e["dest"], e["src"]))
    return sorted(out)


def licences(arch, ents, pkgs):
    """-> [(file name, host path)]: WHENCE + the licence files of the listed blobs, sha256-pinned in the lock."""
    tag = upstream_tag({k: v for k, v in pkgs.items() if k[0] == arch})
    read_lock()
    res = []
    for name in ["WHENCE"] + licence_names(upstream_fetch(tag, "WHENCE"), ents):
        want = read_lock.lics.get((tag, name)) or die("licence %s@%s not in firmware.lock; run refresh" % (name, tag))
        res.append((name, upstream_fetch(tag, name, want)))
    return res


APORTS = "https://gitlab.alpinelinux.org/alpine/aports/-/raw"
RPI = "https://raw.githubusercontent.com/RPi-Distro"


def fetch_url(url):
    """Bytes, or None when the server says the file does not exist; OSError otherwise."""
    try:
        return lk.netretry.retry(lambda: urllib.request.urlopen(
            urllib.request.Request(url, headers={"User-Agent": "curl/8"}), timeout=60).read(), url)
    except urllib.error.HTTPError as ex:
        if ex.code == 404:
            return None
        raise


def http_get(url, want=None):
    """fetch_url(), an error ends the run. A linux-firmware file has two more sources (upstream_get)."""
    if url.startswith(UPSTREAM + "/"):
        path, _, tag = url[len(UPSTREAM) + 1:].partition("?h=")
        return upstream_get(tag, urllib.parse.unquote(path), want)
    try:
        return fetch_url(url)
    except OSError as ex:
        die("cannot fetch %s: %s" % (url, ex))


def permanent_urls(tag, apkbuild, real):
    """Candidate upstream URLs of a member path: the linux-firmware tag, then the RPi-Distro commits of the APKBUILD."""
    rel = real[len("lib/firmware/"):]
    rel = rel[:-4] if rel.endswith(".zst") else rel
    out = ["%s/%s?h=%s" % (UPSTREAM, urllib.parse.quote(rel), tag)]
    commit = dict(re.findall(r"^(_rpi_\w+)=([0-9a-f]{40})$", apkbuild, re.M))
    plain = urllib.parse.quote(rel.replace(".rpiltd.", "."))   # Alpine renames a Pi file that collides with upstream
    if "_rpi_brcm" in commit:
        out.append("%s/firmware-nonfree/%s/debian/added-firmware/%s" % (RPI, commit["_rpi_brcm"], plain))
    if "_rpi_bt" in commit:
        out.append("%s/bluez-firmware/%s/debian/firmware/broadcom/%s" % (RPI, commit["_rpi_bt"], posixpath.basename(plain)))
    return out


def file_lines(arch, ents, fw):
    """`file` lines for the listed files of the apks just pinned; a file no permanent source has gets `-` and a warning."""
    apks = {n: lk.apk_path(arch, {"name": n, "ver": p["ver"]}) for n, p in fw.items()}
    builds, out = {}, []
    for e, real, data in unpack(ents, apks):
        ver = fw[e["pkg"]]["ver"]
        c = (lk.pkginfo(apks[e["pkg"]]).get("commit") or [""])[0]
        if c not in builds:
            builds[c] = (http_get("%s/%s/main/linux-firmware/APKBUILD" % (APORTS, c)) or b"").decode()
        sha, url = hashlib.sha256(data).hexdigest(), "-"
        for u in permanent_urls(ver.rsplit("-r", 1)[0], builds[c], real):
            got = http_get(u)
            if got is not None and hashlib.sha256(got).hexdigest() == sha:
                url = u
                break
        if url == "-":
            print("alpine_firmware: WARNING: no permanent source has %s (%s)" % (e["dest"], real), file=sys.stderr)
        out.append("file %s %s %s %s" % (arch, e["dest"], sha, url))
    return out


def cmd_refresh(cached):
    rel = lk.lock_release("x86_64")
    if not rel or rel != lk.lock_release("aarch64"):
        die("x86_64.lock and aarch64.lock disagree on the release")
    lk.REL = rel
    lines = ["# release %s" % rel,
             "# Alpine firmware pins for ports/alpine/firmware.list; generated by scripts/alpine_firmware.py refresh"]
    for arch in lk.ARCHS:
        names = sorted({e["pkg"] for e in read_list(arch)})
        if not names:
            continue
        idx = lk.load_index(arch, cached)
        for n in names:
            p = idx.get(n)
            if p is None:
                die("%s not in Alpine %s/%s" % (n, rel, arch))
            f, _ = lk.fetch_listed(arch, {"name": n, "ver": p["ver"], "repo": p["repo"], "C": p["C"]})
            lines.append("fw %s %s %s %s %s" % (arch, n, p["ver"], p["repo"], lk.sha256_file(f)))
    npk = len(lines) - 2
    pins = {}
    for arch in lk.ARCHS:
        ents = read_list(arch)
        if not ents:
            continue
        tag = upstream_tag({(arch, e["pkg"]): {"ver": l.split()[3]} for e in ents for l in lines if l.startswith("fw %s %s " % (arch, e["pkg"]))})
        for name in ["WHENCE"] + licence_names(upstream_fetch(tag, "WHENCE"), ents):
            pins[(tag, name)] = lk.sha256_file(upstream_fetch(tag, name))
    for arch in lk.ARCHS:
        fw = {l.split()[2]: {"ver": l.split()[3]} for l in lines if l.startswith("fw %s " % arch)}
        lines += file_lines(arch, read_list(arch), fw) if fw else []
    lines += ["lic %s %s %s" % (t, n, h) for (t, n), h in sorted(pins.items())]
    open(LOCK, "w").write("\n".join(lines) + "\n")
    print("wrote %s (%d packages, %d licence files)" % (LOCK, npk, len(pins)))


def apk_file(arch, p):
    lk.REL = read_lock()[0]
    return lk.fetch_pinned(arch, p, "firmware.lock")


def unpack(ents, apks):
    """Yield (entry, resolved member path, plain bytes) of every listed file; apks = {package: .apk path}."""
    members = {}
    for n in sorted(apks):
        segs = apkdb._apk_segments(open(apks[n], "rb").read())
        tf = tarfile.open(fileobj=io.BytesIO(segs[2][1]))
        for m in tf:
            members[m.name] = (tf, m)

    def resolve(path):
        for _ in range(8):
            if path not in members:
                die("firmware member %s not found in the listed packages" % path)
            tf, m = members[path]
            if m.issym():
                path = posixpath.normpath(posixpath.join(posixpath.dirname(path), m.linkname))
            elif m.islnk():
                path = m.linkname
            else:
                return tf, m, path
        die("symlink loop at " + path)

    for e in ents:
        if e["dest"] == "-":   # "-" only pulls the package in (cross-package symlink targets)
            continue
        tf, m, real = resolve(e["src"])
        data = tf.extractfile(m).read()
        yield e, real, zstd_decompress(data) if real.endswith(".zst") else data


def from_permanent(arch, files):
    """Yield (entry, None, bytes) from the `file` URLs of the lock (hash checked by the caller)."""
    for e in files:
        want, url = read_lock.files.get((arch, e["dest"]), ("", "-"))
        if url == "-":
            die("%s has no permanent source in firmware.lock" % e["dest"])
        data = http_get(url, want)
        if data is None:
            die("%s: %s is gone too" % (e["dest"], url))
        yield e, None, data


def cmd_fetch(arch):
    _, pkgs = read_lock()
    print("%s: %d firmware packages ok, %d files staged" % (arch, sum(1 for k in pkgs if k[0] == arch), len(stage(arch))))


def stage(arch):
    """-> [(dest dir under the image root, file name, host path, src description)] after materialising them."""
    ents = read_list(arch)
    if not ents:
        return []
    files = [e for e in ents if e["dest"] != "-"]   # "-" only pulls the package in (cross-package symlink targets)
    _, pkgs = read_lock()
    key = hashlib.sha256()
    for n in sorted({e["pkg"] for e in ents}):
        p = pkgs.get((arch, n)) or die("%s not in firmware.lock; run refresh" % n)
        key.update(p["sha256"].encode())
    key.update(open(LIST, "rb").read())
    root = os.path.join(FWCACHE, arch, key.hexdigest()[:16])
    done = os.path.join(root, ".done")
    if not os.path.exists(done):
        try:
            src = unpack(ents, {n: apk_file(arch, pkgs[(arch, n)]) for n in sorted({e["pkg"] for e in ents})})
        except lk.PinGone as ex:
            print("%s\nalpine_firmware: taking the %d listed files from their permanent sources instead" % (ex, len(files)), file=sys.stderr)
            src = from_permanent(arch, files)
        shutil.rmtree(root, ignore_errors=True)
        for e, _, data in src:
            want = read_lock.files.get((arch, e["dest"]), ("", ""))[0] or die("%s not in firmware.lock; run refresh" % e["dest"])
            got = hashlib.sha256(data).hexdigest()
            if got != want:
                die("%s: sha256 %s != firmware.lock %s" % (e["dest"], got, want))
            out = os.path.join(root, "lib/firmware", e["dest"])
            os.makedirs(os.path.dirname(out), exist_ok=True)
            with open(out, "wb") as fh:
                fh.write(data)
            os.chmod(out, 0o644)
        open(done, "w").close()
    link = os.path.join(FWCACHE, arch, "current")   # stable path for host tests (drivers/*-tests)
    try:
        if os.path.islink(link) or os.path.exists(link):
            os.unlink(link)
        os.symlink(os.path.basename(root), link)
    except OSError:
        pass
    res = []
    for e in files:
        d, name = posixpath.split(e["dest"])
        res.append(("/lib/firmware" + ("/" + d if d else ""), name,
                    os.path.join(root, "lib/firmware", e["dest"]), "%s:%s" % (e["pkg"], e["src"])))
    for name, host in licences(arch, ents, pkgs):
        res.append(("/lib/firmware", name, host, "linux-firmware@%s:%s" % (upstream_tag({k: v for k, v in pkgs.items() if k[0] == arch}), name)))
    return res


def cmd_check():
    rel, pkgs = read_lock()
    lk.REL = rel
    stale = []
    for arch in lk.ARCHS:
        idx = lk.load_index(arch, False)
        for (a, n), p in sorted(pkgs.items()):
            if a == arch and lk.vcmp(idx[n]["ver"], p["ver"]) > 0:
                print("%s: %s %s -> %s" % (arch, n, p["ver"], idx[n]["ver"]))
                stale.append(n)
    print("firmware lock %s is %s" % (rel, "STALE" if stale else "current"))
    sys.exit(1 if stale else 0)


def main(argv):
    c = argv[1] if len(argv) > 1 else ""
    if c == "refresh":
        cmd_refresh("--cached" in argv)
    elif c == "check":
        cmd_check()
    elif c in ("fetch", "stage", "selftest") and len(argv) > 2 and argv[2] in lk.ARCHS:
        if c == "fetch":
            cmd_fetch(argv[2])
        else:
            for d, n, h, s in stage(argv[2]):
                print("%s/%s  %d  %s  <- %s" % (d, n, os.path.getsize(h), hashlib.sha256(open(h, "rb").read()).hexdigest(), s))
    else:
        die(__doc__)


if __name__ == "__main__":
    main(sys.argv)
