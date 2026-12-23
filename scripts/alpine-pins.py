#!/usr/bin/env python3
"""The pinned Alpine packages of every lock in ports/alpine, and how they follow Alpine edge (stdlib only).

  alpine-pins.py follow [--dry-run] [--list <file>]
                                      move ALL locks (both architectures, dev, generator and port locks, toolchain, firmware) to what Alpine
                                      serves now, with the resolver of alpine-lock.py, both architectures from the same
                                      index state; prints a table (package, old, new, where). A package with the same
                                      version and hash leaves its file unchanged. Our own packages (repository `leandros`)
                                      are kept when Alpine is ahead of them: "own package behind". ports/alpine/holdback
                                      keeps single packages where they are (name, date, reason).
  alpine-pins.py status               compare the locks with the APKINDEX files only (6 requests): exit 0 every pinned
                                      version is served, 1 some are gone, 3 no answer (offline)
  alpine-pins.py own [--cached]       do Alpine's current packages still have every library and package our own ones
                                      (repository `leandros`, also those no lock names) need? Exit 0 yes, 1 a line per gap:
                                      rebuild that package in forain/leandros-apk, 3 no answer. `status` prints the same lines
                                      as warnings. --cached: with the indexes of the last download
  alpine-pins.py ensure               what build-all.sh runs: LEANDROS_APK_LOCKED=1 does nothing (the committed locks are
                                      built exactly), offline warns (lock + cache), a vanished pin runs follow
  alpine-pins.py check [--quiet]      ask the package repositories for every pin (HEAD, a few per second) and list those
                                      that vanished. Exit 0: all served; 1: some vanished; 3: no clear answer (network)
"""
import collections
import email.utils
import fcntl
import importlib.util
import os
import sys
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import alpine_firmware as fw  # noqa: E402

lk = fw.lk
PAUSE = float(os.environ.get("LEANDROS_PINS_PAUSE", "0.05"))   # seconds between two requests
HOLD = "holdback"                                                # ports/alpine/holdback: <name> <YYYY-MM-DD> <reason>


def toolchain_lock():
    spec = importlib.util.spec_from_file_location("tlock", os.path.join(HERE, "toolchain", "toolchain-lock.py"))
    tl = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(tl)
    return tl


def all_pins():
    """[{lock, arch, name, ver, repo, sha256}] of every lock file, one entry per distinct file."""
    out = {}

    def add(lock, arch, p):
        k = (arch, p["repo"], p["name"], p["ver"], p["sha256"])
        out.setdefault(k, dict(p, arch=arch, locks=[]))["locks"].append(lock)

    tl = toolchain_lock()
    for arch in lk.ARCHS:
        for p in lk.read_lock(arch)[0].values():
            add(arch + ".lock", arch, p)
        for line in open(os.path.join(lk.ADIR, arch + ".devlock")):
            t = line.split()
            if t and t[0] == "pkg":
                add(arch + ".devlock", arch, dict(zip(("name", "ver", "repo", "C", "sha256"), t[1:6])))
        for p in lk.read_genlock(arch).values():
            add(arch + ".genlock", arch, p)
        for p in lk.read_privlock(arch).values():
            add(arch + ".privlock", arch, p)
        for p in lk.read_portlock(arch)[0].values():
            add(arch + ".portlock", arch, p)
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


# ---- the indexes ---------------------------------------------------------------------------------
def fetch_index(repo, arch):
    """True when `dest` now holds the current index (downloaded, or the server says it did not change), False: no answer."""
    url, dest = "%s/APKINDEX.tar.gz" % lk.repo_url(repo, arch), lk.index_path(repo, arch)
    hdr = {"User-Agent": "curl/8"}
    if os.path.exists(dest):
        try:
            lk.signed_index(dest, repo, arch)
            hdr["If-Modified-Since"] = email.utils.formatdate(os.path.getmtime(dest), usegmt=True)
        except lk.BadSignature:
            os.unlink(dest)          # ask for a whole new one

    def go():
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers=hdr), timeout=60) as r:
                data, lm = r.read(), r.headers.get("Last-Modified")
        except urllib.error.HTTPError as ex:
            if ex.code == 304:
                return
            raise
        tmp = "%s.part.%d" % (dest, os.getpid())
        try:
            with open(tmp, "wb") as f:
                f.write(data)
            lk.signed_index(tmp, repo, arch, url)   # ends the run: a server that answers with a wrong index is not "offline"
            if lm:
                t = email.utils.parsedate_to_datetime(lm).timestamp()
                os.utime(tmp, (t, t))
            os.replace(tmp, dest)
        finally:
            if os.path.exists(tmp):
                os.unlink(tmp)

    try:
        lk.netretry.retry(go, url)
        return True
    except Exception as ex:  # noqa: BLE001
        print("alpine-pins: no answer for %s (%s)" % (url, ex), file=sys.stderr)
        return False


def fetch_indexes():
    """Download the APKINDEX of every repository and architecture. True only when all of them answered."""
    ok = True
    for arch in lk.ARCHS:
        for repo in lk.REPOS:
            ok = fetch_index(repo, arch) and ok
    return ok


def served(arch):
    """{repo: {(name, version)}} listed by the cached indexes (Alpine's, plus the leandros repository's superseded builds)."""
    out = {}
    for repo in lk.REPOS:
        p = lk.index_path(repo, arch)
        s = out[repo] = set()
        if not os.path.exists(p):
            continue
        name = None
        for line in lk.signed_index(p, repo, arch).split("\n"):
            if line.startswith("P:"):
                name = line[2:]
            elif line.startswith("V:"):
                s.add((name, line[2:]))
    return out


def vanished_pins():
    """Pins whose version no index lists any more: [pin]."""
    sv = {a: served(a) for a in lk.ARCHS}
    return [p for p in all_pins() if (p["name"], p["ver"]) not in sv[p["arch"]].get(p["repo"], ())]


def own_gaps(arch):
    """What no package of the current indexes provides although one of our own packages (repository leandros) needs it:
    [(package record, dependency, what comes nearest)]. Alpine rebuilds its packages when a library changes its soname;
    ours only notice here, or when an image no longer resolves. "held" names come from LeandrOS itself."""
    idx = lk.load_index(arch, True)
    held = set(lk.read_list(os.path.join(lk.ADIR, "held")))
    prov = collections.defaultdict(list)
    for p in idx.values():
        for name, _, ver in [(p["name"], "", p["ver"])] + [x.partition("=") for x in p["prov"]]:
            prov[name].append((ver or None, p))
    out = []
    for n, p in sorted(idx.items()):
        if p["repo"] != "leandros":
            continue
        for dep in p["deps"]:
            neg, name, op, ver = lk.parse_dep(dep)
            if neg or name in held or any(lk.satisfies(v, op, ver) for v, _ in prov.get(name, ())):
                continue
            stem = name.split(".so")[0] + ".so" if name.startswith("so:") else name
            near = sorted({"%s (%s %s)" % (b if v is None or b.startswith("so:") else b + "=" + v, q["name"], q["ver"])
                           for b in prov if b == stem or b.startswith(stem + ".") for v, q in prov[b]})
            out.append((p, dep, ", ".join(near) or "nothing like it"))
    return out


def report_own(prefix="", file=None):
    n = 0
    for arch in lk.ARCHS:
        for p, dep, near in own_gaps(arch):
            print("%sown package behind: %s %s needs %s, Alpine has %s; rebuild it in forain/leandros-apk (%s)"
                  % (prefix, p["name"], p["ver"], dep, near, arch), file=file or sys.stdout)
            n += 1
    return n


def cmd_own(cached):
    all_pins()   # sets the release of the repository addresses
    if not cached and not fetch_indexes():
        print("alpine-pins: WARNING: no complete answer from Alpine; our own packages cannot be compared", file=sys.stderr)
        return 3
    n = report_own()
    if not n:
        print("alpine-pins: Alpine has everything our own packages need")
    return 1 if n else 0


def cmd_status():
    all_pins()
    if not fetch_indexes():
        print("alpine-pins: WARNING: no complete answer from Alpine; the locks cannot be compared", file=sys.stderr)
        return 3
    report_own("alpine-pins: WARNING: ", sys.stderr)
    gone = vanished_pins()
    for p in gone:
        print("gone  %-8s %s %s (%s)" % (p["arch"], p["name"], p["ver"], ", ".join(p["locks"])))
    print("alpine-pins: %d pinned versions are no longer served" % len(gone) if gone
          else "alpine-pins: every pinned version is still served")
    return 1 if gone else 0


# ---- follow ----------------------------------------------------------------------------------------
def read_holdback():
    """{name: (date, reason)} of ports/alpine/holdback."""
    out = {}
    for line in lk.read_list(os.path.join(lk.ADIR, HOLD)):
        t = line.split(None, 2)
        if len(t) < 3:
            lk.die("%s: a line needs <name> <YYYY-MM-DD> <reason>: %r" % (HOLD, line))
        out[t[0]] = (t[1], t[2])
    return out


def offers(p, name, op, ver):
    """Does the index record `p` satisfy the dependency (by its own name, or by a provided name or soname)?"""
    return (p["name"] == name and lk.satisfies(p["ver"], op, ver)) or any(
        b == name and lk.satisfies(v or None, op, ver) for b, _, v in (x.partition("=") for x in p["prov"]))


def locked_provider(arch, dep, old, idx, keep):
    """(name, [lost]) of the locked package that satisfies `dep`, by name or by what it provides (so:libLLVM.so.23.1). Only
    packages the index has in another version can: the others' provides are in the index. lost: files nobody has any more."""
    _, name, op, ver = lk.parse_dep(dep)
    if name in old and name not in keep and lk.satisfies(old[name]["ver"], op, ver):
        return name, []
    lost = []
    for n, p in sorted(old.items()):
        q = idx.get(n)
        if n in keep or (q is not None and q["ver"] == p["ver"] and q["C"] == p["C"]):
            continue
        try:
            if offers(lk.index_entry(arch, p), name, op, ver):
                return n, []
        except lk.PinGone:
            lost.append("%s %s" % (n, p["ver"]))
    return None, lost


def resolve_keep(arch, idx, world, held, old, hold, notes):
    """lk.resolve() over `idx`; a locked package that must stay (held back, or needed by one of our own packages that is
    behind Alpine) replaces what the index offers. -> (chosen, held records)."""
    keep = {n: old[n] for n in hold if n in old}
    for _ in range(len(old) + 1):
        use = dict(idx)
        for n, p in keep.items():
            try:
                use[n] = lk.index_entry(arch, p)
            except lk.PinGone as ex:
                lk.die("%s: %s %s must stay (held back, or pinned by one of our own packages that is behind Alpine), but "
                       "Alpine dropped it and the cache does not have it; rebuild our package in forain/leandros-apk first.\n%s"
                       % (arch, n, p["ver"], ex))
        try:
            return lk.resolve(use, world, held)
        except lk.NoProvider as ex:
            req, cand = use.get(ex.req), old.get(ex.req)
            _, name, op, ver = lk.parse_dep(ex.dep)
            if req is None:
                raise
            if req["repo"] == "leandros" or req.get("kept"):   # our package, or an old one kept for it, needs an old package
                n, lost = locked_provider(arch, ex.dep, old, idx, keep)
                if n is None and lost:
                    lk.die("%s: %s %s needs %s, which Alpine no longer has: our own package is behind Alpine. The locked package "
                           "that provides it is gone from Alpine and not in the cache (one of: %s). Rebuild %s in "
                           "forain/leandros-apk first." % (arch, ex.req, req["ver"], ex.dep, ", ".join(lost), ex.req))
                if n is None:
                    raise
                keep[n] = old[n]
                notes.append("own package behind: %s needs %s, Alpine has %s; kept %s %s (%s)" % (
                    ex.req, ex.dep if name != n else (name + " " + (ver or "")).strip(),
                    idx[n]["ver"] if n in idx else "no such package", n, old[n]["ver"], arch))
            elif cand is not None and cand["ver"] != req["ver"] and any(n in idx and offers(idx[n], name, op, ver) for n in keep):
                keep[ex.req] = cand      # Alpine's new version needs the new version of a package that stays: it stays too
                notes.append("kept %s %s: %s needs %s, and its provider stays at the locked version (%s)" % (
                    ex.req, cand["ver"], req["ver"], ex.dep, arch))
            else:
                raise
    lk.die("%s: the own-package/hold-back loop does not end" % arch)


def behind_notes(arch, chosen, idx):
    """Own packages (repository leandros) that provide the name of a vanilla package Alpine has a newer version of. A
    vanilla package our own package replaces next to it in the lock is an error: never mixed."""
    notes = []
    for n, p in sorted(chosen.items()):
        if p["repo"] != "leandros":
            continue
        late = []
        for pr in p["prov"]:
            base, _, v = pr.partition("=")
            q = idx.get(base)
            if q is not None and q["repo"] != "leandros" and v and lk.vcmp(q["ver"], v) > 0:
                late.append("%s %s (Alpine has %s)" % (base, v, q["ver"]))
        if late:
            notes.append("own package behind: %s %s provides %s (%s)" % (n, p["ver"], ", ".join(late), arch))
        if "-leandros" in n:
            base = n.replace("-leandros", "", 1)
            if base in chosen and chosen[base]["repo"] != "leandros":
                lk.die("%s: %s replaces %s, but the vanilla %s %s is in the lock too; never mixed" % (arch, n, base, base, chosen[base]["ver"]))
    return notes


def new_lock(arch, chosen, old):
    """Lock entries for `chosen`; an entry with the same version and control checksum is the old one (same hash)."""
    pkgs = {}
    for n, p in sorted(chosen.items()):
        o = old.get(n)
        if o is not None and o["ver"] == p["ver"] and o["C"] == p["C"]:
            pkgs[n] = o
            continue
        e = {"name": n, "ver": p["ver"], "repo": p["repo"], "C": p["C"], "sha256": "", "scripts": []}
        f, e["scripts"] = lk.fetch_listed(arch, e)
        e["sha256"] = lk.sha256_file(f)
        pkgs[n] = e
    return pkgs


def follow_lock(arch, notes):
    """Rewrite <arch>.lock and <arch>.genlock when they changed, and make the generated tar again when either did or the
    lock names none; -> True when it did."""
    old, oldheld, gen = lk.read_lock(arch)
    idx = lk.load_index(arch, True)
    chosen, heldrec = resolve_keep(arch, idx, lk.world_for(arch), set(lk.read_list(os.path.join(lk.ADIR, "held"))),
                                   old, read_holdback(), notes)
    notes += behind_notes(arch, chosen, idx)
    lk.refuse_downgrades([(n, old[n]["ver"], p["ver"], arch) for n, p in sorted(chosen.items()) if n in old])
    pkgs = new_lock(arch, chosen, old)
    heldrec = sorted(set(heldrec))
    tools = lk.gen_tools(arch, idx)
    if gen and pkgs == old and heldrec == sorted(set(oldheld)) and tools == lk.read_genlock(arch):
        return False
    bad = lk.policy_violations(pkgs)
    if bad:
        lk.die("maintainer scripts not allowed (ports/alpine/scriptallow): " + "; ".join(bad))
    lk.write_genlock(arch, tools)
    lk.write_lock(arch, pkgs, heldrec, None)   # the old generated tar does not belong to these packages
    lk.cmd_generated(arch)
    return True


def alpine_dev():
    spec = importlib.util.spec_from_file_location("alpine_dev", os.path.join(HERE, "alpine-dev.py"))
    ad = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(ad)
    ad.lk = lk                       # one resolver state (release, cache, index) for every lock
    return ad


def follow_dev(arch, notes):
    ad = alpine_dev()
    old = {}
    for line in open(ad.devlock_path(arch)):
        t = line.split()
        if t and t[0] == "pkg":
            old[t[1]] = {"name": t[1], "ver": t[2], "repo": t[3], "C": t[4], "sha256": t[5], "scripts": []}
    behind = []
    out = ad.dev_entries(arch, lk.read_lock(arch)[0], lk.load_index(arch, True), old, behind)
    notes += ["own package behind: -dev %s (%s)" % (b, arch) for b in behind]
    ad.write_devlock(arch, out)


def follow_ports(arch):
    """<arch>.portlock again, after <arch>.lock: a package both name has one version."""
    lk.write_portlock(arch, *lk.port_pins(arch, lk.load_index(arch, True)))


def follow_toolchain():
    toolchain_lock().refresh()


def follow_firmware():
    """firmware.lock again, only when a firmware package has another version (it asks the permanent sources for every file)."""
    _, pkgs = fw.read_lock()
    for arch in lk.ARCHS:
        idx = lk.load_index(arch, True)
        for (a, n), p in pkgs.items():
            if a == arch and (n not in idx or idx[n]["ver"] != p["ver"]):
                fw.cmd_refresh(True)
                return


def snapshot():
    """{(lock, arch, name): version} over every lock."""
    d = {}
    for p in all_pins():
        for lock in p["locks"]:
            d[(lock, p["arch"], p["name"])] = p["ver"]
    return d


def lock_files():
    return [os.path.join(lk.ADIR, f) for f in sorted(os.listdir(lk.ADIR)) if f.endswith((".lock", ".devlock", ".genlock", ".privlock", ".portlock"))]


def table(before, after):
    """Rows (name, old, new, where); an identical change in both architectures is one row."""
    rows = collections.defaultdict(set)
    for k in set(before) | set(after):
        a, b = before.get(k), after.get(k)
        if a != b:
            lock, arch, name = k
            kind = lock.split(".")[0]
            rows[(name, a or "-", b or "-")].add(arch if kind in lk.ARCHS else "%s %s" % (kind, arch))
    out = []
    for (name, a, b), where in sorted(rows.items()):
        w = sorted(where)
        out.append((name, a, b, "both" if w == sorted(lk.ARCHS) else ", ".join(w)))
    return out


def follow(dry=False, fetch=True, listfile=None):
    all_pins()
    rel = lk.REL
    if fetch and not fetch_indexes():
        lk.die("no complete answer from Alpine; the locks stay as they are (both architectures need the same index state)")
    before = snapshot()
    notes = []
    with lk.locks_kept(lock_files(), always=dry) as saved:   # any failure puts every lock back: a retry starts from the old state
        for step in (lambda a: follow_lock(a, notes), lambda a: follow_dev(a, notes),
                     lambda a: lk.follow_private(a, lk.load_index(a, True)), follow_ports):
            for arch in lk.ARCHS:
                lk.REL = rel
                step(arch)
        lk.REL = rel
        follow_toolchain()
        lk.REL = rel
        follow_firmware()
        after = snapshot()
        rows = table(before, after)
        lk.refuse_downgrades([r for r in rows if "-" not in (r[1], r[2])])
        changed = [os.path.relpath(f, lk.ROOT) for f, b in saved.items() if open(f, "rb").read() != b]
    if rows:
        w = max(len(r[0]) for r in rows)
        print("%-*s  %-18s %-18s %s" % (w, "package", "old", "new", "where"))
        for r in rows:
            print("%-*s  %-18s %-18s %s" % ((w,) + r))
    up = {(n, b) for n, a, b, _ in rows if a != "-" and b != "-"}
    print("alpine-pins follow: %d upgraded, %d added, %d removed%s" % (
        len(up), len({n for n, a, b, _ in rows if a == "-"}), len({n for n, a, b, _ in rows if b == "-"}),
        " (dry run, nothing written)" if dry else ""))
    for n in sorted(set(notes)):
        print(n)
    for n, (date, why) in sorted(read_holdback().items()):
        print("held back: %s since %s: %s" % (n, date, why))
    if listfile:
        with open(listfile, "w") as f:
            for n, a, b, wh in rows:
                f.write("%s\t%s\t%s\t%s\n" % (n, a, b, wh))
            for n in sorted(set(notes)):
                f.write("# %s\n" % n)
    return [] if dry else changed


# ---- build hook ----------------------------------------------------------------------------------
def cmd_ensure():
    if os.environ.get("LEANDROS_APK_LOCKED") == "1" or os.environ.get("FLEET_SHA"):   # FLEET_SHA: a FleetCI build of one commit
        print("alpine-pins: LEANDROS_APK_LOCKED=1 or a FleetCI build: building exactly the committed locks (cache, then Alpine; a missing "
              "version stops the build, `scripts/alpine-pins.py follow` moves the locks)")
        return 0
    os.makedirs(lk.CACHE, exist_ok=True)
    with open(os.path.join(lk.CACHE, ".follow.lock"), "w") as lf:
        fcntl.flock(lf, fcntl.LOCK_EX)   # two builds never follow at once
        r = cmd_status()
        if r == 3:
            print("alpine-pins: WARNING: offline or Alpine does not answer; building the committed locks with the cache", file=sys.stderr)
        if r in (0, 3):
            for arch in lk.ARCHS:
                if not lk.read_lock(arch)[2]:
                    print("alpine-pins: %s.lock names no generated tar (an interrupted follow or refresh): making it" % arch)
                    lk.cmd_generated(arch)
            return 0
        print("alpine-pins: following Alpine: every lock moves to the versions it serves now; the packages below are UPGRADED "
              "in this build")
        changed = follow(fetch=False)
        if changed:
            print("alpine-pins: changed in the working tree: commit these lock files, or undo with\n  git checkout -- %s" % " ".join(changed))
    return 0


# ---- check -----------------------------------------------------------------------------------------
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
    gone, unknown, total = collections.Counter(), 0, collections.Counter()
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
        how = "Alpine no longer serves it; `alpine-pins.py follow` moves the lock"
        if p["locks"] == ["firmware.lock"]:
            urls = [fw.read_lock.files.get((p["arch"], e["dest"]), ("", "-"))[1]
                    for e in fw.read_list(p["arch"]) if e["pkg"] == p["name"] and e["dest"] != "-"]
            ans = [u != "-" and exists(u) for u in urls]
            how = "its files are at their permanent sources" if all(ans) else "a file has no permanent source"
        if not quiet:
            print("vanished   %s (%s): %s" % (where, ", ".join(p["locks"]), how))
    for lock in sorted(total):
        print("%s: %d of %d pins vanished" % (lock, gone[lock], total[lock]))
    print("alpine-pins: %d without an answer" % unknown)
    return 3 if unknown else 1 if gone else 0


def main(argv):
    c, rest = (argv[1] if len(argv) > 1 else ""), argv[2:]
    if c == "check":
        return cmd_check("--quiet" in rest)
    if c == "status":
        return cmd_status()
    if c == "own":
        return cmd_own("--cached" in rest)
    if c == "ensure":
        return cmd_ensure()
    if c == "follow":
        lst = rest[rest.index("--list") + 1] if "--list" in rest else None
        follow("--dry-run" in rest, True, lst)
        return 0
    lk.die(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
