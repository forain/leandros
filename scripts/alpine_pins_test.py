#!/usr/bin/env python3
"""Unit tests of the pinned-package fetch order (alpine-lock.py fetch_pinned, alpine_firmware.py, alpine-pins.py check).
A local HTTP server plays Alpine and the mirror; nothing leaves the machine."""
import contextlib
import hashlib
import http.server
import importlib.util
import io
import os
import sys
import tempfile
import threading
import unittest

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
ALPINE, MIRROR = "/alpine/edge/main/x86_64/foo-1.0-r0.apk", "/mirror/%s.apk" % SHA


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
        self.saved = (lk.CACHE, lk.MIRROR, lk.REL, lk.mirrors, lk.netretry.SLEEP, pins.PAUSE)
        lk.CACHE, lk.MIRROR, lk.REL = self.td.name, self.url + "/alpine", "edge"
        lk.mirrors = lambda: [self.url + "/mirror/{sha}.apk"]
        lk.netretry.SLEEP, pins.PAUSE = (lambda s: None), 0

    def tearDown(self):
        lk.CACHE, lk.MIRROR, lk.REL, lk.mirrors, lk.netretry.SLEEP, pins.PAUSE = self.saved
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
        Handler.files = {ALPINE: GOOD, MIRROR: GOOD}
        self.fetch()
        self.assertEqual(Handler.log, [])

    def test_alpine_serves(self):
        Handler.files = {ALPINE: GOOD, MIRROR: GOOD}
        self.fetch()
        self.assertEqual(Handler.log, [ALPINE])

    def test_only_mirror_serves(self):
        Handler.files = {MIRROR: GOOD}
        self.fetch()
        self.assertEqual(Handler.log, [ALPINE, MIRROR])

    def test_alpine_down_mirror_serves(self):
        Handler.files = {ALPINE: 503, MIRROR: GOOD}
        self.fetch()
        self.assertEqual(Handler.log, [ALPINE] * lk.netretry.MAX_ATTEMPTS + [MIRROR])

    def test_wrong_hash_from_alpine(self):
        Handler.files = {ALPINE: EVIL, MIRROR: GOOD}
        self.fetch()

    def test_wrong_hash_from_mirror(self):
        Handler.files = {MIRROR: EVIL}
        self.assertIn(hashlib.sha256(EVIL).hexdigest(), self.gone())

    def test_wrong_hash_from_both(self):
        Handler.files = {ALPINE: EVIL, MIRROR: EVIL}
        self.assertEqual(self.gone().count("wrong file"), 2)

    def test_wrong_cache_is_replaced(self):
        self.cached(EVIL)
        Handler.files = {ALPINE: GOOD}
        self.fetch()

    def test_wrong_cache_and_all_gone(self):
        self.cached(EVIL)
        self.assertIn("- cache:", self.gone())

    def test_all_gone_says_what_to_do(self):
        msg = self.gone()
        for part in ("foo-1.0-r0.apk", "x86_64.lock", SHA, self.url + ALPINE, self.url + MIRROR, "404",
                     "alpine-pins.py export", "alpine-lock.py refresh x86_64"):
            self.assertIn(part, msg)

    def test_directory_mirror(self):
        d = os.path.join(self.td.name, "m")
        os.mkdir(d)
        lk.mirrors = self.saved[3]
        env = {"LEANDROS_APK_MIRRORS": "/nonexistent " + d, "XDG_CONFIG_HOME": self.td.name}
        with open(os.path.join(d, SHA + ".apk"), "wb") as fh:
            fh.write(GOOD)
        with unittest.mock.patch.dict(os.environ, env):
            self.assertEqual(lk.mirrors()[1], "file://%s/{sha}.apk" % d)
            self.fetch()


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
        self.assertIn("on a mirror", self.check({MIRROR: GOOD}, 1))
        self.assertIn("LOST", self.check({}, 2))
        self.assertIn("NO ANSWER", self.check({ALPINE: 503}, 3))   # a dead network is never "all fine"


if __name__ == "__main__":
    import unittest.mock
    unittest.main()
