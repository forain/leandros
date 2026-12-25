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
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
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


class Upstream(Base):
    """A file of the linux-firmware tree: git.kernel.org, else the GitLab mirror, else the release archive."""
    KERNEL, LAB, ARC = "/k/amd/a.bin?h=20261124", "/m/20261124/amd/a.bin", "/a/20261124.tar.xz"

    def setUp(self):
        super().setUp()
        self.old = (fw.UPSTREAM, fw.MIRROR, fw.ARCHIVE, fw.LICCACHE, fw.read_lock)
        fw.UPSTREAM, fw.MIRROR, fw.ARCHIVE = self.url + "/k", self.url + "/m", self.url + "/a/%s.tar.xz"
        fw.LICCACHE = os.path.join(self.td.name, "up")

        def read_lock():
            return "edge", {}
        read_lock.files = {("x86_64", "b.bin"): (SHA, self.url + "/k/b.bin?h=20260101")}
        read_lock.lics = {("20260101", "LICENCE.x"): SHA}
        fw.read_lock = read_lock

    def tearDown(self):
        fw.UPSTREAM, fw.MIRROR, fw.ARCHIVE, fw.LICCACHE, fw.read_lock = self.old
        super().tearDown()

    def get(self, want=SHA):
        with contextlib.redirect_stderr(io.StringIO()):
            return fw.http_get(self.url + self.KERNEL, want)

    @staticmethod
    def archive(**files):
        b = io.BytesIO()
        with tarfile.open(fileobj=b, mode="w:xz") as t:
            for n, data in files.items():
                m = tarfile.TarInfo("linux-firmware-20261124/" + n.replace("__", "/").replace("_bin", ".bin"))
                m.size = len(data)
                t.addfile(m, io.BytesIO(data))
        return b.getvalue()

    def test_first_source(self):
        Handler.files = {self.KERNEL: GOOD}
        self.assertEqual(self.get(), GOOD)
        self.assertEqual(Handler.log, [self.KERNEL])

    def test_refused_takes_the_mirror(self):
        Handler.files = {self.KERNEL: 403, self.LAB: GOOD}
        self.assertEqual(self.get(), GOOD)

    def test_another_file_is_never_used(self):
        """A 200 with something else (a page for browsers) goes on to the next source, and is an error when that was the last."""
        Handler.files = {self.KERNEL: EVIL, self.LAB: GOOD}
        self.assertEqual(self.get(), GOOD)
        Handler.files = {self.KERNEL: EVIL, self.LAB: EVIL}
        with self.assertRaises(SystemExit) as c:
            self.get()
        self.assertIn("wrong file", str(c.exception))

    def test_archive_is_read_once(self):
        Handler.files = {self.KERNEL: 403, self.LAB: 403, self.ARC: self.archive(amd__a_bin=GOOD, b_bin=EVIL, c_bin=EVIL)}
        self.assertEqual(self.get(), GOOD)
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(fw.from_archive("20261124", "b.bin"), EVIL)       # the lock names it: kept in the same pass
        self.assertEqual(Handler.log.count(self.ARC), 1)
        self.assertFalse(os.path.exists(os.path.join(fw.LICCACHE, "20261124", ".archive", "c.bin")))

    def test_not_in_the_tree(self):
        self.assertIsNone(self.get())
        self.assertEqual(Handler.log, [self.KERNEL])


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


KEYS = tempfile.TemporaryDirectory()


def key(name):
    """Path of a throw-away private key; <path>.rsa.pub is its public half."""
    p = os.path.join(KEYS.name, name)
    if not os.path.exists(p):
        subprocess.run(["openssl", "genrsa", "-out", p, "2048"], check=True, capture_output=True)
        subprocess.run(["openssl", "rsa", "-in", p, "-pubout", "-out", p + ".rsa.pub"], check=True, capture_output=True)
    return p


def tar_gz(files, eof=True):
    """One gzip member with a tar of {name: bytes}; eof=False leaves out the end blocks, as abuild-sign and abuild do."""
    bio = io.BytesIO()
    with tarfile.open(fileobj=bio, mode="w") as t:
        for n, data in files.items():
            ti = tarfile.TarInfo(n)
            ti.size = len(data)
            t.addfile(ti, io.BytesIO(data))
        end = t.offset
    return gzip.compress(bio.getvalue() if eof else bio.getvalue()[:end], mtime=0)


def sign(body, keyname="good", claim=None, extra=None):
    sig = subprocess.run(["openssl", "dgst", "-sha1", "-sign", key(keyname)], input=body, check=True, capture_output=True).stdout
    return tar_gz(dict({".SIGN.RSA.%s.rsa.pub" % (claim or keyname): sig}, **(extra or {})), eof=False) + body


def index_text(entries):
    return "".join("C:Q1%s-%s.apk\nP:%s\nV:%s\nD:%s\np:%s\n\n" % (e["name"], e["ver"], e["name"], e["ver"], e["deps"], e["prov"])
                   for e in entries).encode()


def make_index(entries, **kw):
    return sign(tar_gz({"APKINDEX": index_text(entries)}), **kw)


def make_apk(files=None, datahash=None):
    """A complete .apk: signature, control and data members."""
    data = tar_gz(files or {"usr/bin/foo": b"foo"})
    info = "pkgname = foo\npkgver = 1.0-r0\ndatahash = %s\n" % (datahash or hashlib.sha256(data).hexdigest())
    ctl = tar_gz({".PKGINFO": info.encode()}, eof=False)
    return sign(ctl) + data


def trust(td):
    """Key directories that trust only the key "good": lk.KEYDIR, lk.ALPINE_KEYDIR."""
    d = os.path.join(td, "keys")
    for sub in ("", "x86_64", "aarch64"):
        os.makedirs(os.path.join(d, sub), exist_ok=True)
        shutil.copy(key("good") + ".rsa.pub", os.path.join(d, sub))
    return d, d


class Signatures(Base):
    """The Alpine and leandros indexes count only when a trusted key signed them; a package only with its own data segment."""
    BODY = [entry("foo", "1.0-r0")]

    def setUp(self):
        super().setUp()
        self.keys = lk.KEYDIR, lk.ALPINE_KEYDIR
        lk.KEYDIR, lk.ALPINE_KEYDIR = trust(self.td.name)

    def tearDown(self):
        lk.KEYDIR, lk.ALPINE_KEYDIR = self.keys
        super().tearDown()

    def read(self, data, repo="main"):
        p = os.path.join(self.td.name, "idx")
        with open(p, "wb") as f:
            f.write(data)
        return lk.signed_index(p, repo, "x86_64")

    def refused(self, data, why, repo="main"):
        with self.assertRaises(lk.BadSignature) as c:
            self.read(data, repo)
        self.assertIn(why, str(c.exception))

    def test_good(self):
        self.assertIn("P:foo", self.read(make_index(self.BODY)))
        self.assertIn("P:foo", self.read(make_index(self.BODY), "leandros"))

    def test_changed_index(self):
        good, evil = make_index(self.BODY), tar_gz({"APKINDEX": index_text([entry("foo", "0.9-r0")])})
        self.refused(good[:len(good) - len(tar_gz({"APKINDEX": index_text(self.BODY)}))] + evil, "does not verify")

    def test_other_key(self):
        self.refused(make_index(self.BODY, keyname="evil"), "not a trusted key")
        self.refused(make_index(self.BODY, keyname="evil", claim="good"), "does not verify")
        self.refused(make_index(self.BODY, claim="../keys/good"), "not a trusted key")

    def test_unsigned(self):
        self.refused(tar_gz({"APKINDEX": index_text(self.BODY)}), "not a signed APKINDEX")
        self.refused(b"<html>captive portal</html>", "not a signed APKINDEX")

    def test_index_smuggled_into_the_signature_member(self):
        evil = index_text([entry("foo", "0.9-r0")])
        text = self.read(make_index(self.BODY, extra={"APKINDEX": evil}))
        self.assertIn("V:1.0-r0", text)
        self.assertNotIn("0.9", text)
        self.refused(make_index(self.BODY) + tar_gz({"APKINDEX": evil}), "3 gzip members")

    def test_bad_index_never_replaces_the_cached_one(self):
        repos, lk.REPOS = lk.REPOS, ("main",)
        try:
            url = "/alpine/edge/main/x86_64/APKINDEX.tar.gz"
            Handler.files = {url: make_index(self.BODY)}
            self.assertEqual(lk.load_index("x86_64", False)["foo"]["ver"], "1.0-r0")
            Handler.files = {url: make_index([entry("foo", "2.0-r0")], keyname="evil")}
            for get in (lambda: lk.load_index("x86_64", False), lambda: pins.fetch_index("main", "x86_64")):
                with self.assertRaises(lk.BadSignature):
                    get()
                self.assertEqual(lk.load_index("x86_64", True)["foo"]["ver"], "1.0-r0")
                self.assertEqual(os.listdir(lk.adir("x86_64")), ["APKINDEX-edge-main.tar.gz"])
        finally:
            lk.REPOS = repos

    def test_repo_keys_are_alpines(self):
        for a, k in (("x86_64", "6165ee59"), ("aarch64", "616ae350")):
            self.assertEqual([f for f in os.listdir(os.path.join(self.keys[1], a))], ["alpine-devel@lists.alpinelinux.org-%s.rsa.pub" % k])

    def listed(self, apk, cached=None):
        """fetch_listed() of a package whose index entry was made from the true build."""
        segs = lk.apkdb._apk_segments(make_apk())
        p = dict(PKG, C=lk.apkdb._b64sha1(segs[1][0]))
        if cached is not None:
            self.cached(cached)
        Handler.files = {ALPINE: apk}
        return lk.fetch_listed("x86_64", p)

    def swapped(self):
        true = make_apk()
        data = lk.apkdb._apk_segments(true)[2][0]
        return true[:-len(data)] + tar_gz({"usr/bin/foo": b"something else"})

    def test_package(self):
        f, scripts = self.listed(make_apk())
        self.assertEqual(scripts, [])
        self.assertTrue(os.path.exists(f))

    def test_swapped_data_segment(self):
        """Signature and control member (all that C: covers) are the true ones."""
        with self.assertRaises(lk.BadSignature) as c:
            self.listed(self.swapped())
        self.assertIn("datahash", str(c.exception))
        self.assertFalse(os.path.exists(self.cached()))

    def test_changed_control_segment(self):
        with self.assertRaises(lk.BadSignature) as c:
            self.listed(make_apk({"usr/bin/foo": b"something else"}))
        self.assertIn("control checksum", str(c.exception))

    def test_bad_cached_package_is_fetched_again(self):
        for bad in (self.swapped(), b"garbage"):
            f, _ = self.listed(make_apk(), cached=bad)
            lk.control_info(f)


class Generated(Base):
    """The generated tar is made on this machine when the cache does not have it, and used only with the locked hash. A script
    plays podman: `run` copies $FAKE_TAR to the /out mount."""
    TAR = b"generated files"
    WANT = hashlib.sha256(TAR).hexdigest()

    def setUp(self):
        super().setUp()
        self.old = lk.ADIR, lk.cmd_fetch, lk.fetch_pinned
        self.adir = lk.ADIR = os.path.join(self.td.name, "ports-alpine")
        os.mkdir(self.adir)
        lk.cmd_fetch = lambda arch: None
        self.fetched = []
        lk.fetch_pinned = lambda arch, p, lock=None: self.fetched.append((p["name"], lock))
        self.write("held", "")
        self.write("x86_64.lock", "# release edge\npkg foo 1.0 main Q1x %s -\ngenerated %s\n" % ("0" * 64, self.WANT))
        self.write("x86_64.genlock", "# release edge\n" + "".join(
            "pkg %s 1.0 main Q1x %s -\n" % (n, "0" * 64) for n in ("busybox", "busybox-binsh", "musl", "python3")))
        self.tool, self.log = os.path.join(self.td.name, "podman"), os.path.join(self.td.name, "podman.log")
        with open(self.tool, "w") as f:
            f.write('#!/bin/sh\necho "$*" >> "$FAKE_LOG"\ncase $1 in image) echo "$FAKE_ARCH"; exit 0;; run) ;; *) exit 0;; esac\n'
                    'for a; do case $a in *:/out) o=${a%:/out};; esac; done\ncp "$o/tools.txt" "$FAKE_LOG.tools"; cp "$FAKE_TAR" "$o/generated.tar"\n')
        os.chmod(self.tool, 0o755)
        self.tar = os.path.join(self.td.name, "made.tar")
        with open(self.tar, "wb") as f:
            f.write(self.TAR)
        self.env = unittest.mock.patch.dict(os.environ, {"LEANDROS_CONTAINER": "podman", "PATH": self.td.name + ":" + os.environ["PATH"], "FAKE_LOG": self.log, "FAKE_ARCH": "amd64",
                                                         "FAKE_TAR": self.tar})
        self.env.start()

    def tearDown(self):
        self.env.stop()
        lk.ADIR, lk.cmd_fetch, lk.fetch_pinned = self.old
        super().tearDown()

    def write(self, name, text):
        with open(os.path.join(self.adir, name), "w") as f:
            f.write(text)

    def tars(self):
        return sorted(f for f in os.listdir(lk.adir("x86_64")) if f.startswith("generated-"))

    def runs(self):
        with open(self.log) as f:
            return [x for x in f.read().splitlines() if x.startswith("run ")]

    def make(self):
        with contextlib.redirect_stdout(io.StringIO()):
            return lk.generated_tar("x86_64")

    def test_made_when_missing_and_only_then(self):
        with open(self.make(), "rb") as f:
            self.assertEqual(f.read(), self.TAR)
        self.assertEqual(self.tars(), ["generated-%s.tar" % self.WANT])
        self.make()
        self.assertEqual(len(self.runs()), 1)

    def test_locked_tools_and_no_network(self):
        self.make()
        self.assertIn("--network none", self.runs()[0])
        with open(self.log + ".tools") as f:
            self.assertEqual(f.read().split(), ["busybox-1.0.apk", "busybox-binsh-1.0.apk", "musl-1.0.apk", "python3-1.0.apk"])
        self.assertIn(("python3", "x86_64.genlock"), self.fetched)
        self.assertNotIn("--no-cache", lk.CONTAINER_SH)
        for line in lk.CONTAINER_SH.replace("\\\n", "").splitlines():
            if line.startswith("apk add"):
                self.assertIn("--repositories-file /dev/null", line)

    def test_damaged_cached_tar_is_made_again(self):
        with open(os.path.join(lk.adir("x86_64"), "generated-%s.tar" % self.WANT), "wb") as f:
            f.write(b"half")
        self.make()
        self.assertEqual(len(self.runs()), 1)
        self.assertEqual(lk.sha256_file(self.make()), self.WANT)

    def test_other_hash_stops(self):
        with open(self.tar, "wb") as f:
            f.write(b"something else")
        with self.assertRaises(SystemExit) as c:
            self.make()
        self.assertIn(self.WANT, str(c.exception))
        self.assertIn(hashlib.sha256(b"something else").hexdigest(), str(c.exception))
        self.assertEqual(self.tars(), [])

    def test_no_container_tool(self):
        os.environ["LEANDROS_CONTAINER"] = "none"
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as c:
            self.make()
        self.assertIn("Install podman", str(c.exception))
        self.assertIn("nothing has to be copied", str(c.exception))

    def test_alpinepkgs_makes_it_too(self):
        import alpinepkgs
        with unittest.mock.patch.object(alpinepkgs.lk, "generated_tar", side_effect=SystemExit("made here")) as g, \
             unittest.mock.patch.object(alpinepkgs.lk, "read_lock", lambda arch: ({}, [], self.WANT)), self.assertRaises(SystemExit):
            alpinepkgs.generated_entries("x86_64")
        g.assert_called_once_with("x86_64")

    def test_fetch_unpacks_it(self):
        """The packer finds the tree complete and writes nothing beside its image."""
        import alpinepkgs
        with tarfile.open(self.tar, "w") as t:
            ti = tarfile.TarInfo("usr/share/f")
            ti.size = 5
            t.addfile(ti, io.BytesIO(b"hello"))
        sha = lk.sha256_file(self.tar)
        with unittest.mock.patch.object(alpinepkgs.lk, "read_lock", lambda arch: ({}, [], sha)), \
             unittest.mock.patch.object(alpinepkgs.lk, "generated_tar", lambda arch: self.tar), \
             unittest.mock.patch.object(alpinepkgs.lk, "adir", lambda arch: self.td.name), \
             unittest.mock.patch.object(lk, "private_files", lambda arch: None):
            lk.main(["alpine-lock.py", "fetch", "x86_64"])
            done = os.path.join(self.td.name, "x", "gen-" + sha, ".done")
            before = os.stat(done).st_ctime_ns
            with unittest.mock.patch.object(alpinepkgs.tarfile.TarFile, "extractall", side_effect=AssertionError("unpacked by the packer")):
                entries = alpinepkgs.generated_entries("x86_64")[0]
            self.assertEqual(before, os.stat(done).st_ctime_ns)
            self.assertIn("/usr/share/f", str(entries))

    def test_unremovable_rest_is_no_failure(self):
        """/out/db of a rootful docker belongs to root: played by a directory without write permission."""
        with open(self.tool, "a") as f:
            f.write('mkdir "$o/db" && : > "$o/db/installed" && chmod 555 "$o/db"; echo "$o" > "$FAKE_LOG.out"\n')
        if os.getuid() == 0:
            self.skipTest("root removes everything")
        real = os.chmod

        def chmod(path, *a, **k):            # only its owner may change it
            if isinstance(path, int) or k.get("dir_fd") is not None or "alpgen-" in str(path):   # tempfile's removal uses either
                raise PermissionError(path)
            real(path, *a, **k)
        with unittest.mock.patch.object(os, "chmod", chmod):
            self.make()
        with open(self.log + ".out") as f:
            out = f.read().strip()
        os.chmod(os.path.join(out, "db"), 0o755)
        shutil.rmtree(out)
        self.assertIn("mkdir -m 777 /out/db", lk.CONTAINER_SH)

    def test_unremovable_rest_with_an_older_python(self):
        """Its TemporaryDirectory passes the error of chmod on although it is told to ignore errors."""
        def cleanup(td):
            td._finalizer.detach()
            seen.append(td.name)
            raise PermissionError(td.name)
        seen = []
        with unittest.mock.patch.object(tempfile.TemporaryDirectory, "cleanup", cleanup):
            self.make()
        self.assertEqual(len(seen), 1)
        self.assertFalse(os.path.exists(seen[0]))

    def test_kill_leaves_no_container_and_no_directory(self):
        """A real SIGTERM to a process that waits for the container."""
        with open(self.tool, "w") as f:
            f.write('#!/bin/sh\necho "$*" >> "$FAKE_LOG"\ncase $1 in image) echo amd64;; run) for a; do case $a in *:/out) echo "${a%:/out}" '
                    '> "$FAKE_LOG.out";; esac; done; mv "$FAKE_LOG.out" "$FAKE_LOG.up"; exec sleep 600;; esac\n')
        code = ("import importlib.util, sys\ns = importlib.util.spec_from_file_location('a', sys.argv[1])\nlk = importlib.util.module_from_spec(s)\n"
                "s.loader.exec_module(lk)\nlk.ADIR, lk.CACHE = sys.argv[2:4]\nlk.cmd_fetch = lambda a: None\n"
                "lk.fetch_pinned = lambda *a: None\nlk.generated_tar('x86_64')\n")
        p = subprocess.Popen([sys.executable, "-c", code, os.path.join(HERE, "alpine-lock.py"), self.adir, self.td.name],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            for _ in range(2400):
                if os.path.exists(self.log + ".up"):
                    break
                time.sleep(0.05)
            with open(self.log + ".up") as f:
                out = f.read().strip()
            self.assertTrue(os.path.isdir(out))
            p.send_signal(signal.SIGTERM)
            self.assertEqual(p.wait(120), 128 + signal.SIGTERM)
        finally:
            p.kill()
            p.wait()
        self.assertFalse(os.path.exists(out))
        with open(self.log) as f:
            self.assertIn("rm -f apkpkgs-gen-x86_64-%d" % p.pid, f.read())

    def test_parallel_unpacks(self):
        """Cold tree, or an incomplete one: every process succeeds and the tree is whole."""
        src = os.path.join(self.td.name, "gen.tar")
        with tarfile.open(src, "w") as t:
            for i in range(400):
                ti = tarfile.TarInfo("usr/share/d%d/f%d" % (i % 20, i))
                ti.size = 5
                t.addfile(ti, io.BytesIO(b"hello"))
        d = os.path.join(self.td.name, "x", "gen-1")
        code = "import sys\nsys.path.insert(0, sys.argv[1])\nimport alpinepkgs\nsys.stdin.read()\nalpinepkgs.unpack_once(*sys.argv[2:])\n"
        for start in ("cold", "incomplete", "cold"):
            shutil.rmtree(d, ignore_errors=True)
            if start == "incomplete":
                os.makedirs(os.path.join(d, "usr", "share", "d1", "f1"))      # a directory where a file belongs
            ps = [subprocess.Popen([sys.executable, "-c", code, HERE, src, d], stdin=subprocess.PIPE, stderr=subprocess.PIPE) for _ in range(4)]
            time.sleep(0.5)
            for p in ps:
                p.stdin.close()                                              # all start now
            for p in ps:
                err = p.stderr.read()
                p.stderr.close()
                self.assertEqual(p.wait(), 0, err.decode()[-400:])
            self.assertEqual(sum(len(f) for _, _, f in os.walk(d)), 401)       # the files and .done
            self.assertEqual(sorted(os.listdir(os.path.dirname(d))), ["gen-1", "gen-1.lock"])

    def test_interrupt_removes_the_container(self):
        real = subprocess.run

        def run(cmd, *a, **k):
            if cmd[1:2] == ["run"]:
                raise KeyboardInterrupt
            return real(cmd, *a, **k)
        with unittest.mock.patch.object(lk.subprocess, "run", run), self.assertRaises(KeyboardInterrupt):
            self.make()
        with open(self.log) as f:
            self.assertIn("rm -f apkpkgs-gen-x86_64-%d" % os.getpid(), f.read())


class Records(unittest.TestCase):
    """Records of /lib/apk/db/installed against what apk 3.0.11 wrote for the same members (shadow-subids, tzdata)."""

    def stanza(self, members, pkginfo=b"", **kw):
        def gz(entries):
            b = io.BytesIO()
            with tarfile.open(fileobj=b, mode="w", format=tarfile.PAX_FORMAT) as t:
                for name, data, more in entries:
                    ti = tarfile.TarInfo(name)
                    ti.size = len(data)
                    for k, v in more.items():
                        setattr(ti, k, v)
                    t.addfile(ti, io.BytesIO(data))
            return gzip.compress(b.getvalue())
        with tempfile.NamedTemporaryFile(suffix=".apk") as f:
            f.write(gz([("sig", b"", {})]) + gz([(".PKGINFO", b"pkgname = t\npkgver = 1-r0\narch = x86_64\n" + pkginfo, {})]) + gz(members))
            f.flush()
            return lk.apkdb.apk_stanza(f.name, **kw).decode().split("\n")

    def test_hard_link_has_the_hash_of_its_target(self):
        got = self.stanza([("z/Abidjan", b"zone", {}), ("z/Accra", b"", {"type": tarfile.LNKTYPE, "linkname": "z/Abidjan"}),
                           ("z/Link", b"", {"type": tarfile.SYMTYPE, "linkname": "Accra", "mode": 0o777})])
        sums = {got[i][2:]: next(x for x in got[i:] if x.startswith("Z:")) for i in range(len(got)) if got[i].startswith("R:")}
        self.assertEqual(sums["Accra"], sums["Abidjan"])
        self.assertEqual(sums["Abidjan"], "Z:" + lk.apkdb._b64sha1(b"zone"))
        self.assertEqual(sums["Link"], "Z:" + lk.apkdb._b64sha1(b"Accra"))
        self.assertNotIn("f:x", got)

    def test_package_without_files(self):
        """udev-init-scripts: its .dummy is not a file for apk, and the package still replaces another one."""
        got = self.stanza([(".dummy", b"", {})], pkginfo=b"replaces = udev\ninstall_if = a b\n")
        self.assertEqual(got[-4:], ["i:a b", "r:udev", "", ""])

    def test_mode_of_the_image(self):
        got = self.stanza([("sbin/unix_chkpwd", b"elf", {"mode": 0o2755, "gid": 42}), ("sbin/x", b"elf", {"mode": 0o2755, "gid": 42})],
                          modes={"/sbin/unix_chkpwd": 0o4755})
        self.assertEqual(got[got.index("R:unix_chkpwd") + 1], "a:0:0:4755")
        self.assertEqual(got[got.index("R:x") + 1], "a:0:42:2755")

    def test_capabilities(self):
        cap = bytes.fromhex("0100000240000000000000000000000000000000").decode("utf-8", "surrogateescape")
        got = self.stanza([("bin/newgidmap", b"elf", {"mode": 0o755, "pax_headers": {"SCHILY.xattr.security.capability": cap}}),
                           ("bin/plain", b"elf", {"mode": 0o755})])
        self.assertIn("a:0:0:755:Q1LAjYo6BkscfVNwuBGd4r6T2QIgM=", got)
        self.assertIn("a:0:0:755", got)
        self.assertLess(got.index("f:x"), got.index("F:bin"))      # the image has no attributes: apk audit must know


class Versions(unittest.TestCase):
    def test_order(self):
        """Results of `apk version -t`."""
        for a, b in (("1.1.1", "1.1.1w"), ("1.1.1a", "1.1.1.1"), ("1.0", "1.0.0"), ("1.09", "1.1"), ("1.9", "1.10"), ("1.01", "1.1"),
                     ("1.0", "1.0_p1"), ("1.0_rc1", "1.0"), ("1.2-r1", "1.2-r10"), ("2026c-r0", "2026d-r0"), ("1.9.1", "1.10"),
                     ("0.0.1_git20240101", "0.0.1_git20250101"), ("9.1a", "9.1b"), ("1.010", "1.09")):
            self.assertEqual((lk.vcmp(a, b), lk.vcmp(b, a), lk.vcmp(a, a)), (-1, 1, 0), (a, b))


class Follow(Base):
    """alpine-pins.py follow / ensure / status over a fake Alpine (index + packages on the local server) and a fake ports/alpine."""
    ARCHS = ("x86_64", "aarch64")

    def setUp(self):
        super().setUp()
        self.adir = os.path.join(self.td.name, "ports-alpine")
        os.mkdir(self.adir)
        self.old = (lk.ADIR, lk.REPOS, lk.LEANDROS_URL, lk.control_info, lk.pkginfo, lk.KEYDIR, lk.ALPINE_KEYDIR, lk.cmd_generated,
                    fw.LOCK, pins.toolchain_lock, pins.follow_toolchain, pins.follow_firmware, lk.policy_violations)
        lk.ADIR, lk.REPOS, lk.LEANDROS_URL = self.adir, ("main", "leandros"), self.url + "/leandros"
        lk.control_info = lambda f: ("Q1" + os.path.basename(f), [])
        self.info = {}
        lk.pkginfo = lambda f: self.info.get(os.path.basename(f), {})
        lk.KEYDIR, lk.ALPINE_KEYDIR = trust(self.td.name)
        self.generated = []
        lk.cmd_generated = self.generate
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
        self.write("genworld", "")
        for a in self.ARCHS:
            self.write(a + ".devlock", "# release edge\n# build-time -dev packages for the cross sysroot; scripts/alpine-dev.py lock\n")
            self.write(a + ".genlock", self.genlock())
            self.write(a + ".portlock", self.portlock())
        self.write("portworld", "")

    @staticmethod
    def portlock(*pkgs):
        return "# release edge\n# packages the container ports install (portworld); scripts/alpine-lock.py portlock\n" + "".join(
            "pkg %s %s %s main Q1%s-%s.apk %s\n" % (g, n, v, n, v, hashlib.sha256(apkbytes(n, v)).hexdigest()) for g, n, v in pkgs)

    @staticmethod
    def genlock(*pkgs):
        return "# release edge\n# tools of the container that makes the generated tar (genworld); scripts/alpine-lock.py genlock\n" + "".join(
            "pkg %s %s main Q1%s-%s.apk %s -\n" % (n, v, n, v, hashlib.sha256(apkbytes(n, v)).hexdigest()) for n, v in pkgs)

    def generate(self, arch):
        self.generated.append(arch)
        pkgs, held, _ = lk.read_lock(arch)
        lk.write_lock(arch, pkgs, held, "b" * 64)

    def tearDown(self):
        (lk.ADIR, lk.REPOS, lk.LEANDROS_URL, lk.control_info, lk.pkginfo, lk.KEYDIR, lk.ALPINE_KEYDIR, lk.cmd_generated,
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
            self.write(a + ".lock", "\n".join(lines + ["held %s %s" % h for h in held] + ["generated " + "a" * 64]) + "\n")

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

    def cache(self, *pkgs):
        for n, v in pkgs:
            for a in self.ARCHS:
                with open(lk.apk_path(a, {"name": n, "ver": v}), "wb") as f:
                    f.write(apkbytes(n, v))

    def llvm(self):
        """Alpine moved llvm to a new soname; our mesa was built with the old one. `viewer` moved to the new one as well."""
        self.write("world", "mesa-leandros\nviewer\napp\n")
        self.lock([("app", "1.0", "main"), ("llvm-libs", "23.1.8", "main"), ("mesa-leandros", "1.0", "leandros"), ("viewer", "1.0", "main"),
                   ("zlib", "1.0", "main")])
        self.info["llvm-libs-23.1.8.apk"] = {"provides": ["so:libLLVM.so.23.1=23.1"], "depend": ["so:libz.so.1"]}
        self.info["zlib-1.0.apk"] = {"provides": ["so:libz.so.1=1.0"]}
        self.info["viewer-1.0.apk"] = {"depend": ["so:libLLVM.so.23.1"]}
        self.alpine([entry("app", "1.1"), entry("llvm-libs", "23.2.0", "so:libz.so.2", "so:libLLVM.so.23.2=23.2"),
                     entry("zlib", "2.0", prov="so:libz.so.2=2.0"), entry("viewer", "1.1", "so:libLLVM.so.23.2"),
                     entry("mesa-leandros", "1.0", "so:libLLVM.so.23.1", repo="leandros")])

    def test_own_packages_against_the_index(self):
        """`own` sees a soname Alpine moved on from, also in one of our packages that no lock names, before any image build."""
        def index(av):
            self.alpine([entry("app", "1.0"), entry("libav", av, prov="so:libavutil.so.%s=%s" % (av, av)),
                         entry("ffmpeg-leandros", "8.0", "so:libavutil.so.60 so:libheld.so.1 app>=1.0", repo="leandros")])
        self.write("held", "so:libheld.so.1\n")
        self.lock([("app", "1.0", "main")])
        index("60")
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(pins.cmd_own(False), 0)
        index("61")
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(pins.cmd_own(False), 1)
        for a in self.ARCHS:
            self.assertIn("own package behind: ffmpeg-leandros 8.0 needs so:libavutil.so.60, Alpine has so:libavutil.so.61 (libav 61); "
                          "rebuild it in forain/leandros-apk (%s)" % a, out.getvalue())
        self.assertNotIn("libheld", out.getvalue())

    def test_own_package_behind_a_soname_bump(self):
        """The provider of the old soname stays, with what it needs itself, and so does the Alpine package that moved on."""
        self.llvm()
        self.cache(("llvm-libs", "23.1.8"), ("zlib", "1.0"), ("viewer", "1.0"))
        out = self.follow()
        self.assertEqual(self.names(), {"app": "1.1", "llvm-libs": "23.1.8", "mesa-leandros": "1.0", "viewer": "1.0", "zlib": "1.0"})
        self.assertIn("own package behind: mesa-leandros needs so:libLLVM.so.23.1, Alpine has 23.2.0; kept llvm-libs 23.1.8 (x86_64)", out)
        self.assertIn("kept viewer 1.0: 1.1 needs so:libLLVM.so.23.2", out)

    def test_own_package_behind_a_soname_bump_and_the_old_provider_is_lost(self):
        self.llvm()
        before = self.read("x86_64.lock")
        with contextlib.redirect_stdout(io.StringIO()), self.assertRaises(SystemExit) as c:
            pins.follow()
        for part in ("mesa-leandros", "so:libLLVM.so.23.1", "llvm-libs 23.1.8", "Rebuild mesa-leandros"):
            self.assertIn(part, str(c.exception))
        self.assertEqual(self.read("x86_64.lock"), before)

    UP = [entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.1")]

    def old_generated(self):
        self.lock(self.LOCK)
        return {f: self.read(f) for f in os.listdir(self.adir)}

    def test_failed_generated_step_restores_every_lock(self):
        """The container step fails for the second architecture: nothing stays changed, and a retry does the whole work."""
        before = self.old_generated()
        self.alpine(self.UP)
        works = lk.cmd_generated

        def fails(arch):
            self.assertIsNone(lk.read_lock(arch)[2])     # a run killed here leaves a lock no build accepts, not the old hash
            if arch == self.ARCHS[0]:
                raise SystemExit("container run failed (125)")
        lk.cmd_generated = fails
        for _ in range(2):
            with self.assertRaises(SystemExit) as c:
                self.ensure()
            self.assertIn("container run failed", str(c.exception))
            self.assertEqual({f: self.read(f) for f in os.listdir(self.adir)}, before)
        lk.cmd_generated = works
        self.assertEqual(self.ensure()[0], 0)
        self.assertEqual(sorted(self.generated), ["aarch64", "x86_64"])
        self.assertEqual(self.names()["libfoo"], "1.1")

    def test_interrupt_and_policy_restore_too(self):
        before = self.old_generated()
        self.alpine(self.UP)
        for name, err in (("follow_toolchain", KeyboardInterrupt), ("follow_firmware", SystemExit)):
            with unittest.mock.patch.object(pins, name, side_effect=err), self.assertRaises(err):
                self.follow()
            self.assertEqual({f: self.read(f) for f in os.listdir(self.adir)}, before)
        for sig in (signal.SIGTERM, signal.SIGHUP):
            lk.cmd_generated = lambda arch: os.kill(os.getpid(), sig)
            handler = signal.getsignal(sig)
            with self.assertRaises(SystemExit) as c:
                self.follow()
            self.assertEqual(c.exception.code, 128 + sig)
            self.assertEqual({f: self.read(f) for f in os.listdir(self.adir)}, before)
            self.assertEqual(signal.getsignal(sig), handler)
        lk.control_info = lambda f: ("Q1" + os.path.basename(f), ["post-install"])
        with self.assertRaises(SystemExit) as c:
            self.follow()
        self.assertIn("scriptallow", str(c.exception))
        self.assertEqual({f: self.read(f) for f in os.listdir(self.adir)}, before)

    def test_downgrade_is_refused(self):
        """A stale mirror: tool 1.5 is locked, the index still has 1.0."""
        self.lock([("app", "1.0", "main"), ("libfoo", "1.0", "main"), ("tool", "1.5", "main")])
        before = {f: self.read(f) for f in os.listdir(self.adir)}
        self.alpine(self.UP)
        with self.assertRaises(SystemExit) as c:
            self.ensure()
        self.assertIn("tool: locked 1.5, offered 1.0", str(c.exception))
        self.assertIn("OLDER", str(c.exception))
        self.assertEqual({f: self.read(f) for f in os.listdir(self.adir)}, before)
        self.write("pins", "tool 1.2\n")            # the cap allows 1.2, not whatever is older
        with self.assertRaises(SystemExit) as c:
            self.follow()
        self.assertIn("tool: locked 1.5, offered 1.0", str(c.exception))
        self.write("pins", "tool 1.0\n")            # a withdrawn build, capped on purpose
        self.follow()
        self.assertEqual(self.names()["tool"], "1.0")

    def test_downgrade_in_the_other_locks_is_refused(self):
        self.lock(self.LOCK)
        self.alpine(self.BASE)
        old, new = {("toolchain.lock", "x86_64", "musl-dev"): "1.2"}, {("toolchain.lock", "x86_64", "musl-dev"): "1.1"}
        with unittest.mock.patch.object(pins, "snapshot", side_effect=[old, new]), self.assertRaises(SystemExit) as c:
            self.follow()
        self.assertIn("musl-dev: locked 1.2, offered 1.1 (toolchain x86_64)", str(c.exception))

    def test_missing_generated_hash_is_made(self):
        """What a killed follow leaves: every pin is served, one lock names no generated tar. Also offline."""
        self.lock(self.LOCK)
        self.alpine(self.BASE)
        for offline in (False, True):
            self.generated.clear()
            self.write("aarch64.lock", self.read("aarch64.lock").split("generated ")[0])
            if offline:
                Handler.files = {}
            self.assertEqual(self.ensure()[0], 0)
            self.assertEqual(self.generated, ["aarch64"])
            self.assertEqual(lk.read_lock("aarch64")[2], "b" * 64)
        self.write("aarch64.lock", self.read("aarch64.lock").split("generated ")[0])
        self.alpine(self.BASE)
        self.follow()
        self.assertEqual(self.generated, ["aarch64", "aarch64"])

    def test_private_packages_follow_alpine(self):
        """private.list: pinned, served and moved like every other lock, but not part of the image's package list."""
        self.write("private.list", "gen usr/lib/x.so.1 /usr/lib/gen/x.so.1\n")
        self.lock(self.LOCK)
        self.alpine(self.BASE + [entry("gen", "1.0")])
        with contextlib.redirect_stdout(io.StringIO()):
            self.follow()
        self.assertEqual({n: p["ver"] for n, p in lk.read_privlock("aarch64").items()}, {"gen": "1.0"})
        self.assertNotIn("gen", self.names())
        self.assertIn("x86_64.privlock", [x for p in pins.all_pins() if p["name"] == "gen" for x in p["locks"]])
        self.alpine(self.BASE + [entry("gen", "1.1")])
        self.assertEqual(self.ensure()[0], 0)
        self.assertEqual(lk.read_privlock("x86_64")["gen"]["ver"], "1.1")

    def test_container_ports_follow_the_image(self):
        """A port's package moves with Alpine, one the image has too stays at the image's version (held back here), and each group
        gets its own closure. Of two equal providers the higher version is taken, a virtual name finds its package."""
        self.write("portworld", "snd player\nsnd libfoo\ncross cc\n")
        self.write("holdback", "libfoo 2026-12-01 test\n")
        self.lock(self.LOCK)
        for a in self.ARCHS:
            self.write(a + ".portlock", self.portlock(("snd", "player", "1.0"), ("snd", "libfoo", "1.0")))
            with open(lk.apk_path(a, {"name": "libfoo", "ver": "1.0", "repo": "main"}), "wb") as f:
                f.write(apkbytes("libfoo", "1.0"))
        self.alpine([entry("app", "1.0", "libfoo"), entry("tool", "1.0"), entry("libfoo", "1.1"), entry("player", "2.0", "libfoo"),
                     entry("cc9", "9.0", "so:libx.so.1", "cc=9.0"), entry("cc10", "10.0", "so:libx.so.1", "cc=10.0"),
                     entry("x1", "1.0", prov="so:libx.so.1=1.1"), entry("x2", "1.0", prov="so:libx.so.1=1.2")])
        out = self.follow()
        pkgs, groups = lk.read_portlock("x86_64")
        self.assertEqual({n: p["ver"] for n, p in pkgs.items()}, {"player": "2.0", "libfoo": "1.0", "cc10": "10.0", "x2": "1.0"})
        self.assertEqual(groups, {"snd": ["libfoo", "player"], "cross": ["cc10", "x2"]})
        self.assertRegex(out, r"player\s+1\.0\s+2\.0\s+both")
        d = os.path.join(self.td.name, "pkgs")
        with contextlib.redirect_stdout(io.StringIO()):
            lk.cmd_portpkgs("x86_64", "snd", d)
        self.assertEqual(sorted(os.listdir(d)), ["libfoo-1.0.apk", "player-2.0.apk"])
        with self.assertRaises(SystemExit):
            lk.cmd_portpkgs("x86_64", "nosuch", d)

    def test_generator_tools_follow_alpine(self):
        """A new version of a tool moves the genlock and makes the tar again, though no package of the image changed."""
        self.write("genworld", "gen\n")
        self.lock(self.LOCK)
        for a in self.ARCHS:
            self.write(a + ".genlock", self.genlock(("gen", "1.0"), ("genlib", "1.0")))
        self.alpine(self.BASE + [entry("gen", "1.1", "genlib"), entry("genlib", "1.0")])
        rc, out, _ = self.ensure()
        self.assertEqual(rc, 0)
        self.assertEqual({n: p["ver"] for n, p in lk.read_genlock("x86_64").items()}, {"gen": "1.1", "genlib": "1.0"})
        self.assertEqual(sorted(self.generated), ["aarch64", "x86_64"])
        self.assertRegex(out, r"gen\s+1\.0\s+1\.1")
        self.assertNotIn("gen", self.names())
        self.alpine(self.BASE + [entry("gen", "1.0", "genlib"), entry("genlib", "1.0")])
        with self.assertRaises(SystemExit) as c:
            self.follow()
        self.assertIn("gen: locked 1.1, offered 1.0", str(c.exception))

    def test_undo_names_only_the_changed_locks(self):
        self.lock(self.LOCK)
        self.alpine(self.UP)
        _, out, _ = self.ensure()
        undo = [x for x in out.splitlines() if "git checkout" in x][0].split(" -- ")[1].split()
        self.assertEqual(sorted(os.path.basename(p) for p in undo), ["aarch64.lock", "x86_64.lock"])

    def test_refresh_keep(self):
        """refresh --keep: a new world package and its new dependency come in, what is locked stays, a named one moves."""
        self.lock(self.LOCK)
        self.write("world", "app\ntool\nnewsvc\n")
        self.alpine([entry("app", "1.1", "libfoo"), entry("tool", "1.1"), entry("libfoo", "1.1"), entry("newdep", "1.0"),
                     entry("newsvc", "1.0", "libfoo newdep")])
        for n in ("app", "libfoo", "tool"):
            self.info["%s-1.0.apk" % n] = {}
            with open(lk.apk_path("x86_64", {"name": n, "ver": "1.0"}), "wb") as f:
                f.write(apkbytes(n, "1.0"))
        self.info["app-1.0.apk"] = {"depend": ["libfoo"]}
        self.info["newsvc-1.0.apk"] = {"depend": ["libfoo", "newdep"]}
        before = [l for l in self.read("x86_64.lock").splitlines() if l.startswith("pkg ")]

        def refresh(names):
            with contextlib.redirect_stdout(io.StringIO()):
                lk.cmd_refresh("x86_64", False, False, names)
        refresh([])
        after = self.read("x86_64.lock").splitlines()
        self.assertEqual(self.names(), {"app": "1.0", "libfoo": "1.0", "tool": "1.0", "newsvc": "1.0", "newdep": "1.0"})
        self.assertEqual([l for l in before if l not in after], [])
        self.assertFalse([l for l in after if l.startswith("generated ")])
        refresh(["tool"])
        self.assertEqual(self.names(), {"app": "1.0", "libfoo": "1.0", "tool": "1.1", "newsvc": "1.0", "newdep": "1.0"})
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            refresh(["nosuch"])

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
            if not env:
                os.environ.pop("LEANDROS_APK_LOCKED", None)
                os.environ.pop("FLEET_SHA", None)   # this test may run on the farm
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


class Overtaken(unittest.TestCase):
    """`alpine-lock.py check` tells when Alpine moved past what one of our packages stands in for."""
    def idx(self, alpine):
        def p(name, ver, repo, prov=()):
            return {"name": name, "ver": ver, "repo": repo, "prov": list(prov), "deps": [], "iif": [], "k": 0}
        rows = [p("rpi-ffmpeg9-libs", "9.1_git20261201-r5", "leandros",
                  ["ffmpeg-libavcodec=9.1-r1", "ffmpeg-libavutil=9.1-r1", "so:libavcodec.so.63=63.1.100", "bare"]),
                p("ffmpeg-libavcodec", alpine, "community"), p("ffmpeg-libavutil", "9.1-r1", "community"),
                p("bare", "2-r0", "main"), p("so:libavcodec.so.63", "64-r0", "main")]
        return {r["name"]: r for r in rows}

    def test_newer_version_and_revision(self):
        for new in ("9.2-r0", "9.1-r2"):
            self.assertEqual(lk.overtaken(self.idx(new), "rpi-ffmpeg9-libs"), [("ffmpeg-libavcodec", "9.1-r1", new)])

    def test_same_or_older_is_quiet(self):
        for new in ("9.1-r1", "9.0-r7"):
            self.assertEqual(lk.overtaken(self.idx(new), "rpi-ffmpeg9-libs"), [])

    def test_only_our_packages(self):
        i = self.idx("9.2-r0")
        self.assertEqual(lk.overtaken(i, "ffmpeg-libavcodec"), [])
        self.assertEqual(lk.overtaken(i, "absent"), [])

    def check(self, alpine):
        i, out = self.idx(alpine), io.StringIO()
        lock = {"rpi-ffmpeg9-libs": i["rpi-ffmpeg9-libs"]}
        with unittest.mock.patch.object(lk, "REL", "edge"), \
             unittest.mock.patch.object(lk, "read_lock", lambda a: (lock, [], None)), \
             unittest.mock.patch.object(lk, "load_index", lambda a, c: i), \
             contextlib.redirect_stdout(out), self.assertRaises(SystemExit) as e:
            lk.cmd_check("aarch64")
        return e.exception.code, out.getvalue()

    def test_check_reports_it(self):
        code, out = self.check("9.2-r0")
        self.assertEqual(code, 1)
        self.assertIn("rpi-ffmpeg9-libs needs a rebuild in leandros-apk", out)
        self.assertEqual(self.check("9.1-r1")[0], 0)


if __name__ == "__main__":
    unittest.main()
