#!/usr/bin/env python3
"""claude_code_install_test - claude-code-install.sh against a stand-in registry (host only, no network, no root).

The script runs in a scratch directory with small programs in front of PATH: `chroot` runs the command on the host with
every path of the root mapped into the scratch root, `curl` copies a fixture, `alpine-sysroot` only makes the tree.
"""
import base64
import hashlib
import io
import json
import os
import re
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = open(os.path.join(HERE, "claude-code-install.sh")).read()

CHROOT = r'''#!/usr/bin/env python3
import os, re, sys
root, cmd, args = sys.argv[1], sys.argv[2], sys.argv[3:]
if cmd == "/bin/busybox":
    cmd, args = args[0], args[1:]
cmd = os.path.basename(cmd)
with open(os.environ["T_LOG"], "a") as f:
    f.write(" ".join([cmd] + args) + "\n")
m = [root + a if a.startswith("/") else a for a in args]
if cmd == "curl":
    out, url = m[m.index("-o") + 1], m[-1]
    fix = os.environ["T_TGZ" if url.endswith(".tgz") else "T_META"]
    if os.path.lexists(out):
        sys.exit("curl: the output file is not new")
    if os.stat(os.path.dirname(out)).st_mode & 0o777 != 0o700:
        sys.exit("curl: the output directory is not private")
    open(out, "wb").write(open(fix, "rb").read())
    sys.exit(0)
if cmd == "mktemp":
    import subprocess
    p = subprocess.run([cmd] + m, capture_output=True, text=True, check=True).stdout.strip()
    print(p[len(root):])
    sys.exit(0)
os.execvp(cmd, [cmd] + m)
'''


class Install(unittest.TestCase):
    def setUp(self):
        self.t = tempfile.TemporaryDirectory()
        t = self.t.name
        self.root = t + "/root"
        self.bin = t + "/bin"
        os.makedirs(self.bin)
        self.put("chroot", CHROOT)
        self.put("alpine-sysroot", '#!/bin/sh\nmkdir -p "$1/tmp" "$1/var/lib" "$1/usr/local"\nchmod 1777 "$1/tmp"\n')
        self.put("chown", "#!/bin/sh\nexit 0\n")
        self.put("uname", "#!/bin/sh\necho aarch64\n")  # the host may be a Mac ("arm64")
        self.script = t + "/install.sh"
        text = SRC.replace("/usr/sbin/alpine-sysroot", self.bin + "/alpine-sysroot")
        # the last lines remove a launcher of old versions from the running system
        text, n = re.subn(r"(?m)^rm -f /usr/bin/claude$", ":", text)
        self.assertEqual(n, 1)
        open(self.script, "w").write(text)
        self.log = t + "/log"
        self.release("1.2.3", b"program one")

    def tearDown(self):
        self.t.cleanup()

    def put(self, name, text):
        p = os.path.join(self.bin, name)
        open(p, "w").write(text)
        os.chmod(p, 0o755)

    def release(self, ver, prog, served=None):
        b = io.BytesIO()
        with tarfile.open(fileobj=b, mode="w:gz") as tar:
            i = tarfile.TarInfo("package/claude")
            i.size, i.mode = len(prog), 0o755
            tar.addfile(i, io.BytesIO(prog))
        t = self.t.name
        open(t + "/tgz", "wb").write(served or b.getvalue())
        d = hashlib.sha512(b.getvalue()).digest()
        self.sum = d.hex()
        json.dump({"name": "x", "version": ver, "dist": {"integrity": "sha512-" + base64.b64encode(d).decode(), "size": 1}},
                  open(t + "/meta", "w"), separators=(",", ":"))

    def run_it(self, **env):
        open(self.log, "w").close()
        t = self.t.name
        r = subprocess.run(["bash", self.script], capture_output=True, text=True,
                           env={"PATH": self.bin + ":" + os.environ["PATH"], "CLAUDE_CODE_ROOT": self.root, "T_LOG": self.log,
                                "T_META": t + "/meta", "T_TGZ": t + "/tgz", **env})
        # whatever happened, nothing of the work directory is left
        state = self.root + "/var/lib/claude-code"
        self.assertEqual([n for n in os.listdir(state) if n.startswith("work.")] if os.path.isdir(state) else [], [])
        return r

    def program(self, ver="1.2.3"):
        return open(f"{self.root}/opt/claude-code/{ver}/claude", "rb").read()

    def test_install(self):
        r = self.run_it()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(self.program(), b"program one")
        self.assertEqual(open(self.root + "/usr/local/bin/claude", "rb").read(), b"program one")
        self.assertEqual(stat.S_IMODE(os.stat(self.root + "/opt/claude-code/1.2.3/claude").st_mode), 0o755)
        self.assertEqual(stat.S_IMODE(os.stat(self.root + "/var/lib/claude-code").st_mode), 0o700)

    def test_shared_tmp_is_not_used(self):
        r = self.run_it()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(os.listdir(self.root + "/tmp"), [])
        self.assertNotRegex(open(self.log).read(), r"(^| )/tmp")

    def test_second_run_keeps_a_good_program(self):
        self.run_it()
        r = self.run_it()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("already installed", r.stdout)
        self.assertNotIn(".tgz", open(self.log).read())

    def test_changed_program_is_installed_again(self):
        self.run_it()
        p = self.root + "/opt/claude-code/1.2.3/claude"
        for change in ("content", "link"):
            if change == "content":
                open(p, "wb").write(b"half a prog")
            else:
                os.rename(p, p + ".old")
                os.symlink(p + ".old", p)
            r = self.run_it()
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertFalse(os.path.islink(p), change)
            self.assertEqual(self.program(), b"program one", change)

    def test_program_without_a_record_is_installed_again(self):
        self.run_it()
        os.unlink(self.root + "/var/lib/claude-code/1.2.3.sum")
        r = self.run_it()
        self.assertNotIn("already installed", r.stdout)
        self.assertEqual(r.returncode, 0, r.stderr)

    def test_wrong_package_is_refused(self):
        self.release("1.2.4", b"program two", served=b"something else")
        r = self.run_it()
        self.assertEqual(r.returncode, 1)
        self.assertIn("does not match", r.stderr)
        self.assertFalse(os.path.exists(self.root + "/opt/claude-code/1.2.4"))

    def test_bad_version_is_refused(self):
        for v in ("1/../../x", "..", "1 2"):
            r = self.run_it(CLAUDE_CODE_VERSION=v, CLAUDE_CODE_SHA512="0" * 128)
            self.assertEqual(r.returncode, 1, v)
            self.assertIn("bad version", r.stderr)

    def test_pinned_version_and_sum(self):
        r = self.run_it(CLAUDE_CODE_VERSION="1.2.3", CLAUDE_CODE_SHA512=self.sum)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("meta.json", open(self.log).read())


if __name__ == "__main__":
    sys.exit(unittest.main(warnings="ignore"))
