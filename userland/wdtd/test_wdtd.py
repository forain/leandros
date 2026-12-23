#!/usr/bin/env python3
"""Host tests of wdtd's storage check: builds the shipped wdtd.c as a library (its functions exported) and calls them.

The full, read-only and healthy disks are small tmpfs mounts in a private user namespace; hosts without one skip those
three and still test the errno decision and the I/O error."""
import ctypes
import errno
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

SRC = os.path.join(os.path.dirname(os.path.abspath(__file__)), "wdtd.c")


def load(so):
    lib = ctypes.CDLL(so)
    lib.disk_check.argtypes = [ctypes.c_ulong]

    def check(path):
        ctypes.c_char_p.in_dll(lib, "alive_path").value = path.encode()
        return lib.disk_check(1)
    return lib, check


class Storage(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp(prefix="wdtd-test-")
        cls.addClassCleanup(shutil.rmtree, cls.tmp, True)
        cls.so = os.path.join(cls.tmp, "wdtd.so")
        cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("clang")
        subprocess.run([cc, "-shared", "-fPIC", "-Dstatic=", "-o", cls.so, SRC], check=True)
        cls.lib, cls.check = load(cls.so)[0], staticmethod(load(cls.so)[1])

    def test_which_errors_are_an_answer(self):
        for e in (errno.ENOSPC, errno.EDQUOT, errno.EROFS):
            self.assertTrue(self.lib.fs_answered(e), errno.errorcode[e])
        for e in (0, errno.EIO, errno.ENOENT, errno.EACCES, errno.ENODEV, errno.ENXIO, errno.ETIMEDOUT, errno.ENOMEM):
            self.assertFalse(self.lib.fs_answered(e), e)

    def test_missing_directory_is_a_failure(self):
        e = self.check(os.path.join(self.tmp, "no", "alive"))
        self.assertNotEqual(e, 0)

    @unittest.skipUnless(os.path.exists("/proc/self/mem"), "needs Linux")
    def test_io_error_is_a_failure(self):
        self.assertEqual(self.check("/proc/self/mem"), errno.EIO)  # a write at the unmapped address 0

    def test_mounts(self):
        ns = ["unshare", "-Urm"]
        if not shutil.which("unshare") or subprocess.run(ns + ["true"], capture_output=True).returncode:
            self.skipTest("no private user namespace here")
        r = subprocess.run(ns + [sys.executable, os.path.abspath(__file__), "--mounts", self.so, self.tmp],
                           capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)


def mounts(so, tmp):
    _, check = load(so)
    d = os.path.join(tmp, "m")
    os.mkdir(d)
    alive = os.path.join(d, "alive")

    def expect(what, want):
        got = check(alive)
        assert got == want, f"{what}: {got}, expected {want}"

    def fill():
        with open(os.path.join(d, "fill"), "ab", buffering=0) as f:
            try:
                while f.write(b"x" * 4096):
                    pass
            except OSError as e:
                assert e.errno == errno.ENOSPC
    subprocess.run(["mount", "-t", "tmpfs", "-o", "size=64k", "none", d], check=True)
    expect("healthy", 0)
    assert os.path.getsize(alive) == 4096
    fill()
    expect("full, the file keeps its block", 0)
    os.unlink(alive)
    fill()
    expect("full, new file", errno.ENOSPC)
    os.unlink(os.path.join(d, "fill"))
    expect("space again", 0)
    subprocess.run(["mount", "-o", "remount,bind,ro", d], check=True)
    expect("read-only", errno.EROFS)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--mounts"]:
        mounts(*sys.argv[2:4])
    else:
        unittest.main()
