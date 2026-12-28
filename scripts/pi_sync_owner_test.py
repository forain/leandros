#!/usr/bin/env python3
"""pi_sync.py gives files the target's ids, by account name. The sync runs whole, with its real shell scripts, on
a directory that stands in for the target's root. chown, stat and sha256sum are replaced: owners are kept in a
side folder by inode, so no root is needed, and chown clears setuid/setgid like the real one.
Run: python3 scripts/pi_sync_owner_test.py"""
import contextlib
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import types
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import pi_sync as S  # noqa: E402

SHIM = r'''
import hashlib, os, stat, sys
root, db, cmd, *a = sys.argv[1:]
rec = lambda p: os.path.join(db, str(os.lstat(p).st_ino))
rc = 0
if cmd == "chown":
    for p in a[1:]:
        m = os.stat(p).st_mode
        if stat.S_ISREG(m):
            os.chmod(p, m & 0o1777)
        open(os.path.join(db, str(os.stat(p).st_ino)), "w").write(a[0])
else:
    for p in a[a.index("--") + 1 if "--" in a else 0:]:
        if not os.path.lexists(p):
            rc = 1
            continue
        name = p[len(root):]
        if cmd == "stat":
            s = os.lstat(p)
            o = open(rec(p)).read() if os.path.exists(rec(p)) else "0:0"
            print(f"{name}|{s.st_mode:x}|{o.replace(':', '|')}|{s.st_size}")
        else:
            print(hashlib.sha256(open(p, "rb").read()).hexdigest() + "  " + name)
sys.exit(rc)
'''
ABS = re.compile(r"(?<![\w./-])/(?=(?:usr|etc|var|home|bin|srv|tmp/pisync)\b)")

IMG_PASSWD = ("root:x:0:0:root:/root:/bin/sh\nmessagebus:x:106:106::/dev/null:/sbin/nologin\n"
              "chrony:x:113:113::/dev/null:/sbin/nologin\nleandro:x:1000:1000::/home/leandro:/bin/sh\n")
IMG_GROUP = "root:x:0:\nmessagebus:x:106:\nchrony:x:113:\nnetdev:x:108:leandro\nleandro:x:1000:\n"
DEV_PASSWD = ("root:x:0:0:root:/root:/bin/sh\nmessagebus:x:100:100::/dev/null:/sbin/nologin\n"
              "leandro:x:1000:1000::/home/leandro:/bin/sh\n")
DEV_GROUP = "root:x:0:\nmessagebus:x:100:\nnetdev:x:108:leandro\nleandro:x:1000:\n"
HELPER = "/usr/libexec/dbus-daemon-launch-helper"


class Target:
    """The target and the part of remote.py that pi_sync uses."""

    def __init__(self, tmp):
        self.root, self.db = os.path.join(tmp, "root"), os.path.join(tmp, "owners")
        self.shim = os.path.join(tmp, "shim.py")
        os.makedirs(self.root)
        os.makedirs(self.db)
        os.chown(self.root, -1, os.getgid())   # macOS: new files take the folder's group, and setgid needs our own
        with open(self.shim, "w") as f:
            f.write(SHIM)
        self.fail_on = None

    def label(self):
        return "fake"

    def path(self, p):
        return self.root + p

    def put(self, p, data, mode=0o644, owner="0:0"):
        os.makedirs(os.path.dirname(self.path(p)), exist_ok=True)
        with open(self.path(p), "w") as f:
            f.write(data)
        self.own(p, mode, owner)

    def mkdir(self, p, mode=0o755, owner="0:0"):
        os.makedirs(self.path(p))
        self.own(p, mode, owner)

    def own(self, p, mode, owner):
        self.sh(f"chown {owner} {p}")
        os.chmod(self.path(p), mode)

    def get(self, p):
        with open(self.path(p)) as f:
            return f.read()

    def st(self, p):
        """'mode uid:gid', the mode in octal"""
        f = self.sh(f"stat -c x -- {p}").stdout.decode().strip().split("|")
        return f"{int(f[1], 16) & 0o7777:o} {f[2]}:{f[3]}"

    def sh(self, text):
        fn = "".join(f'{c}() {{ "{sys.executable}" -I "{self.shim}" "{self.root}" "{self.db}" {c} "$@"; }}\n'
                     for c in ("chown", "stat", "sha256sum"))
        return subprocess.run(["sh", "-c", fn + ABS.sub(self.root + "/", text)], capture_output=True, check=False)

    # remote.py
    def rrun(self, t, cmd, timeout=60, tries=6, what=None):
        if cmd.startswith("sh /tmp/pisync/"):
            with open(self.path(cmd[3:])) as f:
                cmd = f.read()
        return self.sh(cmd)

    def upload_one(self, t, local, dest, sha, mode, quiet=False):
        if self.fail_on and dest.endswith("/bundle"):
            with open(local, "rb") as f:
                if self.fail_on in f.read():
                    open(local, "wb").close()
        shutil.copyfile(local, self.path(dest))

    def sha256_file(self, p):
        with open(p, "rb") as f:
            return hashlib.sha256(f.read()).hexdigest()


class Owners(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="pisync-owner-")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.t = Target(self.tmp)
        saved = S.run_detached
        self.addCleanup(setattr, S, "run_detached", saved)
        S.run_detached = S.run_script      # no polling
        self.files, self.dirs = [], []
        self.image("/etc/passwd", IMG_PASSWD)
        self.image("/etc/group", IMG_GROUP)
        self.device(DEV_PASSWD, DEV_GROUP)

    def image(self, path, data, mode=0o644, uid=0, gid=0):
        src = os.path.join(self.tmp, "src-" + path.replace("/", "_"))
        with open(src, "w") as f:
            f.write(data)
        self.files = [e for e in self.files if e["paths"] != [path]]
        self.files.append(dict(paths=[path], mode=0o100000 | mode, uid=uid, gid=gid, size=len(data),
                               sha256=hashlib.sha256(data.encode()).hexdigest(), src=src))

    def image_dir(self, path, mode, uid, gid):
        self.dirs.append(dict(path=path, mode=0o040000 | mode, uid=uid, gid=gid))

    def device(self, passwd, group):
        self.t.put("/etc/passwd", passwd)
        self.t.put("/etc/group", group)

    def sync(self, want=0):
        mf = os.path.join(self.tmp, "manifest.json")
        with open(mf, "w") as f:
            json.dump(dict(files=self.files, dirs=self.dirs), f)
        a = types.SimpleNamespace(manifest=mf, list=True, plan_out=None, dry_run=False, board=None)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = S.main(self.t, self.t, a)
        self.assertEqual(rc, want, out.getvalue())
        return out.getvalue()

    def settled(self):
        self.assertIn("up to date: 0 bytes", self.sync())

    def ids(self, path):
        return {l.split(":")[0]: l.split(":")[2] for l in self.t.get(path).splitlines()}

    def test_different_id_and_setuid(self):
        os.makedirs(self.t.path("/usr/libexec"))
        self.image(HELPER, "helper", 0o4750, 0, 106)
        self.image("/usr/libexec/sgid", "s", 0o2755, 0, 108)
        self.sync()
        self.assertEqual(self.t.st(HELPER), "4750 0:100")
        self.assertEqual(self.t.st("/usr/libexec/sgid"), "2755 0:108")
        self.assertEqual(self.ids("/etc/group")["messagebus"], "100")
        self.settled()

    def test_repair_with_unchanged_content(self):
        self.image(HELPER, "helper", 0o4750, 0, 106)
        self.t.put(HELPER, "helper", 0o4750, "0:106")
        out = self.sync()
        self.assertIn(f"meta    {HELPER} 0o4750 0:100", out)
        self.assertEqual(self.t.st(HELPER), "4750 0:100")
        self.settled()

    def test_missing_accounts_keep_a_free_id(self):
        self.image_dir("/var/lib/chrony", 0o750, 113, 113)
        self.sync()
        self.assertEqual(self.ids("/etc/passwd")["chrony"], "113")
        self.assertEqual(self.ids("/etc/group")["chrony"], "113")
        self.assertEqual(self.t.st("/var/lib/chrony"), "750 113:113")
        self.settled()

    def test_missing_accounts_do_not_clash(self):
        self.device(DEV_PASSWD + "own:x:113:999::/:/bin/sh\n", DEV_GROUP + "own:x:113:\n")
        self.image_dir("/var/lib/chrony", 0o750, 113, 113)
        self.image("/usr/chronyfile", "c", 0o640, 113, 113)
        os.makedirs(self.t.path("/usr"))
        self.sync()
        u, g = self.ids("/etc/passwd"), self.ids("/etc/group")
        self.assertEqual((u["own"], g["own"]), ("113", "113"))
        self.assertEqual((u["chrony"], g["chrony"]), ("998", "998"))   # 999 is a primary group
        self.assertIn("chrony:x:998:998:", self.t.get("/etc/passwd"))
        self.assertEqual(self.t.st("/var/lib/chrony"), "750 998:998")
        self.assertEqual(self.t.st("/usr/chronyfile"), "640 998:998")
        self.settled()

    def test_new_user_joins_the_targets_group(self):
        self.device(DEV_PASSWD, DEV_GROUP + "chrony:x:120:\n")
        self.sync()
        self.assertIn("chrony:x:113:120:", self.t.get("/etc/passwd"))

    def test_person_gets_a_persons_id(self):
        self.device("root:x:0:0::/root:/bin/sh\nbob:x:1000:1000::/home/bob:/bin/sh\n", "root:x:0:\nbob:x:1000:\n")
        self.t.put("/home/leandro/note", "mine", 0o600, "1000:1000")
        self.image("/home/leandro/note", "image", 0o644, 1000, 1000)
        self.sync()
        self.assertEqual(self.ids("/etc/passwd")["leandro"], "1001")
        self.assertEqual(self.t.st("/home/leandro/note"), "600 1000:1000")    # bob's

    def test_id_without_a_name_stays(self):
        os.makedirs(self.t.path("/usr"))
        self.image("/usr/bare", "b", 0o644, 777, 778)
        self.sync()
        self.assertEqual(self.t.st("/usr/bare"), "644 777:778")
        self.settled()

    def test_repair_of_kept_paths(self):
        self.image_dir("/var/lib/bus", 0o755, 106, 106)
        self.image_dir("/var/lib/own", 0o755, 106, 106)
        self.image("/var/lib/bus/state", "image", 0o644, 106, 106)
        self.image("/var/lib/own/state", "image", 0o644, 106, 106)
        self.t.mkdir("/var/lib/bus", 0o2700, "106:106")
        self.t.put("/var/lib/bus/state", "changed by the user", 0o600, "106:106")
        self.t.mkdir("/var/lib/own", 0o711, "1000:106")
        self.t.put("/var/lib/own/state", "changed by the user", 0o600, "1000:1000")
        self.sync()
        self.assertEqual(self.t.st("/var/lib/bus"), "2700 100:100")
        self.assertEqual(self.t.st("/var/lib/bus/state"), "600 100:100")
        self.assertEqual(self.t.st("/var/lib/own"), "711 1000:106")
        self.assertEqual(self.t.st("/var/lib/own/state"), "600 1000:1000")
        self.assertEqual(self.t.get("/var/lib/bus/state"), "changed by the user")
        self.settled()

    def test_files_only_on_the_target_are_left(self):
        self.t.put("/usr/local/own", "x", 0o4755, "0:106")
        self.sync()
        self.assertEqual(self.t.st("/usr/local/own"), "4755 0:106")

    def test_shared_id_is_reported(self):
        self.device(DEV_PASSWD, DEV_GROUP + "chrony:x:113:\nown:x:113:\n")
        self.assertIn("WARNING: group chrony shares id 113 with own", self.sync())

    def test_unreadable_accounts_stop_the_sync(self):
        os.unlink(self.t.path("/etc/group"))
        self.image("/usr/f", "f")
        with self.assertRaises(SystemExit), contextlib.redirect_stdout(io.StringIO()):
            self.sync()
        self.assertFalse(os.path.exists(self.t.path("/usr/f")))

    def test_failed_account_update_changes_no_file(self):
        self.image(HELPER, "helper", 0o4750, 0, 106)
        self.t.put(HELPER, "helper", 0o4750, "0:106")
        self.t.fail_on = b"chrony"
        self.assertIn("no other file was changed", self.sync(want=1))
        self.assertEqual(self.t.st(HELPER), "4750 0:106")
        self.assertEqual(self.t.get("/etc/passwd"), DEV_PASSWD)
        self.t.fail_on = None
        self.sync()
        self.assertEqual(self.t.st(HELPER), "4750 0:100")


if __name__ == "__main__":
    unittest.main()
