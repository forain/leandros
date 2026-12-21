#!/usr/bin/env python3
"""Host test (no network, no real clang) for the keyed musl sysroot dirs and the portable lock.

  1. two mk-sysroot.sh runs for two different toolchain.lock files at the same time: both end with a
     stamp naming their own lock, in separate lock-<key> dirs, no leftover *.new.* dirs;
  2. eight concurrent runs on ONE lock build once and all end up to date;
  3. tclock.py recovers a lock left by a dead pid (and one with no pid file after 30 s), and waits for a live one;
  4. tclock.py prune keeps the current key, the newest N and anything touched within the age limit.

Usage: python3 scripts/toolchain/tclock_test.py
"""
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import tclock  # noqa: E402

fails = []


def check(n, ok):
    print(("ok   " if ok else "FAIL ") + n, flush=True)
    if not ok:
        fails.append(n)


STUB_LOCK = '''#!/usr/bin/env python3
import os, sys
c = sys.argv[1]
if c == "print":
    print("1.2.6-r6")
else:   # extract <arch> <dest>
    arch, dest = sys.argv[2], sys.argv[3]
    for p in ("musl", "musl-dev", "linux-headers", "llvm-libunwind-static", "llvm-libunwind-dev", "libc++", "libc++-dev", "libc++-static"):
        os.makedirs(os.path.join(dest, p, "usr", "lib"), exist_ok=True)
    open(os.path.join(dest, "musl-dev", "usr", "lib", "libc.so"), "w").write("x")
    os.makedirs(os.path.join(dest, "compiler-rt", "lib"), exist_ok=True)
    open(os.path.join(dest, "compiler-rt", "lib", "libclang_rt.builtins-%s.a" % arch), "w").write("b")
    import time; time.sleep(0.5)   # widen the race window
'''


def mkrepo(root, name, lock):
    r = os.path.join(root, name)
    os.makedirs(os.path.join(r, "scripts", "toolchain"))
    os.makedirs(os.path.join(r, "ports", "alpine"))
    for f in ("env.sh", "mk-sysroot.sh", "tclock.py", "sysroot_guard.py"):
        shutil.copy(os.path.join(HERE, f), os.path.join(r, "scripts", "toolchain", f))
    st = os.path.join(r, "scripts", "toolchain", "toolchain-lock.py")
    open(st, "w").write(STUB_LOCK)
    for a in ("aarch64", "x86_64"):
        open(os.path.join(r, "ports", "alpine", a + ".lock"), "w").write("pkg musl 1.2.6-r6\n")
    open(os.path.join(r, "ports", "alpine", "toolchain.lock"), "w").write(lock)
    return r


def mk(repo, arch, env):
    return subprocess.Popen(["bash", os.path.join(repo, "scripts", "toolchain", "mk-sysroot.sh"), arch],
                            env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)


def main():
    tmp = tempfile.mkdtemp(prefix="tclocktest-")
    try:
        bindir = os.path.join(tmp, "llvm")
        os.makedirs(bindir)
        clang = os.path.join(bindir, "clang")
        open(clang, "w").write('#!/bin/sh\ncase "$1" in --version) echo "clang version 21.1.0";; -print-resource-dir) echo %s/res;; esac\n' % bindir)
        os.chmod(clang, 0o755)
        tc = os.path.join(tmp, "llvm-musl")
        env = dict(os.environ, LEANDROS_TOOLCHAIN=tc, LLVM_BIN=bindir, LLD="/bin/true")
        env.pop("TC_MK_LOCKED", None)
        ra = mkrepo(tmp, "treeA", "toolchain lock r6\n")
        rb = mkrepo(tmp, "treeB", "toolchain lock r7\n")
        ka = subprocess.check_output(["bash", "-c", ". %s/scripts/toolchain/env.sh; echo $TC_LOCK_KEY" % ra], env=env, text=True).strip()
        kb = subprocess.check_output(["bash", "-c", ". %s/scripts/toolchain/env.sh; echo $TC_LOCK_KEY" % rb], env=env, text=True).strip()
        check("different locks give different keys", ka != kb and len(ka) == 12)

        ps = [(r, a, mk(r, a, env)) for r in (ra, rb) for a in ("aarch64", "x86_64")]
        outs = [(r, a, p.communicate()[0], p.returncode) for r, a, p in ps]
        check("concurrent builds for two locks all succeed", all(rc == 0 for _, _, _, rc in outs))
        for r, k in ((ra, ka), (rb, kb)):
            for a in ("aarch64", "x86_64"):
                try:
                    st = open(os.path.join(tc, "lock-" + k, a, "stamp")).read()
                except OSError:
                    st = ""
                check("%s/%s stamp names its own lock" % (os.path.basename(r), a),
                      "lock=" + subprocess.check_output(["sha256sum", os.path.join(r, "ports/alpine/toolchain.lock")], text=True)[:64] in st)
        check("no leftover .new dirs", not [n for d, ds, _ in os.walk(tc) for n in ds if ".new." in n])
        check("no leftover lock dirs", not [n for n in os.listdir(tc) if n.endswith(".lockd")])

        # 8 concurrent runs on one fresh lock: exactly one builds
        rc_ = mkrepo(tmp, "treeC", "toolchain lock r8\n")
        ps = [mk(rc_, "aarch64", env) for _ in range(8)]
        os_ = [p.communicate()[0] for p in ps]
        check("8 concurrent runs succeed", all(p.returncode == 0 for p in ps))
        check("8 concurrent runs: exactly one build", sum("built" in o for o in os_) == 1)

        # stale lock recovery
        ld = os.path.join(tmp, "x.lockd")
        dead = subprocess.Popen(["true"]); dead.wait()
        os.mkdir(ld); open(os.path.join(ld, "pid"), "w").write("%d\n" % dead.pid)
        t0 = time.time()
        tclock.acquire(ld, timeout=10)
        check("dead-pid lock taken over at once", time.time() - t0 < 3 and open(os.path.join(ld, "pid")).read().strip() == str(os.getpid()))
        tclock.release(ld)
        os.mkdir(ld)
        old = time.time() - 120
        os.utime(ld, (old, old))
        tclock.acquire(ld, timeout=10)
        check("pid-less old lock dir taken over", os.path.exists(os.path.join(ld, "pid")))
        tclock.release(ld)
        # a live holder is waited for, not stolen
        holder = subprocess.Popen([sys.executable, os.path.join(HERE, "tclock.py"), "run", ld, "--", "sleep", "2"])
        time.sleep(0.7)
        try:
            tclock.acquire(ld, timeout=0.5)
            check("live lock is not stolen", False)
        except TimeoutError:
            check("live lock is not stolen", True)
        holder.wait()
        check("lock released after the command", not os.path.exists(ld))

        # prune
        base = os.path.join(tmp, "pb")
        now = time.time()
        for i, n in enumerate(("lock-aaa", "lock-bbb", "lock-ccc", "lock-ddd", "lock-eee", "lock-fff")):
            os.makedirs(os.path.join(base, n))
            t = now - (i + 2) * 86400 * 2   # aaa newest ... all older than 24 h
            os.utime(os.path.join(base, n), (t, t))
        os.makedirs(os.path.join(base, "lock-hot"))   # touched now
        gone = tclock.prune(base, "fff", keep=3, min_age_h=24)
        left = sorted(n for n in os.listdir(base))
        check("prune keeps current key, newest 3 and recently used", left == ["lock-aaa", "lock-bbb", "lock-fff", "lock-hot"])
        check("prune removed the old ones", "lock-eee" in gone and "lock-fff" not in gone)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    print(("FAIL tclock_test: " + ", ".join(fails)) if fails else "PASS tclock_test")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
