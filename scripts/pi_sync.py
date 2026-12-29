"""pi-sync: bring a live LeandrOS root (the Pi 5's SD-card f2fs) up to date with
the current build's aarch64 rootfs, in place, without reflashing.

Driven by `scripts/remote.py pi-sync [--dry-run] [--list]`.

1. Manifest: scripts/mkfs-f2fs-populated.py (the same packer card prep runs,
   LEANDROS_BOARD=rpi5, with the pinned CYW43455 Wi-Fi + BCM4345C0.hcd BT
   firmware fetched first) is run with LEANDROS_ROOT_MANIFEST set, so it writes
   manifest.json (every path, mode, owner, sha256) instead of an image.
2. Remote state: two scripts run on the target: `stat` of every manifest path,
   then `sha256sum` of the regular files whose size already matches.
3. Plan: per path one of new / changed / meta (mode or owner only) / link
   (hardlink to a sibling name) / symlink. What is protected:
     skip   never read or written: /boot (pi-deploy's kernel slots), /proc, /dev,
            /tmp, /run/user, /mnt, /old_root, intercepted /sys nodes,
            /etc/shadow, /etc/gshadow, any .ssh/, ssh host keys, wifi.conf,
            /etc/leandros/network/profiles.*
     keep   created when missing, never overwritten: /etc/leandros/**, /home/**,
            /root/**, /var/**
     merge  /etc/passwd and /etc/group: lines the target lacks are appended and
            group members the build has are added; nothing is removed. An added
            account whose id is taken on the target gets a free one.
   Owners go by name: the build's ids are translated to the ids the target's own
   passwd/group give the same names (an id without a name stays a number).
   Existing directories keep their mode/owner; missing ones are created. Only an
   owner that an older sync copied as a bare number (it is the build's id, has no
   name on the target, and the name has another id there) is put right, also on
   "keep" files.
   What the user added stays: packages from `apk add` (world list, package
   database, scripts, triggers) are merged into the image's, and finger login
   that is on stays on. A package leaves the database only if the image shipped
   it before (/lib/apk/db/leandros-image on the target says what it shipped),
   does not now, and nothing of the user's needs it.
   Files on the target that the build does not have are left alone.
4. Upload: changed contents are concatenated into <=64 MiB bundles, each sent
   with remote.py's resumable sha256-verified uploader to /tmp/pisync, then an
   extraction script cuts every file out into <dest>.pisync-new, checks its
   sha256, sets mode/owner and renames it over <dest> (atomic per file).
"""
import fnmatch
import gzip
import hashlib
import io
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

import apkdb

REQUIRED_BINS = "rg,grep,dmesg,coreutils"
REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RTMP = "/tmp/pisync"
BUNDLE_MAX = int(os.environ.get("LEANDROS_PISYNC_BUNDLE", 64 << 20))
CHUNK_PATHS = 120
S_IFMT, S_IFLNK, S_IFREG, S_IFDIR = 0o170000, 0o120000, 0o100000, 0o040000

SKIP_PREFIXES = ("/boot/", "/proc/", "/dev/", "/tmp/", "/run/user/", "/mnt/", "/old_root/",
                 "/sys/")
SKIP_EXACT = {"/boot", "/proc", "/dev", "/tmp", "/run/user", "/mnt", "/old_root", "/sys", "/etc/shadow", "/etc/gshadow", "/etc/shadow-", "/etc/gshadow-",
              "/etc/machine-id"}   # the device's own id (created by the dbus service on its first boot)
KEEP_PREFIXES = ("/etc/leandros/", "/home/", "/root/", "/var/")
MERGE = {"/etc/passwd", "/etc/group"}
XFIX = True    # the last duplicate manifest path wins (the image writes it last)


def guarded(path):
    """Binaries and config real PAM needs a usable /etc/shadow for: swapping them
    on a root whose shadow records musl getspnam() rejects (short lines,
    `$sha256$` root hash, passwd account without a record) locks everyone out,
    root and the greeter included."""
    base = os.path.basename(path)
    return (base in ("sudo", "su", "greetd", "unix_chkpwd") or "libpam" in base
            or base.startswith("pam_") or "/pam.d/" in path or path.startswith("/usr/lib/security/")
            or path.startswith("/lib/security/"))


def with_greetd(path):
    """login and sshd write login ids, and a kernel may expect them from greetd then as well: they
    are swapped together with it or not at all."""
    return os.path.basename(path) in ("login", "sshd") and os.path.basename(os.path.dirname(path)) in ("bin", "sbin")


def shadow_gate(t, R):
    """Run shadowfix on the target, then `shadowfix --check`; (ok, message).
    An old shadowfix without --check ignores the flag and prints nothing, so the
    success line is required, not just exit status 0."""
    cmd = ("if [ -x /usr/sbin/shadowfix ]; then /usr/sbin/shadowfix; echo SHADOWFIX-RC=$?; "
           "/usr/sbin/shadowfix --check; echo SHADOWFIX-CHECK=$?; else echo SHADOWFIX-MISSING; fi 2>&1")
    p = R.rrun(t, f"sh -c {q(cmd)}", timeout=300, what="shadowfix")
    out = p.stdout.decode(errors="replace") + p.stderr.decode(errors="replace")
    if "SHADOWFIX-MISSING" in out:
        return False, "no /usr/sbin/shadowfix on the target"
    if "SHADOWFIX-RC=0" in out and "SHADOWFIX-CHECK=0" in out and "usable by PAM" in out:
        return True, "shadowfix ok"
    return False, "shadowfix did not leave /etc/shadow usable by PAM:\n" + out.strip()[-600:]


def classify(path):
    """skip | keep | merge | sync"""
    if path in SKIP_EXACT or path.startswith(SKIP_PREFIXES):
        return "skip"
    base = os.path.basename(path)
    if "/.ssh/" in path or path.endswith("/.ssh") or base.startswith("ssh_host_") \
            or base == "wifi.conf" or (path.startswith("/etc/leandros/network/") and base.startswith("profiles.")):
        return "skip"
    if path in MERGE:
        return "merge"
    if path.startswith(KEEP_PREFIXES):
        return "keep"
    return "sync"


def q(s):
    return shlex.quote(s)


# ── 1. manifest ─────────────────────────────────────────────────────────────

def build_manifest(out_dir, board, log, allow_missing=False, arch="aarch64"):
    env = dict(os.environ)
    for k in ("LEANDROS_WIFI_CONF", "LEANDROS_AUTHORIZED_KEYS"):
        env.pop(k, None)          # never stage credentials into the manifest
    if arch != "aarch64" and not env.get("LEANDROS_M5_SHIP"):
        # the ship tree build-all.sh uses for this source tree, else a lane slot reads the shared (stale) one
        own = subprocess.run([os.path.join(REPO, "scripts/m5-ship-dir.sh"), REPO], capture_output=True, text=True, errors="replace").stdout.strip()
        if own and os.path.isdir(own):
            env["LEANDROS_M5_SHIP"] = own
    with open(log, "w") as lf:
        for fetch in (["scripts/alpine_firmware.py", "fetch", arch],):
            r = subprocess.run([sys.executable, os.path.join(REPO, fetch[0])] + fetch[1:], cwd=REPO, env=env, stdout=lf, stderr=lf)
            if r.returncode != 0:
                lf.flush()
                last = [l.strip() for l in open(log, errors="replace") if l.strip()][-1:]
                print(f"WARNING: {fetch[0]} failed (rc {r.returncode}); firmware may be missing" + (f": {last[0]}" if last else ""))
        if board:
            env["LEANDROS_BOARD"] = board
        else:
            env.pop("LEANDROS_BOARD", None)
        env["LEANDROS_ROOT_MANIFEST"] = out_dir
        # A sync must never again silently drop the userland tools the Pi
        # root depends on (rg/grep/dmesg/coreutils). Override: --allow-missing
        # or LEANDROS_PISYNC_ALLOW_MISSING=1.
        if allow_missing or os.environ.get("LEANDROS_PISYNC_ALLOW_MISSING") == "1":
            env.pop("LEANDROS_REQUIRE", None)
        else:
            env["LEANDROS_REQUIRE"] = REQUIRED_BINS
        r = subprocess.run([sys.executable, "scripts/mkfs-f2fs-populated.py",
                            os.path.join(out_dir, "unused.img"), arch],
                           cwd=REPO, env=env, stdout=lf, stderr=lf)
    mf = os.path.join(out_dir, "manifest.json")
    if r.returncode != 0 or not os.path.exists(mf):
        # The log lies in the work folder, which is removed on the way out: keep a copy that the message can name.
        fd, kept = tempfile.mkstemp(prefix="pisync-mkfs-", suffix=".log")
        os.close(fd)
        shutil.copyfile(log, kept)
        log = kept
        miss = [l.strip() for l in open(log, errors="replace") if l.startswith(("MISSING", "FATAL"))]
        if miss:
            print("\n".join(miss[-8:]))
        sys.exit(f"manifest generation failed (rc {r.returncode}); see {log} "
                 f"(run ./scripts/build-all.sh --arch {arch} first)")
    return json.load(open(mf))


# ── 2. remote state ─────────────────────────────────────────────────────────

def run_script(t, R, name, text, timeout):
    """Uploads `text` as RTMP/name (verified) and runs it with sh."""
    with tempfile.NamedTemporaryFile("w", suffix=".sh", delete=False) as f:
        f.write(text)
        local = f.name
    try:
        R.upload_one(t, local, f"{RTMP}/{name}", R.sha256_file(local), "600", quiet=True)
    finally:
        os.unlink(local)
    p = R.rrun(t, f"sh {RTMP}/{name}", timeout=timeout, tries=2, what=name)
    return p.stdout.decode(errors="replace")


def run_detached(t, R, name, text, timeout):
    """Uploads `text` as RTMP/name and runs it detached from the ssh session,
    then polls for its done marker with short ssh calls. A big extraction on
    the Pi's SD card can outlast the ssh connection (keepalives starve while
    the card is busy); sshd's channel close then SIGHUPs the session's process
    group (userland/sshd/src/session.rs), which used to kill `head` midway.
    Here the job ignores SIGHUP (inherited by every child through exec), has
    no tie to the session's stdio, and a dropped poll is simply retried.
    Starting is idempotent (a `.started` marker), so an ssh retry of the
    start command never runs the script twice. Returns the script's output
    ("" if it did not finish within `timeout`)."""
    with tempfile.NamedTemporaryFile("w", suffix=".sh", delete=False) as f:
        f.write("trap '' HUP\n" + text)
        local = f.name
    try:
        R.upload_one(t, local, f"{RTMP}/{name}", R.sha256_file(local), "600", quiet=True)
    finally:
        os.unlink(local)
    base = f"{RTMP}/{name}"
    start = (f"[ -e {base}.started ] || {{ : > {base}.started; rm -f {base}.log {base}.done; "
             f"sh -c 'trap \"\" HUP; sh {base} > {base}.log 2>&1; : > {base}.done' "
             f"< /dev/null > /dev/null 2>&1 & }}; echo started")
    R.rrun(t, start, timeout=60, tries=3, what=f"start {name}")
    deadline, last = time.time() + timeout, ""
    while time.time() < deadline:
        try:
            p = subprocess.run(t.ssh_argv(f"cat {base}.log; [ -e {base}.done ] && echo PISYNC-DONE"),
                               capture_output=True, timeout=30)
            out = p.stdout.decode(errors="replace")
            if p.returncode != 255:
                last = out
                if "PISYNC-DONE" in out.splitlines()[-1:]:
                    R.rrun(t, f"rm -f {base} {base}.log {base}.done {base}.started", timeout=60, tries=3,
                           what=f"clean {name}")
                    return out
        except subprocess.TimeoutExpired:
            pass
        time.sleep(5)
    return last if "PISYNC-DONE" in last else ""


def remote_stat(t, R, paths):
    """{path: (fmt_mode, uid, gid, size)} for the paths that exist."""
    lines = []
    for i in range(0, len(paths), CHUNK_PATHS):
        lines.append("stat -c '%n|%f|%u|%g|%s' -- " + " ".join(q(p) for p in paths[i:i + CHUNK_PATHS])
                     + " 2>/dev/null")
    lines.append("echo PISYNC-END")
    out = run_script(t, R, "stat.sh", "\n".join(lines) + "\n", timeout=1800)
    if "PISYNC-END" not in out:
        sys.exit("remote stat script did not finish")
    res = {}
    for line in out.splitlines():
        parts = line.rsplit("|", 4)
        if len(parts) == 5:
            try:
                res[parts[0]] = (int(parts[1], 16), int(parts[2]), int(parts[3]), int(parts[4]))
            except ValueError:
                pass
    return res


def remote_hashes(t, R, paths, links):
    lines = []
    for i in range(0, len(paths), CHUNK_PATHS):
        lines.append("sha256sum -- " + " ".join(q(p) for p in paths[i:i + CHUNK_PATHS]) + " 2>/dev/null")
    for p in links:
        lines.append(f'echo "L|{p}|$(readlink -- {q(p)} 2>/dev/null)"')
    lines.append("echo PISYNC-END")
    out = run_script(t, R, "hash.sh", "\n".join(lines) + "\n", timeout=3600)
    if "PISYNC-END" not in out:
        sys.exit("remote hash script did not finish")
    shas, targets = {}, {}
    for line in out.splitlines():
        if line.startswith("L|"):
            _, p, tgt = line.split("|", 2)
            targets[p] = tgt
            continue
        parts = line.split(None, 1)
        if len(parts) == 2 and len(parts[0]) == 64:
            shas[parts[1].lstrip("*")] = parts[0]
    return shas, targets


# ── passwd / group merge ────────────────────────────────────────────────────

def merge_db(remote_text, build_text, is_group):
    """Union by name; for groups also the member lists. Never removes."""
    out = remote_text.splitlines()
    idx = {l.split(":", 1)[0]: i for i, l in enumerate(out) if l and not l.startswith("#")}
    notes = []
    for bl in build_text.splitlines():
        if not bl or bl.startswith("#"):
            continue
        name = bl.split(":", 1)[0]
        if name not in idx:
            out.append(bl)
            idx[name] = len(out) - 1
            notes.append(f"+{name}")
        elif is_group:
            r = out[idx[name]].split(":")
            b = bl.split(":")
            if len(r) == 4 and len(b) == 4:
                have = [m for m in r[3].split(",") if m]
                add = [m for m in b[3].split(",") if m and m not in have]
                if add:
                    r[3] = ",".join(have + add)
                    out[idx[name]] = ":".join(r)
                    notes.append(f"{name}+={','.join(add)}")
    return "\n".join(out) + "\n", notes


def db_ids(text):
    """[(name, id, primary gid or None)] of a passwd or group text; lines without a numeric id are left out."""
    res = []
    for line in text.splitlines():
        f = line.split(":")
        if line.startswith("#") or len(f) < 4 or not f[0] or not f[2].isdigit():
            continue
        res.append((f[0], int(f[2]), int(f[3]) if len(f) >= 7 and f[3].isdigit() else None))
    return res


class IdMap:
    """Translates the build's numeric owners to the target's, by account name.

    An account the target lacks keeps the build's id if that is free there, else it gets a free one
    (from 999 down for a system account, from 1000 up for a person's)."""

    def __init__(self, build_passwd, build_group, remote_passwd, remote_group, used=()):
        bu, bg, ru, rg = (db_ids(x) for x in (build_passwd, build_group, remote_passwd, remote_group))
        self.named_uids = {i for _, i, _ in ru}
        self.named_gids = {i for _, i, _ in rg} | {g for _, _, g in ru if g is not None}
        # An id picked here is free as a user, as a group, in the build and in the files' bare numbers.
        taken = self.named_uids | self.named_gids | {i for _, i, _ in bu + bg} | set(used)
        picked = {}

        def pick(name, old):
            if name not in picked:
                ids = range(1000, 60000) if 1000 <= old < 60000 else range(999, 99, -1)
                new = next((i for i in ids if i not in taken), None)
                if new is None:
                    sys.exit(f"no free id on the target for {name}")
                taken.add(new)
                picked[name] = new
            return picked[name]

        def table(build, remote, named):
            have, busy, ids, by_id = {}, set(named), {}, {}
            for name, i, _ in remote:
                have.setdefault(name, i)
            for name, i, _ in build:
                if name in ids:
                    continue
                if name in have:
                    ids[name] = have[name]
                else:
                    ids[name] = pick(name, i) if i in busy else i
                    busy.add(ids[name])
                by_id.setdefault(i, ids[name])
            return ids, by_id

        self.users, self.uids = table(bu, ru, self.named_uids)
        self.groups, self.gids = table(bg, rg, self.named_gids)
        self.notes = []
        for build, remote, what in ((bu, ru, "user"), (bg, rg, "group")):
            for name in sorted({n for n, _, _ in build} & {n for n, _, _ in remote}):
                i = next(x for n, x, _ in remote if n == name)
                other = sorted({n for n, x, _ in remote if x == i and n != name})
                if other:
                    self.notes.append(f"WARNING: {what} {name} shares id {i} with {', '.join(other)} on the target; not changed")

    def owner(self, uid, gid):
        return self.uids.get(uid, uid), self.gids.get(gid, gid)

    def rewrite(self, text, is_group):
        """The build's passwd or group text with the target's ids."""
        out = []
        for line in text.splitlines():
            f = line.split(":")
            if db_ids(line):
                f[2] = str((self.groups if is_group else self.users)[f[0]])
                if not is_group and f[3].isdigit():
                    f[3] = str(self.gids.get(int(f[3]), int(f[3])))
            out.append(":".join(f))
        return "\n".join(out) + "\n"

    def bare_copy(self, st, build, mapped):
        """True if the owner `st` is the build's bare number where the name has another id on the target."""
        return st == build != mapped and (build[0] == mapped[0] or build[0] not in self.named_uids) \
            and (build[1] == mapped[1] or build[1] not in self.named_gids)


def translate_owners(t, R, man):
    """(manifest with the target's ids and the build's as "build_owner", IdMap, {path: build text}, {path: target text})"""
    src = {p: e["src"] for e in man["files"] for p in e["paths"] if p in MERGE}
    build = {p: open(src[p], "rb").read().decode(errors="replace") if p in src else "" for p in MERGE}
    remote = {p: "" for p in MERGE}
    if src:       # contents are never printed
        p = R.rrun(t, "cat /etc/passwd; echo PISYNC-SPLIT; cat /etc/group", what="passwd/group")
        remote["/etc/passwd"], _, remote["/etc/group"] = p.stdout.decode(errors="replace").partition("PISYNC-SPLIT\n")
        for path in sorted(MERGE):
            if not db_ids(remote[path]):
                sys.exit(f"cannot read {path} on the target: the owners of the files are not known, nothing changed")
    items = man["files"] + man["dirs"]
    ids = IdMap(build["/etc/passwd"], build["/etc/group"], remote["/etc/passwd"], remote["/etc/group"],
                {i for e in items for i in (e["uid"], e["gid"])})

    def conv(e):
        uid, gid = ids.owner(e["uid"], e["gid"])
        return dict(e, uid=uid, gid=gid, build_owner=(e["uid"], e["gid"]))
    return dict(man, files=[conv(e) for e in man["files"]], dirs=[conv(d) for d in man["dirs"]]), ids, build, remote


# ── what the user added on the target ───────────────────────────────────────
# The image's apk database, world list and finger login switch are not the whole truth of a machine in use: `apk add` and
# `fprint-login enable` changed the target's copies, and the sync keeps those changes.

APK_DB = "/lib/apk/db/"
APK_WORLD = "/etc/apk/world"
APK_INSTALLED = APK_DB + "installed"
APK_SCRIPTS = APK_DB + "scripts.tar.gz"
APK_TRIGGERS = APK_DB + "triggers"
APK_RECORD = APK_DB + "leandros-image"    # what the image itself asked for and shipped (mkfs-f2fs-populated.py)
FPRINT = "/etc/pam.d/leandros-fprint"


def dep_name(dep):
    return re.split(r"[=<>~@]", dep, maxsplit=1)[0]


def image_record(data):
    """(world lines, package names) of an APK_RECORD; (None, None) without one: then nothing counts as dropped."""
    lines = data.decode(errors="replace").splitlines()
    if not lines:
        return None, None
    return {l[2:] for l in lines if l.startswith("w ")}, {l[2:] for l in lines if l.startswith("p ")}


def merge_world(image, target, old_world):
    """The image's world list plus the target's own lines. A line the previous image had and this one has not is removed."""
    out = image.split()
    have = {dep_name(l) for l in out}
    for line in target.split():
        if dep_name(line) not in have and line not in (old_world or ()):
            out.append(line)
            have.add(dep_name(line))
    return "".join(l + "\n" for l in out)


def merge_installed(image_db, target_db, world, old_world, old_names):
    """-> (database, [kept stanza texts], notes). The image's records, then the target's records of packages the image
    does not ship. Of those, only a package the previous image shipped, and that nothing of the user's needs, is left out."""
    def records(data):
        return [(apkdb.parse_db(s.encode() + b"\n")[0], s) for s in data.decode(errors="surrogateescape").split("\n\n") if s.strip()]
    image, target = records(image_db), records(target_db)
    image_names = {d["P"] for d, _ in image}
    base = {p.partition("=")[0] for d, _ in image if d["P"] == apkdb.PKG for p in d["p"]}
    notes, own = [], {}
    for d, s in target:
        name = d["P"]
        if name in image_names or name == apkdb.PKG:
            continue
        if name in base:
            notes.append(f"apk: {name} is part of the image's base system now; its own record is dropped")
            continue
        own[name] = (d, s)
    provides = {}
    for d, _ in list(own.values()) + image:
        for p in [d["P"]] + d["p"]:
            provides.setdefault(p.partition("=")[0], []).append(d["P"])
    mine = [dep_name(l) for l in world.split() if l not in (old_world or ())]
    todo = mine + [n for n in own if old_names is None or n not in old_names]
    kept = set()
    records_by = {d["P"]: d for d, _ in image}
    records_by.update({n: d for n, (d, _) in own.items()})
    seen = set()
    while todo:
        want = todo.pop()
        for name in [want] if want in records_by else provides.get(want, []):
            if name in seen:
                continue
            seen.add(name)
            if name in own:
                kept.add(name)
            todo += [dep_name(x) for x in records_by[name]["D"] if not x.startswith("!")]
    for name in sorted(own):
        if name not in kept:
            notes.append(f"apk: {name} left the image and nothing needs it: removed from the package database")
    stanzas = [s for n, (_, s) in own.items() if n in kept]
    if kept:
        notes.append(f"apk: keeping {len(kept)} package(s) added on the target: {' '.join(sorted(kept))}")
    data = image_db + "".join(s + "\n\n" for s in stanzas).encode(errors="surrogateescape")
    bad = [f"{n} needs {d}" for n, d in apkdb.check_deps(apkdb.parse_db(data), []) if n in kept]
    if bad:
        notes.append("apk: WARNING: not satisfied after the sync: " + "; ".join(bad[:8]))
    return data, stanzas, notes


def merge_scripts(image_tar, target_tar, stanzas):
    """scripts.tar.gz of the image plus the target's members of the kept packages."""
    kept = [apkdb.parse_db(s.encode(errors="surrogateescape") + b"\n")[0] for s in stanzas]
    prefixes = tuple(f"{d['P']}-{d['V']}." for d in kept)
    if not prefixes or not target_tar:
        return image_tar
    out = io.BytesIO()
    added = 0
    with tarfile.open(fileobj=out, mode="w", format=tarfile.GNU_FORMAT) as new:
        for data, mine in ((image_tar, False), (target_tar, True)):
            if not data:
                continue
            with tarfile.open(fileobj=io.BytesIO(data)) as old:
                for m in old:
                    if not mine or m.name.startswith(prefixes):
                        new.addfile(m, old.extractfile(m) if m.isreg() else None)
                        added += mine
    return gzip.compress(out.getvalue(), mtime=0) if added else image_tar


def merge_triggers(image, target, stanzas):
    sums = set()
    for s in stanzas:
        chk = apkdb.parse_db(s.encode(errors="surrogateescape") + b"\n")[0].get("C")
        if chk:
            sums |= {chk, apkdb._x1(chk)}
    return image + b"".join(l + b"\n" for l in target.splitlines() if l.split() and l.split()[0].decode(errors="replace") in sums)


def merge_fprint(image, target):
    """The image's slot file, switched on if the target's is (the rewrite `fprint-login enable` does)."""
    uses = lambda l: "pam_fprintd.so" in l.partition("#")[0]
    on = [l for l in target.splitlines() if uses(l)]
    if not on:
        return image
    rest = [l for l in image.splitlines() if not uses(l) and not (l.startswith("#-auth") and "pam_fprintd.so" in l)]
    return "".join(l + "\n" for l in rest + on)


def keep_user_state(t, R, man, blobdir):
    """-> (manifest with the user's changes merged into the image's files, paths owned by kept packages, notes)."""
    where = {p: e for e in man["files"] for p in e["paths"]}

    def target(path):
        p = R.rrun(t, f"sh -c {q(f'if [ -e {path} ]; then cat {path}; fi')}", what=path)
        if p.returncode != 0:
            sys.exit(f"cannot read {path} on the target: what the user added is not known, nothing changed")
        return p.stdout

    def image(path):
        if path not in where:
            return b""
        with open(where[path]["src"], "rb") as f:
            return f.read()

    merged, owned, notes = {}, set(), []
    if APK_WORLD in where and APK_INSTALLED in where:
        old_world, old_names = image_record(target(APK_RECORD))
        target_world = target(APK_WORLD).decode(errors="replace")
        world = merge_world(image(APK_WORLD).decode(), target_world, old_world)
        have = {dep_name(l) for l in world.split()}
        gone = sorted(l for l in target_world.split() if dep_name(l) not in have)
        if gone:
            notes.append(f"apk: left the image, removed from world: {' '.join(gone)}")
        db, stanzas, more = merge_installed(image(APK_INSTALLED), target(APK_INSTALLED), world, old_world, old_names)
        notes += more
        owned = set(apk_owned("\n".join(stanzas)))
        # An untouched list stays byte for byte the image's.
        merged[APK_WORLD] = image(APK_WORLD) if world.split() == image(APK_WORLD).decode().split() else world.encode()
        merged[APK_INSTALLED] = db
        if APK_SCRIPTS in where:
            merged[APK_SCRIPTS] = merge_scripts(image(APK_SCRIPTS), target(APK_SCRIPTS), stanzas)
        if APK_TRIGGERS in where:
            merged[APK_TRIGGERS] = merge_triggers(image(APK_TRIGGERS), target(APK_TRIGGERS), stanzas)
    if FPRINT in where:
        text = image(FPRINT).decode()
        new = merge_fprint(text, target(FPRINT).decode(errors="replace"))
        if new != text:
            merged[FPRINT] = new.encode()
            notes.append("finger login: on at the target, stays on")

    changed = {p: d for p, d in merged.items() if d != image(p)}
    if not changed:
        return man, owned, notes
    files = []
    for e in man["files"]:
        rest = [p for p in e["paths"] if p not in changed]
        if rest:
            files.append(dict(e, paths=rest))
        for p in e["paths"]:
            if p in changed:
                sha = hashlib.sha256(changed[p]).hexdigest()
                blob = os.path.join(blobdir, "keep-" + sha)
                with open(blob, "wb") as f:
                    f.write(changed[p])
                files.append(dict(e, paths=[p], src=blob, sha256=sha, size=len(changed[p])))
    return dict(man, files=files), owned, notes


# ── 3. plan ─────────────────────────────────────────────────────────────────

def plan(t, R, man, blobdir):
    man, ids, build_db, remote_db = translate_owners(t, R, man)
    entries = []      # (path, entry)
    last = {}
    for e in man["files"]:
        for p in e["paths"]:
            last[p] = id(e)
    for e in man["files"]:
        for p in e["paths"]:
            if XFIX and last[p] != id(e):
                continue    # the image writes the later entry over this path
            entries.append((p, e))
    paths = [p for p, e in entries if classify(p) != "skip"]
    dirs = [d for d in man["dirs"] if classify(d["path"]) != "skip" and d["path"] != "/"]
    st = remote_stat(t, R, paths + [d["path"] for d in dirs])
    to_hash, links = [], []
    for p, e in entries:
        c = classify(p)
        if c == "skip" or p not in st:
            continue
        if (e["mode"] & S_IFMT) == S_IFLNK:
            if (st[p][0] & S_IFMT) == S_IFLNK:
                links.append(p)
        elif (st[p][0] & S_IFMT) == S_IFREG and st[p][3] == e["size"] and c != "keep":
            to_hash.append(p)
    shas, targets = remote_hashes(t, R, to_hash, links)

    acts = {"mkdir": [], "new": [], "changed": [], "meta": [], "link": [], "symlink": [], "merge": []}
    notes = list(ids.notes)

    def repair(p, e):
        """The owner only, with the mode the target has."""
        r = st[p]
        if (r[0] & S_IFMT) == (e["mode"] & S_IFMT) != S_IFLNK and ids.bare_copy(r[1:3], e["build_owner"], (e["uid"], e["gid"])):
            acts["meta"].append((p, dict(e, mode=r[0])))
    for d in dirs:
        if d["path"] not in st:
            acts["mkdir"].append(d)
        else:
            repair(d["path"], d)
    for e in man["files"]:
        primary = None    # first name of this inode that already has (or will get) the content
        need = []
        for p in e["paths"]:
            if XFIX and last[p] != id(e):
                continue
            c = classify(p)
            if c == "skip":
                continue
            r = st.get(p)
            if c == "keep" and r is not None:
                repair(p, e)
                continue
            if c == "merge":
                acts["merge"].append((p, e))
                continue
            if (e["mode"] & S_IFMT) == S_IFLNK:
                if r is None or (r[0] & S_IFMT) != S_IFLNK or targets.get(p) != e["target"]:
                    acts["symlink"].append((p, e))
                continue
            if r is not None and (r[0] & S_IFMT) == S_IFREG and shas.get(p) == e["sha256"]:
                primary = primary or p
                if (r[0] & 0o7777) != (e["mode"] & 0o7777) or (r[1], r[2]) != (e["uid"], e["gid"]):
                    acts["meta"].append((p, e))
                continue
            need.append((p, e, "changed" if r is not None else "new"))
        for p, e2, kind in need:
            if primary is None:
                acts[kind].append((p, e2))
                primary = p
            else:
                acts["link"].append((p, e2, primary))

    # passwd/group: merge against the target's copy (contents are never printed)
    if acts["merge"]:
        merged = []
        for path, e in acts["merge"]:
            is_group = path == "/etc/group"
            build, remote = ids.rewrite(build_db[path], is_group), remote_db[path]
            text, n = merge_db(remote, build, is_group)
            if n:
                data = text.encode()
                sha = hashlib.sha256(data).hexdigest()
                blob = os.path.join(blobdir, "merge-" + sha)
                open(blob, "wb").write(data)
                e2 = dict(e, src=blob, sha256=sha, size=len(data), paths=[path], mode=0o100644, uid=0, gid=0)
                merged.append((path, e2, n))
                notes.append(f"{path}: {' '.join(n)}")
                if path == "/etc/passwd":
                    notes.append("  (shadowfix gives new users a `*` shadow record: no password login until one is set)")
        acts["merge"] = merged
    return acts, notes


def apk_owned(text):
    """{path: package} from an apk db `installed` text (F:dir / R:file stanzas)."""
    own, pkg, d = {}, None, ""
    for line in text.splitlines():
        if line.startswith("P:"):
            pkg, d = line[2:], ""
        elif line.startswith("F:"):
            d = line[2:]
        elif line.startswith("R:") and pkg:
            own["/" + (d + "/" if d else "") + line[2:]] = pkg
    return own


def plan_prune(t, R, man, old_db=None, only=None, keep=()):
    """Files the target's CURRENT apk db owns that the new image no longer ships:
    old-owned paths, not in the new manifest, in sync class (never skip/keep/merge),
    not in `keep` (files of packages the user added), and present on the target. Returns [(path, package)]."""
    newdb = None
    inman = set()
    for e in man["files"]:
        for p in e["paths"]:
            inman.add(p)
            if p == "/lib/apk/db/installed":
                newdb = e["src"]
    if old_db:      # the target's own db is already the new one after a sync: use a saved old copy
        old = apk_owned(open(old_db, errors="replace").read())
    else:
        p = R.rrun(t, "cat /lib/apk/db/installed", what="old apk db")
        old = apk_owned(p.stdout.decode(errors="replace"))
    if not old:
        sys.exit("--prune-owned: the target's /lib/apk/db/installed is empty or unreadable")
    cand = [(f, pk) for f, pk in sorted(old.items())
            if f not in inman and f not in keep and classify(f) == "sync"
            and (not only or any(fnmatch.fnmatchcase(f, g) for g in only))]
    if not cand:
        return []
    st = remote_stat(t, R, [f for f, _ in cand])
    return [(f, pk) for f, pk in cand if f in st and (st[f][0] & S_IFMT) in (S_IFREG, S_IFLNK)]


def total_bytes(acts):
    return sum(e["size"] for k in ("new", "changed") for _, e in acts[k]) + \
        sum(e["size"] for _, e, _ in acts["merge"])


def describe(acts, list_all):
    lines = []
    for d in acts["mkdir"]:
        lines.append(f"mkdir   {d['path']}")
    for k in ("new", "changed"):
        for p, e in acts[k]:
            lines.append(f"{k:<8}{p} ({e['size']} B)")
    for p, e, _ in acts["merge"]:
        lines.append(f"merge   {p}")
    for p, e, prim in acts["link"]:
        lines.append(f"link    {p} = {prim}")
    for p, e in acts["symlink"]:
        lines.append(f"symlink {p} -> {e['target']}")
    for p, e in acts["meta"]:
        lines.append(f"meta    {p} {oct(e['mode'] & 0o7777)} {e['uid']}:{e['gid']}")
    for p, pk in acts.get("prune", []):
        lines.append(f"prune   {p} (owned by {pk}, not shipped any more)")
    by_top = {}
    for l in lines:
        path = l.split()[1]
        top = "/".join(path.split("/")[:3]) or "/"
        by_top[top] = by_top.get(top, 0) + 1
    return lines, by_top


# ── 4. apply ────────────────────────────────────────────────────────────────

def apply(t, R, acts):
    pre = ["umask 022"]
    for d in sorted(acts["mkdir"], key=lambda d: d["path"]):
        pre.append(f"mkdir -p {q(d['path'])} && chmod {d['mode'] & 0o7777:o} {q(d['path'])} && "
                   f"chown {d['uid']}:{d['gid']} {q(d['path'])} || echo 'FAIL mkdir {d['path']}'")
    for p, e in acts["meta"]:
        # chown first: chown clears the setuid/setgid bits (Linux semantics)
        pre.append(f"chown {e['uid']}:{e['gid']} {q(p)} && chmod {e['mode'] & 0o7777:o} {q(p)} "
                   f"|| echo 'FAIL meta {p}'")
    pre.append("echo PISYNC-END")
    out = run_script(t, R, "pre.sh", "\n".join(pre) + "\n", timeout=600)
    fails = [l for l in out.splitlines() if l.startswith("FAIL")]

    content = [(p, e) for k in ("new", "changed") for p, e in acts[k]] + \
              [(p, e) for p, e, _ in acts["merge"]]
    bundles, cur, size = [], [], 0
    for p, e in content:
        if cur and size + e["size"] > BUNDLE_MAX:
            bundles.append(cur)
            cur, size = [], 0
        cur.append((p, e))
        size += e["size"]
    if cur:
        bundles.append(cur)
    t0, sent = time.time(), 0
    for bi, b in enumerate(bundles):
        with tempfile.NamedTemporaryFile(suffix=".bundle", delete=False) as bf:
            local = bf.name
            lines, off = ["umask 077", f"B={RTMP}/bundle"], 0
            for p, e in b:
                with open(e["src"], "rb") as sf:
                    data = sf.read()
                if hashlib.sha256(data).hexdigest() != e["sha256"]:
                    sys.exit(f"{e['src']} changed while syncing; rerun")
                bf.write(data)
                n = len(data)
                x = q(p + ".pisync-new")
                if n == 0:
                    cut = f": > {x}"
                elif off == 0:
                    cut = f"head -c {n} $B > {x}"
                else:
                    cut = f"tail -c +{off + 1} $B | head -c {n} > {x}"
                own = f"chown {e['uid']}:{e['gid']} {x} && chmod {e['mode'] & 0o7777:o} {x}"
                lines.append(f"{cut} && set -- $(sha256sum {x}) && [ \"$1\" = {e['sha256']} ] && "
                             f"{own} && "
                             f"mv -f {x} {q(p)} || {{ rm -f {x}; echo 'FAIL {p}'; }}")
                off += n
            lines.append(f"rm -f $B\necho PISYNC-END")
        try:
            R.upload_one(t, local, f"{RTMP}/bundle", R.sha256_file(local), "600", quiet=True)
        finally:
            os.unlink(local)
        # Budget: 1800 s, or 200 kB/s of SD write for a big bundle (the Pi's
        # card wrote ~0.5 MB/s single-sector, and each byte is written twice:
        # the upload, then the cut).
        out = run_detached(t, R, f"extract{bi}.sh", "\n".join(lines) + "\n",
                           timeout=max(1800, off / 200e3))
        if "PISYNC-END" not in out:
            fails.append(f"FAIL bundle {bi}: extraction script did not finish")
        fails += [l for l in out.splitlines() if l.startswith("FAIL")]
        sent += off
        dt = time.time() - t0
        print(f"  bundle {bi + 1}/{len(bundles)}: {len(b)} file(s), {sent >> 20} MiB total, "
              f"{sent / dt / 1e6 if dt else 0:.1f} MB/s", flush=True)

    post = []
    for p, e, prim in acts["link"]:
        x = q(p + ".pisync-new")
        post.append(f"rm -f {x}; ln -f {q(prim)} {x} && mv -f {x} {q(p)} || echo 'FAIL link {p}'")
    for p, e in acts["symlink"]:
        post.append(f"rm -f {q(p)}; ln -s {q(e['target'])} {q(p)} || echo 'FAIL symlink {p}'")
    for p, pk in acts.get("prune", []):
        post.append(f"rm -f {q(p)} || echo 'FAIL prune {p}'")
    post.append(f"sync; rm -rf {RTMP}; echo PISYNC-END")
    out = run_script(t, R, "post.sh", "\n".join(post) + "\n", timeout=1800)
    fails += [l for l in out.splitlines() if l.startswith("FAIL")]
    return fails


def _last_commit(paths):
    r = subprocess.run(["git", "-C", REPO, "log", "-1", "--format=%ct", "--"] + paths, capture_output=True, text=True, errors="replace")
    try:
        return int(r.stdout.strip())
    except ValueError:
        return 0


def stale_guard(man, arch):
    """Refuse a manifest built from stale output (a stale per-checkout target dir
    shipped a broken sshd to the Pi on 2026-12-05): /usr/sbin/sshd must be newer
    than the last commit touching userland/sshd's sources, the userland-built
    files newer than the last commit touching userland/ (minus sshd), and the Mesa
    files must come from mesa-leandros APKs recorded in the staged
    /lib/apk/db/installed. Returns a list of problems (empty = fine)."""
    bad, have_sshd, have_mesa, db = [], False, False, None
    sshd_t = _last_commit(["userland/sshd/src", "userland/sshd/Cargo.toml", "userland/sshd/Cargo.lock",
                           "userland/sshd/vendor"])
    for e in man["files"]:
        for p in e["paths"]:
            if p == "/usr/sbin/sshd":
                have_sshd = True
                if os.path.getmtime(e["src"]) < sshd_t:
                    bad.append(f"{p}: {e['src']} predates the last commit touching userland/sshd")
            elif p.startswith("/usr/lib/libgallium"):
                have_mesa = True
            elif p == "/lib/apk/db/installed":
                db = e["src"]
    if not have_sshd:
        bad.append("no /usr/sbin/sshd in the manifest")
    if arch == "x86_64":
        if not have_mesa:
            bad.append("no /usr/lib/libgallium-*.so in the manifest")
        if db is None or "P:mesa-leandros" not in open(db, errors="replace").read():
            bad.append("staged /lib/apk/db/installed has no mesa-leandros package")
    return bad


def main(t, R, a):
    t0 = time.time()
    arch = getattr(a, "arch", None) or "aarch64"
    work = tempfile.mkdtemp(prefix="pisync-")
    try:
        if a.manifest:
            man = json.load(open(a.manifest))
        else:
            print("building root manifest (mkfs-f2fs-populated.py, board "
                  f"{a.board or 'virt'}{'' if arch == 'aarch64' else ', ' + arch}) ...", flush=True)
            man = build_manifest(work, a.board, os.path.join(work, "mkfs.log"),
                                 getattr(a, "allow_missing", False), arch)
        if arch != "aarch64" or getattr(a, "guard", False):
            if not getattr(a, "no_guard", False):
                bad = stale_guard(man, arch)
                if bad:
                    print("REFUSED: stale build output:\n  " + "\n  ".join(bad[:10]) +
                          f"\n(rebuild: ./scripts/build-all.sh --arch {arch}; --no-guard overrides)")
                    return 1
        print(f"manifest: {len(man['files'])} inodes, {len(man['dirs'])} dirs; probing {t.label()} ...",
              flush=True)
        R.rrun(t, f"mkdir -p {RTMP}", what="mkdir")
        man, user_files, user_notes = keep_user_state(t, R, man, work)
        acts, notes = plan(t, R, man, work)
        notes += user_notes
        prune = plan_prune(t, R, man, getattr(a, "old_db", None), getattr(a, "prune_only", None), user_files) if getattr(a, "prune_owned", False) else []
        if prune:
            acts["prune"] = prune
        lines, by_top = describe(acts, a.list)
        nbytes = total_bytes(acts)
        if a.plan_out:
            with open(a.plan_out, "w") as f:
                f.write("\n".join(lines) + "\n")
        if a.list:
            print("\n".join(lines))
        else:
            for top in sorted(by_top):
                print(f"  {by_top[top]:6d}  {top}")
        for n in notes:
            print("  " + n)
        print(f"plan: {len(lines)} change(s): " +
              ", ".join(f"{k} {len(v)}" for k, v in acts.items() if v) +
              f"; {nbytes} bytes ({nbytes / 1e6:.1f} MB) to upload"
              + (f"; full list in {a.plan_out}" if a.plan_out else ""))
        if a.dry_run or not lines:
            R.rrun(t, f"rm -rf {RTMP}", what="cleanup")
            if not lines:
                print("up to date: 0 bytes uploaded")
            return 0
        waits = lambda p: guarded(p) or with_greetd(p)
        held = {k: [x for x in v if waits(x[0])] for k, v in acts.items() if k != "mkdir"}
        held["mkdir"] = []
        rest = {k: ([x for x in v if not waits(x[0])] if k != "mkdir" else v) for k, v in acts.items()}
        if rest.get("merge"):     # the accounts first: no file may get an owner that has no name yet
            fails = apply(t, R, {k: (v if k == "merge" else []) for k, v in rest.items()})
            if fails:
                print("\n".join("  " + f for f in fails) + "\npi-sync: FAILED to update passwd/group; no other file was changed")
                return 1
            rest["merge"] = []
            R.rrun(t, f"mkdir -p {RTMP}", what="mkdir")
        fails = apply(t, R, rest)
        if any(held.values()):
            n = sum(len(v) for v in held.values())
            ok, msg = shadow_gate(t, R)
            if ok and not fails:
                print(f"shadow gate: {msg}; swapping {n} PAM-dependent path(s)")
                R.rrun(t, f"mkdir -p {RTMP}", what="mkdir")
                fails += apply(t, R, held)
            else:
                fails.append(f"REFUSED: {n} PAM-dependent path(s) (sudo/su/greetd/libpam/pam.d/..., and login/sshd, which go with greetd) NOT swapped: "
                             + (msg if not ok else "earlier changes failed") )
        for f in fails[:20]:
            print("  " + f)
        print(f"pi-sync: {len(lines) - len(fails)}/{len(lines)} change(s) applied, {nbytes} bytes, "
              f"{time.time() - t0:.0f} s" + (f"; {len(fails)} FAILED" if fails else ""))
        return 1 if fails else 0
    finally:
        subprocess.run(["rm", "-rf", work])
