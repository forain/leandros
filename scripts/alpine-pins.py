#!/usr/bin/env python3
"""The pinned Alpine packages of every lock in ports/alpine: are they still served, and copies of them (stdlib only).

  alpine-pins.py check [--quiet]      ask the package repositories for every pin (HEAD, a few per second) and list those
                                      that vanished. Exit 0: all served; 1: some vanished, a clean build still works
                                      (mirror or permanent source); 2: a clean build fails; 3: no clear answer (network)
  alpine-pins.py export <dir> [--all] [--fetch]
                                      put every cached pin into <dir> as <sha256>.apk (hard link, else copy). <dir> is a
                                      mirror: LEANDROS_APK_MIRRORS=<dir>, or copied to / served to another machine.
                                      linux-firmware is left out unless --all (only for our own machines, never public);
                                      --fetch downloads what the cache lacks
  alpine-pins.py plan                 what a public mirror would hold: counts, sizes, licences, and what stays out
  alpine-pins.py publish [--upload]   upload to the releases alpine-pins-<first hex digit> of $LEANDROS_PINS_REPO
                                      (forain/leandros-apk) what they lack; prints the commands unless --upload is given
"""
import collections
import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import alpine_firmware as fw  # noqa: E402

lk = fw.lk
PAUSE = float(os.environ.get("LEANDROS_PINS_PAUSE", "0.05"))   # seconds between two requests
# The public mirror takes a package only when every term of its licence is listed here: an unknown one stays out.
FREE = set("""0BSD AFL-2.1 Apache-2.0 BSD BSD-2-Clause BSD-3-Clause BSD-3-Clause-Attribution BSD-3-Clause-Clear BSD-4-Clause
 BSL-1.0 Beerware Bitstream-Vera CC-BY-SA-4.0 CC0-1.0 FTL GPL-2.0-only GPL-2.0-or-later GPL-3.0-only GPL-3.0-or-later HPND
 HPND-sell-variant ICU IJG ISC LGPL-2.0-only LGPL-2.0-or-later LGPL-2.1-only LGPL-2.1-or-later LGPL-3.0-only
 LGPL-3.0-or-later LLVM-exception Libpng MIT MIT-open-group MPL-1.1 MPL-2.0 NCSA OFL-1.1 OLDAP-2.8 OpenSSL Public-Domain
 SGI-B-2.0 SSH-OpenSSH Unlicense WTFPL X11 XFree86-1.1 Zlib blessing bzip2-1.0.6 curl
 LicenseRef-AOM-Patent-1.0 LicenseRef-Public-Domain LicenseRef-encodings-Public-Domain
 LicenseRef-digital-equipment-corporation""".split())


def all_pins():
    """[{lock, arch, name, ver, repo, sha256}] of every lock file, one entry per distinct file."""
    out = {}

    def add(lock, arch, p):
        k = (arch, p["repo"], p["name"], p["ver"], p["sha256"])
        out.setdefault(k, dict(p, arch=arch, locks=[]))["locks"].append(lock)

    spec = importlib.util.spec_from_file_location("tlock", os.path.join(HERE, "toolchain", "toolchain-lock.py"))
    tl = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(tl)
    for arch in lk.ARCHS:
        for p in lk.read_lock(arch)[0].values():
            add(arch + ".lock", arch, p)
        for line in open(os.path.join(lk.ADIR, arch + ".devlock")):
            t = line.split()
            if t and t[0] == "pkg":
                add(arch + ".devlock", arch, dict(zip(("name", "ver", "repo", "C", "sha256"), t[1:6])))
        for p in tl.read()[1].get(arch, {}).values():
            add("toolchain.lock", arch, p)
        for (a, _), p in fw.read_lock()[1].items():
            if a == arch:
                add("firmware.lock", arch, p)
    rels = {lk.lock_release(a) for a in lk.ARCHS} | {tl.read()[0], fw.read_lock()[0]}
    if len(rels) != 1:
        lk.die("the locks name different releases: %s" % sorted(rels))
    lk.REL = rels.pop()
    return sorted(out.values(), key=lambda p: (p["arch"], p["name"]))


def exists(url):
    """True, False (the server says no such file) or None (no answer)."""
    time.sleep(PAUSE)
    if url.startswith("file://"):
        return os.path.exists(url[len("file://"):])
    try:
        req = urllib.request.Request(url, method="HEAD", headers={"User-Agent": "curl/8"})
        lk.netretry.retry(lambda: urllib.request.urlopen(req, timeout=30).close(), url)
        return True
    except urllib.error.HTTPError as ex:
        return False if ex.code in (404, 410) else None
    except OSError:
        return None


def cmd_check(quiet):
    gone, lost, unknown, total = collections.Counter(), 0, 0, collections.Counter()
    for p in all_pins():
        for lock in p["locks"]:
            total[lock] += 1
        r = exists("%s/%s" % (lk.repo_url(p["repo"], p["arch"]), lk.apk_name(p)))
        if r:
            continue
        where = "%s %s" % (p["arch"], lk.apk_name(p))
        if r is None:
            unknown += 1
            print("NO ANSWER  %s" % where)
            continue
        for lock in p["locks"]:
            gone[lock] += 1
        alt = [exists(lk.mirror_url(m, p["sha256"])) for m in lk.mirrors()]
        if any(alt):
            how = "on a mirror"
        elif p["locks"] == ["firmware.lock"]:
            fw.read_lock()
            urls = [fw.read_lock.files.get((p["arch"], e["dest"]), ("", "-"))[1]
                    for e in fw.read_list(p["arch"]) if e["pkg"] == p["name"] and e["dest"] != "-"]
            ans = [u != "-" and exists(u) for u in urls]
            how = "its files are at their permanent sources" if all(ans) else None if False in ans else "?"
        else:
            how = "?" if None in alt else None
        if how == "?":
            unknown += 1
            how = "vanished, mirror or permanent source gave no answer"
        elif how is None:
            lost += 1
            how = "LOST: only the caches of our machines have it"
        if not quiet or how.startswith("LOST"):
            print("vanished   %s (%s): %s" % (where, ", ".join(p["locks"]), how))
    for lock in sorted(total):
        print("%s: %d of %d pins vanished" % (lock, gone[lock], total[lock]))
    print("alpine-pins: %d without any source, %d without an answer" % (lost, unknown))
    return 2 if lost else 3 if unknown else 1 if gone else 0


def is_firmware(p):
    return "firmware" in p["name"]


def cmd_export(dest, everything, fetch):
    os.makedirs(dest, exist_ok=True)
    n, size, missing = 0, 0, []
    for p in all_pins():
        if is_firmware(p) and not everything:
            continue
        out = os.path.join(dest, p["sha256"] + ".apk")
        if not os.path.exists(out):
            f = lk.fetch_pinned(p["arch"], p, p["locks"][0]) if fetch else lk.apk_path(p["arch"], p)
            if not os.path.exists(f) or lk.sha256_file(f) != p["sha256"]:
                missing.append("%s %s" % (p["arch"], lk.apk_name(p)))
                continue
            tmp = "%s.part.%d" % (out, os.getpid())
            try:
                os.link(f, tmp)
            except OSError:
                shutil.copyfile(f, tmp)
            os.replace(tmp, out)
        n += 1
        size += os.path.getsize(out)
    print("%s: %d packages, %d MB" % (dest, n, size // 10**6))
    for m in missing:
        print("not in the cache: " + m)
    return 1 if missing else 0


def licence_terms(text):
    return {t for t in text.replace("(", " ").replace(")", " ").split() if t not in ("AND", "OR", "WITH")}


def public_set():
    """(take, leave): pins for the public mirror with size/licence/origin, and [(pin, reason)] that stay out."""
    take, leave, seen = [], [], set()
    for p in all_pins():
        if p["sha256"] in seen:
            continue
        seen.add(p["sha256"])
        if is_firmware(p):
            leave.append((p, "firmware; its files have permanent sources (firmware.lock)"))
            continue
        if p["repo"] == "leandros":
            leave.append((p, "our own repository, which we do not delete from"))
            continue
        f = lk.fetch_pinned(p["arch"], p, p["locks"][0])
        info = lk.pkginfo(f)
        p.update(file=f, size=os.path.getsize(f), licence=" ".join(info.get("license", ["?"])),
                 origin=(info.get("origin") or [p["name"]])[0], commit=(info.get("commit") or ["?"])[0])
        bad = licence_terms(p["licence"]) - FREE
        if bad:
            leave.append((p, "licence not on the list: " + " ".join(sorted(bad))))
        else:
            take.append(p)
    return take, leave


def cmd_plan():
    take, leave = public_set()
    print("mirror: %d files, %d MB" % (len(take), sum(p["size"] for p in take) // 10**6))
    lic = collections.defaultdict(list)
    for p in take:
        lic[p["licence"]].append(p)
    for k in sorted(lic, key=lambda k: -len(lic[k])):
        print("  %4d files %5d MB  %s" % (len(lic[k]), sum(p["size"] for p in lic[k]) // 10**6, k))
    print("left out: %d" % len(leave))
    for p, why in leave:
        if p["repo"] != "leandros":
            print("  %s %s: %s" % (p["arch"], lk.apk_name(p), why))
    return 0


def cmd_publish(upload):
    repo = os.environ.get("LEANDROS_PINS_REPO", "forain/leandros-apk")
    take, _ = public_set()
    with tempfile.TemporaryDirectory() as td:
        for s1 in "0123456789abcdef":
            tag = "alpine-pins-" + s1
            r = subprocess.run(["gh", "release", "view", tag, "-R", repo, "--json", "assets", "--jq", ".assets[].name"],
                               capture_output=True, text=True)
            if r.returncode and "not found" not in r.stderr:
                lk.die("gh release view %s: %s" % (tag, r.stderr.strip()))
            have = set(r.stdout.split())
            todo = [p for p in take if p["sha256"][0] == s1 and p["sha256"] + ".apk" not in have]
            print("%s: %d there, %d to upload (%d MB)" % (tag, len(have), len(todo), sum(p["size"] for p in todo) // 10**6))
            if not todo:
                continue
            if len(have) + len(todo) + 1 > 1000:
                lk.die("%s would pass GitHub's limit of 1000 files" % tag)
            # what each file is and where its source is: the aports commit names the exact sources and patches
            idx = os.path.join(td, "SOURCES-%s.tsv" % time.strftime("%Y%m%d%H%M%S"))
            with open(idx, "w") as f:
                f.write("sha256\tarch\tpackage\tlicence\taports\n")
                for p in todo:
                    f.write("%s\t%s\t%s\t%s\thttps://gitlab.alpinelinux.org/alpine/aports/-/tree/%s/%s/%s\n" % (
                        p["sha256"], p["arch"], lk.apk_name(p), p["licence"], p["commit"], p["repo"], p["origin"]))
            cmds = []
            if r.returncode:
                cmds.append(["gh", "release", "create", tag, "-R", repo, "--latest=false", "--title", tag, "--notes",
                             "Unmodified Alpine packages pinned by LeandrOS, by sha256. SOURCES-*.tsv names each package, its licence and its source."])
            files = [idx]
            for p in todo:
                files.append(os.path.join(td, p["sha256"] + ".apk"))
                os.symlink(p["file"], files[-1])
            cmds += [["gh", "release", "upload", tag, "-R", repo] + files[i:i + 50] for i in range(0, len(files), 50)]
            for c in cmds:
                if upload:
                    subprocess.run(c, check=True)
                else:
                    print("  would run: " + " ".join(c[:7]) + (" ... (%d files)" % (len(c) - 6) if c[2] == "upload" else ""))
    return 0


def main(argv):
    c, rest = (argv[1] if len(argv) > 1 else ""), argv[2:]
    if c == "check":
        return cmd_check("--quiet" in rest)
    if c == "export" and rest and not rest[0].startswith("-"):
        return cmd_export(os.path.abspath(rest[0]), "--all" in rest, "--fetch" in rest)
    if c == "plan":
        return cmd_plan()
    if c == "publish":
        return cmd_publish("--upload" in rest)
    lk.die(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
