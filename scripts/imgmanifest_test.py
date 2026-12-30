#!/usr/bin/env python3
"""Host test for imgmanifest.py (strict image inputs, file lists)."""
import io, os, sys, tempfile
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import imgmanifest as im

im.load_accept("x86_64"), im.load_accept("aarch64")        # the shipped accept list parses
assert im.tokens(im.TREE + "/target/x") == "$TREE/target/x"
assert im.tokens(os.path.dirname(im.TREE) + "/mame/x") == "$SIB/mame/x"

real = os.path.exists, os.path.isfile, os.path.isdir
with tempfile.TemporaryDirectory() as d:
    bad = os.path.join(d, "bad.txt")
    open(bad, "w").write("* $TREE/x\n")
    try: im.load_accept("x86_64", bad)
    except SystemExit: pass
    else: raise AssertionError("an entry without a reason was accepted")

    rec = im.Recorder("x86_64", d + "/out.img", accept=[("*/allowed/*", "test")])
    # the recorder looks at the caller's file: run the checks as one of the packer's own files
    ns = {}
    exec(compile("import os\ndef probe(p): return os.path.exists(p)\ndef sibling_dir(p): return os.path.isdir(p)\n",
                 os.path.join(im.HERE, "mkfs-f2fs-populated.py"), "exec"), ns)
    open(d + "/here", "w").write("x")
    assert ns["probe"](d + "/here")
    for p in ("/lost", "/allowed/a", "/later", "/out.img.gpu"):
        assert not ns["probe"](d + p)
    assert not ns["sibling_dir"](d + "/candidate")          # a search helper
    other = {}
    exec(compile("import os\ndef probe(p): return os.path.exists(p)\n", d + "/lib.py", "exec"), other)
    assert not other["probe"](d + "/not-the-packer")        # a check in a file that is not the packer's
    exec(compile("import os\ndef probe(p): return os.path.exists(p)\n", os.path.join(im.HERE, "stale_check.py"), "exec"), other)
    assert not other["probe"](d + "/Cargo.toml")            # the freshness check takes no input
    open(d + "/later", "w").write("made by the build")
    assert [p for p, _w in rec.missing()] == [d + "/lost"], rec.missing()
    try: rec.check()
    except SystemExit as e: assert d + "/lost" in str(e) and "mkfs-f2fs-populated.py:2" in str(e)
    else: raise AssertionError("an absent input did not fail")
    os.path.exists, os.path.isfile, os.path.isdir = real

    # LEANDROS_IMAGE_ABSENT_OK: a second accept list (a release leaves inputs out on purpose)
    extra = os.path.join(d, "release.txt")
    open(extra, "w").write("x86_64 */left-out/* -- may not be passed on\n")
    os.environ["LEANDROS_IMAGE_ABSENT_OK"] = extra
    rec = im.Recorder("x86_64", d + "/out2.img")
    del os.environ["LEANDROS_IMAGE_ABSENT_OK"]
    assert ("*/left-out/*", "may not be passed on") in rec.accept and len(rec.accept) == len(im.load_accept("x86_64")) + 1
    # ... and one that is there is left out all the same, but only for the packer's own checks
    os.mkdir(d + "/left-out")
    open(d + "/left-out/prog", "w").write("x")
    assert not ns["probe"](d + "/left-out/prog") and ns["probe"](d + "/here") and os.access(d + "/left-out/prog", os.R_OK)
    assert rec.missing() == []
    os.path.exists, os.path.isfile, os.path.isdir = real
    assert len(im.Recorder("x86_64", d + "/out3.img").accept) == len(im.load_accept("x86_64"))
    os.path.exists, os.path.isfile, os.path.isdir = real

    class Pop:
        entries = [(3, b"a", 10, 1), (3, b"b", 10, 1), (3, b"c", 11, 1)]
        files = {10: dict(path=b"hello", mode=0o100755, uid=0, gid=0), 11: dict(path=d + "/here", mode=0o100644, uid=0, gid=5)}
    im.write_list(Pop, {3: "/"}, {}, d + "/1.files")
    Pop.files[11]["path"] = b"y"
    im.write_list(Pop, {3: "/"}, {}, d + "/2.files")
    Pop.entries = Pop.entries[:2]
    im.write_list(Pop, {3: "/"}, {}, d + "/3.files")
    o = io.StringIO()
    assert im.diff(d + "/1.files", d + "/1.files", o) == 0
    assert im.diff(d + "/1.files", d + "/2.files", o) == 3 and "content\t/c" in o.getvalue()
    assert im.diff(d + "/1.files", d + "/3.files", o) == 1 and "only-first\t/c" in o.getvalue()
print("imgmanifest: ok")
