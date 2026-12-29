#!/usr/bin/env python3
"""Host-side checks for scripts/pi_sync.py's protection rules and passwd/group merge.
Run: python3 scripts/pi_sync_test.py"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import pi_sync as S  # noqa: E402

fails = 0


def check(cond, what):
    global fails
    print(("ok   " if cond else "FAIL ") + what)
    fails += 0 if cond else 1


for p in ("/etc/shadow", "/etc/gshadow", "/etc/leandros/wifi.conf", "/etc/leandros/network/profiles.a",
          "/root/.ssh/authorized_keys", "/home/leandro/.ssh/id_ed25519", "/etc/ssh/ssh_host_ed25519_key",
          "/boot/pi/good/kernel", "/boot/kexec", "/tmp/x", "/run/user/0", "/sys/class/block/vda/dev",
          "/sys/dev/char/226:0/uevent", "/sys/bus/platform/x", "/proc/self", "/etc/machine-id"):
    check(S.classify(p) == "skip", f"skip {p}")
for p in ("/etc/leandros/network.conf", "/home/leandro/.config/x", "/root/.profile", "/var/log/x"):
    check(S.classify(p) == "keep", f"keep {p}")
for p in ("/etc/passwd", "/etc/group"):
    check(S.classify(p) == "merge", f"merge {p}")
for p in ("/bin/btd", "/lib/firmware/brcm/BCM4345C0.hcd", "/etc/init.rc", "/usr/lib/libEGL.so.1",
          "/run/dbus"):
    check(S.classify(p) == "sync", f"sync {p}")

remote_g = "root:x:0:\nnetdev:x:108:leandro\nlocalgrp:x:500:bob\n"
build_g = "root:x:0:\nnetdev:x:108:leandro\nbluetooth:x:112:leandro\nvideo:x:44:leandro,cosmic-greeter\n"
text, notes = S.merge_db(remote_g, build_g, True)
lines = text.splitlines()
check("localgrp:x:500:bob" in lines, "group merge keeps a target-only group")
check("bluetooth:x:112:leandro" in lines, "group merge adds bluetooth")
check("+bluetooth" in notes and len(notes) == 2, f"group notes {notes}")
text2, notes2 = S.merge_db(text, build_g, True)
check(text2 == text and not notes2, "group merge is idempotent")
remote_g2 = "bluetooth:x:112:alice\n"
t3, n3 = S.merge_db(remote_g2, "bluetooth:x:112:leandro\n", True)
check(t3 == "bluetooth:x:112:alice,leandro\n" and n3 == ["bluetooth+=leandro"], "member added to existing group")
rp = "root:x:0:0:root:/root:/bin/shell\nleandro:x:1000:1000::/home/leandro:/bin/brush\n"
bp = "root:x:0:0:root:/root:/bin/sh\nleandro:x:1000:1000::/home/leandro:/bin/sh\nbtd:x:112:112::/:/bin/false\n"
t4, n4 = S.merge_db(rp, bp, False)
check(t4.startswith(rp) and t4.endswith("btd:x:112:112::/:/bin/false\n") and n4 == ["+btd"],
      "passwd merge: existing users untouched, new user appended")

# manifest generation: rg/grep/dmesg/coreutils are required unless --allow-missing
import tempfile, io, contextlib
_calls = []
def _fake_run(cmd, **kw):
    class R: returncode = 0
    if "mkfs-f2fs-populated.py" in " ".join(map(str, cmd)):
        _calls.append(kw["env"].get("LEANDROS_REQUIRE"))
        if kw["env"].get("LEANDROS_REQUIRE"):
            kw["stdout"].write("MISSING optional: rg (../ripgrep/x)\nFATAL: required binaries missing (LEANDROS_REQUIRE): rg\n")
            kw["stdout"].flush()
            R.returncode = 1
        else:
            open(os.path.join(kw["env"]["LEANDROS_ROOT_MANIFEST"], "manifest.json"), "w").write("{}")
    return R
_real_run = S.subprocess.run
S.subprocess.run = _fake_run
try:
    d = tempfile.mkdtemp()
    buf = io.StringIO()
    died = False
    try:
        with contextlib.redirect_stdout(buf):
            S.build_manifest(d, None, os.path.join(d, "l.log"))
    except SystemExit:
        died = True
    check(died and "MISSING optional: rg" in buf.getvalue(), "manifest without /bin/rg fails with the MISSING message")
    check(_calls[-1] == "rg,grep,dmesg,coreutils", "default requires rg,grep,dmesg,coreutils")
    S.build_manifest(d, None, os.path.join(d, "l2.log"), allow_missing=True)
    check(_calls[-1] is None, "--allow-missing passes without LEANDROS_REQUIRE")
finally:
    S.subprocess.run = _real_run
# what the user added on the target survives the sync: made-up package lists
import base64, gzip, hashlib, subprocess, tarfile


def chk(name):
    return "Q1" + base64.b64encode(hashlib.sha1(name.encode()).digest()).decode()


def stanza(name, ver="1-r0", deps=(), provides=(), files=()):
    L = [f"C:{chk(name)}", f"P:{name}", f"V:{ver}"]
    L += [f"D:{' '.join(deps)}"] if deps else []
    L += [f"p:{' '.join(provides)}"] if provides else []
    for f in files:
        d, _, n = f.rpartition("/")
        L += [f"F:{d}", f"R:{n}"]
    return "\n".join(L) + "\n\n"


def scripts(*names):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w") as t:
        for n in names:
            ti = tarfile.TarInfo(n)
            ti.size = 2
            t.addfile(ti, io.BytesIO(b"x\n"))
    return gzip.compress(out.getvalue(), mtime=0)


def members(data):
    with tarfile.open(fileobj=io.BytesIO(data)) as t:
        return t.getnames()


base = stanza("leandros-base", provides=["cmd:sh=1", "absorbed=1-r0"])
new_db = base + stanza("editor", "2-r0") + stanza("newthing")
old_record = "w leandros-base\nw editor\nw dropped\nw stillneeded\np leandros-base\np editor\np dropped\np droppeddep\np stillneeded\n"
target_db = (base + stanza("editor", "1-r0") + stanza("dropped", deps=["droppeddep"], files=["usr/bin/dropped"])
             + stanza("droppeddep") + stanza("stillneeded", files=["usr/lib/still.so"])
             + stanza("htop", deps=["libhtop", "stillneeded"], files=["usr/bin/htop"])
             + stanza("libhtop", files=["usr/lib/libhtop.so"]) + stanza("absorbed"))
image_files = {
    "/etc/apk/world": b"leandros-base\neditor\nnewthing\n",
    "/lib/apk/db/installed": new_db.encode(),
    "/lib/apk/db/scripts.tar.gz": scripts("editor-2-r0.Q1editor.post-upgrade"),
    "/lib/apk/db/triggers": f"{chk('editor')} /usr/share/e\n".encode(),
    "/etc/pam.d/leandros-fprint": b"# slot\n#-auth      sufficient     pam_fprintd.so max-tries=3\n",
}
target_files = {
    "/etc/apk/world": b"absorbed\ndropped\neditor\nhtop\nleandros-base\nstillneeded\n",
    "/lib/apk/db/installed": target_db.encode(),
    "/lib/apk/db/scripts.tar.gz": scripts("editor-1-r0.Q1editor.post-upgrade", "htop-1-r0.Q1htop.post-deinstall",
                                          "dropped-1-r0.Q1dropped.trigger"),
    "/lib/apk/db/triggers": f"{chk('htop')} /usr/share/h\n{chk('dropped')} /usr/share/d\n".encode(),
    "/lib/apk/db/leandros-image": old_record.encode(),
    "/etc/pam.d/leandros-fprint": b"# slot\n-auth      sufficient     pam_fprintd.so max-tries=3\n",
}


class FakeR:
    def rrun(self, t, cmd, what=None, **kw):
        data = target_files.get("/lib/apk/db/installed" if what == "old apk db" else what, b"")
        return subprocess.CompletedProcess(cmd, 0, stdout=data, stderr=b"")


def keep(tmp):
    man = {"files": [], "dirs": []}
    for i, (path, data) in enumerate(sorted(image_files.items())):
        src = os.path.join(tmp, f"img{i}")
        open(src, "wb").write(data)
        man["files"].append({"paths": [path], "src": src, "size": len(data), "sha256": "", "mode": 0o100644,
                             "uid": 0, "gid": 0})
    man, owned, notes = S.keep_user_state(None, FakeR(), man, tmp)
    return {p: open(e["src"], "rb").read() for e in man["files"] for p in e["paths"]}, owned, notes


with tempfile.TemporaryDirectory() as tmp:
    out, owned, notes = keep(tmp)
    world = out["/etc/apk/world"].decode().split()
    check(world == ["leandros-base", "editor", "newthing", "absorbed", "htop"],
          f"world: the image's list, the user's additions, not what the image dropped: {world}")
    db = out["/lib/apk/db/installed"].decode()
    have = [l[2:] for l in db.splitlines() if l.startswith("P:")]
    check(sorted(have) == ["editor", "htop", "leandros-base", "libhtop", "newthing", "stillneeded"],
          f"database: added packages and what they need, not the dropped ones: {have}")
    check("V:2-r0" in db and "V:1-r0\nF" not in db.split("P:editor")[1].split("\n\n")[0],
          "database: the image's version of a package the image ships")
    check(members(out["/lib/apk/db/scripts.tar.gz"]) == ["editor-2-r0.Q1editor.post-upgrade", "htop-1-r0.Q1htop.post-deinstall"],
          "scripts: the image's and the added packages'")
    check(out["/lib/apk/db/triggers"] == f"{chk('editor')} /usr/share/e\n{chk('htop')} /usr/share/h\n".encode(), "triggers likewise")
    fp = out["/etc/pam.d/leandros-fprint"].decode()
    check(fp == "# slot\n-auth      sufficient     pam_fprintd.so max-tries=3\n", "finger login stays on")
    check(owned == {"/usr/bin/htop", "/usr/lib/libhtop.so", "/usr/lib/still.so"}, f"files of added packages: {owned}")

    # --prune-owned deletes what the image dropped and leaves what the user added
    real_stat = S.remote_stat
    S.remote_stat = lambda t, R, paths: {p: (S.S_IFREG | 0o644, 0, 0, 1) for p in paths}
    try:
        pruned = [p for p, _ in S.plan_prune(None, FakeR(), {"files": []}, None, None, owned)]
    finally:
        S.remote_stat = real_stat
    check(pruned == ["/usr/bin/dropped"], f"prune: {pruned}")

    # a second sync changes nothing
    target_files.update({p: d for p, d in out.items()})
    target_files["/lib/apk/db/leandros-image"] = b"w leandros-base\nw editor\nw newthing\np leandros-base\np editor\np newthing\n"
    again, _, _ = keep(tmp)
    check(again == out, "a second sync plans the same files")

    # a target without the record of its image: nothing counts as dropped
    target_files.update({"/lib/apk/db/installed": target_db.encode(), "/lib/apk/db/leandros-image": b"",
                         "/etc/apk/world": b"leandros-base\neditor\ndropped\n",
                         "/etc/pam.d/leandros-fprint": image_files["/etc/pam.d/leandros-fprint"]})
    out, _, _ = keep(tmp)
    check("dropped" in out["/etc/apk/world"].decode().split() and "P:droppeddep\n" in out["/lib/apk/db/installed"].decode(),
          "no record: every package of the target stays")
    check(out["/etc/pam.d/leandros-fprint"] == image_files["/etc/pam.d/leandros-fprint"], "finger login off stays off")

    # an untouched machine gets the image's files byte for byte
    target_files.update({p: d for p, d in image_files.items()})
    out, owned, notes = keep(tmp)
    check(all(out[p] == d for p, d in image_files.items()) and not owned, f"untouched machine: image files as they are {notes}")

sys.exit(1 if fails else 0)
