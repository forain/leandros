#!/usr/bin/env python3
"""oomsplittest - runtests gives every small-guest suite (SMALL_RAM) a boot of its own (host-only, no boot).

The VM is stubbed. Checks which commands run in which boot, the guest RAM and cmdline of each, the single combined
footer, and that a failure or a failed boot in either part fails the run. Usage: oomsplittest.py [arch] (ignored)
"""
import contextlib, io, os, re, shutil, subprocess, sys, tempfile
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
tmp = tempfile.mkdtemp(prefix="oomsplittest-")
for k in ("LEANDROS_QEMU_MEM", "LEANDROS_DISK_IMAGE", "LEANDROS_RUN_CMDLINE", "RUNTESTS_SHARDS", "RUNTESTS_VIRGL", "RUNTESTS_DURATIONS"):
    os.environ.pop(k, None)
os.environ["LEANDROS_RUN_ID"] = f"oomsplit{os.getpid()}"
os.environ["FFSESSION_OUT"] = tmp
import driver, runtests

fails = 0
def check(name, ok, info=""):
    global fails
    print(("PASS " if ok else "FAIL ") + name + ("" if ok else f" {info}"))
    fails += not ok

boots, bad_cmd, bad_mem, no_guest = [], None, None, False
def fake_boot(*a, **k):
    mem = os.environ.get("LEANDROS_QEMU_MEM")
    boots.append({"mem": mem, "cmdline": os.environ.get("LEANDROS_RUN_CMDLINE", ""), "cmds": []})
    return mem != bad_mem or bad_mem is None
def fake_serial(c, timeout=0, arch=None, raw=False, watch_login=False):
    if no_guest: raise OSError("no console")
    if c.startswith("grep ") and "/proc/rqhold" in c:  # the guards that runtests reads after each command
        return {"rc": 0, "status": "ok", "secs": 0.0, "output": "# sigfast miss 0\nlink_bad 0\nkill_stale_nodes 0\nkill_pinned_reaped 0\n"}
    boots[-1]["cmds"].append(c)
    return {"rc": 1 if c == bad_cmd else 0, "status": "ok", "secs": 0.0, "output": "x\n"}
class FakeSub:
    def __getattr__(self, n): return getattr(subprocess, n)
    @staticmethod
    def run(*a, **k): return subprocess.CompletedProcess(a, 0, "", "")
runtests.boot_and_login = fake_boot
driver.serial_run = fake_serial
driver._qemu_pid = lambda: 1
runtests.subprocess = FakeSub()
runtests.save_evidence = lambda *a, **k: None
runtests.record_durations = lambda *a, **k: None

def run(*args, arch="x86_64"):
    boots.clear()
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        rc = runtests.main([arch, "t"] + list(args), _claimed=True)
    t = out.getvalue()
    return rc, t, re.findall(r"^boots failed: .*$", t, re.M)

try:
    two = ("--suite", "taskmax", "--suite", "oomtest", "--suite", "pidwrap", "--suite", "cdev")
    want = [c for s in ("taskmax", "pidwrap", "cdev") for c in runtests.SUITES[s]]
    oom = runtests.SUITES["oomtest"]
    for a in ("x86_64", "aarch64"):
        rc, t, foot = run(*two, arch=a)
        check(f"{a} two boots, nothing dropped", [b["cmds"] for b in boots] == [want, oom], boots)
        check(f"{a} RAM 16G then 1G", [b["mem"] for b in boots] == ["16G", "1G"], boots)
        check(f"{a} cmdline of part 1 stays there", "cdev.selftest" in boots[0]["cmdline"] and "cdev.selftest" not in boots[1]["cmdline"], boots)
        check(f"{a} one footer, PASS", rc == 0 and foot == ["boots failed: 0/2; overall: PASS"] and t.rstrip().endswith(foot[0]), foot)
        check(f"{a} one === line per command", len(re.findall(r"^=== ", t, re.M)) == len(want) + len(oom), t)
    check("results under the tag dir", os.path.exists(f"{tmp}/tests-t/results.txt") and os.path.exists(f"{tmp}/tests-t/oomtest/results.txt"))
    check("environment restored", "LEANDROS_QEMU_MEM" not in os.environ and "LEANDROS_RUN_CMDLINE" not in os.environ)
    for bad_cmd in ("/bin/pidwraptest", oom[-1]):
        rc, t, foot = run(*two)
        check(f"{bad_cmd} failing fails the run", rc != 0 and foot == ["boots failed: 0/2; overall: FAIL"], foot)
    bad_cmd = None
    for bad_mem in ("16G", "1G"):
        rc, t, foot = run(*two)
        check(f"failed {bad_mem} boot fails the run", rc != 0 and foot == ["boots failed: 1/2; overall: FAIL"], foot)
    bad_mem = None
    no_guest = True
    rc, t, foot = run(*two)
    check("boots in which no command could run fail the run", rc != 0 and boots and not any(b["cmds"] for b in boots) and foot == ["boots failed: 0/2; overall: FAIL"], foot)
    no_guest = False
    rc, t, foot = run("--suite", "oomtest")
    check("oomtest alone", rc == 0 and len(boots) == 1 and boots[0]["mem"] == "1G" and boots[0]["cmds"] == oom and len(foot) == 1, boots)
    rc, t, foot = run("--suite", "oomtest", "/bin/sigtest")
    check("oomtest plus a raw command", rc == 0 and [b["cmds"] for b in boots] == [["/bin/sigtest"], oom], boots)
    rc, t, foot = run(*two, "--list")
    check("--list names every command, no boot", not boots and sorted(t.split("\n")[:-1]) == sorted(want + oom), t)
    open(f"{tmp}/only", "w").write(oom[0] + "\n")
    rc, t, foot = run(*two, "--only", f"{tmp}/only")
    check("--only", rc == 0 and [b["cmds"] for b in boots] == [[oom[0]]] and len(foot) == 1, boots)
    open(f"{tmp}/only", "w").write("\n".join(oom) + "\n")
    rc, t, foot = run(*two, "--skip", f"{tmp}/only")
    check("--skip", rc == 0 and [b["cmds"] for b in boots] == [want] and len(foot) == 1, boots)
    os.environ.pop("LEANDROS_QEMU_MEM", None)  # a run of one suite sets it for good (one process per run outside this test)
    for s, mem in runtests.SMALL_RAM.items():
        rc, t, foot = run("--suite", "pidwrap", "--suite", s)
        check(f"{s} beside another suite: own boot, the other keeps the default RAM", rc == 0 and [(b["mem"], b["cmds"]) for b in boots]
              == [(None, runtests.SUITES["pidwrap"]), (mem, runtests.SUITES[s])], boots)
    rc, t, foot = run("--suite", "oomfloor", "--suite", "oomkheap")
    check("two small suites, two boots", rc == 0 and [b["cmds"] for b in boots] == [runtests.SUITES["oomfloor"], runtests.SUITES["oomkheap"]], boots)
finally:
    shutil.rmtree(tmp, ignore_errors=True)
print("OOMSPLITTEST: " + ("PASS" if not fails else f"FAIL {fails}"))
sys.exit(1 if fails else 0)
