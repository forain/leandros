#!/usr/bin/env python3
"""harnesstest - harness footguns are handled in code (host-only, no boot).

 * piped output is line-buffered without `python3 -u`
 * host tracing (-d / -trace) gets `-D <log>` automatically
 * stopping and killing a VM: which lost monitor connections are normal, and a QEMU that ended by itself is reported
 * a quoted command with arguments survives runtests parsing and the
   box/regress.sh -> ssh quoting (printf %q round trip)
Usage: harnesstest.py [arch]   (arch ignored)
"""
import contextlib, io, os, re, shutil, signal, socket, subprocess, sys, tempfile, threading, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
# A run id of its own, before driver is imported: this also runs beside a live VM of the caller (suite hostunit), and
# stopping the fake QEMU below must not remove that VM's sockets.
caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-harness{os.getpid()}".lstrip("-")
import driver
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
    """The wait's answer for a guest that prints `lines` one by one, and the seconds it took."""
    a, b = socket.socketpair()
    stop = threading.Event()

    def guest():
        for l in lines:
            if stop.wait(step):
                return
            b.sendall(l.encode())
        stop.wait(20)
    th = threading.Thread(target=guest)
    old = driver._connect_with_retry, driver.SERIAL_LOG, driver._qemu_pid
    driver._connect_with_retry, driver.SERIAL_LOG, driver._qemu_pid = lambda p: a, os.devnull, lambda: 1
    t0 = time.time()
    try:
        th.start()
        return driver._read_serial_until(["login: "], at_prompt=True, **kw), time.time() - t0
    finally:
        stop.set()
        th.join()
        b.close()
        driver._connect_with_retry, driver.SERIAL_LOG, driver._qemu_pid = old


_words = ["mounting root\n", "starting udev\n", "network up\n", "starting greetd\n", "getty\n", "login: "]
_kw = {"timeout": 0.6, "limit": 6, "quiet": 1.5}
check("slow_boot_that_gets_on_is_waited_for", (_boot(_words, 0.4, **_kw)[0] or "").endswith("login: "))
check("without_a_limit_it_is_not", _boot(_words, 0.4, timeout=0.6)[0] is None)
_r, _t = _boot([f"[{i}.000001] [WDOG] cpu{i % 4} stuck for {i} s at 0x{i * 77:x}\n" for i in range(99)], 0.2, **_kw)
check("counters_of_a_hung_boot_are_no_progress", _r is None and _t < 4)
_r, _t = _boot([f"line {'x' * i}\n" for i in range(99)], 0.2, **{**_kw, "limit": 3})
check("the_limit_holds", _r is None and 2.5 < _t < 5)
# A read can end anywhere in a banner of init's: only the login prompt ends the wait, and only a shell's prompt is one.
_banner = "\n######\n## NO GPU RENDERER: the graphical login was NOT started.\n## Details: /var/log/greetd.log.\n######\nStarting getty loop...\n\nLeandrOS\n\n"
check("no_part_of_a_banner_is_a_prompt", not [i for i in range(len(_banner) + 1) if driver._at_prompt(_banner[:i].encode())])
check("a_banner_after_the_password_is_no_prompt", not driver._login_prompt_seen(_banner.encode()))
check("shell_prompts_are_seen", all(driver._at_prompt(b"\n" + p) for p in (b"brush-0.5# ", b"# ", b"$ ", b"user@host:~$ "))
      and driver._login_prompt_seen(b"\n" + _banner.encode() + b"brush-0.5# "))
check("a_start_waits_for_the_login_behind_a_banner", (_boot(["\n######\n## ", "NO GPU RENDERER\n######\n", "login: "], 0.7, timeout=6)[0] or "").endswith("login: "))

# None of this may touch the files of a VM the caller has running.
if caller:
    check("the_callers_vm_keeps_its_qmp_socket", os.path.exists(f"/tmp/leandros-{caller}-qmp-sockpath") == had_qmp)
sys.exit(1 if fails else 0)
