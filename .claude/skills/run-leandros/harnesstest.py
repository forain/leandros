#!/usr/bin/env python3
"""harnesstest - harness footguns are handled in code (host-only, no boot).

 * piped output is line-buffered without `python3 -u`
 * host tracing (-d / -trace) gets `-D <log>` automatically
 * stopping and killing a VM: which lost monitor connections are normal, and a QEMU that ended by itself is reported
 * a quoted command with arguments survives runtests parsing and the
   box/regress.sh -> ssh quoting (printf %q round trip)
Usage: harnesstest.py [arch]   (arch ignored)
"""
import ast, contextlib, importlib.util, io, json, math, os, re, shutil, signal, socket, subprocess, sys, tempfile, threading, time, types
from unittest import mock
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
# A run id of its own, before driver is imported: this also runs beside a live VM of the caller (suite hostunit), and
# stopping the fake QEMU below must not remove that VM's sockets.
caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-harness{os.getpid()}".lstrip("-")
import driver
PATHS = {n: getattr(driver, n) for n in ("SERIAL_SOCK", "SERIAL_LOG", "MONITOR_SOCK", "PID_FILE", "QEMU_STDERR_LOG")}   # as `driver.py`, a process of its own, has them
had_qmp = os.path.exists(f"/tmp/leandros-{caller}-qmp-sockpath")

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

# The port of the guest's sshd is taken between the look at it and QEMU's start: `driver.py start` tries others itself, before and
# after QEMU has made the serial socket. The QEMU here is a small program that finds the port taken the first `clashes` times.
PORT_TEST = r'''
import os, re, sys
sys.path.insert(0, sys.argv[1])
import driver
clashes, sock_first, rule = int(sys.argv[2]), sys.argv[3] == "1", sys.argv[4]
FAKE = """
import socket, sys, time
sock, port, clash, first, rule = sys.argv[1], sys.argv[2], sys.argv[3] == "1", sys.argv[4] == "1", sys.argv[5]
s = socket.socket(socket.AF_UNIX)
if first or not clash:
    s.bind(sock)
    s.listen()
if clash:
    time.sleep(0.3)
    sys.exit("qemu: Could not set up host forwarding rule '" + rule.replace("PORT", port) + "'")
c = s.accept()[0]
c.sendall(b"leandros login: ")
time.sleep(1)
"""
ports = []
def build(arch, mode, **kw):
    ports.append(re.search(r":(\d+)-:22", " ".join(driver._netdev_args(arch)))[1])
    return [sys.executable, "-c", FAKE, driver.SERIAL_SOCK, ports[-1], str(int(len(ports) <= clashes)), str(int(sock_first)), rule]
driver._build_cmd, driver._socket_vmnet_prefix = build, lambda: None
driver._prepare_qmp, driver._hold_host_awake = lambda *a: [], lambda pid: None
driver.ensure_trace_log = lambda cmd, *a: cmd
rc = 0
try:
    driver.cmd_start("x86_64")
except SystemExit:
    rc = 1
print("RESULT", rc, len(ports), len(set(ports)), open(driver.SSH_STATE_FILE).read().split()[1] == ports[-1])
for p in driver._started.values():
    p.wait()
driver._cleanup_socks()
for f in (driver.PID_FILE, driver.SSH_STATE_FILE, driver.QEMU_STDERR_LOG, driver.SERIAL_LOG, driver.START_ERROR):
    if os.path.exists(f):
        os.unlink(f)
'''


def port_test(name, want, clashes, sock_first, rule="tcp:127.0.0.1:PORT-:22", **env):
    e = {k: v for k, v in os.environ.items() if not k.startswith("LEANDROS_")}
    e.update(LEANDROS_RUN_ID=f"{name}-{os.getpid()}", LEANDROS_NET="user", **env)
    r = subprocess.run([sys.executable, "-c", PORT_TEST, os.path.dirname(os.path.abspath(__file__)), str(clashes), str(int(sock_first)), rule],
                       capture_output=True, text=True, errors="replace", timeout=120, env=e)
    ok = f"RESULT {want}" in r.stdout.splitlines()
    check(name, ok)
    if not ok:
        print(r.stdout[-600:] + r.stderr[-600:])


# The result: exit code, starts, different ports, and whether the file for `ssh-target` names the last one.
port_test("ssh_port_taken_before_the_socket", "0 3 3 True", 2, False)
port_test("ssh_port_taken_after_the_socket", "0 3 3 True", 2, True)
port_test("ssh_port_taken_every_time_ends", "1 6 6 True", 99, True)
port_test("ssh_port_pinned_is_kept", "1 1 1 True", 1, True, LEANDROS_SSH_PORT="2999")
port_test("other_forward_is_not_the_ssh_port", "1 1 1 True", 1, True, rule="tcp:127.0.0.1:20001-:18081")

# The port is there whenever a command of the run needs it, however the command came: here by a suite and a list in a file.
def _forward(cmds):
    for v in runtests.AUTO_HOSTFWD:
        os.environ.pop(v, None)
    runtests.forward_for(cmds)
    return [os.environ.pop(v, None) for v in runtests.AUTO_HOSTFWD]


class _Cmds(Exception):
    pass


def _stop(cmds):
    raise _Cmds(cmds)


with tempfile.TemporaryDirectory() as _d, contextlib.redirect_stdout(io.StringIO()), mock.patch.object(runtests, "forward_for", _stop), \
        mock.patch.object(driver, "claim_run_id"), mock.patch.dict(os.environ, {"FFSESSION_OUT": _d, "RUNTESTS_SHARDS": "1"}):
    with open(os.path.join(_d, "only.txt"), "w") as f:
        f.write("host:podbridgetest.py\n")
    try:
        _asked = runtests.main(["x86_64", "fwd", "--suite", "alonenight", "--only", f.name])
    except _Cmds as e:
        _asked = e.args[0]
_p = _forward(["/bin/true", "host:podbridgetest.py"])
with tempfile.TemporaryDirectory() as _t:   # a /proc of its own: the host's hides the calls of other processes
    os.makedirs(f"{_t}/7/task/8"); os.makedirs(f"{_t}/7/fd")
    for _n, _v in (("wchan", "tcp_connect"), ("syscall", "7 0x1 0x2")):
        with open(f"{_t}/7/task/8/{_n}", "w") as _f: _f.write(_v)
    os.symlink("socket:[42]", f"{_t}/7/fd/3")
    _d = subprocess.run(["sh", "-c", runtests.STALL_DUMPS[1][1].replace("/proc", _t)], capture_output=True, text=True, errors="replace").stdout
check("hang_report_names_waits_calls_and_sockets", all(x in _d for x in ("7/task/8/wchan:tcp_connect", "7/task/8/syscall:7 0x1 0x2", "socket:[42]")))
check("the_port_goes_by_the_commands", _asked == ["host:podbridgetest.py"] and _p[2] == "1" and f":{_p[1]}-:18081" in _p[0]
      and _forward(["/bin/true"]) == [None] * 3)
with mock.patch.dict(os.environ, dict(zip(runtests.AUTO_HOSTFWD, _p))), mock.patch.object(runtests, "private_images", lambda *a: None), \
        mock.patch.object(runtests, "reap_leaked_qemu"), mock.patch.object(runtests.subprocess, "Popen", side_effect=lambda *a, env, **k: _stop(env)):
    _envs = []
    for own in (True, False):
        with mock.patch.object(runtests, "self_boots", lambda c, own=own: own):
            try:
                runtests.host_run("host:podbridgetest.py", 5, "x86_64")
            except _Cmds as e:
                _envs.append([v in e.args[0] for v in runtests.AUTO_HOSTFWD])
check("a_test_with_its_own_vm_does_not_get_the_port", _envs == [[False] * 3, [True] * 3])

# The desktop stays off for tests that need the DRM card for themselves, also when the card is a fake one.
alone = runtests.needs_the_card_alone
check("fake_card_runs_without_the_desktop", all(alone("none", "i915.fake=2 i915.kms=1", runtests.SUITES[s]) for s in
      ("i915fake", "i915crtc2", "i915multi", "i915hotplug", "i915fence", "i915infence")) and alone("none", "amdgpu.fake=1", runtests.SUITES["amdfake"]))
check("real_card_runs_without_the_desktop", alone("virgl", None, ["/bin/vttest"]) and alone("venus", "", ["/bin/venustest"]))
check("no_card_or_no_such_test_changes_nothing", not alone("none", "vdec.test=1", ["/bin/vttest"]) and not alone("virgl", None, ["/bin/true"]))

# The monitor of a QEMU that ends: a fake one, with a real process in the place of QEMU.
tmp = tempfile.mkdtemp(prefix="hmon")
for name in ("MONITOR_SOCK", "PID_FILE", "QEMU_STDERR_LOG", "SERIAL_SOCK", "QMP_SOCK_FILE"):
    setattr(driver, name, os.path.join(tmp, name))
driver._scratch_home = lambda arch: os.path.join(tmp, "home-" + arch)


def fake_qemu(end, code="import time; time.sleep(60)"):
    """A process as QEMU and a monitor that takes one connection. end: what the monitor does with it."""
    proc = subprocess.Popen([sys.executable, "-c", code])
    driver._started[proc.pid] = proc
    with open(driver.PID_FILE, "w") as f:
        f.write(str(proc.pid))
    with contextlib.suppress(FileNotFoundError):
        os.unlink(driver.MONITOR_SOCK)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(driver.MONITOR_SOCK)
    srv.listen(1)

    def serve():
        c, _ = srv.accept()
        with srv, c:
            end(c, proc)
    threading.Thread(target=serve, daemon=True).start()
    return proc


def answer(c, proc):
    c.sendall(b"QEMU 10 monitor\r\n(qemu) ")
    c.recv(100)
    c.sendall(b"info x\r\nfine\r\n(qemu) ")


def reset_after_command(c, proc):   # closing with unread bytes in the socket resets a unix connection
    c.sendall(b"QEMU 10 monitor\r\n(qemu) ")
    c.recv(1)
    proc.kill()


def close_after_command(c, proc):
    c.sendall(b"QEMU 10 monitor\r\n(qemu) ")
    c.recv(100)
    proc.kill()


def close_before_command(c, proc):
    proc.terminate()


def outcome(fn, *a):
    with contextlib.redirect_stdout(io.StringIO()) as out:
        try:
            return fn(*a), out.getvalue()
        except (Exception, SystemExit) as e:
            return e, out.getvalue()


def lost(r, sent):
    return isinstance(r, driver.MonitorLost) and r.sent == sent


fake_qemu(answer).kill()
check("monitor_answer_is_returned", outcome(driver._monitor_send, "info x")[0] == "fine")
for name, end in (("reset", reset_after_command), ("close", close_after_command)):
    fake_qemu(end)
    r, out = outcome(driver.cmd_stop)
    check(f"stop_accepts_a_{name}_after_quit", r is None and "QEMU stopped." in out and not os.path.exists(driver.PID_FILE))
    fake_qemu(end)
    check(f"{name}_during_another_command_is_an_error", lost(outcome(driver._monitor_send, "system_reset")[0], True))
fake_qemu(close_before_command)
r, _ = outcome(driver.cmd_stop)
check("stop_reports_a_monitor_closed_before_quit", isinstance(r, RuntimeError) and "ended by itself, signal 15" in str(r))
check("and_leaves_nothing_behind", not os.path.exists(driver.PID_FILE) and not os.path.exists(driver.MONITOR_SOCK))
fake_qemu(close_before_command)
check("closed_before_another_command_is_an_error", lost(outcome(driver._monitor_send, "info x")[0], False))

p = fake_qemu(answer)
seen = []
check("hard_kill_of_a_running_qemu", driver.hard_kill(lambda: seen.append(1)) is None and seen == [1] and p.returncode == -signal.SIGKILL)
check("stop_after_a_hard_kill_has_nothing_to_do", outcome(driver.cmd_stop) == (None, "QEMU not running.\n"))
with open(driver.QEMU_STDERR_LOG, "w") as f:
    f.write("assertion failed")
for name, code, want in (("that_powered_off", "", "exit code 0"), ("that_crashed", "import os; os.abort()", "signal 6")):
    p = fake_qemu(answer, code)
    p.wait()
    r = driver.hard_kill()
    check(f"hard_kill_reports_a_qemu_{name}", f"ended by itself, {want}" in str(r) and "assertion failed" in str(r))
check("hard_kill_reports_that_none_was_started", "no QEMU to kill" in str(driver.hard_kill()))
shutil.rmtree(tmp)

# LEANDROS_DISK_CACHE: only the virtio disks get the mode, and one that names its own keeps it.
_disks = ["-drive", "if=pflash,unit=0,format=raw,file=/fw", "-drive", "if=none,id=d0,format=raw,file=/a", "-drive", "if=none,id=d1,cache=none,file=/b"]
_env = {k: os.environ.pop(k, None) for k in ("LEANDROS_DISK_CACHE", "LEANDROS_USB_STICK")}
_plain = driver._disk_args(list(_disks))
os.environ["LEANDROS_DISK_CACHE"] = "unsafe"
_cached = driver._disk_args(list(_disks))
del os.environ["LEANDROS_DISK_CACHE"]
os.environ.update({k: v for k, v in _env.items() if v is not None})
check("disk_cache_mode_of_the_virtio_disks", len(_plain) == len(_cached) and "cache=unsafe" not in " ".join(_plain)
      and [b for a, b in zip(_plain, _cached) if a != b] == ["if=none,id=d0,format=raw,file=/a,cache=unsafe"])
# The memory check of the module races: its control ends by itself, and one cut short neither passes for more nor hides a leak.
import modrace
_race = lambda kb, n=97718, fd=4: f"RACE_OK=81 RACE_BAD=19 BN={n}\n0\n0\nMEM_DELTA_KB={kb} FD0=4 FD1={fd}\n"
_ctrl = lambda kb, n=97718: f"CTRL_DELTA_KB={kb} CTRL_N={n}\nCT_END\n"
_j = lambda r, c: (lambda good, why: "ok" if good else "unmeasured" if "not measured" in why else "bad")(*modrace.judge(r, c))
check("module_race_judged", [_j(_race(116), _ctrl(80, 9000)), _j(_race(12000), _ctrl(80)), _j(_race(12000), _ctrl(80, 9000)), _j(_race(116, fd=5), _ctrl(80)),
                             _j(_race(6000), _ctrl(3000)), _j(_race(9000), _ctrl(700, 9000)), _j(_race(116), "RC=? status=timeout"), _j(_race(116), _ctrl(0, 0)),
                             _j("no answer within 640 s", "")] == ["ok", "bad", "bad", "bad", "ok", "unmeasured", "unmeasured", "unmeasured", "unmeasured"])
_loop = lambda n, secs: re.search(r"CTRL_DELTA_KB=-?\d+ CTRL_N=(\d+)\nCT_END", subprocess.run(
    ["bash", "-c", "kmodctl() { sleep 0.01; }; grep() { echo MemFree: 5 kB; }; " + modrace.control("fuse", n, secs)], capture_output=True, text=True, errors="replace").stdout)
check("module_race_control_ends_by_itself", int(_loop(120, 600)[1]) == 120 and 0 < int(_loop(10**9, 2)[1]) < 10**9)
_rl = lambda *kb: "".join(f"LR_AT={n} RAW_KB={k} CACHED=0 BUSY=0 WAITED=0 LR_DELTA_KB={k}\n" for n, k in zip(modrace.RELOADS, kb)) + "LR_END\n"
check("module_reload_judged", [modrace.judge_reload(o)[0] for o in (_rl(-44, -28, -76), _rl(700, 710, 690), _rl(200, 400, 800), _rl(1100, 1100, 1100), _rl(0, 0), "")]
      == [True, True, False, False, False, False])
# The guest's command on a machine where every cycle keeps KB and the first 40 fill the cache of stacks: only the first is a leak.
_reload = lambda kb, stacks: modrace.judge_reload(subprocess.run(["bash", "-c", f"n=0; kmodctl() {{ [ $1 = load ] && n=$((n+1)); return 0; }}; s() {{ echo $((n<40 ? n*{stacks} : 40*{stacks})); }}; "
    f"grep() {{ case $1 in MemFree) echo MemFree: $((900000-n*{kb}-$(s)*128)) kB;; *cached*) echo cached $(s);; *) echo x 7;; esac; }}; "
    + modrace.reload("fat").replace("/proc/sys/vm/drop_caches", "/dev/null")], capture_output=True, text=True, errors="replace").stdout)[0]
check("module_reload_measured", [_reload(0, 0), _reload(0, 1), _reload(4, 0), _reload(4, 1)] == [True, True, False, False])
def _busy(*a, **k):
    raise subprocess.TimeoutExpired("driver.py", 1)
check("a_busy_shell_is_no_traceback", "busy" in modrace.run(_busy, "true", 5))
# Which host tests start their own VM: declared, or found through imports. A test that starts one while the shared VM is
# up fails, and a second try to start shows why the first one failed.
check("own_vm_found_through_an_import", runtests.self_boots("host:kvalowtest.py aarch64"))
check("own_vm_declared", all(runtests.self_boots("host:" + s) for s in ("deadtimertest.py", "instsetuptest.py", "xfsnofailtest.py", "uartgaptest.py")))
check("importing_the_driver_alone_is_no_own_vm", not runtests.self_boots("host:evclocktest.py") and not runtests.self_boots("/bin/sh"))
_tests = {c.split()[0][len("host:"):] for v in runtests.SUITES.values() for c in v if c.startswith("host:")}
check("no_marker_left_in_a_comment", not [s for s in _tests - {"harnesstest.py"} if re.search(r"^ *#.*SELF_BOOTS|SELF_BOOTS:", open(os.path.join(HERE, s), encoding="utf-8").read(), re.M)])
# A script that runs runtests.py starts a VM through it, which the search for a VM start does not see.
_runs = [s for s in _tests if re.search(r"""sys\.executable, [^\n]*["']runtests\.py["']""", open(os.path.join(HERE, s), encoding="utf-8").read())]
check("a_test_that_runs_runtests_has_its_own_vm", "s3guesttest.py" in _runs and not [s for s in _runs if not runtests.self_boots("host:" + s)])
_d = tempfile.mkdtemp()
_note = os.path.join(_d, "note")
_run = lambda env: subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "start", "x86_64"], capture_output=True, text=True, errors="replace",
                                  env={**{k: v for k, v in os.environ.items() if k != driver.SHARED_VM_NOTE}, "LEANDROS_RUN_ID": f"harness-2nd-{os.getpid()}", **env})
_r = _run({driver.SHARED_VM_NOTE: _note})
check("a_start_beside_the_shared_vm_is_refused", _r.returncode == 1 and "SELF_BOOTS = True" in _r.stderr and os.path.exists(_note))
_tag = f"/tmp/leandros-harness-2nd-{os.getpid()}"
with open(_tag + "-start-error.log", "w") as f:
    f.write("the first reason")
with open(PIDF := _tag + "-qemu.pid", "w") as f:
    f.write(str(os.getpid()))
_r = _run({})
check("a_second_start_tells_why_the_first_failed", _r.returncode == 1 and "already running" in _r.stdout and "the first reason" in _r.stdout)
for f in (_tag + "-start-error.log", PIDF):
    os.unlink(f)
shutil.rmtree(_d)

# The wait for the login prompt: goes on past its time while the boot prints something new, and only then.
def _boot(lines, step, **kw):
    """The wait's answer for a guest that prints `lines` one by one, and the seconds it took, by a clock of its own: how busy
    the machine is does not matter."""
    now, left = [0.0], [(step * (i + 1), l.encode()) for i, l in enumerate(lines)]

    def select(r, _w, _x, wait):
        due = left[0][0] if left else math.inf
        now[0] = max(now[0], min(due, now[0] + wait))
        return (r if due <= now[0] else []), [], []
    line = types.SimpleNamespace(setblocking=lambda on: None, recv=lambda n: left.pop(0)[1], close=lambda: None)
    fake = {"_connect_with_retry": lambda p: line, "SERIAL_LOG": os.devnull, "_qemu_pid": lambda: 1,
            "time": types.SimpleNamespace(time=lambda: now[0]), "select": types.SimpleNamespace(select=select)}
    old = {n: getattr(driver, n) for n in fake}
    for n, v in fake.items():
        setattr(driver, n, v)
    try:
        return driver._read_serial_until(["login: "], at_prompt=True, **kw), now[0]
    finally:
        for n, v in old.items():
            setattr(driver, n, v)


_words = ["mounting root\n", "starting udev\n", "network up\n", "starting greetd\n", "getty\n", "login: "]
_kw = {"timeout": 0.6, "limit": 6, "quiet": 1.5}
check("slow_boot_that_gets_on_is_waited_for", (_boot(_words, 0.4, **_kw)[0] or "").endswith("login: "))
check("without_a_limit_it_is_not", _boot(_words, 0.4, timeout=0.6)[0] is None)
_r, _t = _boot([f"[{i}.000001] [WDOG] cpu{i % 4} stuck for {i} s at 0x{i * 77:x}\n" for i in range(99)], 0.2, **_kw)
check("counters_of_a_hung_boot_are_no_progress", _r is None and 1.5 <= _t < 4)
_r, _t = _boot([f"line {'x' * i}\n" for i in range(99)], 0.2, **{**_kw, "limit": 3})
check("the_limit_holds", _r is None and 3 <= _t < 4)
# A read can end anywhere in a banner of init's: only the login prompt ends the wait, and only a shell's prompt is one.
_banner = "\n######\n## NO GPU RENDERER: the graphical login was NOT started.\n## Details: /var/log/greetd.log.\n######\nStarting getty loop...\n\nLeandrOS\n\n"
check("no_part_of_a_banner_is_a_prompt", not [i for i in range(len(_banner) + 1) if driver._at_prompt(_banner[:i].encode())])
check("a_banner_after_the_password_is_no_prompt", not driver._login_prompt_seen(_banner.encode()))
_kl = b"[   20.261089] [pcache] 5 s: hits 23697 (dirty 0 KiB, written back 0)\n"
check("a_kernel_line_is_not_the_echo_of_a_command",
      driver._echo_end(_kl, b"dir") == -1 and driver._echo_end(_kl[:40] + b"[   20.3] x dir", b"dir") == -1
      and driver._echo_end(_kl + b"brush-0.5#   dir\x1b7", b"dir") == len(_kl) + len(b"brush-0.5#   dir"))
check("shell_prompts_are_seen", all(driver._at_prompt(b"\n" + p) for p in (b"brush-0.5# ", b"# ", b"$ ", b"user@host:~$ "))
      and driver._login_prompt_seen(b"\n" + _banner.encode() + b"brush-0.5# "))
check("a_start_waits_for_the_login_behind_a_banner", (_boot(["\n######\n## ", "NO GPU RENDERER\n######\n", "login: "], 0.7, timeout=6)[0] or "").endswith("login: "))


class _Guest:
    """A console with a shell and a login that are just good enough for driver.serial_run and `driver.py login`."""
    LOGIN = "\r\nLeandrOS\r\n\r\nlogin: "
    BOOT = driver._BOOT_MARK.decode() + ". Memmap len: 9\r\n"
    PANIC = "\n--- KERNEL PANIC ---\n\n*** KERNEL EXCEPTION ***\nVector=0x000000000000000D\n" + "stack:\n" + "  0000000000000000\n" * 20 + "--------------------\n"

    def __init__(self):
        self.srv = socket.socket(socket.AF_UNIX)
        self.srv.bind(driver.SERIAL_SOCK)
        self.srv.listen(1)
        self.log = open(driver.SERIAL_FULL_LOG, "a")   # (a start begins it anew)
        self.c, self.ask, self.ran, self.next = None, "shell", [], ""
        threading.Thread(target=self.serve, daemon=True).start()

    def say(self, t):
        if self.ask == "dead":   # a kernel that stands still
            return
        self.log.write(t)
        self.log.flush()
        if self.c:
            with contextlib.suppress(OSError):
                self.c.sendall(t.encode())

    def serve(self):
        while True:
            try:
                self.c = self.srv.accept()[0]
            except OSError:
                return
            if self.ask == "dead" and not os.path.getsize(driver.SERIAL_FULL_LOG):
                self.ask = "login"   # another VM
            line = ""
            while d := self.c.recv(64):
                for ch in d.decode():
                    if ch == "\x03":
                        line = ""
                        self.say("^C\r\nsh$ ")
                    elif ch in "\r\n":
                        self.say("\r\n")
                        self.line(line.strip())
                        line = ""
                    else:
                        line += ch
                        self.say("" if self.ask == "password" else ch)
            self.c = None

    def die(self, how):
        """The end of the fake QEMU of _whole_run."""
        with open(driver.PID_FILE) as f:
            pid = int(f.read())
        self.log.write("last words of the guest\r\n")
        self.log.flush()
        os.kill(pid, signal.SIGUSR1 if how in ("die-exit", "poweroff") else signal.SIGKILL)
        while driver._pid_alive(pid):
            time.sleep(0.01)
        self.ask = "login"
        if how in ("die", "poweroff"):   # (the others still give their status)
            self.c.shutdown(socket.SHUT_RDWR)

    def panic(self):
        self.say(self.PANIC)
        self.ask = "dead"

    def line(self, l):
        if self.ask == "dead":
            return
        if self.ask != "shell":
            self.say("Password: " if self.ask == "login" else "\r\nsh$ ")
            self.ask = "password" if self.ask == "login" else "shell"
            return
        if l:
            self.ran.append(l.split(";")[0])
        if l.startswith("hangup"):
            self.ask = "login"
            return self.say("last words\r\n" + self.LOGIN + "[   12.345678] [FORK] tgid=9\r\n")
        what = l.split(" ")[0]
        if what in ("die-after", "die-exit"):
            self.die(what)
        if self.next and (l or self.next == "early"):
            what, self.next = self.next if self.next != "early" else "crash", ""
        if what == "die":
            return self.die(what)
        if what == "poweroff":
            return self.die("poweroff")
        if what == "panic":
            self.say("case one: PASS\r\n")
            return self.panic()
        if what in ("crash", "reboot"):   # the kernel crashes and starts again
            self.ask = "login"
            return self.say("panic\r\n" + self.BOOT + self.LOGIN)
        m = re.search(r"<<LRC:(\w+):", l)
        self.say((f"out\r\n<<LRC:{m[1]}:0>>\r\n" if m else "") + "sh$ ")
        if what in ("later", "oops"):   # after the status: a process left behind hangs up the console, or the kernel crashes
            self.ask = "login"
            self.say(("panic\r\n" + self.BOOT if what == "oops" else "") + self.LOGIN)
        elif what == "stands":   # the same, but the kernel does not start again
            self.panic()
        elif what == "/bin/kexec":   # another kernel, and somebody has logged in there
            self.say(self.BOOT + "sh$ ")
        elif what in ("next-crash", "next-oops", "next-early", "next-die", "next-panic", "next-stands"):   # the next line, a query of the harness, meets it
            self.next = what[5:]

    def close(self):
        self.srv.close()
        self.log.close()
        for f in (driver.SERIAL_SOCK, driver.SERIAL_LOG, driver.SERIAL_FULL_LOG):
            with contextlib.suppress(FileNotFoundError):
                os.unlink(f)


@contextlib.contextmanager
def _guest():
    old = {n: getattr(driver, n) for n in PATHS}
    for n, p in PATHS.items():
        setattr(driver, n, p)
    g = _Guest()
    try:
        yield g
    finally:
        g.close()
        for n, p in old.items():
            setattr(driver, n, p)


driver.LOGIN_QUIET = 0.5   # the fake guest answers at once
_LIMIT = 600   # seconds a command may take. The guest needs none, so half of it says that somebody waited for the limit, on a busy machine too.
with contextlib.redirect_stdout(io.StringIO()), _guest() as _g:
    runtests.console_is_ours()
    _lost, _r = [], []
    for _c in ("hangup one", "echo two", "later three", "echo four", "crash five", "echo six", "oops seven", "echo eight", "later nine", "echo ten"):
        _r.append(runtests.guest_run(_c, _LIMIT, None, 0.2, lambda how: _lost.append((how, _c))))
check("a_hangup_fails_the_command", _r[0]["rc"] is None and _r[0]["status"] == "hangup" and "last words" in _r[0]["output"]
      and "logged in again: yes" in _r[0]["output"])
check("a_crash_during_a_command_is_a_reboot", _r[4]["rc"] is None and _r[4]["status"] == "reboot" and "booted again" in _r[4]["output"])
check("the_next_commands_have_a_shell", [(x["rc"], x["status"]) for x in _r[1:4] + _r[5:]] == [(0, "ok")] * 8)
check("a_console_lost_between_commands_is_told", _lost == [("hangup", "echo four"), ("reboot", "echo eight"), ("hangup", "echo ten")])
check("every_command_ran_once", [x.split()[-1] for x in _g.ran] == "one two three four five six seven eight nine ten".split())
check("no_time_limit_was_waited_for", max(x["secs"] for x in _r) < _LIMIT / 2)


# `driver.py` with a start that needs no QEMU: a process with a monitor that knows `quit`, and the guest above behind the console.
_FAKE_DRV = """
import os, subprocess, sys
sys.path.insert(0, HERE)
import driver
QEMU = '''
import os, signal, socket, sys
signal.signal(signal.SIGUSR1, lambda *a: os._exit(0))
s = socket.socket(socket.AF_UNIX)
s.bind(sys.argv[1])
s.listen(1)
while True:
    c = s.accept()[0]
    c.sendall(b"(qemu) ")
    if b"quit" in c.recv(100):
        os._exit(0)
'''
if sys.argv[1] == "stop":   # (the real one also takes away the console's socket, which is the test's own here)
    pid = driver._qemu_pid()
    if pid is not None:
        os.kill(pid, 9)
        os.unlink(driver.PID_FILE)
    sys.exit(0)
if sys.argv[1] != "start":
    os.execv(sys.executable, [sys.executable, os.path.join(HERE, "driver.py")] + sys.argv[1:])
if os.path.exists(driver.MONITOR_SOCK):
    os.unlink(driver.MONITOR_SOCK)
open(driver.SERIAL_FULL_LOG, "w").close()
with open(driver.QEMU_STDERR_LOG, "wb") as err:
    p = subprocess.Popen([sys.executable, "-c", QEMU, driver.MONITOR_SOCK], stdout=err, stderr=err)
with open(driver.PID_FILE, "w") as f:
    f.write(str(p.pid))
"""


def _whole_run(*cmds):
    """runtests.main() with this guest as its VM: the exit status, the rows of the summary, what it printed."""
    tmp = tempfile.mkdtemp(prefix="harness-lost-")
    env, saved = dict(os.environ), [(o, n, getattr(o, n)) for o, n in (
        (runtests, "DRV"), (runtests, "set_cmdline"), (runtests, "record_durations"), (runtests, "STATE_SCRIPT"), (driver, "claim_run_id"))]
    img, drv = os.path.join(tmp, "no-image.img"), os.path.join(tmp, "drv.py")
    with open(img, "wb") as f:
        f.write(bytes(4096))
    with open(drv, "w") as f:
        f.write(f"HERE = {HERE!r}\n" + _FAKE_DRV)
    os.environ.update(FFSESSION_OUT=tmp, RUNTESTS_FLAKE_LEDGER=os.path.join(tmp, "flake.tsv"), LEANDROS_DISK_IMAGE=img, RUNTESTS_SHARDS="1",
                      RUNTESTS_RETRY_FAILED="0")
    try:
        with contextlib.redirect_stdout(io.StringIO()) as said, _guest() as g:
            g.ask = "login"
            runtests.DRV = drv
            runtests.STATE_SCRIPT = ":"   # (a long line goes through a file, which this guest has not)
            runtests.set_cmdline = lambda *a: None
            runtests.record_durations = lambda *a: None
            driver.claim_run_id = lambda *a: None
            rc = runtests.main(["x86_64", "lost", "--timeout", str(_LIMIT), *cmds])
        with open(os.path.join(tmp, "tests-lost", "summary.json")) as f:
            rows = json.load(f)["runs"][0]["results"]
        _whole_run.secs = max(r["secs"] or 0 for r in rows)
        return rc, [(r["cmd"], r["rc"], r["fails"]) for r in rows], said.getvalue()
    finally:
        for o, n, f in saved:
            setattr(o, n, f)
        os.environ.clear()
        os.environ.update(env)
        shutil.rmtree(tmp, ignore_errors=True)


_reboot, _hangup = ("console-hangup", 1, ["console_reboot"]), ("console-hangup", 1, ["console_hangup"])
_ok = lambda c: (c, 0, [])
_rc, _rows, _ = _whole_run("echo one", "echo two")
check("a_quiet_run_passes", (_rc, _rows) == (0, [_ok("echo one"), _ok("echo two")]))
_rc, _rows, _out = _whole_run("oops one", "echo two", "later three")
check("a_crash_between_commands_fails_the_run", (_rc, _rows) == (1, [_ok("oops one"), _reboot, _ok("echo two"), _ok("later three"), _hangup]))
check("the_failure_names_the_command_before_it", "=== console guard: FAIL the guest has booted again (after oops one)" in _out)
_rc, _rows, _ = _whole_run("next-crash one", "echo two")
check("a_crash_in_the_guard_query_fails_the_run", (_rc, _rows) == (1, [_ok("next-crash one"), _reboot, _ok("echo two")]))
_rc, _rows, _ = _whole_run("next-early one", "echo two")
check("a_crash_before_a_line_is_typed_fails_the_run", (_rc, _rows) == (1, [_ok("next-early one"), _reboot, _ok("echo two")]))
_rc, _rows, _ = _whole_run("echo one", "next-oops two")
check("a_crash_after_the_last_query_fails_the_run", (_rc, _rows) == (1, [_ok("echo one"), _ok("next-oops two"), _reboot]))
_rc, _rows, _ = _whole_run("next-oops one", "echo two")
check("a_crash_before_the_next_command_fails_the_run", (_rc, _rows) == (1, [_ok("next-oops one"), _reboot, _ok("echo two")]))

# The kernel panics and stands still: no status, no login. Nobody may wait for the time limit, and the command,
# or the one before the panic, fails with the report's first lines.
_stood = ("console-hangup", 1, ["console_panic"])
_rc, _rows, _out = _whole_run("panic one", "echo two")
check("a_panic_ends_the_command_at_once", (_rc, _rows) == (1, [("panic one", None, ["kernel_panic"]), _ok("echo two")]) and _whole_run.secs < _LIMIT / 2)
check("a_panic_has_its_own_status_and_first_lines", re.search(r"=== panic one: RC=\? \[panic, ", _out) and "timeout" not in _out.split("panic one", 1)[1]
      and "    | --- KERNEL PANIC ---\n    | *** KERNEL EXCEPTION ***\n    | Vector=0x000000000000000D\n" in _out)
for _c, _after in (("stands one", "after a command"), ("next-stands one", "after the last query"), ("next-panic one", "in the guard query")):
    _rc, _rows, _out = _whole_run(_c, "echo two")
    check("a_panic_" + _after.replace(" ", "_") + "_fails_the_run", (_rc, _rows) == (1, [_ok(_c), _stood, _ok("echo two")])
          and f"the kernel panicked (after {_c})\n    | --- KERNEL PANIC ---\n" in _out)
_rc, _rows, _ = _whole_run("echo one", "stands two")
check("a_panic_after_the_last_command_fails_the_run", (_rc, _rows) == (1, [_ok("echo one"), _ok("stands two"), _stood]))
check("a_saved_log_with_a_panic_is_no_panic", driver.panic_at(b"\r\n[   12.345678] --- KERNEL PANIC ---\r\nx") < 0 and driver.panic_at(b"see --- KERNEL PANIC ---\n") < 0
      and driver.panic_at(b"x\r\n\r\n--- KERNEL PANIC ---\r\n") == 5)

# QEMU itself is gone, and nobody stopped it.
_linux = sys.platform.startswith("linux")   # elsewhere the exit code stays unknown
_killed = ("qemu-ended", 1, ["qemu_signal_9" if _linux else "qemu_ended"])
_quit = ("qemu-ended", 1, ["qemu_exit_0" if _linux else "qemu_ended"])
_rc, _rows, _out = _whole_run("die-after one", "echo two")
check("a_dead_qemu_fails_the_run_and_the_rest_still_runs", (_rc, _rows) == (1, [_ok("die-after one"), _killed, _ok("echo two")]))
check("the_failure_names_the_end_and_the_last_lines", "ended by itself" + (", signal 9" if _linux else "") in _out
      and "(after die-after one)" in _out and "    | last words of the guest" in _out)
_rc, _rows, _ = _whole_run("echo one", "die-exit two")
check("a_qemu_that_ends_after_the_last_command_fails_the_run", (_rc, _rows) == (1, [_ok("echo one"), _ok("die-exit two"), _quit]))
_rc, _rows, _ = _whole_run("next-die one", "echo two")
check("a_qemu_that_ends_in_the_guard_query_fails_the_run", (_rc, _rows) == (1, [_ok("next-die one"), _killed, _ok("echo two")]))
_rc, _rows, _ = _whole_run("poweroff", "echo two")
check("a_power_off_on_purpose_is_no_such_failure", [r[0] for r in _rows] == ["poweroff", "echo two"] and _rows[1] == _ok("echo two"))
_rc, _rows, _ = _whole_run("reboot", "echo two")
check("a_reboot_on_purpose_is_no_such_failure", [r[0] for r in _rows] == ["reboot", "echo two"] and _rows[1] == _ok("echo two"))
_rc, _rows, _ = _whole_run("/bin/kexec -e", "echo two")
check("a_kexec_on_purpose_is_no_failure", (_rc, _rows) == (0, [_ok("/bin/kexec -e"), _ok("echo two")]))
check("what_ends_the_guest_on_purpose", all(map(runtests.ends_guest, ("poweroff", "/sbin/reboot -f", "/bin/kexec -e", "host:kexecfdttest.py")))
      and not any(map(runtests.ends_guest, ("/bin/sh -c 'kexec -l x; kexec -u'", "/bin/kexectest", "echo reboot", "host:sshsmoke.py"))))
_kexecs = {c.split()[0][5:] for l in runtests.SUITES.values() for c in l if c.startswith("host:") and not runtests.self_boots(c)
           and re.search(r"--kexec-exec|pi-serial-kexec", open(os.path.join(HERE, c.split()[0][5:]), encoding="utf-8").read())}
check("tests_that_kexec_in_the_shared_vm_are_known", _kexecs == runtests.KEXECS_SHARED_VM)
check("a_program_that_asks_for_a_login_is_no_hangup", not driver._at_login(b"\r\nout\r\nlogin: ") and not driver._at_login(b"\nLeandrOS\n\nlogin: root\n"))

# scripts/pi-serial-push.py --cmd: the shell's escape sequences do not stick to the output, wherever the line feed is.
_spec = importlib.util.spec_from_file_location("pi_serial_push", os.path.join(HERE, "../../../scripts/pi-serial-push.py"))
_push = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_push)


class _Port:
    mark = staticmethod(lambda: 0)
    write = staticmethod(lambda d: None)

    def __init__(self, buf):
        self.buf = bytearray(buf)

    def wait(self, pat, start, timeout):
        return re.compile(pat, re.S).search(self.buf, start)


_echo = b"\x1b[?2004h\x1b[0m\x1b[29;1H\x1b[J\x1b[39mbrush-0.5# grep -c x f; echo \"@DO\"\"NE$?.\""
check("serial_push_output_has_no_escapes", [_push.shell(_Port(_echo + x + b"4\r\n@DONE0."), "") for x in (b"\r\n\x1b[?2004l", b"\x1b[?2004l\r\n")] == [(0, "4\r\n")] * 2)

# A big file goes packed and is the same after it; without an unpacker over there, or with one that fails, no wrong file passes.
def _push_big(size, gz=True, spoil=False):
    sent = []
    with tempfile.TemporaryDirectory() as d, contextlib.redirect_stderr(io.StringIO()):
        src, dst = os.path.join(d, "src"), os.path.join(d, "dst")
        with open(src, "wb") as f:
            f.write(b"kernel " * (size // 7))

        def push(port, local, remote, rb):
            sent.append(os.path.getsize(local))
            shutil.copyfile(local, remote)

        def shell(port, cmd, timeout=0):
            cmd = cmd.replace("serrx -s ", "sum ")
            if spoil:
                cmd = cmd.replace(".part &&", ".part && echo x >> " + dst + ".part &&", 1)
            r = subprocess.run(["bash", "-c", 'sum() { echo "@SHA$(sha256sum < $1 | cut -c1-64)."; }; ' + ("" if gz else "gzip() { false; }; ") + cmd],
                               capture_output=True, text=True, errors="replace")
            return r.returncode, r.stdout
        with mock.patch.object(_push, "push", push), mock.patch.object(_push, "shell", shell):
            try:
                _push.push_file(None, src, dst, "serrx")
            except SystemExit:
                return "refused"
        with open(src, "rb") as a, open(dst, "rb") as b:
            return a.read() == b.read() and os.listdir(d).__len__() == 2 and sent[0] < size // 2


check("serial_push_packs_a_big_file", [_push_big(700_000), _push_big(700), _push_big(700_000, gz=False), _push_big(700_000, spoil=True)] == [True, False, False, "refused"])

# usbunplugtest: only what lies between the unplugging and the reader's error counts as a stall of the root disk.
import usbunplugtest
check("unplug_limit_follows_the_root_disk", [usbunplugtest.stall(y, 100.0, 109.0) for y in (
    "99.50 99.60\r\n101.00 108.50\r\n", "90.00 104.00\n105.00 105.10\n", "108.00 140.00\n", "50.00 60.00\nRC=0 secs=0.5\n", "")] == [7.5, 4.0, 1.0, 0.0, 0.0])
# The guest's clock is read before the answer is here: the sample with the least delay is taken, and one without a clock is none.
with mock.patch.object(usbunplugtest, "sh", side_effect=["48.00 9.00\r\n", "", "49.50 9.00\r\n"]), mock.patch.object(usbunplugtest.time, "time", return_value=1000.0):
    check("unplug_guest_clock", usbunplugtest.guest_clock() == -950.5)

# A long test in parts (SPLIT_PARTS): together the parts are the whole test, each case once, and no list has only some of them
# (but for a suite that is one part and nothing else).
def _cases(script, name="CASES"):
    """CASES of a test, read without importing it."""
    for n in ast.parse(open(os.path.join(HERE, script), encoding="utf-8").read()).body:
        if isinstance(n, ast.Assign) and [getattr(t, "id", "") for t in n.targets] == [name]:
            return ast.literal_eval(n.value)


for _s in ("stoplocktest.py", "espresettest.py", "usbunplugtest.py"):
    _got = [x for c in runtests.PARTS["host:" + _s] for x in c.split()[-1].split(",")]
    check(f"the_parts_of_{_s[:-3]}_are_all_its_cases", len(_got) > 1 and sorted(_got) == sorted(_cases(_s)))
_got = [c.split()[-1] for c in runtests.PARTS["host:hostcratetest.py"]]
check("the_parts_of_hostcratetest_are_all_crates", _got == [f"{i + 1}/{len(_got)}" for i in range(len(_got))])
_got = {f"host:hostcratetest.py {c}" for c in _cases("hostcratetest.py", "SLOW")}
check("the_slow_crates_have_commands_of_their_own", _got and all(_got <= set(runtests.SUITES[s]) for s in ("regress", "hostcrate")))
for _whole, _parts in runtests.PARTS.items():
    _bad = [n for n, l in runtests.SUITES.items() if len(set(l)) > 1 and (k := [l.count(p) for p in _parts]) != [0] * len(k) and (k != [1] * len(k) or _whole in l)]
    check(f"no_list_loses_a_part_of_{_whole[5:-3]}", not _bad and any(_parts[0] in l for l in runtests.SUITES.values()))
check("every_part_is_in_the_full_run", {p for w in ("stoplocktest", "espresettest", "usbunplugtest", "hostcratetest") for p in runtests.PARTS[f"host:{w}.py"]}
      <= set(runtests.SUITES["regress"]) | set(runtests.SUITES["alonenight"]))

check("the_parts_of_usbfstest_are_all_its_cases", sorted(x for c in runtests.SUITES["usbfs"] for x in c.split()[-1].split(",")) == sorted(_cases("usbfstest.py", "PARTS")))


# A part that QEMU cannot run here is a skip, no pass; on an x86_64 host, whose QEMU has everything, it is a failure.
def _part(cmd, machine, text):
    with tempfile.TemporaryDirectory() as d:
        with open(os.path.join(d, cmd.split()[0][len("host:"):]), "w") as f:
            f.write(f"print({text!r})\n")
        with mock.patch.object(runtests, "HERE", d), mock.patch.object(runtests.platform, "machine", lambda: machine):
            r = runtests.host_run(cmd, 60, "aarch64")
        return r["rc"], r["status"]


for _c in runtests.HOST_NEEDS_QEMU:
    _t = _c.split()[0][len("host:"):-3]
    _s = f"{_t}: SKIP (not here)"
    check(f"a_skipped_part_of_{_t}_is_no_pass", (_part(_c, "arm64", _s), _part(_c, "aarch64", _s), _part(_c, "x86_64", _s)[0]) == ((0, "skip"), (0, "skip"), 1)
          and _part(_c, "aarch64", "PASS") == _part(_c, "x86_64", "PASS") == (0, "ok") and any(_c in l for l in runtests.SUITES.values()))

# The full build test on a machine that cannot build an image: a skip that names what is missing, on every machine; the short form
# never is one. The real script runs, with nothing beside it.
_F = "host:fastbuildtest.py --full"
_t = "fastbuildtest: SKIP (x)"
check("a_skipped_full_build_is_no_pass", [_part(_F, m, _t) for m in ("arm64", "x86_64")] == [(0, "skip")] * 2
      and _part(_F, "x86_64", "PASS x") == _part("host:fastbuildtest.py", "x86_64", _t) == (0, "ok"))
import fastbuildtest
with tempfile.TemporaryDirectory() as _d, mock.patch.object(fastbuildtest, "SRC", f"{_d}/tree"):
    _env = {"LEANDROS_ARTIFACTS": f"{_d}/art", "LEANDROS_BRUSH_DIR": f"{_d}/pin", "DYN_S3": ""}
    with mock.patch.dict(os.environ, _env):
        _all = len(fastbuildtest.lacking("x86_64"))
        for _p in ("crossterm", "coreutils", "pin", "art/m3-gl-stack/sysroot-x86_64"):
            os.makedirs(f"{_d}/{_p}")
        _one = fastbuildtest.lacking("aarch64")
        check("full_build_test_names_what_is_missing", _all == 4 and fastbuildtest.lacking("x86_64") == [] and len(_one) == 1 and "sysroot-aarch64" in _one[0])

# The suite mnt asks for the filesystem types the kernel was built with. The real command runs on made-up files.
def _mnt_ok(config, listed, alias=""):
    with tempfile.TemporaryDirectory() as d:
        os.makedirs(f"{d}/target/kconfig-x86_64")
        os.makedirs(f"{d}/lib/modules/1")
        for name, text in (("filesystems", "nodev\ttmpfs\n" + "".join(f"\t{t}\n" for t in listed.split())), ("lib/modules/1/modules.alias", alias)) + (
                (("target/kconfig-x86_64/.config", config),) if config is not None else ()):
            with open(f"{d}/{name}", "w") as f:
                f.write(text)
        root, driver.REPO_ROOT = driver.REPO_ROOT, d
        try:
            cmd = runtests.filesystems_as_built(runtests.SUITES["mnt"], "x86_64")[-1]
        finally:
            driver.REPO_ROOT = root
        return subprocess.run(["sh", "-c", cmd.replace("/proc/filesystems", f"{d}/filesystems").replace("/lib/modules", f"{d}/lib/modules")]).returncode == 0


_Y, _M = "CONFIG_XFS_FS=y\nCONFIG_EXT4_FS=y\n", "CONFIG_XFS_FS=m\nCONFIG_EXT4_FS=m\n"
_NO = "CONFIG_XFS_FS=y\n# CONFIG_EXT4_FS is not set\n"
check("mnt_ext2_built_in_is_listed", all(_mnt_ok(c, "xfs ext4 ext3 ext2") and not _mnt_ok(c, "xfs") for c in (_Y, None)))
check("mnt_ext2_not_built_is_not_listed", _mnt_ok(_NO, "xfs") and not _mnt_ok(_NO, "xfs ext4 ext3 ext2"))
check("mnt_modules_are_listed_or_have_an_alias", _mnt_ok(_M, "", "fs xfs xfs\nfs ext2 ext4\n") and _mnt_ok(_M, "xfs ext2") and not _mnt_ok(_M, "", "fs xfs xfs\n")
      and not _mnt_ok(_M, "", "fs ext2 ext4\n"))
check("mnt_an_unknown_type_is_not_listed", not _mnt_ok(_Y, "xfs ext2 nosuchfs"))

def _nfs(config):
    """not_built() for the commands of the suite nfs with this .config (None: there is none)."""
    with tempfile.TemporaryDirectory() as d:
        os.makedirs(f"{d}/target/kconfig-x86_64")
        if config is not None:
            with open(f"{d}/target/kconfig-x86_64/.config", "w") as f:
                f.write(config)
        root, driver.REPO_ROOT = driver.REPO_ROOT, d
        try:
            return [runtests.not_built(c, "x86_64") for c in runtests.SUITES["nfs"]]
        finally:
            driver.REPO_ROOT = root


check("tests_of_an_option_that_is_off_are_skipped_and_say_how", all(x and x.startswith("SKIP ") and "--suite nfs --kcfg nfs" in x for x in _nfs("# CONFIG_NFS_FS is not set\n")))
check("tests_of_an_option_that_is_on_run", _nfs("CONFIG_NFS_FS=y\n") == _nfs(None) == [None, None] and runtests.not_built("/bin/memtest", "x86_64") is None)
import nfsservertest  # noqa: E402

_ch = [p for l in nfsservertest.SERVER.splitlines() for p in l.split(";") if "/channel" in p]
check("the_nfs_servers_tables_get_whole_lines", len(_ch) == 3 and all(re.match(r"\s*(do )?echo ", p) for p in _ch) and "'all 1 \\x00000000 '" in nfsservertest.SERVER)
# No suite is run by nobody: it is in regress, in alonenight, or in one of the tables KCFG and BY_HAND, which say why not.
# The vdec-test nodes come from a boot option: whatever lists a command that uses them gets it (alonefast and alonenew did not).
check("vdectest_gets_its_boot_option",
      all(runtests.needs_vdec_test(runtests.SUITES[s]) for s in ("alonefast", "alonenew", "vdec", "v4l2comp"))
      and not runtests.needs_vdec_test(["/bin/camtest --probe", "/bin/true"]))


def _gate(arch, kvm, *args):
    """(status, output) of the kvmgate suite for a kernel with CONFIG_KVM=`kvm`; nothing boots."""
    real, out = runtests.kernel_cfg, io.StringIO()
    runtests.kernel_cfg = lambda a, sym: kvm
    try:
        with contextlib.redirect_stdout(out):
            rc = runtests.main([arch, "harness-gate", "--suite", "kvmgate", *args], _claimed=True)
    finally:
        runtests.kernel_cfg = real
    return rc, out.getvalue()


check("kvmgate_lists_with_any_kernel", all(_gate(a, k, "--list") == (0, "kvmgate\n") for a in ("aarch64", "x86_64") for k in ("y", "m", None)))
_rc, _out = _gate("aarch64", "m")
check("kvmgate_is_not_applicable_to_a_kvm_module", _rc == 0 and "=== kvmgate: RC=0 [skip" in _out and "not applicable: " in _out)
_rc, _out = _gate("aarch64", None)
check("kvmgate_without_kvm_fails", _rc == 1 and "=== kvmgate: RC=1 [fail" in _out)


def _renderer(devices, displays="egl-headless", nodes=("/dev/dri/renderD128",), rc=0):
    """gpu_renderer_missing() for a QEMU and a host that look like this."""
    def run(argv, **kw):
        return subprocess.CompletedProcess(argv, rc, devices if "-device" in argv else displays, "")
    with mock.patch.object(runtests.subprocess, "run", run), mock.patch.object(runtests.glob, "glob", lambda p: list(nodes)), \
            mock.patch.object(runtests.sys, "platform", "linux"):
        return runtests.gpu_renderer_missing("x86_64")


_gl = 'name "virtio-vga-gl", bus PCI\n'
check("a_host_with_a_renderer_runs_gpuprobe", _renderer(_gl) is None)
check("no_renderer_is_told_with_its_reason",
      "virtio-vga-gl" in _renderer('name "virtio-vga", bus PCI\n') and "egl-headless" in _renderer(_gl, "none")
      and "render node" in _renderer(_gl, nodes=()))
check("a_qemu_that_does_not_answer_is_no_proof", _renderer("", rc=1) is None)


def _nowhere():
    own = runtests.own_boot()
    return [s for s in runtests.SUITES if not runtests.where(s, own)]


def _with(suites, table=None):
    """What _nowhere() says with these suites (and entries of BY_HAND) as well."""
    runtests.SUITES.update(suites)
    runtests.BY_HAND.update(table or {})
    try:
        return _nowhere()
    finally:
        for s in suites:
            del runtests.SUITES[s]
        for s in table or {}:
            del runtests.BY_HAND[s]


_left = _nowhere()
check("every_suite_is_run_or_says_why_not" + ("" if not _left else ": " + " ".join(_left)), not _left)
check("a_new_suite_in_no_list_is_noticed", _with({"new1": ["/bin/newtest"], "new2": ["/bin/newtest", "/bin/memtest"], "new3": ["/bin/memtest"]}) == _left + ["new1", "new2"]
      and _with({"new1": ["/bin/newtest"]}, {"new1": "a reason"}) == _left)
# FleetCI runs the suites of main one by one, as maintests.py says: every command of the nightly run is in one of them.
import maintests  # noqa: E402


def _lost():
    """Commands of alonenight that no single suite runs, on its architecture and with its boot options."""
    opts = {s: o for o, l in maintests.options({"tcg": ["m"], "svm": ["m"]}) for s in l}
    regress, own, lost = set(runtests.SUITES["regress"]), runtests.own_boot(), []
    run = {s for s, l in runtests.SUITES.items() if "leave_out" not in opts.get(s, {}) and set(l) - regress}
    for c in runtests.ALONENIGHT:
        m = re.fullmatch(r"host:suite(?:test|x86|a64)\.py ([\w-]+)", c)
        if not (any(c in runtests.SUITES[s] for s in run) or (m and (m.group(1) in run or m.group(1) not in own and set(runtests.SUITES[m.group(1)]) <= regress))):
            lost.append(c)
    return lost


_left = _lost()
check("scheduled_runs_have_every_nightly_command" + ("" if not _left else f": {_left}"), not _left)
runtests.ALONENIGHT.append("/bin/newtest")
check("a_command_only_in_a_collection_is_noticed", _lost() == _left + ["/bin/newtest"])
runtests.ALONENIGHT.remove("/bin/newtest")
_all = [s for _, l in maintests.options({}) for s in l]
check("scheduled_runs_name_a_suite_once", len(_all) == len(set(_all)) and set(_all) <= set(runtests.SUITES))
check("scheduled_runs_leave_out_what_no_machine_offers", all("leave_out" in o for o, l in maintests.options({}) if {"kvm", "kvmx86"} & set(l)))
# What a command leaves behind is named, by the script the guest runs (here with this machine's /proc).
_sh = subprocess.run(["sh", "-c", runtests.STATE_SCRIPT], capture_output=True, text=True, errors="replace").stdout if os.path.exists("/proc/mounts") else "+mount / f2fs\n+process (init)\n"
_was = runtests.guest_state(_sh)
check("state_script_reads_mounts_and_processes", bool(_was) and "'" not in runtests.STATE_SCRIPT)
check("state_script_names_no_kernel_threads", bool(_was) and not any(k.startswith(("process (kthreadd)", "process (ksoftirqd", "process (kworker")) for k in _was))
_now = runtests.guest_state(_sh + "+mount /tmp/a/s\\040p tmpfs\r\n+process (sleep)\n")
check("what_a_command_leaves_is_named", runtests.left_behind(_was, _was) == [] and {"mount /tmp/a/s\\040p tmpfs", "process (sleep)"} == {x.split(" (x")[0] for x in runtests.left_behind(_was, _now)}
      and runtests.left_behind(_now, _was) == ["gone: mount /tmp/a/s\\040p tmpfs"] and runtests.left_behind(_was, None) == [] and runtests.guest_state("x\n") is None)
_own = runtests.own_boot()
check("suites_with_boot_options_are_known", {"aio", "uring", "memcg", "tmplazy", "oomfail", "straysweep", "vrr", "sysfs", "el2boot", "oomtest", "kvmvhe", "uvc"} <= _own
      and not {"regress", "mnt", "mountopt", "vt"} & _own)
_std = set(runtests.SUITES["regress"]) | set(runtests.ALONENIGHT)
# FleetCI has no guest with a hardware renderer: such a command could only skip itself, and that ends a run without a verdict.
_flat = {c for x in _std for c in (runtests.SUITES.get(x.split()[1], ()) if re.match(r"host:suite(test|x86|a64)\.py ", x) else (x,))}
check("nothing_in_the_standard_runs_needs_a_hardware_renderer", "/bin/pidwraptest" in _flat and not _flat & runtests.GPU_ONLY_CMDS)
_bad = [s for s in runtests.KCFG if runtests.alone(s) in _std or set(runtests.SUITES[s]) & _std]
check("no_list_of_the_standard_kernel_has_a_suite_for_another" + ("" if not _bad else ": " + " ".join(_bad)), not _bad)
# A fragment (configs/<name>.config) or a whole configuration (configs/<name>_defconfig, build-all.sh --kconfig).
check("the_other_kernels_have_a_config", all(any(os.path.exists(os.path.join(HERE, f"../../../configs/{k}{e}")) for e in (".config", "_defconfig"))
                                             for k in runtests.KCFG.values()))
_told = set(runtests.KCFG) | set(runtests.BY_HAND) | {c.split()[1] for c in _std if re.match(r"host:suite(test|x86|a64)\.py ", c)}
_one = {"stepaudittest.py": "x86_64", "vmmovetest.py": "x86_64", "batlowtest.py": "x86_64", "s3gstest.py": "x86_64", "suitex86.py nitrox86": "x86_64", "suitex86.py nitrolevel": "x86_64",
        "suitex86.py cpuidlepoll": "x86_64", "suitex86.py cpuidleteo": "x86_64", "suitea64.py el2boot": "aarch64",
        "suitea64.py a64root0": "aarch64", "suitea64.py a64asid": "aarch64",
        "userroottest.py 0": "aarch64", "userroottest.py 1": "aarch64", "userroottest.py asid": "aarch64"}
check("tests_of_one_architecture_say_so", all("host:" + c in _std and runtests.HOST_ARCH_ONLY.get(c.split()[0]) == a and
      f"{a} only" in runtests.host_run("host:" + c, 5, {"x86_64": "aarch64", "aarch64": "x86_64"}[a])["output"] for c, a in _one.items()))
import suitetest
_rcs, _skips = [], types.SimpleNamespace(stdout=["SKIP x: no\n"], wait=lambda: 0, poll=lambda: 0)
for _s, _a in (("el2boot", "aarch64"), ("nitrolevel", "x86_64"), ("vrr", "x86_64")):
    with contextlib.redirect_stdout(io.StringIO()), mock.patch.dict(os.environ, {"LEANDROS_TEST_ARCH": _a}), \
            mock.patch.object(suitetest.signal, "signal"), mock.patch.object(suitetest.subprocess, "Popen", return_value=_skips):
        _rcs.append(suitetest.main([_s]))
check("on_the_right_architecture_they_cannot_skip", _rcs == [1, 1, 0])
check("a_suite_of_one_architecture_is_left_out_of_the_other", not [c for c in _std if c.startswith("host:suite") and not c.startswith(runtests.alone(c.split()[1]))]
      and [runtests.HOST_ARCH_ONLY.get(runtests.alone(s).split()[0][5:]) for s in ("nitrox86", "el2boot", "cdev")] == ["x86_64", "aarch64", None])
check("the_tables_name_suites_that_exist", _told <= set(runtests.SUITES) and not set(runtests.KCFG) & set(runtests.BY_HAND) and all(runtests.BY_HAND.values()))
_dup = [c[:60] for l in (runtests.SUITES["regress"], runtests.ALONENIGHT) for c in set(l) if l.count(c) > 1]
check("no_command_is_in_regress_or_alonenight_twice", not _dup)
# The suite mnttree boots with the value of vfs.mnttree that is not the kernel's default.
with open(os.path.join(HERE, "../../../servers/vfs/src/mnt.rs")) as _f:
    _tree = re.search(r"static FIRST_TREE: .*AtomicBool::new\((true|false)\)", _f.read())
check("mnttree_boots_with_the_value_that_is_not_the_default", bool(_tree) and runtests.MNTTREE_DEFAULT == (_tree[1] == "true")
      and all(c.endswith(f" --cmdline vfs.mnttree={1 - runtests.MNTTREE_DEFAULT}") for c in runtests.SUITES["mnttree"]))
# So does the suite memfdmemfs with memfd.memfs=.
with open(os.path.join(HERE, "../../../servers/memfs/src/lib.rs")) as _f:
    _memfd = re.search(r"static MEMFD_ON: .*AtomicBool::new\((true|false)\)", _f.read())
with open(os.path.join(HERE, "runtests.py")) as _f:
    _boots = '("memfdmemfs", f"memfd.memfs={1 - MEMFD_MEMFS_DEFAULT}")' in _f.read()
check("memfdmemfs_boots_with_the_value_that_is_not_the_default", bool(_memfd) and runtests.MEMFD_MEMFS_DEFAULT == (_memfd[1] == "true") and _boots)
# A program that only prints its usage without arguments (exit status 2) is no test.
check("fpostest_has_a_directory", not [s for s, l in runtests.SUITES.items() if any(re.search(r"/bin/fpostest\s*($|[;&|])", c) for c in l)])
# A run with lockdep=1: the option goes with every suite, and what the checker prints fails the run (it is only a line on the console).
check("lockdep_is_taken_out_of_the_cmdline", [runtests.split_lockdep(x) for x in (None, "a=1", "lockdep=1", "a=1 lockdep=1 b")] ==
      [(None, None), ("a=1", None), (None, "lockdep=1"), ("a=1 b", "lockdep=1")])
_seen = set()
# A test that sets its own command line (set-image-cmdline.sh) keeps the lockdep= of the run, unless it brings its own.
def _cmdlines(*lines):
    with tempfile.TemporaryDirectory() as d:
        img = os.path.join(d, "t.img"); conf = os.path.join(d, "limine.conf"); off = f"{img}@@{2048 * 512}"
        with open(img, "wb") as f: f.truncate(10 << 20)
        open(conf, "w").write("timeout: 0\n/x\n\tpath: boot():/kernel\n\tcmdline: root=r lockdep=1 a=1\n")
        subprocess.run(["mformat", "-i", off, "-T", "16384", "::"], check=True, capture_output=True)
        subprocess.run(["mcopy", "-o", "-i", off, conf, "::/limine.conf"], check=True, capture_output=True)
        out = []
        for l in lines:
            subprocess.run([os.path.join(HERE, "..", "..", "..", "scripts", "set-image-cmdline.sh"), img, l], check=True, capture_output=True)
            t = subprocess.run(["mtype", "-i", off, "::/limine.conf"], capture_output=True, text=True, errors="replace").stdout
            out.append(next(x.split("cmdline:")[1].strip() for x in t.splitlines() if "cmdline:" in x))
        return out
if shutil.which("mformat") and shutil.which("mcopy") and shutil.which("mtype"):
    check("a_set_cmdline_keeps_the_lockdep_of_the_run", _cmdlines("b=2", "lockdep=0 c=3") == ["root=r b=2 lockdep=1", "root=r lockdep=0 c=3"])
_line = b"[    3.1] [LOCKDEP] lock order inverted: class 0x%x (irqsafe) at a.rs:1 vs b.rs:2\r\n"
_quiet = (b"[LOCKDEP] on (log)\n[LOCKDEP-SELFTEST] lock order inverted: at a.rs:3\n[LOCKDEP] held at irq-exit on cpu 1:\n"
          b"[LOCKDEP]   #0 class 0x10 (plain) acquired at c.rs:4\n[LOCKDEP]   bt: ffffffff80001234 ffffffff80005678\n")
check("lockdep_findings_are_found_once", [runtests.lockdep_findings(x, _seen) for x in (_quiet, _line % 16 + _quiet, _line % 32)] ==
      [[], ["lock order inverted: (irqsafe) at a.rs:1 vs b.rs:2"], []])
# A test that starts VMs of its own: what the checker printed on any of their boots fails it, when the run asked for lockdep.
def _own_vms(body, asked=True, script="fakeownvmtest.py", run_id=None):
    """host_run of a made-up self-booting script. `body` runs in it with LOG (the console log of the VM) and note(), which is what
    `driver.py start` and `stop` do between boots. With `run_id` the script tags its VMs itself, as most such scripts do."""
    with tempfile.TemporaryDirectory() as d:
        _log, _note = os.path.join(d, "serial-full.log"), os.path.join(d, "lockdep.txt")
        with open(os.path.join(d, script), "w") as f:
            tag = f"os.environ['LEANDROS_RUN_ID'] = {run_id!r}\n" if run_id else ""
            f.write("SELF_BOOTS = True\nimport os, sys\nsys.path.insert(0, %r)\n%simport driver\n"
                    "LOG = os.environ['FAKE_LOG']\ndriver.SERIAL_FULL_LOG = LOG\n"
                    "def note(): driver.note_lockdep()\n%s\n" % (HERE, tag, body))
        with mock.patch.object(runtests, "HERE", d), mock.patch.object(runtests, "LOCKDEP_ASKED", asked), \
                mock.patch.object(driver, "SERIAL_FULL_LOG", _log), mock.patch.object(driver, "LOCKDEP_NOTE", _note), \
                mock.patch.dict(os.environ, {"FAKE_LOG": _log}):
            return runtests.host_run("host:" + script, 60, None)
_bad = "[  3.1] [LOCKDEP] lock order inverted: class 0x%x (irqsafe) at a.rs:1 vs b.rs:2\n"
_one = f"open(LOG, 'w').write({_bad % 16!r}); note()"
_two = (f"open(LOG, 'w').write({_bad % 16!r}); note()\nopen(LOG, 'w').write('[ 1.0] booted\\n'); note()\n"
        f"open(LOG, 'w').write({_bad % 32!r}.replace('a.rs:1', 'c.rs:7')); note()")
_r1, _r2, _r3, _r4 = _own_vms(_one), _own_vms(_one, asked=False), _own_vms("open(LOG, 'w').write('[ 1.0] booted\\n'); note()"), _own_vms(_two)
check("a_finding_in_the_own_vm_of_a_test_fails_it", _r1["rc"] == 1 and "FAIL fakeownvmtest.py: the lock checker reported 1" in _r1["output"] and "a.rs:1 vs b.rs:2" in _r1["output"])
check("no_finding_no_failure_and_no_ask_no_guard", (_r2["rc"], _r3["rc"]) == (0, 0) and "lock checker" not in _r2["output"] + _r3["output"])
check("every_boot_of_the_test_is_looked_at", _r4["rc"] == 1 and "reported 2" in _r4["output"] and "c.rs:7" in _r4["output"])
check("a_test_that_tags_its_own_vms_is_seen", _own_vms(_one, run_id="sub")["rc"] == 1)
check("a_test_that_plants_faults_is_left_alone", _own_vms(_one, script="lockdeptest.py")["rc"] == 0)
check("fpostest_gets_more_time_than_the_base_limit", runtests.guest_timeout("mkdir -p /tmp/fpos && /bin/fpostest /tmp/fpos", 300.0, 1.0) == 900.0
      and runtests.guest_timeout("/bin/memtest", 300.0, 2.0) == 300.0 and runtests.guest_timeout("/bin/fpostest", 1000.0, 1.0) == 1000.0)
# fatrotest: a kernel line in the middle of a checksum line does not break it.
import fatrotest
_sha = "0123456789abcdef" * 4
_sp = _sha[:23] + "[   55.123456] fat: some kernel text\r\n" + _sha[23:] + "  ./a b.dat\r\n[   55.2] other\r\n" + _sha[::-1] + "  ./c\r\n"
check("fatrotest_joins_a_line_a_kernel_line_cut_in_two",
      fatrotest.console_text(_sp) == f"{_sha}  ./a b.dat\n{_sha[::-1]}  ./c\n" and fatrotest.console_text("x  [1.5]y\n") == "x  ")
_sum = "lockdep {} classes 9 edges 3 overflow {} edge_full 0 stack_overflow 0 nonnested 0 reports 0\r\n"
check("lockdep_off_and_full_tables_are_seen", [runtests.lockdep_state(x)[0] for x in (_sum.format("log", 0), _sum.format("off", 0), "")] == [True, False, False]
      and "tables full" in runtests.lockdep_state(_sum.format("log", 4))[1] and "tables full" not in runtests.lockdep_state(_sum.format("log", 0))[1])

# sshsmoke: a client that died is started again only when the guest's sshd logged no fault of its own at that time.
import sshsmoke
_log = ("[90] sshd[7]: 1.2.3.4:5: connection process ended abnormally (status 0xb)\n"
        "[101] sshd[7]: 1.2.3.4:6: connection from 1.2.3.4:6\n[101] sshd[7]: net[8]: 1.2.3.4:6: handshake failed: Disconnect\n"
        "[101] sshd[7]: 1.2.3.4:6: connection process ended abnormally (status 0x100)\n"
        "[101] sshd[5]: 1.2.3.4:6: connection process ended abnormally: exit status: 1\n[102] sshd[7]: 1.2.3.4:6: connection closed\n")
_faults = ["[101] sshd[7]: 1.2.3.4:6: connection process ended abnormally (status 0xb)", "[102] sshd[5]: 1.2.3.4:6: connection process ended abnormally: signal: 11 (SIGSEGV)",
           "[103] sshd[7]: net[8]: 1.2.3.4:6: direct-tcpip to 127.0.0.1:2222 failed: Connection refused", "[103] sshd[5]: accept: Bad file descriptor (os error 9)"]
check("sshsmoke_knows_a_fault_of_the_guest", sshsmoke.sshd_faults(_log, 100) == [] and sshsmoke.sshd_faults(_log + "\n".join(_faults), 100) == _faults)

# mamesession --wltrace: the lines about the keyboard's focus are kept, the many others (keys, frames) are not.
with mock.patch.object(sys, "argv", ["mamesession.py", "x86_64", "t"]), tempfile.TemporaryDirectory() as _d, \
        mock.patch.dict(os.environ, {"MAMESESSION_OUT": _d}):
    import mamesession
_keep = ["TRACE cosmic_comp::shell::focus: No previous window, focus fixup", "DEBUG cosmic_comp::shell::focus: Restoring focus to None",
         "[1.2] wl_seat#7.get_keyboard(new id wl_keyboard#9)", "[1.3] -> wl_keyboard#9.enter(4, wl_surface#3, array)",
         "[1.4] zwlr_layer_surface_v1#12.destroy()", "[1.5] xdg_toplevel#8.set_app_id(\"mame\")",
         "WARN smithay::wayland::seat::keyboard: Failed write keymap to client in a tempfile", "[1.6]  -> wl_keyboard@9.keymap(1, 44, 60000)",
         "[1.7]  -> xdg_toplevel@8.configure(0, 0, array)"]
_drop = ["[1.6] -> wl_keyboard#9.key(5, 1, 6, 1)", "[1.7] wl_surface#3.commit()", "[1.8] wl_buffer#5.destroy()"]
check("mamesession_keeps_the_focus_lines", mamesession.focus_trace("\n".join(_drop + _keep + _drop)) == _keep
      and "'" not in mamesession.COMP_WRAP + mamesession.GUEST_FILTER)
# A run without focus says at which step the keyboard was lost.
_way = ["[1.1]  <- wl_seat@7.get_keyboard, (9)", "[1.2]  -> wl_keyboard@9.keymap(1, 44, 60000)", "[1.3]  -> xdg_toplevel@8.configure(0, 0, array)",
        "[1.4]  -> wl_keyboard@9.enter(4, wl_surface@3, array)"]
check("mamesession_says_where_the_keyboard_was_lost",
      [mamesession.lost_at(mamesession.focus_trace("\n".join(_way[:n]))).split(":")[0] for n in range(5)]
      == ["get_keyboard", "keymap", "configure", "enter", "after enter"]
      and "could not hand it over" in mamesession.lost_at(mamesession.focus_trace("\n".join(_way + [_keep[6]]))))
check("mamesession_writes_its_wrapper_in_one_line", "\n" not in mamesession.WRITE_WRAP
      and subprocess.run(["sh", "-c", mamesession.WRITE_WRAP], capture_output=True, text=True, errors="replace").stdout == mamesession.COMP_WRAP)

# The farm runs equal commands of a job once: a repeat suite of host: commands tells them apart (runtests.rounds).
twice = [n for n, cmds in runtests.SUITES.items() if len(h := [c for c in cmds if c.startswith("host:")]) != len(set(h))]
check(f"no_suite_repeats_an_equal_host_command {twice or ''}".rstrip(), not twice)

# Serial lines as a loaded host logs them (driver.full_log_find): a doubled byte, and another CPU's line mixed in (from a failed
# run of reboottest). A line that was never printed is not found.
_mixed = "[Rad-EBoOnOTl]y) powe\nr[-  o f f4:.08 46q27u] [iesPceO=1"
_po = ("[REBOOT] power-off: ", "[POWER] phase 6 final(")
check("serial_line_found_mixed", driver.full_log_find(_mixed, *_po) is not None)
check("serial_line_found_doubled", driver.full_log_split("a [REBOOT] powwer-off: quiesce", _po[0]) == ("a ", "quiesce"))
check("serial_line_found_other_step", driver.full_log_find("[POWER] phase 6 final(psci/acpi)", *_po) is not None)
check("serial_line_not_there", driver.full_log_find("[REBOOT] restart: quiesce=1\n[REBOOT] phase 1 done; next: reset\n"
      "[init] power-off requested by pid 1\n[REBOOT] bus mastering off\n", *_po) is None)
check("short_serial_line_is_exact", driver.full_log_find("log in: ", "login:") is None)
check("serial_line_has", driver.full_log_has(_mixed, *_po) and not driver.full_log_has("log in: ", "login:"))
check("serial_line_counted", driver.full_log_pieces("x [netwatch] armed y [nettwatch] arrmed z", "[netwatch] armed") == ["x ", " y ", " z"]
      and driver.full_log_pieces("none", "[netwatch] armed") == ["none"])
# A test that reads the whole serial log finds a doubled line as well.
import s3guesttest
_s3 = "[PM] suspend\n[TSCSYNC] resume: registered again\nKERNEL PANNIC\n"
check("serial_line_doubled_is_judged", not dict((n, ok) for n, ok, _ in s3guesttest.judge(_s3))["s3_no_panic"])

# A watchdog report counts as a pause of the host only with evidence (hostpause.py); everything else stays a fault.
import hostpause
_T = "[9.1] \n[WDOG] cpu2 took no timer tick for ~3 s (kicked): pid=13 in syscall\n"
_NO, _OVER = "[WDOG]   cpu2 NMI sample: no answer in 2 ms\n", "\n[WDOG] cpu2 ticks again after 3592 ms: pid=13, taken by the host for 746 ms"
def _wdog(s): return tuple(len(x) for x in hostpause.wdog(s))
check("hostpause_forgives_a_cpu_the_host_did_not_run",
      _wdog(_T + _NO + _OVER + "\n") == _wdog(_T + _T + _NO + _NO + _OVER + "\n") == (0, 0, 1)
      and _wdog(_T + "[WDOG]   cpu2 holds FD_TABLES\n" + _OVER + ", executed for 3 ms, host 1\n") == (0, 0, 1) and _wdog("no report") == (0, 0, 0))
_RIP = "[WDOG]   cpu2 NMI sample: kernel RIP=0xffffffff80001234 RSP=0x1 IF=0\n"
_bad = {"the NMI was answered": _T + _RIP + _OVER, "it was answered once": _T + _NO + _T + _RIP + _OVER, "nothing is known": _T + _OVER,
        "the kernel says it ran": _T + _OVER + ", executed for 3500 ms, host 0", "no answer but it ran": _T + _NO + _OVER + ", host 0",
        "a soft lockup": "[WDOG] cpu1 soft lockup: pid=4", "an unknown line": _T + _NO + "[WDOG] cp" + _OVER, "an end without a beginning": _OVER + ", host 1"}
_wrong = [k for k, s in _bad.items() if _wdog(s + "\n")[0] != 1]
check(f"hostpause_keeps_every_other_report_a_fault {_wrong or ''}".rstrip(), not _wrong)
check("hostpause_keeps_a_cpu_that_never_ticks_again_open", _wdog(_T + _NO) == (0, 1, 0) and _wdog(_T + _NO + _OVER.replace("cpu2", "cpu3") + "\n") == (1, 1, 0))

# A QMP greeting that does not come: the error says whether QEMU kept silent, closed the connection or has ended.
def qmp_open(serve, end_qemu=False):
    """(session or None, error, what was printed) of _qmp_open with `serve` as QEMU's QMP server."""
    proc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
    driver._started[proc.pid] = proc
    folder = tempfile.mkdtemp()
    path, pid_file, sock_file = (os.path.join(folder, n) for n in ("q", "pid", "sockpath"))
    for name, text in ((pid_file, str(proc.pid)), (sock_file, path)):
        with open(name, "w") as f:
            f.write(text)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(path)
    srv.listen(1)
    done = threading.Event()

    def run():
        c, _ = srv.accept()
        with c:
            if end_qemu:
                proc.kill()
                proc.wait()
            serve(c)
            if not (end_qemu or serve is closes):
                done.wait(20)
    threading.Thread(target=run, daemon=True).start()
    err = io.StringIO()
    try:
        with contextlib.redirect_stderr(err), mock.patch.multiple(driver, QMP_LATE_S=0.3, QMP_GREETING_S=1.5, PID_FILE=pid_file, QMP_SOCK_FILE=sock_file):
            driver._qmp_open(timeout=1).close()
        return True, "", err.getvalue()
    except SystemExit as e:
        return False, str(e.code), err.getvalue()
    finally:
        done.set()
        srv.close()
        proc.kill()
        proc.wait()
        shutil.rmtree(folder)


def closes(c): pass
def silent(c): pass
def greets(c, wait=0, answer=b'{"return": {}}\n'):
    time.sleep(wait)
    c.sendall(b'{"QMP": {}}\n')
    c.recv(100)
    c.sendall(answer)


check("qmp_greeting", qmp_open(greets) == (True, "", ""))
_r = qmp_open(lambda c: greets(c, 0.8))
check(f"qmp_late_greeting_is_taken_and_told {_r[1]}".rstrip(), _r[0] and "greeting came after" in _r[2] and "QEMU runs" in _r[2])
_r = qmp_open(silent)
check("qmp_silent_server_is_a_timeout", not _r[0] and "no greeting" in _r[1] and "timeout, the connection is open; QEMU runs" in _r[1])
_r = qmp_open(closes)
check("qmp_closed_connection_is_no_timeout", not _r[0] and "the connection was closed; QEMU runs" in _r[1])
_r = qmp_open(closes, end_qemu=True)
check("qmp_says_that_qemu_has_ended", not _r[0] and "the connection was closed; QEMU has ended with exit code -9" in _r[1])
_r = qmp_open(lambda c: greets(c, answer=b""))
check("qmp_says_which_answer_is_missing", not _r[0] and "no answer to qmp_capabilities" in _r[1])

# None of this may touch the files of a VM the caller has running.
if caller:
    check("the_callers_vm_keeps_its_qmp_socket", os.path.exists(f"/tmp/leandros-{caller}-qmp-sockpath") == had_qmp)
sys.exit(1 if fails else 0)
