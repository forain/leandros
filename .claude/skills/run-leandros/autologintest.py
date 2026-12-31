#!/usr/bin/env python3
"""autologintest.py -- greetd autologin (lane instsetup-autologin).

One virgl boot of the image, several phases (arch from LEANDROS_TEST_ARCH):
  1 default   no [initial_session] in /etc/greetd/greetd.conf; the boot reaches the
              greeter (cosmic-greeter runs as the greeter account), no session of
              the user runs: autologin is OFF by default.
  2 enable    copy /etc/{passwd,group,shadow,subuid,subgid,greetd/greetd.conf} out,
              rename leandro -> alice and add [initial_session] with lib/instsetup
              (ports/greetd/test/autologin-acct), move /home/leandro, write back,
              reboot.
  3 autologin the boot goes straight to the desktop: cosmic-comp + cosmic-panel +
              cosmic-session run as alice (uid 1000) with USER=alice and no greeter
              process ever started.
  4 logout    cosmic-session is terminated; the greeter comes back (cosmic-greeter
              as the greeter account), alice's session processes are gone, greetd is
              the same process and does not start another autologin session.
    CS_REPO=<repo> CS_OUT=<dir> LEANDROS_RUN_ID=x LEANDROS_VNC_PORT=59xx python3 autologintest.py
"""
import base64, os, re, subprocess, sys, time
HERE = os.path.dirname(os.path.abspath(__file__))
R = os.environ.setdefault("CS_REPO", os.path.abspath(os.path.join(HERE, "..", "..", "..")))
_arch = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
OUT = os.environ.setdefault("CS_OUT", os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"autologin-{_arch}"))
os.makedirs(OUT, exist_ok=True)
os.environ["LEANDROS_RUN_ID"] = os.environ.get("LEANDROS_RUN_ID", "autologin") + "-autologin"
os.environ["LEANDROS_TEST_ARCH"] = _arch
sys.path.insert(0, R + "/.claude/skills/run-leandros")
import importlib.util
spec = importlib.util.spec_from_file_location("cb", R + "/.claude/skills/run-leandros/coldstart-bench.py")
cb = importlib.util.module_from_spec(spec); spec.loader.exec_module(cb)

# The exact session command: what the greeter's session launches today
# (ports/greetd/data/cosmic.desktop Exec=, userland/greetdlogin FALLBACK_CMD).
CMD = "/bin/sh /bin/start-cosmic-leandros"
NEW = "alice"
OLD = "leandro"
ETC = ["passwd", "group", "shadow", "subuid", "subgid"]
ok = True


def check(name, cond, detail=""):
    global ok
    cb.log(("PASS " if cond else "FAIL ") + name, detail)
    if not cond:
        ok = False
    return cond


def procs():
    """[(comm, uid)] of every process, read in the guest."""
    out = cb.SER.cmd('for p in /proc/[0-9]*; do c=$(cat $p/comm 2>/dev/null); while read k v r; do '
                     '[ "$k" = Uid: ] && echo "PROC $c $v ${p#/proc/}"; done < $p/status; done; echo ENDPROCS', 40, wait=r"\nENDPROCS")
    return [(m[0], m[1], m[2]) for m in re.findall(r"^PROC (\S+) (\d+) (\d+)\s*$", out, re.M)]


def has(ps, comm, uid=None):
    return any(c.startswith(comm) and (uid is None or u == str(uid)) for c, u, _ in ps)


def pid_of(ps, comm):
    for c, _, p in ps:
        if c.startswith(comm):
            return p
    return None


def wait_ps(pred, secs, step=10):
    dl = time.time() + secs
    ps = []
    while time.time() < dl:
        ps = procs()
        if pred(ps):
            return True, ps
        time.sleep(step)
    return False, ps


def serial_evidence():
    """On a failed serial login: the filtered tail of the guest console."""
    try:
        import driver
        t = open(driver.SERIAL_FULL_LOG, "rb").read()[-60000:]
        t = driver._strip_ansi(t).decode(errors="replace")
        keep = [l for l in t.splitlines() if re.search(r"login|Password|greetd|GREETER|getty|cosmic-session|initial|panic|PAM|session|EXEC|unable|exit|spawn", l)
                and not re.search(r"FORK|MMAP|pcache|fslock", l)]
        cb.log("serial-evidence", " || ".join(keep[-25:])[:3000])
    except Exception as e:
        cb.log("serial-evidence failed", e)


def relogin():
    for t in range(4):
        r = cb.drv("login", "root", "root", "120", timeout=400)
        cb.log("login", t, r[-80:].replace("\n", " | "))
        if "ERROR" not in r:
            break
        serial_evidence()
        time.sleep(15)
    cb.SER = cb.Serial()


def dm_pid():
    out = cb.SER.cmd("echo DMPID=$(cat /run/greetd-init.pid);", 20)
    m = re.search(r"^DMPID=(\d+)", out, re.M)
    return m.group(1) if m else None


def restart_greetd():
    """Make greetd start as on a fresh boot: init respawns the display manager after
    it is terminated, and /run/greetd.run (greetd's 'already started since boot'
    marker, on a tmpfs, so absent after every real boot) is removed first, so
    [initial_session] applies again. A serial login after a guest reboot does not
    come back while the COSMIC greeter runs (also without autologin), so the test
    keeps its serial shell instead of rebooting."""
    cb.SER.cmd("/bin/rm -f /run/greetd.run; kill -TERM $(cat /run/greetd-init.pid); echo TERMED", 30, wait=r"\nTERMED")
    time.sleep(20)


def guest_file(path):
    """File contents from the guest; short tagged base64 lines survive the kernel log
    that shares the serial console, and the byte count is checked (retried)."""
    for _ in range(4):
        out = cb.SER.cmd(f'echo BEGINB64; base64 -w48 {path} | while read l; do echo "B:$l;"; done; '
                         f'echo "SIZE:$(wc -c < {path});"; echo ENDB64', 40, wait=r"\nENDB64")
        lines = re.findall(r"^B:([A-Za-z0-9+/=]+);", out, re.M)
        sz = re.search(r"^SIZE:\s*(\d+);", out, re.M)
        try:
            data = base64.b64decode("".join(lines))
        except Exception:
            continue
        if sz and len(data) == int(sz.group(1)):
            return data
    return b""


def push_file(data, path):
    b = base64.b64encode(data).decode()
    cb.SER.cmd(f": > {path}.b64", 20)
    for i in range(0, len(b), 120):
        cb.SER.cmd(f"printf %s {b[i:i+120]} >> {path}.b64", 20)
    cb.SER.cmd(f"base64 -d {path}.b64 > {path}; /bin/rm -f {path}.b64; echo PUSHED", 20, wait=r"\nPUSHED")


try:
    cb.log("start", cb.drv("start", os.environ.get("LEANDROS_TEST_ARCH", "aarch64"), "--virgl")[-200:].replace("\n", " | "))
    relogin()
    # ---- 1 default: greeter, no session
    conf = guest_file("/etc/greetd/greetd.conf").decode(errors="replace")
    check("1 default conf has no [initial_session]", "[initial_session]" not in conf and "[default_session]" in conf)
    up, ps = wait_ps(lambda p: has(p, "cosmic-greeter") and has(p, "greetd"), 240)
    check("1 default boot reaches the greeter", up, [c for c, _, _ in ps if c.startswith(("cosmic", "greet"))])
    time.sleep(30)
    ps = procs()
    check("1 default: no session of the user", not has(ps, "cosmic-panel") and not has(ps, "cosmic-session")
          and not any(u == "1000" and c.startswith("cosmic") for c, u, _ in ps))

    # ---- 1b control: a plain reboot of the default image comes back to the greeter and the serial login works
    restart_greetd()
    up, ps = wait_ps(lambda p: has(p, "cosmic-greeter") and has(p, "greetd"), 240)
    check("1b default: a fresh greetd start comes back to the greeter", up and not has(ps, "cosmic-panel", 1000))

    # ---- 2 enable autologin for a renamed account
    d = f"{OUT}/acct"; os.makedirs(d, exist_ok=True)
    tgt = f"{OUT}/acct-target"
    # for this machine: the helper runs here, and .cargo/config.toml would build for the kernel's target
    r = subprocess.run(["rustc", "-vV"], cwd=R, capture_output=True, text=True, errors="replace")
    host = re.search(r"^host: (\S+)", r.stdout, re.M)[1]
    r = subprocess.run(["cargo", "build", "--release", "--target", host],
                       cwd=f"{R}/ports/greetd/test/autologin-acct", env=dict(os.environ, CARGO_TARGET_DIR=tgt),
                       capture_output=True, text=True, errors="replace")
    tool = f"{tgt}/{host}/release/autologin-acct"
    check("2 acct tool builds", r.returncode == 0 and os.path.exists(tool), r.stderr[-200:])
    for n in ETC:
        open(f"{d}/{n}", "wb").write(guest_file(f"/etc/{n}"))
    open(f"{d}/greetd.conf", "wb").write(guest_file("/etc/greetd/greetd.conf"))
    r = subprocess.run([tool, d, NEW, CMD], capture_output=True, text=True, errors="replace")
    check("2 crate renames the account", r.returncode == 0 and r.stdout.strip() == f"{OLD} -> {NEW}", r.stdout + r.stderr)
    for n in ETC:
        push_file(open(f"{d}/{n}.new", "rb").read(), f"/etc/{n}")
    push_file(open(f"{d}/greetd.conf.new", "rb").read(), "/etc/greetd/greetd.conf")
    cb.SER.cmd(f"/bin/mv /home/{OLD} /home/{NEW}; ls -d /home/{NEW}; echo MVDONE", 30, wait=r"\nMVDONE")
    conf = guest_file("/etc/greetd/greetd.conf").decode(errors="replace")
    check("2 conf has the initial_session", f'[initial_session]\ncommand = "{CMD}"\nuser = "{NEW}"' in conf, conf[-120:])
    check("2 passwd renamed", f"{NEW}:x:1000:1000:" in guest_file("/etc/passwd").decode())
    cb.SER.cmd("sync; echo SYNCED", 30, wait=r"\nSYNCED")
    restart_greetd()

    # ---- 3 autologin start
    up, ps = wait_ps(lambda p: has(p, "cosmic-panel", 1000) and has(p, "cosmic-comp", 1000), 300)
    check("3 desktop session runs as alice (cosmic-comp + cosmic-panel uid 1000)", up,
          sorted({(c, u) for c, u, _ in ps if c.startswith(("cosmic", "greet"))}))
    check("3 cosmic-session runs as alice", has(ps, "cosmic-session", 1000))
    # the session's lock screen is the same program, run by the user; the greeter is the greeter account's (uid 990)
    check("3 no greeter process", not has(ps, "cosmic-greeter", 990) and not has(ps, "greeter-launch"))
    sp = pid_of(ps, "cosmic-session")
    env = cb.SER.cmd(f"tr '\\0' '\\n' < /proc/{sp}/environ | grep -E '^(USER|LOGNAME|HOME|XDG_RUNTIME_DIR|XDG_SESSION_TYPE|XDG_SESSION_CLASS)='; echo ENVEND", 30, wait=r"\nENVEND") if sp else ""
    check("3 session env is the user's", f"USER={NEW}" in env and f"HOME=/home/{NEW}" in env and "XDG_RUNTIME_DIR=/run/user/1000" in env
          and "XDG_SESSION_TYPE=wayland" in env, env.replace("\r", "").replace("\n", " ")[-300:])
    gpid = dm_pid()
    serial = open(f"{OUT}/serial.log", errors="replace").read()
    check("3 no greetd/session errors", not re.search(r"unable to start|client loop failed|PAM.*(fail|error)", serial[-200000:]))
    cb.save("3-desktop")

    # ---- 4 logout: back to the greeter, no respawn loop
    cb.SER.cmd(f"kill -TERM {sp}; echo KILLED", 20, wait=r"\nKILLED")
    up, ps = wait_ps(lambda p: has(p, "cosmic-greeter") and not has(p, "cosmic-session"), 120, 8)
    check("4 greeter back after logout", up, sorted({(c, u) for c, u, _ in ps if c.startswith(("cosmic", "greet"))}))
    time.sleep(60)
    ps = procs()
    check("4 still the greeter after 60 s (no autologin respawn)", has(ps, "cosmic-greeter") and not has(ps, "cosmic-panel", 1000)
          and not has(ps, "cosmic-session"))
    check("4 same greetd daemon (init did not respawn it)", gpid is not None and dm_pid() == gpid, f"{gpid} -> {dm_pid()}")
    cb.save("4-greeter")
finally:
    cb.log("stop", cb.drv("stop")[-100:])
    cb.log("RESULT", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
