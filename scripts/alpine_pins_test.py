#!/usr/bin/env python3
"""Unit tests of the pinned-package fetch order (alpine-lock.py fetch_pinned, alpine_firmware.py) and of
alpine-pins.py (check, status, ensure, follow). A local HTTP server plays Alpine and the leandros repository, a small fake
index and fake packages feed the resolver; nothing leaves the machine."""
import contextlib
import gzip
import hashlib
import http.server
import importlib.util
import io
import os
import sys
import tarfile
import tempfile
import threading
import unittest
import unittest.mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import alpine_firmware as fw  # noqa: E402

_spec = importlib.util.spec_from_file_location("alpine_pins", os.path.join(HERE, "alpine-pins.py"))
pins = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(pins)
lk = fw.lk
GOOD, EVIL = b"the pinned package" * 1000, b"another build of the same version" * 1000
SHA = hashlib.sha256(GOOD).hexdigest()
PKG = {"name": "foo", "ver": "1.0-r0", "repo": "main", "sha256": SHA}
ALPINE = "/alpine/edge/main/x86_64/foo-1.0-r0.apk"


class Handler(http.server.BaseHTTPRequestHandler):
    files, log = {}, []

    def do_GET(self, body=True):
        self.log.append(self.path)
        data = self.files.get(self.path)
        if isinstance(data, int):
            self.send_response(data)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self.send_response(200 if data is not None else 404)
        self.send_header("Content-Length", str(len(data or b"")))
        self.end_headers()
        if body:
            self.wfile.write(data or b"")

    def do_HEAD(self):
        self.do_GET(body=False)

    def log_message(self, *a):
        pass


class Base(unittest.TestCase):
    def setUp(self):
        self.srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()
        self.url = "http://127.0.0.1:%d" % self.srv.server_port
        self.td = tempfile.TemporaryDirectory()
        Handler.files, Handler.log = {}, []
        self.saved = (lk.CACHE, lk.MIRROR, lk.REL, lk.netretry.SLEEP, pins.PAUSE)
        lk.CACHE, lk.MIRROR, lk.REL = self.td.name, self.url + "/alpine", "edge"
        lk.netretry.SLEEP, pins.PAUSE = (lambda s: None), 0

    def tearDown(self):
        lk.CACHE, lk.MIRROR, lk.REL, lk.netretry.SLEEP, pins.PAUSE = self.saved
        self.srv.shutdown()
        self.srv.server_close()
        self.td.cleanup()

    def cached(self, data=None):
        f = lk.apk_path("x86_64", PKG)
        if data is not None:
            with open(f, "wb") as fh:
                fh.write(data)
        return f

    def fetch(self):
        with contextlib.redirect_stderr(io.StringIO()):
            f = lk.fetch_pinned("x86_64", PKG)
        with open(f, "rb") as fh:
            self.assertEqual(fh.read(), GOOD)
        self.assertEqual(os.listdir(os.path.dirname(f)), ["foo-1.0-r0.apk"])   # no partial files left

    def gone(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(lk.PinGone) as c:
            lk.fetch_pinned("x86_64", PKG)
        self.assertEqual(os.listdir(os.path.dirname(self.cached())), [])       # nothing wrong ever stays in the cache
        return str(c.exception)


class FetchOrder(Base):
    def test_cached_asks_nobody(self):
        self.cached(GOOD)
        Handler.files = {ALPINE: GOOD}
        self.fetch()
        self.assertEqual(Handler.log, [])

    def test_alpine_serves(self):
        Handler.files = {ALPINE: GOOD}
        self.fetch()
        self.assertEqual(Handler.log, [ALPINE])

    def test_alpine_down(self):
        Handler.files = {ALPINE: 503}
        self.assertIn("503", self.gone())

    def test_wrong_hash_from_alpine(self):
        Handler.files = {ALPINE: EVIL}
        self.assertIn(hashlib.sha256(EVIL).hexdigest(), self.gone())

    def test_wrong_cache_is_replaced(self):
        self.cached(EVIL)
        Handler.files = {ALPINE: GOOD}
        self.fetch()

    def test_wrong_cache_and_all_gone(self):
        self.cached(EVIL)
        self.assertIn("- cache:", self.gone())

    def test_all_gone_says_to_follow(self):
        msg = self.gone()
        for part in ("foo-1.0-r0.apk", "x86_64.lock", SHA, self.url + ALPINE, "404", "alpine-pins.py follow", "LEANDROS_APK_LOCKED=1"):
            self.assertIn(part, msg)
        self.assertNotIn("mirror", msg.lower())


class Firmware(Base):
    """A vanished firmware apk: the listed files come from their permanent URLs, with their own hash check."""
    def setUp(self):
        super().setUp()
        self.old = (fw.read_list, fw.read_lock, fw.licences, fw.FWCACHE, fw.read_lock)
        ent = [{"arch": "x86_64", "pkg": "linux-firmware-foo", "src": "lib/firmware/foo.bin.zst", "dest": "foo.bin"}]
        pkg = dict(PKG, name="linux-firmware-foo")

        def read_lock():
            return "edge", {("x86_64", "linux-firmware-foo"): pkg}
        read_lock.files = {("x86_64", "foo.bin"): (SHA, self.url + "/upstream/foo.bin")}
        fw.read_list, fw.read_lock = (lambda arch=None: ent), read_lock
        fw.licences, fw.FWCACHE = (lambda *a: []), os.path.join(self.td.name, "fw")

    def tearDown(self):
        fw.read_list, fw.read_lock, fw.licences, fw.FWCACHE, _ = self.old
        super().tearDown()

    def stage(self):
        with contextlib.redirect_stderr(io.StringIO()):
            return fw.stage("x86_64")

    def test_permanent_source(self):
        Handler.files = {"/upstream/foo.bin": GOOD}
        with open(self.stage()[0][2], "rb") as fh:
            self.assertEqual(fh.read(), GOOD)

    def test_permanent_source_wrong_hash(self):
        Handler.files = {"/upstream/foo.bin": EVIL}
        with self.assertRaises(SystemExit) as c:
            self.stage()
        self.assertIn("!= firmware.lock", str(c.exception))

    def test_permanent_source_gone(self):
        with self.assertRaises(SystemExit) as c:
            self.stage()
        self.assertIn("is gone too", str(c.exception))


class Check(Base):
    def check(self, files, want):
        Handler.files = files
        old = pins.all_pins
        pins.all_pins = lambda: [dict(PKG, arch="x86_64", locks=["x86_64.lock"])]
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(pins.cmd_check(False), want)
        finally:
            pins.all_pins = old
        return out.getvalue()

    def test_check(self):
        self.check({ALPINE: GOOD}, 0)
        self.assertIn("follow", self.check({}, 1))
        self.assertIn("NO ANSWER", self.check({ALPINE: 503}, 3))   # a dead network is never "all fine"


def apkbytes(name, ver):
    return ("apk %s %s" % (name, ver)).encode()


def entry(name, ver, deps="", prov="", repo="main"):
    return dict(name=name, ver=ver, deps=deps, prov=prov, repo=repo)


def make_index(entries):
    text = "".join("C:Q1%s-%s.apk\nP:%s\nV:%s\nD:%s\np:%s\n\n" % (e["name"], e["ver"], e["name"], e["ver"], e["deps"], e["prov"])
                   for e in entries)
    bio = io.BytesIO()
    with tarfile.open(fileobj=bio, mode="w:gz") as t:
        data = text.encode()
        ti = tarfile.TarInfo("APKINDEX")
        ti.size = len(data)
        t.addfile(ti, io.BytesIO(data))
    return bio.getvalue()


class Follow(Base):
    """alpine-pins.py follow / ensure / status over a fake Alpine (index + packages on the local server) and a fake ports/alpine."""
    ARCHS = ("x86_64", "aarch64")

    def setUp(self):
        super().setUp()
        self.adir = os.path.join(self.td.name, "ports-alpine")
        os.mkdir(self.adir)
        self.old = (lk.ADIR, lk.REPOS, lk.LEANDROS_URL, lk.control_info, lk.pkginfo, lk.verify_index_signature, lk.cmd_generated,
                    fw.LOCK, pins.toolchain_lock, pins.follow_toolchain, pins.follow_firmware, lk.policy_violations)
        lk.ADIR, lk.REPOS, lk.LEANDROS_URL = self.adir, ("main", "leandros"), self.url + "/leandros"
        lk.control_info = lambda f: ("Q1" + os.path.basename(f), [])
        self.info = {}
        lk.pkginfo = lambda f: self.info.get(os.path.basename(f), {})
        lk.verify_index_signature = lambda p: None
        self.generated = []
        lk.cmd_generated = lambda arch: self.generated.append(arch)
        fw.LOCK = os.path.join(self.adir, "firmware.lock")
        self.write("firmware.lock", "# release edge\n")
        tl = unittest.mock.Mock()
        tl.read.return_value = ("edge", {})
        pins.toolchain_lock = lambda: tl
        self.fw_calls = []
        pins.follow_firmware = lambda: self.fw_calls.append(1)
        pins.follow_toolchain = lambda: None
        self.write("world", "app\ntool\n")
        self.write("held", "")
        self.write("devworld", "")
        self.write("scriptallow", "")
        for a in self.ARCHS:
            self.write(a + ".devlock", "# release edge\n# build-time -dev packages for the cross sysroot; scripts/alpine-dev.py lock\n")

    def tearDown(self):
        (lk.ADIR, lk.REPOS, lk.LEANDROS_URL, lk.control_info, lk.pkginfo, lk.verify_index_signature, lk.cmd_generated,
         fw.LOCK, pins.toolchain_lock, pins.follow_toolchain, pins.follow_firmware, lk.policy_violations) = self.old
        super().tearDown()

    def write(self, name, text):
        with open(os.path.join(self.adir, name), "w") as f:
            f.write(text)

    def read(self, name):
        with open(os.path.join(self.adir, name)) as f:
            return f.read()

    def alpine(self, entries):
        """Publish `entries` as Alpine's (and the leandros repository's) current state for both architectures."""
        Handler.files = {}
        for a in self.ARCHS:
            for repo, base in (("main", "/alpine/edge/main/%s" % a), ("leandros", "/leandros/%s" % a)):
                es = [e for e in entries if e["repo"] == repo]
                Handler.files[base + "/APKINDEX.tar.gz"] = make_index(es)
                for e in es:
                    Handler.files["%s/%s-%s.apk" % (base, e["name"], e["ver"])] = apkbytes(e["name"], e["ver"])
        Handler.log = []

    def lock(self, pkgs, held=()):
        """The committed lock for both architectures: pkgs = [(name, ver, repo)]."""
        for a in self.ARCHS:
            lines = ["# release edge", "# test"]
            for n, v, r in sorted(pkgs):
                lines.append("pkg %s %s %s Q1%s-%s.apk %s -" % (n, v, r, n, v, hashlib.sha256(apkbytes(n, v)).hexdigest()))
            self.write(a + ".lock", "\n".join(lines + ["held %s %s" % h for h in held]) + "\n")

    def follow(self, **kw):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            pins.follow(**kw)
        return out.getvalue()

    def names(self, arch="x86_64"):
        return {n: p["ver"] for n, p in lk.read_lock(arch)[0].items()}

    BASE = [entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.0")]
    LOCK = [("app", "1.0", "main"), ("libfoo", "1.0", "main"), ("tool", "1.0", "main")]

    def test_upgrade(self):
        self.lock(self.LOCK)
        self.alpine([entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.1")])
        out = self.follow()
        self.assertEqual(self.names(), {"app": "1.0", "libfoo": "1.1", "tool": "1.0"})
        self.assertEqual(self.names("aarch64"), self.names())
        self.assertRegex(out, r"libfoo\s+1\.0\s+1\.1\s+both")
        self.assertIn("1 upgraded", out)
        self.assertEqual(sorted(self.generated), ["aarch64", "x86_64"])
        self.assertIn("app 1.0 main Q1app-1.0.apk", self.read("x86_64.lock"))     # the others keep their lines
        self.assertEqual(self.fw_calls, [1])

    def test_unchanged_touches_nothing(self):
        self.lock(self.LOCK)
        self.alpine(self.BASE)
        before = {f: (open(os.path.join(self.adir, f), "rb").read(), os.stat(os.path.join(self.adir, f)).st_mtime_ns)
                  for f in os.listdir(self.adir)}
        out = self.follow()
        self.assertIn("0 upgraded, 0 added, 0 removed", out)
        self.assertEqual(self.generated, [])
        for f, b in before.items():
            self.assertEqual((open(os.path.join(self.adir, f), "rb").read(), os.stat(os.path.join(self.adir, f)).st_mtime_ns), b, f)

    def test_one_arch_differs(self):
        self.lock(self.LOCK)
        self.alpine([entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.1")])
        del Handler.files["/alpine/edge/main/aarch64/libfoo-1.1.apk"]
        Handler.files["/alpine/edge/main/aarch64/APKINDEX.tar.gz"] = make_index(self.BASE)
        out = self.follow()
        self.assertRegex(out, r"libfoo\s+1\.0\s+1\.1\s+x86_64")
        self.assertEqual(self.names("aarch64")["libfoo"], "1.0")

    def test_removal(self):
        self.lock(self.LOCK)
        self.alpine([entry("app", "2.0"), entry("tool", "1.0"), entry("libfoo", "1.0")])
        out = self.follow()
        self.assertEqual(self.names(), {"app": "2.0", "tool": "1.0"})
        self.assertRegex(out, r"libfoo\s+1\.0\s+-\s+both")
        self.assertIn("1 upgraded, 0 added, 1 removed", out)

    def test_dry_run_writes_nothing(self):
        self.lock(self.LOCK)
        self.alpine([entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.1")])
        before = self.read("x86_64.lock")
        out = self.follow(dry=True)
        self.assertIn("libfoo", out)
        self.assertEqual(self.read("x86_64.lock"), before)

    def test_own_package_behind_is_kept(self):
        """Our meta package pins term=1.0; Alpine moved to 1.1 and dropped 1.0: term stays, nothing newer is mixed in."""
        self.write("world", "app\ncosmic-leandros\n")
        self.lock([("app", "1.0", "main"), ("cosmic-leandros", "1.0", "leandros"), ("term", "1.0", "main")])
        self.info["term-1.0.apk"] = {}
        for a in self.ARCHS:                      # the kept package comes from the cache: Alpine dropped it
            with open(lk.apk_path(a, {"name": "term", "ver": "1.0"}), "wb") as f:
                f.write(apkbytes("term", "1.0"))
        self.alpine([entry("app", "1.1"), entry("term", "1.1"),
                     entry("cosmic-leandros", "1.0", "term=1.0", repo="leandros")])
        out = self.follow()
        self.assertEqual(self.names(), {"app": "1.1", "cosmic-leandros": "1.0", "term": "1.0"})
        self.assertIn("own package behind: cosmic-leandros needs term 1.0, Alpine has 1.1; kept term 1.0 (x86_64)", out)
        self.assertRegex(out, r"app\s+1\.0\s+1\.1")

    def test_own_package_new_version_follows_alpine(self):
        self.write("world", "cosmic-leandros\n")
        self.lock([("cosmic-leandros", "1.0", "leandros"), ("term", "1.0", "main")])
        self.alpine([entry("term", "1.1"), entry("cosmic-leandros", "1.1", "term=1.1", repo="leandros")])
        out = self.follow()
        self.assertEqual(self.names(), {"cosmic-leandros": "1.1", "term": "1.1"})
        self.assertNotIn("behind", out)

    def test_own_package_provides_older_version(self):
        self.write("world", "mesa-leandros\n")
        self.lock([("mesa-leandros", "1.0", "leandros")])
        self.alpine([entry("mesa", "1.1"), entry("mesa-leandros", "1.0", prov="mesa=1.0", repo="leandros")])
        out = self.follow()
        self.assertEqual(self.names(), {"mesa-leandros": "1.0"})
        self.assertIn("own package behind: mesa-leandros 1.0 provides mesa 1.0 (Alpine has 1.1)", out)

    def test_vanilla_never_mixed_with_own(self):
        self.write("world", "mesa-leandros\nviewer\n")
        self.lock([("mesa-leandros", "1.0", "leandros"), ("viewer", "1.0", "main")])
        self.alpine([entry("mesa", "1.1"), entry("viewer", "1.1", "mesa=1.1"),
                     entry("mesa-leandros", "1.0", prov="mesa=1.0", repo="leandros")])
        with contextlib.redirect_stdout(io.StringIO()), self.assertRaises(SystemExit) as c:
            pins.follow()
        self.assertIn("never mixed", str(c.exception))

    def test_held_back_package(self):
        self.lock(self.LOCK)
        self.write("holdback", "# one package, a reason and a date\nlibfoo 2026-12-20 1.1 breaks the gpu probe\n")
        self.info["libfoo-1.0.apk"] = {}
        for a in self.ARCHS:
            with open(lk.apk_path(a, {"name": "libfoo", "ver": "1.0"}), "wb") as f:
                f.write(apkbytes("libfoo", "1.0"))
        self.alpine([entry("app", "1.0", "libfoo"), entry("tool", "1.1"), entry("libfoo", "1.1")])
        out = self.follow()
        self.assertEqual(self.names(), {"app": "1.0", "libfoo": "1.0", "tool": "1.1"})
        self.assertIn("held back: libfoo since 2026-12-20: 1.1 breaks the gpu probe", out)

    def test_status(self):
        self.lock(self.LOCK)
        self.alpine(self.BASE)
        with contextlib.redirect_stdout(io.StringIO()) as o:
            self.assertEqual(pins.cmd_status(), 0)
        self.assertEqual(len(Handler.log), 4)   # two repositories, two architectures: the indexes only
        self.assertTrue(all(p.endswith("APKINDEX.tar.gz") for p in Handler.log))
        self.alpine([entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.1")])
        with contextlib.redirect_stdout(io.StringIO()) as o:
            self.assertEqual(pins.cmd_status(), 1)
        self.assertIn("gone  x86_64   libfoo 1.0", o.getvalue())

    def ensure(self, env=None):
        out, err = io.StringIO(), io.StringIO()
        with unittest.mock.patch.dict(os.environ, env or {}), contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            os.environ.pop("LEANDROS_APK_LOCKED", None) if not env else None
            rc = pins.cmd_ensure()
        return rc, out.getvalue(), err.getvalue()

    def test_ensure_follows_when_a_pin_vanished(self):
        self.lock(self.LOCK)
        self.alpine([entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.1")])
        rc, out, _ = self.ensure()
        self.assertEqual(rc, 0)
        self.assertIn("UPGRADED", out)
        self.assertEqual(self.names()["libfoo"], "1.1")

    def test_ensure_current_changes_nothing(self):
        self.lock(self.LOCK)
        self.alpine(self.BASE)
        before = self.read("x86_64.lock")
        rc, out, _ = self.ensure()
        self.assertEqual((rc, self.read("x86_64.lock")), (0, before))
        self.assertNotIn("UPGRADED", out)

    def test_ensure_locked_asks_nobody(self):
        self.lock(self.LOCK)
        self.alpine([entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.1")])
        before = self.read("x86_64.lock")
        rc, out, _ = self.ensure({"LEANDROS_APK_LOCKED": "1"})
        self.assertEqual((rc, Handler.log, self.read("x86_64.lock")), (0, [], before))
        self.assertIn("exactly the committed locks", out)

    def test_locked_build_uses_cache_or_says_follow(self):
        """A vanished pin: the cache serves it; without the cache the error says what to do."""
        self.lock(self.LOCK)
        self.alpine([entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.1")])
        p = {"name": "libfoo", "ver": "1.0", "repo": "main", "sha256": hashlib.sha256(apkbytes("libfoo", "1.0")).hexdigest()}
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(lk.PinGone) as c:
            lk.fetch_pinned("x86_64", p)
        self.assertIn("alpine-pins.py follow", str(c.exception))
        with open(lk.apk_path("x86_64", p), "wb") as f:
            f.write(apkbytes("libfoo", "1.0"))
        Handler.log = []
        self.assertTrue(os.path.exists(lk.fetch_pinned("x86_64", p)))
        self.assertEqual(Handler.log, [])

    def test_ensure_offline_warns_and_builds_the_lock(self):
        self.lock(self.LOCK)
        before = self.read("x86_64.lock")
        self.srv.shutdown()
        self.srv.server_close()
        rc, out, err = self.ensure()
        self.assertEqual((rc, self.read("x86_64.lock")), (0, before))
        self.assertIn("WARNING", err)
        self.assertIn("cache", err)
        self.srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)   # tearDown shuts it down
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()

    def test_dev_pin_behind_its_runtime(self):
        ad = pins.alpine_dev()
        self.write("devworld", "libfoo-dev\n")
        self.write("x86_64.devlock", "# release edge\npkg libfoo-dev 1.0 main Q1libfoo-dev-1.0.apk %s -\n" % ("0" * 64))
        old = {"libfoo-dev": {"name": "libfoo-dev", "ver": "1.0", "repo": "main", "C": "Q1libfoo-dev-1.0.apk", "sha256": "0" * 64, "scripts": []}}
        idx = {"libfoo-dev": {"name": "libfoo-dev", "ver": "1.1", "repo": "main", "C": "x", "deps": ["libfoo=1.1"]}}
        behind = []
        out = ad.dev_entries("x86_64", {"libfoo": {"ver": "1.0"}}, idx, old, behind)
        self.assertEqual(out["libfoo-dev"]["ver"], "1.0")
        self.assertEqual(len(behind), 1)
        with self.assertRaises(SystemExit):
            ad.dev_entries("x86_64", {"libfoo": {"ver": "1.0"}}, idx)

    def test_table_merges_architectures(self):
        rows = pins.table({("x86_64.lock", "x86_64", "a"): "1", ("aarch64.lock", "aarch64", "a"): "1", ("toolchain.lock", "x86_64", "m"): "1"},
                          {("x86_64.lock", "x86_64", "a"): "2", ("aarch64.lock", "aarch64", "a"): "2", ("toolchain.lock", "x86_64", "m"): "2"})
        self.assertEqual(rows, [("a", "1", "2", "both"), ("m", "1", "2", "toolchain x86_64")])


if __name__ == "__main__":
    unittest.main()
