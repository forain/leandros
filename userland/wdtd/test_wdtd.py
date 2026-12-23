#!/usr/bin/env python3
"""Host tests of wdtd's storage check: builds the shipped wdtd.c as a library (its functions exported) and calls them.

The full, read-only and healthy disks are small tmpfs mounts in a private user namespace; hosts without one skip those
three and still test the errno decision, the empty write and the I/O error. wdtd is a Linux program (O_DIRECT, the watchdog
ioctls) and is not built on another host: there every test is skipped."""
import ctypes
import errno
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

SRC = os.path.join(os.path.dirname(os.path.abspath(__file__)), "wdtd.c")


FSYNC = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_int, use_errno=True)
PREAD = ctypes.CFUNCTYPE(ctypes.c_ssize_t, ctypes.c_int, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_long, use_errno=True)
PWRITE = PREAD


def hook(lib, fsync=None, pread=None, pwrite=None):
    """The errno that every fsync / pread / pwrite of the library fails with; None = the real call, 0 = it returns 0."""
    libc = ctypes.CDLL(None)

    def failing(proto, e):
        def f(*_):
            ctypes.set_errno(e)
            return -1 if e else 0
        return proto(f)
    lib.hooks = []  # keeps the callbacks alive
    for var, proto, real, e in (("t_fsync", FSYNC, "fsync", fsync), ("t_pread", PREAD, "pread", pread),
                                ("t_pwrite", PWRITE, "pwrite", pwrite)):
        f = failing(proto, e) if e is not None else getattr(libc, real)
        lib.hooks.append(f)
        ctypes.c_void_p.in_dll(lib, var).value = ctypes.cast(f, ctypes.c_void_p).value


def name(lib, var, path):
    b = ctypes.create_string_buffer(path.encode())
    setattr(lib, "keep_" + var, b)  # the library holds only the pointer
    ctypes.c_void_p.in_dll(lib, var).value = ctypes.addressof(b)


def load(so):
    lib = ctypes.CDLL(so)
    hook(lib)
    lib.disk_check.argtypes = [ctypes.c_ulong]

    def check(path):
        name(lib, "alive_path", path)
        return lib.disk_check(1)
    return lib, check


@unittest.skipUnless(sys.platform.startswith("linux"), "wdtd is built on Linux hosts only")
class Storage(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp(prefix="wdtd-test-")
        cls.addClassCleanup(shutil.rmtree, cls.tmp, True)
        cls.so = os.path.join(cls.tmp, "wdtd.so")
        cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("clang")
        # fsync, pread and pwrite go through pointers that hook() sets, so a test can let them fail
        ptrs = os.path.join(cls.tmp, "ptrs.s")
        with open(ptrs, "w") as f:
            f.write(".data\n.balign 8\n" + "".join(f".globl {v}\n{v}: .quad 0\n" for v in ("t_fsync", "t_pread", "t_pwrite")) +
                    '.section .note.GNU-stack,"",%progbits\n')
        subprocess.run([cc, "-shared", "-fPIC", "-Dstatic=", "-Dfsync=(*t_fsync)", "-Dpread=(*t_pread)",
                        "-Dpwrite=(*t_pwrite)", "-o", cls.so, SRC, ptrs], check=True)
        cls.lib, cls.check = load(cls.so)[0], staticmethod(load(cls.so)[1])

    def test_which_errors_are_an_answer(self):
        for e in (errno.ENOSPC, errno.EDQUOT, errno.EROFS):
            self.assertTrue(self.lib.fs_answered(e), errno.errorcode[e])
        for e in (0, errno.EIO, errno.ENOENT, errno.EACCES, errno.ENODEV, errno.ENXIO, errno.ETIMEDOUT, errno.ENOMEM):
            self.assertFalse(self.lib.fs_answered(e), e)

    def test_shortage_is_fed_for_ten_minutes(self):
        ok = self.lib.may_ping
        ok.argtypes = [ctypes.c_int, ctypes.c_long]
        self.assertTrue(ok(errno.ENOSPC, 0))
        for e in (errno.ENOMEM, errno.EMFILE, errno.ENFILE):
            self.assertTrue(ok(0, 900))
            self.assertTrue(ok(e, 1000))
            self.assertTrue(ok(e, 1599))
            self.assertFalse(ok(e, 1600))
            self.assertTrue(ok(errno.EROFS, 1630))  # a check that got through starts it afresh
            self.assertTrue(ok(e, 1660))
        # an I/O error withholds the ping and does not start the time afresh
        self.assertTrue(ok(0, 2000))
        self.assertTrue(ok(errno.ENOMEM, 2030))
        self.assertFalse(ok(errno.EIO, 2060))
        self.assertTrue(ok(errno.ENOMEM, 2090))
        self.assertFalse(ok(errno.ENOMEM, 2630))

    def test_missing_directory_is_a_failure(self):
        e = self.check(os.path.join(self.tmp, "no", "alive"))
        self.assertNotEqual(e, 0)

    def test_a_write_that_places_nothing_is_a_full_disk(self):
        alive = os.path.join(self.tmp, "empty-write")
        self.addCleanup(hook, self.lib)
        hook(self.lib, pwrite=0)
        self.assertEqual(self.check(alive), errno.ENOSPC)
        hook(self.lib, pwrite=0, fsync=errno.EIO)  # but the disk must still answer
        self.assertEqual(self.check(alive), errno.EIO)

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
    lib, check = load(so)
    d = os.path.join(tmp, "m")
    os.mkdir(d)
    alive = os.path.join(d, "alive")

    def expect(what, want):
        got = check(alive)
        assert got == want, f"{what}: {got}, expected {want}"

    def dead(what):
        """The same disk, but it no longer answers: reads fail, then writes."""
        hook(lib, pread=errno.EIO)
        expect(what + ", reads fail", errno.EIO)
        hook(lib)

    def fill():
        with open(os.path.join(d, "fill"), "ab", buffering=0) as f:
            try:
                while f.write(b"x" * 4096):
                    pass
            except OSError as e:
                assert e.errno == errno.ENOSPC
    subprocess.run(["mount", "-t", "tmpfs", "-o", "size=64k", "none", d], check=True)
    # stands for /bin/wdtd on the root file system: what the check reads when the alive file is missing
    with open(os.path.join(d, "wdtd"), "wb") as f:
        f.write(b"x" * 8192)
    name(lib, "exe_path", f.name)
    expect("healthy", 0)
    assert os.path.getsize(alive) == 4096
    os.truncate(alive, 8192)
    expect("a longer file", 0)
    os.truncate(alive, 4096)
    fill()
    expect("full, the file keeps its block", 0)
    os.unlink(alive)
    fill()
    expect("full, new file", errno.ENOSPC)
    dead("full, new file")
    hook(lib, fsync=errno.EIO)
    expect("full, new file, writes fail", errno.EIO)
    hook(lib)
    os.unlink(os.path.join(d, "fill"))
    expect("space again", 0)
    subprocess.run(["mount", "-o", "remount,bind,ro", d], check=True)
    expect("read-only", errno.EROFS)
    dead("read-only")
    reads = []
    real = ctypes.CDLL(None).pread64
    real.argtypes, real.restype = PREAD._argtypes_, PREAD._restype_

    def count(fd, *a):
        reads.append(os.path.basename(os.readlink(f"/proc/self/fd/{fd}")))
        return real(fd, *a)
    f = PREAD(count)
    ctypes.c_void_p.in_dll(lib, "t_pread").value = ctypes.cast(f, ctypes.c_void_p).value
    expect("read-only, both files", errno.EROFS)
    assert reads == ["alive", "wdtd"], reads
    hook(lib)
    subprocess.run(["mount", "-o", "remount,bind,rw", d], check=True)
    os.unlink(alive)
    subprocess.run(["mount", "-o", "remount,bind,ro", d], check=True)
    expect("read-only, file missing", errno.EROFS)
    dead("read-only, file missing")


if __name__ == "__main__":
    if sys.argv[1:2] == ["--mounts"]:
        mounts(*sys.argv[2:4])
    else:
        unittest.main()
