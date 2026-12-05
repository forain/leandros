#!/usr/bin/env python3
"""Host test for stale_check.py."""
import os, sys, tempfile, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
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
print("stale_check_test: ok")
