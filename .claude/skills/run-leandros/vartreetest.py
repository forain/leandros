#!/usr/bin/env python3
"""vartreetest - vartree.guard: SIGTERM during the "build" removes the variant tree, stale dead-pid siblings are swept,
live-pid and fresh siblings are kept. Host-only, no QEMU. Usage: vartreetest.py"""
import os
import signal
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
fails = []


def check(n, ok):
    print(("ok   " if ok else "FAIL ") + n)
    if not ok:
        fails.append(n)


def dead_pid():
    p = subprocess.Popen(["true"])
    p.wait()
    return p.pid


def readv(p):
    while True:
        l = p.stdout.readline().strip()
        if not l.startswith("vartree:"):
            return l


def main():
    tmp = tempfile.mkdtemp(prefix="vartreetest-")
    repo = os.path.join(tmp, "tree")
    os.mkdir(repo)
    old = time.time() - 3 * 3600
    stale = f"{repo}-fsmodvar-x86_64-{dead_pid()}"
    fresh = f"{repo}-kmodvar-x86_64-{dead_pid()}"
    live = f"{repo}-fusemodvar-x86_64-{os.getpid()}"
    other = f"{repo}-fsmodvar-aarch64-{dead_pid()}"
    for p in (stale, fresh, live, other):
        os.makedirs(p + "/sub")
    for p in (stale, live, other):
        os.utime(p, (old, old))
    code = (f"import sys,time,os;sys.path.insert(0,{HERE!r});import vartree\n"
            f"v={repo!r}+'-ovlmodvar-x86_64-'+str(os.getpid());os.makedirs(v+'/build')\n"
            f"vartree.guard(v,{repo!r},'x86_64');print(v,flush=True);time.sleep(600)\n")
    p = subprocess.Popen([sys.executable, "-c", code], stdout=subprocess.PIPE, text=True, errors="replace")
    v = readv(p)
    check("variant tree exists while running", os.path.isdir(v))
    check("stale dead-pid sibling swept", not os.path.exists(stale))
    check("fresh dead-pid sibling kept", os.path.exists(fresh))
    check("live-pid sibling kept", os.path.exists(live))
    check("other-arch sibling kept", os.path.exists(other))
    p.send_signal(signal.SIGTERM)
    rc = p.wait(timeout=30)
    check("SIGTERM: tree removed", not os.path.exists(v))
    check("SIGTERM: killed by the re-raised signal", rc == -signal.SIGTERM)
    code2 = code.replace("time.sleep(600)", "pass")
    p = subprocess.Popen([sys.executable, "-c", code2], stdout=subprocess.PIPE, text=True, errors="replace")
    v = readv(p)
    p.wait(timeout=30)
    check("normal exit: tree removed", not os.path.exists(v))
    # progress lines and the log tail on a timeout kill
    code3 = (f"import sys,time,os;sys.path.insert(0,{HERE!r});import vartree\n"
             f"v={repo!r}+'-fsmodvar-x86_64-'+str(os.getpid());os.makedirs(v)\n"
             "open(v+'/kmodsuite-build.log','w').write(''.join('line %d\\n'%i for i in range(100)))\n"
             f"vartree.guard(v,{repo!r},'x86_64',beat_s=1);print(v,flush=True);time.sleep(600)\n")
    p = subprocess.Popen([sys.executable, "-c", code3], stdout=subprocess.PIPE, text=True, errors="replace")
    v = readv(p)
    time.sleep(2.5)
    p.send_signal(signal.SIGTERM)
    out = p.communicate(timeout=30)[0]
    check("progress line streamed while building", out.count("variant build") >= 1 and "last line: line 99" in out)
    check("SIGTERM prints the last 40 log lines", "line 99" in out and "line 60" in out and "line 59" not in out.split("last 40 lines")[-1])
    check("SIGTERM with log: tree removed", not os.path.exists(v))
    subprocess.run(["rm", "-rf", tmp])
    print(("FAIL vartree: " + ", ".join(fails)) if fails else "PASS vartree")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
