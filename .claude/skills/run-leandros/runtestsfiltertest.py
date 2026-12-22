#!/usr/bin/env python3
"""Host unit test for runtests.py --list / --only / --skip (merge-queue Pi shard split). Usage: python3 runtestsfiltertest.py"""
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import runtests  # noqa: E402


def run_list(*args):
    r = subprocess.run([sys.executable, os.path.join(HERE, "runtests.py"), "aarch64", "t", *args],
                       capture_output=True, text=True, errors="replace", timeout=60)
    return r.returncode, r.stdout.splitlines()


class FilterTest(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.TemporaryDirectory()

    def tearDown(self):
        self.d.cleanup()

    def lst(self, lines):
        p = os.path.join(self.d.name, "l%d" % len(os.listdir(self.d.name)))
        with open(p, "w") as f:
            f.write("\n".join(lines) + "\n")
        return p

    def test_only_skip_partition(self):
        cmds = ["/bin/a", "host:b.py", "/bin/c x y", "/bin/d"]
        pi = self.lst(["# comment", "", "host:b.py", "/bin/d"])
        a = runtests.filter_cmds(cmds, only_f=pi)
        b = runtests.filter_cmds(cmds, skip_f=pi)
        self.assertEqual(a, ["host:b.py", "/bin/d"])
        self.assertEqual(b, ["/bin/a", "/bin/c x y"])
        self.assertEqual(sorted(a + b), sorted(cmds))

    def test_exact_match_only(self):
        self.assertEqual(runtests.filter_cmds(["/bin/c x y"], only_f=self.lst(["/bin/c x"])), [])

    def test_only_and_skip_combine(self):
        cmds = ["/bin/a", "/bin/b", "/bin/c"]
        self.assertEqual(runtests.filter_cmds(cmds, self.lst(["/bin/a", "/bin/b"]), self.lst(["/bin/b"])), ["/bin/a"])

    def test_cli_list_regress_partition(self):
        rc, full = run_list("--suite", "regress", "--list")
        self.assertEqual(rc, 0)
        self.assertGreater(len(full), 100)
        sel = self.lst(full[::3])
        rc, a = run_list("--suite", "regress", "--only", sel, "--list")
        rc2, b = run_list("--suite", "regress", "--skip", sel, "--list")
        self.assertEqual((rc, rc2), (0, 0))
        self.assertEqual(sorted(a + b), sorted(full))
        self.assertFalse(set(a) & set(b) - {c for c in full if full.count(c) > 1})


if __name__ == "__main__":
    unittest.main(verbosity=1)
