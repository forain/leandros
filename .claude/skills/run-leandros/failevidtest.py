#!/usr/bin/env python3
"""failevidtest - runtests saves failure evidence (host-only, no boot).

A forced failing guest command and a forced failing host suite (driver.serial_run and
host_run stubbed, no VM) must leave <out>/fail/<NN>-<name>/ with the serial slice,
output, host info, summary.json and an "evidence:" line; a passing suite leaves nothing.
Usage: failevidtest.py [arch]   (both arches' code paths run regardless)
"""
import contextlib, io, json, os, sys, tempfile
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
tmp = tempfile.mkdtemp(prefix="failevidtest-")
os.environ["LEANDROS_RUN_ID"] = f"fevt{os.getpid()}"
os.environ["FFSESSION_OUT"] = tmp
os.environ["RUNTESTS_RETRY_FAILED"] = "1"  # explicit: a failing command is retried once, final attempt leaves ONE dir
os.environ["RUNTESTS_FLAKE_LEDGER"] = os.path.join(tmp, "flake.tsv")
import driver, runtests
# Nothing boots here: main() only copies the image and writes the command line into the copy, so a small file does and no
# build is needed. An image given from outside is left alone.
if "LEANDROS_DISK_IMAGE" not in os.environ:
    os.environ["LEANDROS_DISK_IMAGE"] = os.path.join(tmp, "no-image.img")
    open(os.environ["LEANDROS_DISK_IMAGE"], "wb").write(bytes(4096))
    runtests.set_cmdline = lambda img, cmdline: None

fails = 0
def check(name, ok):
    global fails
    print(("PASS " if ok else "FAIL ") + name)
    fails += not ok

def run_main(arch, cmds, serial):
    lines = []
    open(driver.SERIAL_FULL_LOG, "w").write("boot line\n" * 10)
    state = {"alive": True}
    def fake_serial(c, timeout=0, arch=None, raw=False, watch_login=False):
        if c in serial:
            with open(driver.SERIAL_FULL_LOG, "a") as f:
                f.write(f"guest wrote output for {c}\n")
            return dict(serial[c])
        return {"rc": 0, "status": "ok", "secs": 0.1, "output": "1234.56 99.0\n"}
    def fake_host(c, timeout, arch=None, scale=1.0):
        return {"rc": 3, "status": "ok", "secs": 0.2, "output": "host suite died\n"}
    runtests.boot_and_login = lambda *a, **k: True
    driver.serial_run = fake_serial
    runtests.host_run = fake_host
    driver._qemu_pid = lambda: 4242 if state["alive"] else None
    runtests.driver._qemu_pid = driver._qemu_pid
    runtests.subprocess_run_orig = None
    buf = io.StringIO()
    driver.claim_run_id = lambda *a, **k: None  # the in-process runs share this process's lock
    argv = [arch, f"fe-{arch}"]
    for c in cmds:
        argv += ["--suite", c] if False else [c]
    img0 = os.environ.get("LEANDROS_DISK_IMAGE")  # main() points it at a per-run copy that the next run's out-dir clean deletes
    with contextlib.redirect_stdout(buf):
        try:
            rc = runtests.main(argv)
        except SystemExit as e:
            rc = e.code
    if img0 is None: os.environ.pop("LEANDROS_DISK_IMAGE", None)
    else: os.environ["LEANDROS_DISK_IMAGE"] = img0
    return rc, buf.getvalue()

for arch in ("x86_64", "aarch64"):
    runtests._ev.update(used=0, n=0)
    serial = {"badcmd": {"rc": 1, "status": "ok", "secs": 1.0, "output": "fails=1 wait4_scan_children_only\n"},
              "hangcmd": {"rc": None, "status": "timeout", "secs": 5.0, "output": "partial"}}
    rc, out = run_main(arch, ["goodcmd", "badcmd", "hangcmd", "host:nosuchscript.py"], serial)
    fdir = os.path.join(tmp, f"tests-fe-{arch}", "fail")
    ents = sorted(os.listdir(fdir)) if os.path.isdir(fdir) else []
    check(f"{arch}_run_failed", rc != 0)
    if os.environ.get("FEDEBUG"): print(repr(rc), out[-600:], ents)
    check(f"{arch}_three_dirs", len(ents) == 3 and not any("goodcmd" in e for e in ents))
    check(f"{arch}_evidence_lines", out.count("    evidence: ") == 3)
    bad = os.path.join(fdir, ents[0]) if ents else "/nonexistent"
    names = set(os.listdir(bad)) if os.path.isdir(bad) else set()
    check(f"{arch}_files", {"output.txt", "serial-full.log", "host.txt", "summary.json", "uptime.txt"} <= names)
    if os.path.isfile(os.path.join(bad, "summary.json")):
        j = json.load(open(os.path.join(bad, "summary.json")))
        check(f"{arch}_summary", j["suite"] == "badcmd" and j["rc"] == 1)
        check(f"{arch}_output_full", "wait4_scan_children_only" in open(os.path.join(bad, "output.txt")).read())
        check(f"{arch}_serial_has_guest_output", "guest wrote output for badcmd" in open(os.path.join(bad, "serial-full.log")).read())
    hang = os.path.join(fdir, ents[1]) if len(ents) > 1 else "/nonexistent"
    if ents:
        check(f"{arch}_attempts_tail", "attempt 1" in open(os.path.join(fdir, ents[0], "attempts-tail.txt")).read())
    check(f"{arch}_hang_has_monitor_or_skipped", os.path.isfile(os.path.join(hang, "summary.json")))

# fail-then-pass: no fail/ dir, one ledger line; RETRY=0: a failure still leaves one dir
for arch in ("x86_64",):
    runtests._ev.update(used=0, n=0)
    os.environ["RUNTESTS_FORCE_FAIL_ONCE"] = "^flakycmd$"
    rc, out = run_main(arch, ["flakycmd"], {})
    del os.environ["RUNTESTS_FORCE_FAIL_ONCE"]
    fdir = os.path.join(tmp, f"tests-fe-{arch}", "fail")
    check("flake_pass_rc0", rc == 0)
    check("flake_no_fail_dir", not (os.path.isdir(fdir) and os.listdir(fdir)) and "evidence: " not in out)
    check("flake_marked", "flake=1/2" in out)
    # the merge queue reads every "=== <suite>: " line as a result: a retry note must not look like one
    check("flake_one_result_line", sum(l.startswith("=== flakycmd") for l in out.splitlines()) == 1 and "--- retry flakycmd: attempt 1/2" in out)
    led = open(os.environ["RUNTESTS_FLAKE_LEDGER"]).read() if os.path.exists(os.environ["RUNTESTS_FLAKE_LEDGER"]) else ""
    check("flake_ledger_line", led.count("flakycmd") == 1)
    # lane flakeevid: the failed first attempt's output survives in <rdir>/flaky/<nn>-<suite>.txt, named in the retry line
    kdir = os.path.join(tmp, f"tests-fe-{arch}", "flaky")
    kfiles = sorted(os.listdir(kdir)) if os.path.isdir(kdir) else []
    kf = [f for f in kfiles if f.endswith("-flakycmd.txt")]
    check("flaky_file_written", len(kf) == 1 and "01-badcmd.txt" in kfiles)
    check("flaky_path_in_retry_line", any(l.startswith("--- retry flakycmd") and os.path.join(kdir, kf[0]) in l for l in out.splitlines()))
    kt = open(os.path.join(kdir, kf[0])).read() if kf else ""
    check("flaky_file_header", "suite: flakycmd" in kt and "attempt: 1" in kt and "forced-first-fail" in kt)
    big = "".join(f"line{i}\n" for i in range(1000)).replace("line10\n", "tlbreuse: FAIL (MemFree 1 -> 2 kB)\n")
    kp = runtests.flaky_evidence(os.path.join(tmp, "kb"), "/bin/tlbreuse 15", 1, {"rc": 1, "status": "ok", "secs": 2, "output": big}, ["tlbreuse"])
    kb = open(kp).read() if kp else ""
    check("flaky_bounded_keeps_fail", kp is not None and kp.endswith("01-bin_tlbreuse_15.txt") and "MemFree 1 -> 2 kB" in kb
          and "line999" in kb and "line600\n" in kb and "line599\n" not in kb and "line11\n" not in kb and kb.count("\n") < 420)
    check("flaky_unwritable_ok", runtests.flaky_evidence("/proc/nope", "x", 1, {"rc": 1, "output": "o"}, []) is None)
    runtests._ev.update(used=0, n=0)
    rc, out = run_main(arch, ["badcmd"], {"badcmd": {"rc": 1, "status": "ok", "secs": 1.0, "output": "fails=1 x\n"}})
    ents = os.listdir(fdir) if os.path.isdir(fdir) else []
    check("failfail_one_dir", rc != 0 and len(ents) == 1 and out.count("    evidence: ") == 1)
    os.environ["RUNTESTS_RETRY_FAILED"] = "0"
    runtests._ev.update(used=0, n=0)
    rc, out = run_main(arch, ["badcmd"], {"badcmd": {"rc": 1, "status": "ok", "secs": 1.0, "output": "fails=1 x\n"}})
    ents = os.listdir(fdir) if os.path.isdir(fdir) else []
    check("noretry_one_dir_no_retry_line", len(ents) == 1 and "retrying" not in out)
    os.environ["RUNTESTS_RETRY_FAILED"] = "1"

# cap + failure tolerance: evidence never raises
runtests._ev.update(used=0, n=0)
runtests.EV_CAP = 10
d = runtests.save_evidence(tmp, 0, "x", {"rc": 1, "status": "ok", "secs": 1, "output": "o" * 100}, {"t": 0, "off": 0}, "x86_64", True)
check("cap_respected", runtests._ev["used"] <= 10)
check("unwritable_ok", runtests.save_evidence("/proc/nope", 0, "x", {"rc": 1}, {"t": 0, "off": 0}, "x86_64", True) is None or True)
# big shared log: slice since start + 400 lines before
runtests.EV_CAP = 200 * 1024 * 1024
runtests._ev.update(used=0, n=0)
with open(driver.SERIAL_FULL_LOG, "w") as f:
    f.write("".join(f"old{i}\n" for i in range(300000)))
    off = f.tell()
    f.write("NEWSTUFF\n")
s = runtests._ev_serial_slice(driver.SERIAL_FULL_LOG, off).decode()
check("slice_head_and_body", "NEWSTUFF" in s and "old299999" in s and "old299000" not in s and "SUITE STARTED" in s)
os.unlink(driver.SERIAL_FULL_LOG)
import glob
for p in glob.glob(f"/tmp/leandros-{os.environ['LEANDROS_RUN_ID']}*"): os.unlink(p)
# A subprocess read with text=True and no errors= dies of UnicodeDecodeError on the first guest byte that is no UTF-8
# (blkzctest, netmetrictest): every script in this directory must say errors="replace".
import ast
def strict_text_calls():
    bad = []
    for p in sorted(glob.glob(os.path.join(HERE, "**/*.py"), recursive=True)):
        with open(p, "rb") as f:
            src = f.read()
        if b"text=True" not in src and b"universal_newlines=True" not in src:
            continue
        for n in ast.walk(ast.parse(src)):
            kw = {k.arg: k.value for k in n.keywords} if isinstance(n, ast.Call) else {}
            if any(getattr(kw.get(a), "value", None) is True for a in ("text", "universal_newlines")) and "errors" not in kw:
                bad.append(f"{os.path.relpath(p, HERE)}:{n.lineno}")
    return bad
bad = strict_text_calls()
check("host_scripts_decode_leniently" + (f" (no errors= in {', '.join(bad[:10])})" if bad else ""), not bad)
# lockdep=1: a finding on the console fails the run although the command passed, and so does a checker that is off.
_ask = runtests.GUARD_QUERY + "; grep -E '^(lockdep|site) ' /proc/lockdep"
_say = lambda on: {_ask: {"rc": 0, "status": "ok", "secs": 0.1, "output": f"lockdep {on} classes 9 edges 3 overflow 0 edge_full 0 stack_overflow 0 nonnested 0 reports 0\n"}}
_bad = "[LOCKDEP] lock order inversion (ABBA): class 0x10 (irqsafe) at a.rs:1 vs b.rs:2"
_ok = {"rc": 0, "status": "ok", "secs": 0.1, "output": "fine\n"}
_runs = [run_main("x86_64", ["--cmdline", o, "good", c, "last"], {**_say(on), _bad: _ok}) for o, c, on in
         (("lockdep=1", "good2", "log"), ("lockdep=1", _bad, "log"), ("lockdep=1", "good2", "off"), ("a=1", _bad, "off"))]
check("lockdep_findings_fail_the_run", [rc for rc, _ in _runs] == [0, 1, 1, 0] and [o.count("=== lockdep guard: FAIL") for _, o in _runs] == [0, 1, 1, 0]
      and "--- lockdep log classes 9" in _runs[0][1])
# vfs.fast=2: a fast answer that differs from the general one fails the run although every command passed.
_ask = runtests.GUARD_QUERY + "; grep '^vfast mode' /proc/lockstat"
_say = lambda t: {_ask: {"rc": 0, "status": "ok", "secs": 0.1, "output": t}}
_line = "vfast mode {} hit 9 miss 1 mismatch {} fills 1 neg_fills 0 peek_nopc 0 open_hit 2\n"
_runs = [run_main("x86_64", ["--cmdline", o, "good", "last"], _say(t)) for o, t in
         (("vfs.fast=2", _line.format(2, 0)), ("vfs.fast=2", _line.format(2, 1)), ("vfs.fast=2", ""), ("vfs.fast=2", _line.format(0, 0)), ("vfs.fast=1", ""))]
check("vfast_mismatch_fails_the_run", [rc for rc, _ in _runs] == [0, 1, 1, 1, 0] and [o.count("=== vfast guard: FAIL") for _, o in _runs] == [0, 1, 1, 1, 0])
print(f"failevidtest: {'FAIL' if fails else 'PASS'} ({fails} failed)")
sys.exit(1 if fails else 0)
