#!/usr/bin/env python3
"""Host test for stale_check.py."""
import os, sys, tempfile, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
os.environ["LEANDROS_STALE_NO_SYSROOT"] = "1"   # the source-vs-binary cases below ignore the sysroot stamp
import stale_check as sc

with tempfile.TemporaryDirectory() as d:
    def w(rel, txt="x", t=None):
        p = os.path.join(d, rel); os.makedirs(os.path.dirname(p), exist_ok=True)
        open(p, "w").write(txt)
        if t: os.utime(p, (t, t))
        return p
    now = time.time()
    w("lib/dep/Cargo.toml", "[package]", now - 1000); w("lib/dep/src/lib.rs", "", now - 1000)
    w("app/Cargo.toml", '[dependencies]\ndep = { path = "../lib/dep" }\n', now - 1000)
    w("app/src/main.rs", "", now - 1000)
    b = w("app/target/aarch64-unknown-linux-musl/release/app", "bin", now - 500)
    assert sc.stale(b) is None, "fresh binary flagged"
    w("app/src/main.rs", "new", now - 100)
    assert sc.stale(b), "older than own source not flagged"
    os.utime(b, (now, now)); assert sc.stale(b) is None
    w("lib/dep/src/lib.rs", "new", now + 50)
    assert sc.stale(b), "older than path dep not flagged"
    w("app/target/junk", "j", now + 500); os.utime(b, (now + 100, now + 100))
    assert sc.stale(b) is None, "target/ must be ignored"
    assert sc.stale(w("plain/file")) is None
    try: sc.check_all([b, w("app/target/x/release/y", "", now - 9999)], allow=False)
    except SystemExit as e: assert "y is older" in str(e)
    else: raise AssertionError("check_all did not refuse")

# sysroot stamp: a musl binary is stale when its target dir stamp differs from the sysroot hash
os.environ["LEANDROS_STALE_NO_SYSROOT"] = "0"
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "toolchain"))
import sysroot_guard as sg
with tempfile.TemporaryDirectory() as d:
    tc0 = os.path.join(d, "tc"); os.environ["LEANDROS_TOOLCHAIN"] = tc0
    repo = os.path.join(d, "repo"); os.makedirs(os.path.join(repo, "scripts", "toolchain")); os.makedirs(os.path.join(repo, "ports", "alpine"))
    open(os.path.join(repo, "ports", "alpine", "toolchain.lock"), "w").write("lock-A")
    sys.modules["sysroot_guard"].REPO = repo
    tc = sg.toolchain_root(repo)
    lib = os.path.join(tc, "aarch64", "sysroot", "usr", "lib"); os.makedirs(lib)
    open(os.path.join(tc, "aarch64", "stamp"), "w").write("s1")
    open(os.path.join(lib, "libc.a"), "w").write("musl-A")
    tgt = os.path.join(repo, "userland", "app", "target", "aarch64-unknown-linux-musl")
    os.makedirs(os.path.join(tgt, "release")); b = os.path.join(tgt, "release", "app")
    open(b, "w").write("bin")
    sg.REPO = repo
    assert "missing" in sg.stale(b), "unstamped binary not flagged"
    sg.wipe("aarch64", repo)
    assert not os.path.exists(b), "wipe kept the old binary"
    os.makedirs(os.path.dirname(b), exist_ok=True); open(b, "w").write("bin")
    h1 = sg.sysroot_hash("aarch64", repo)
    open(os.path.join(tgt, sg.STAMP), "w").write(h1)
    open(os.path.join(lib, "libc.a"), "w").write("musl-B")
    assert sg.sysroot_hash("aarch64", repo) != h1, "libc.a change not hashed"
    sg.wipe("aarch64", repo)
    assert not os.path.exists(b), "sysroot change did not wipe the target dir"
print("stale_check_test: ok")
