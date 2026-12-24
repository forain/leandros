#!/usr/bin/env python3
"""Host test (no network, no real clang) for the keyed musl sysroot dirs and the portable lock.

  1. two mk-sysroot.sh runs for two different toolchain.lock files at the same time: both end with a
     stamp naming their own lock, in separate lock-<key> dirs, no leftover *.new.* dirs;
  2. eight concurrent runs on ONE lock build once and all end up to date;
  3. tclock.py takes an flock: a live holder is waited for, a SIGKILLed holder frees the lock at once but its
     orphaned command keeps it until it ends (no overlap, exactly one of two waiters builds);
  4. tclock.py prune keeps the current key, the newest N, anything touched within 72 h and any key whose build
     lock is held, even an old one; check.sh touches the sysroot dir it validates;
  5. a dead run's $T.new.* sibling is removed by the next build;
  6. SIGINT to the caller's process group stops a script running `tclock run` (the command's group is gone,
     the script does not carry on); grandchildren left behind by a finished command do not keep the lock.

Usage: python3 scripts/toolchain/tclock_test.py
"""
import os
import shutil
import signal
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
    for f in ("env.sh", "mk-sysroot.sh", "check.sh", "tclock.py", "sysroot_guard.py"):
        shutil.copy(os.path.join(HERE, f), os.path.join(r, "scripts", "toolchain", f))
    st = os.path.join(r, "scripts", "toolchain", "toolchain-lock.py")
    open(st, "w").write(STUB_LOCK)
    for a in ("aarch64", "x86_64"):
        open(os.path.join(r, "ports", "alpine", a + ".lock"), "w").write("pkg musl 1.2.6-r6\n")
    open(os.path.join(r, "ports", "alpine", "toolchain.lock"), "w").write(lock)
    return r


def mk(repo, arch, env):
    return subprocess.Popen(["bash", os.path.join(repo, "scripts", "toolchain", "mk-sysroot.sh"), arch],
                            env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")


def main():
    tmp = tempfile.mkdtemp(prefix="tclocktest-")
    try:
        bindir = os.path.join(tmp, "llvm")
        os.makedirs(bindir)
        clang = os.path.join(bindir, "clang")
        open(clang, "w").write('#!/bin/sh\ncase "$1" in --version) echo "clang version 21.1.0";; -print-resource-dir) echo %s/res;; esac\n' % bindir)
        os.chmod(clang, 0o755)
        lld = os.path.join(bindir, "ld.lld")   # check.sh wants an executable; macOS has no /bin/true
        open(lld, "w").write("#!/bin/sh\nexit 0\n")
        os.chmod(lld, 0o755)
        tc = os.path.join(tmp, "llvm-musl")
        env = dict(os.environ, LEANDROS_TOOLCHAIN=tc, LLVM_BIN=bindir, LLD=lld)
        env.pop("TC_MK_LOCKED", None)
        ra = mkrepo(tmp, "treeA", "toolchain lock r6\n")
        rb = mkrepo(tmp, "treeB", "toolchain lock r7\n")
        ka = subprocess.check_output(["bash", "-c", ". %s/scripts/toolchain/env.sh; echo $TC_LOCK_KEY" % ra], env=env, text=True, errors="replace").strip()
        kb = subprocess.check_output(["bash", "-c", ". %s/scripts/toolchain/env.sh; echo $TC_LOCK_KEY" % rb], env=env, text=True, errors="replace").strip()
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
                      "lock=" + subprocess.check_output(["sha256sum", os.path.join(r, "ports/alpine/toolchain.lock")], text=True, errors="replace")[:64] in st)
        check("no leftover .new dirs", not [n for d, ds, _ in os.walk(tc) for n in ds if ".new." in n])
        check("no leftover lock dirs", not [n for n in os.listdir(tc) if n.endswith(".lockd")])

        # 8 concurrent runs on one fresh lock: exactly one builds
        rc_ = mkrepo(tmp, "treeC", "toolchain lock r8\n")
        ps = [mk(rc_, "aarch64", env) for _ in range(8)]
        os_ = [p.communicate()[0] for p in ps]
        check("8 concurrent runs succeed", all(p.returncode == 0 for p in ps))
        check("8 concurrent runs: exactly one build", sum("built" in o for o in os_) == 1)

        # check.sh marks the sysroot dir in use (prune keeps dirs touched within 72 h)
        d = os.path.join(tc, "lock-" + ka)
        old = time.time() - 30 * 86400
        os.utime(d, (old, old))
        r = subprocess.run(["bash", os.path.join(ra, "scripts/toolchain/check.sh"), "x86_64"], env=env, capture_output=True, text=True, errors="replace")
        check("check.sh passes on the built sysroot", r.returncode == 0)
        if r.returncode:
            print("     check.sh: rc %d: %s" % (r.returncode, (r.stdout + r.stderr).strip()))
        check("check.sh touches the sysroot dir it validated", time.time() - os.stat(d).st_mtime < 60)

        # a dead run's tmp sibling is removed, never left or nested
        rd = mkrepo(tmp, "treeD", "toolchain lock r9\n")
        kd = subprocess.check_output(["bash", "-c", ". %s/scripts/toolchain/env.sh; echo $TC_LOCK_KEY" % rd], env=env, text=True, errors="replace").strip()
        dead_tmp = os.path.join(tc, "lock-" + kd, "x86_64.new.99999")
        os.makedirs(os.path.join(dead_tmp, "sysroot"))
        r = mk(rd, "x86_64", env); out = r.communicate()[0]
        check("build after a dead run succeeds", r.returncode == 0)
        check("dead run's x86_64.new.* sibling removed", not os.path.exists(dead_tmp))

        lf = os.path.join(tmp, "x.lock")
        tcl = os.path.join(HERE, "tclock.py")
        holder = subprocess.Popen([sys.executable, tcl, "run", lf, "--", "sleep", "2"])
        time.sleep(0.7)
        try:
            tclock.acquire(lf, timeout=0.5)
            check("live lock is not stolen", False)
        except TimeoutError:
            check("live lock is not stolen", True)
        holder.wait()
        check("lock released after the command", not tclock.held(lf))
        fd = tclock.acquire(lf, timeout=2)
        check("held() sees a held lock", tclock.held(lf))
        tclock.release(fd)

        # holder SIGKILLed while its command runs: two waiters, exactly one builds, no overlap with the orphan
        ev = os.path.join(tmp, "events")
        done = os.path.join(tmp, "done")
        job = ("n=$1; echo \"start $n $(python3 -c 'import time;print(time.time())')\" >> %s; if [ $n = orphan ]; then sleep 2; else "
               "if [ -e %s ]; then echo skip $n >> %s; else echo built $n >> %s; sleep 0.5; : > %s; fi; fi; "
               "echo \"end $n $(python3 -c 'import time;print(time.time())')\" >> %s") % (ev, done, ev, ev, done, ev)
        holder = subprocess.Popen([sys.executable, tcl, "run", lf, "--", "sh", "-c", job, "sh", "orphan"])
        time.sleep(0.5)
        os.kill(holder.pid, 9); holder.wait()
        ws = [subprocess.Popen([sys.executable, tcl, "run", lf, "--", "sh", "-c", job, "sh", "w%d" % i]) for i in range(2)]
        for w in ws:
            w.wait()
        lines = [l.split() for l in open(ev)]
        check("both waiters finish", all(w.returncode == 0 for w in ws))
        check("exactly one waiter builds after the holder was SIGKILLed", sum(1 for l in lines if l[0] == "built") == 1)
        end_orphan = [float(l[2]) for l in lines if l[0] == "end" and l[1] == "orphan"]
        first_w = min(float(l[2]) for l in lines if l[0] == "start" and l[1] != "orphan")
        check("no waiter starts while the orphaned command still runs", bool(end_orphan) and first_w >= end_orphan[0] - 0.05)

        # SIGINT to the caller's group: the script must stop and the command's group must be gone
        lf2 = os.path.join(tmp, "y.lock")
        pidf = os.path.join(tmp, "cmd.pid")
        marker = os.path.join(tmp, "carried-on")
        script = ("%s %s run %s -- sh -c 'echo $$ > %s; sleep 6 & wait'; echo $? > %s" %
                  (sys.executable, tcl, lf2, pidf, marker))
        t0 = time.time()
        sh = subprocess.Popen(["bash", "-c", script], start_new_session=True)
        for _ in range(50):
            if os.path.exists(pidf) and open(pidf).read().strip():
                break
            time.sleep(0.1)
        cpid = int(open(pidf).read().strip())
        os.killpg(sh.pid, signal.SIGINT)
        try:
            sh.wait(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(sh.pid, 9)
            sh.wait()
        time.sleep(0.5)
        check("SIGINT to the caller's group ends the script early", time.time() - t0 < 4)
        check("script does not carry on after SIGINT", not os.path.exists(marker))
        try:
            os.kill(cpid, 0)
            alive = True
        except OSError:
            alive = False
        check("the command's group is gone after SIGINT", not alive and not tclock.held(lf2))
        try:
            os.killpg(cpid, 9)   # clean up on a failing run (the command leads its own group)
        except OSError:
            pass

        # a grandchild left behind by a finished command must not keep the lock
        lf3 = os.path.join(tmp, "z.lock")
        subprocess.run([sys.executable, tcl, "run", lf3, "--", "sh", "-c", "sleep 30 & echo $! > %s" % os.path.join(tmp, "gc.pid")])
        t0 = time.time()
        r = subprocess.run([sys.executable, tcl, "run", lf3, "--timeout", "5", "--", "true"], capture_output=True)
        check("waiter gets the lock right after the holder exits (leftover grandchild)", r.returncode == 0 and time.time() - t0 < 3)
        try:
            os.kill(int(open(os.path.join(tmp, "gc.pid")).read()), 9)
        except (OSError, ValueError):
            pass

        # prune
        base = os.path.join(tmp, "pb")
        now = time.time()
        for i, n in enumerate(("lock-aaa", "lock-bbb", "lock-ccc", "lock-ddd", "lock-eee", "lock-fff")):
            os.makedirs(os.path.join(base, n))
            t = now - (i + 2) * 86400 * 4   # aaa newest ... all older than 72 h
            os.utime(os.path.join(base, n), (t, t))
        os.makedirs(os.path.join(base, "lock-hot"))   # touched now
        gone = tclock.prune(base, "fff", keep=3, min_age_h=72)
        left = sorted(n for n in os.listdir(base))
        check("prune keeps current key, newest 3 and recently used", left == ["lock-aaa", "lock-bbb", "lock-fff", "lock-hot"])
        check("prune removed the old ones", "lock-eee" in gone and "lock-fff" not in gone)
        # in use but old: the build lock is held -> kept; released -> pruned
        base2 = os.path.join(tmp, "pb2")
        os.makedirs(os.path.join(base2, "lock-used")); os.makedirs(os.path.join(base2, "lock-idle"))
        for n in ("lock-used", "lock-idle"):
            t = now - 30 * 86400
            os.utime(os.path.join(base2, n), (t, t))
        fd = tclock.acquire(os.path.join(base2, ".mk-used.lock"), timeout=2)
        gone = tclock.prune(base2, "cur", keep=0, min_age_h=72)
        check("prune skips an old sysroot whose build lock is held", gone == ["lock-idle"] and os.path.isdir(os.path.join(base2, "lock-used")))
        tclock.release(fd)
        gone = tclock.prune(base2, "cur", keep=0, min_age_h=72)
        check("prune removes it once the lock is free", gone == ["lock-used"])
        # default minimum age is 72 h: a 48 h old dir survives
        base3 = os.path.join(tmp, "pb3")
        os.makedirs(os.path.join(base3, "lock-two"))
        t = now - 48 * 3600
        os.utime(os.path.join(base3, "lock-two"), (t, t))
        check("prune default minimum age is 72 h", tclock.prune(base3, "cur", keep=0) == [])
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    print(("FAIL tclock_test: " + ", ".join(fails)) if fails else "PASS tclock_test")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
