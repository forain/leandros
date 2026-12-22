#!/usr/bin/env python3
"""harnesstest - harness footguns are handled in code (host-only, no boot).

 * piped output is line-buffered without `python3 -u`
 * host tracing (-d / -trace) gets `-D <log>` automatically
 * a quoted command with arguments survives runtests parsing and the
   box/regress.sh -> ssh quoting (printf %q round trip)
Usage: harnesstest.py [arch]   (arch ignored)
"""
import os, subprocess, sys
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver

fails = 0
def check(name, ok):
    global fails
    print(("PASS " if ok else "FAIL ") + name)
    fails += not ok

check("stdout_line_buffered", sys.stdout.line_buffering)
t = driver.ensure_trace_log(["qemu", "-d", "int"], "/x.log")
check("trace_d_adds_D", t[-2:] == ["-D", "/x.log"])
check("no_trace_untouched", driver.ensure_trace_log(["qemu"], "/x") == ["qemu"])
check("explicit_D_kept", driver.ensure_trace_log(["-d", "int", "-D", "/y"], "/x") == ["-d", "int", "-D", "/y"])
check("trace_file_kept", driver.ensure_trace_log(["-trace", "enable=a,file=/t"], "/x") == ["-trace", "enable=a,file=/t"])
check("trace_nofile_adds_D", driver.ensure_trace_log(["-trace", "enable=a"], "/x")[-2:] == ["-D", "/x"])

# regress.sh quotes runtests args with printf %q before the ssh hop.
args = ["--suite", "/bin/sh -c 'echo a b'"]
q = subprocess.run(["bash", "-c", 'printf "%q " "$@"', "_"] + args, capture_output=True, text=True, errors="replace").stdout
out = subprocess.run(["bash", "-c", 'printf "[%s]" ' + q], capture_output=True, text=True, errors="replace").stdout
check("quoted_cmd_survives_shell_hop", out == "[--suite][/bin/sh -c 'echo a b']")
bad = subprocess.run(["bash", "-c", 'printf "[%s]" ' + " ".join(args)], capture_output=True, text=True, errors="replace").stdout
check("unquoted_join_splits (documents old bug)", bad != out)
# hostfwd port clash: boot_and_login re-picks the auto port and relaunches (<= 5 times).
import runtests
class _R:
    def __init__(self, rc, err=""):
        self.returncode, self.stdout, self.stderr = rc, "", err
calls = []
def _fake_run(cmd, **kw):
    kind = cmd[2]
    calls.append((kind, os.environ.get("LEANDROS_HOSTFWD")))
    if kind == "start":
        n = sum(1 for c in calls if c[0] == "start")
        if n <= 2:
            return _R(1, "qemu: Could not set up host forwarding rule 'tcp:127.0.0.1:58723-:18081'")
    return _R(0)
_real_run, runtests.subprocess.run = runtests.subprocess.run, _fake_run
os.environ.pop("LEANDROS_HOSTFWD", None)
runtests.set_auto_hostfwd()
first = os.environ["LEANDROS_HOSTFWD"]
ok = runtests.boot_and_login("aarch64", "tcg", "none", 1, 1)
starts = [c for c in calls if c[0] == "start"]
check("hostfwd_clash_retried_and_boots", ok and len(starts) == 3)
check("hostfwd_clash_repicks_port", len({c[1] for c in starts}) >= 2 and starts[-1][1] != first)
check("hostfwd_port_below_ephemeral", 20000 <= int(runtests.pick_hostfwd_port()) < 32768)
calls.clear()
os.environ.pop("RUNTESTS_AUTO_HOSTFWD")  # user-pinned rule: no silent re-pick
check("hostfwd_pinned_not_retried", not runtests.boot_and_login("aarch64", "tcg", "none", 1, 1) and sum(1 for c in calls if c[0] == "start") == 2)
runtests.subprocess.run = _real_run
sys.exit(1 if fails else 0)
