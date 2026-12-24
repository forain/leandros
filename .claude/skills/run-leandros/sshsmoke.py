#!/usr/bin/env python3
"""sshsmoke.py [--full] [--user U --password P] -- drive the guest's sshd from
the host with the real OpenSSH client (ssh, scp, sftp, git).

The VM must be running (driver.py start, same LEANDROS_RUN_ID); the target
comes from `driver.py ssh-target` (127.0.0.1:<hostfwd port> on SLIRP, the
guest's own address under socket_vmnet). Passwords go through SSH_ASKPASS
(SSH_ASKPASS_REQUIRE=force, OpenSSH >= 8.4), so no sshpass is needed.

Quick (the regress step): sshd answers with its banner, password login as
leandro runs a command with the right uid/home/PATH, the exit status comes
back, stderr arrives separately, and a pty session gets a tty.

--phases a,b runs only those phases (PHASES, below); --sections a,b limits sshdcfg to those
sections. runtests uses both to run the merge-queue ssh smoke as parallel parts (lane slowsplit).

--full adds: root password login refused (prohibit-password), public-key
login (key installed over ssh), window-change reaching the pty, sftp and scp
round trips, git clone/push over ssh against a repository in the guest, and
git in the guest (version, init/add/commit/log, clone over https).

Prints `ssh_<step>: PASS|FAIL <detail>` per step and a summary; exit 0
iff all passed.
"""
import atexit
import os
import pty
import re
import select
import socket
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import fcntl
import termios

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

RESULTS = []
SECTIONS = None  # --sections a,b: sshdcfg runs only those sections (None = all)


def section_on(name):
    return SECTIONS is None or name in SECTIONS


_LAST_STEP = [time.time()]


def step(name, ok, detail=""):
    RESULTS.append((name, ok))
    now = time.time()
    took, _LAST_STEP[0] = now - _LAST_STEP[0], now
    print(f"ssh_{name}: {'PASS' if ok else 'FAIL'} [{took:.1f}s] {detail}".rstrip(), flush=True)
    return ok


def target():
    r = subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "ssh-target"],
                       capture_output=True, text=True, errors="replace")
    if r.returncode != 0:
        sys.exit(f"sshsmoke: no ssh target: {r.stdout}{r.stderr}")
    host, port = r.stdout.split()
    return host, int(port)


class Ssh:
    def __init__(self, host, port, tmp):
        self.host, self.port, self.tmp = host, port, tmp
        self.askpass = os.path.join(tmp, "askpass.sh")
        with open(self.askpass, "w") as f:
            f.write("#!/bin/sh\nprintf '%s\\n' \"$SSHSMOKE_PW\"\n")
        os.chmod(self.askpass, 0o700)
        self.known = os.path.join(tmp, "known_hosts")
        self.key = os.path.join(tmp, "id_ed25519")
        self.proxy = None  # ProxyCommand reaching a second sshd through the first one

    def base_opts(self):
        return ["-F", "/dev/null", "-o", "StrictHostKeyChecking=no",
                "-o", f"UserKnownHostsFile={self.known}", "-o", "ConnectTimeout=20",
                "-o", "LogLevel=ERROR", *(["-o", f"ProxyCommand={self.proxy}"] if self.proxy else [])]

    def pw_opts(self):
        return self.base_opts() + ["-o", "PreferredAuthentications=password,keyboard-interactive",
                                   "-o", "PubkeyAuthentication=no", "-o", "NumberOfPasswordPrompts=1"]

    def key_opts(self):
        return self.base_opts() + ["-o", "PreferredAuthentications=publickey", "-o", "BatchMode=yes",
                                   "-o", "IdentitiesOnly=yes", "-i", self.key]

    def kbd_opts(self):
        return self.base_opts() + ["-o", "PreferredAuthentications=keyboard-interactive", "-o", "PubkeyAuthentication=no",
                                   "-o", "KbdInteractiveAuthentication=yes", "-o", "NumberOfPasswordPrompts=1"]

    def env(self, password):
        e = dict(os.environ)
        e.update(SSH_ASKPASS=self.askpass, SSH_ASKPASS_REQUIRE="force", DISPLAY=":0",
                 SSHSMOKE_PW=password or "")
        return e

    def run(self, user, cmd, password=None, key=False, stdin=None, timeout=120, extra=()):
        opts = self.key_opts() if key else self.pw_opts()
        argv = ["ssh", *opts, *extra, "-p", str(self.port), f"{user}@{self.host}", cmd]
        r = subprocess.run(argv, input=stdin, capture_output=True, timeout=timeout,
                           env=self.env(password), stdin=None if stdin is not None else subprocess.DEVNULL)
        return r.returncode, r.stdout.decode(errors="replace"), r.stderr.decode(errors="replace")


def pty_session(ssh, user, password, script, rows=24, cols=80, resize=None, timeout=60):
    """Run `ssh -tt` under a real pty of the given size, feed `script` lines,
    optionally resize (SIGWINCH to ssh) before the lines after a 'RESIZE'
    marker. Returns everything the session printed."""
    pid, fd = pty.fork()
    if pid == 0:
        os.execvpe("ssh", ["ssh", *ssh.pw_opts(), "-tt", "-p", str(ssh.port),
                           f"{user}@{ssh.host}"], ssh.env(password))
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    out = b""

    def read_for(secs, until=None):
        nonlocal out
        end = time.time() + secs
        while time.time() < end:
            r, _, _ = select.select([fd], [], [], 0.2)
            if r:
                try:
                    d = os.read(fd, 4096)
                except OSError:
                    return False
                if not d:
                    return False
                out += d
                # Answer cursor-position queries (DSR, ESC[6n) as a real
                # terminal does: brush (reedline) asks at every prompt and
                # gives up on the line editor when nobody replies.
                for _ in range(d.count(b"\x1b[6n")):
                    os.write(fd, b"\x1b[1;1R")
                if until and until in out:
                    return True
        return True

    read_for(15, until=b"$")  # the prompt (brush: user@host:dir$ or #)
    for line in script:
        if line == "RESIZE" and resize:
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", resize[0], resize[1], 0, 0))
            os.kill(pid, signal.SIGWINCH)
            read_for(1.5)
            continue
        try:
            os.write(fd, (line + "\r").encode())
        except OSError:
            break
        read_for(3)
    read_for(timeout / 4)
    try:
        os.kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    _, status = os.waitpid(pid, 0)
    os.close(fd)
    return out.decode(errors="replace"), status


def quick(ssh, user, pw):
    r = subprocess.run(["ssh-keyscan", "-T", "15", "-t", "ed25519", "-p", str(ssh.port), ssh.host],
                       capture_output=True, text=True, errors="replace", timeout=60)
    m = re.search(r"ssh-ed25519 (\S+)", r.stdout)
    step("hostkey", bool(m), m.group(1)[:24] + "..." if m else (r.stderr.strip()[-200:]))
    rc, out, err = ssh.run(user, 'id -un; id -u; echo "$HOME"; echo "$PATH"; echo "$SSH_CONNECTION"', password=pw)
    lines = out.split("\n")
    step("password_exec", rc == 0 and lines[:1] == [user],
         f"rc={rc} out={out.strip()!r} err={err.strip()[-200:]!r}")
    step("session_path_standard",
         len(lines) > 3 and lines[3] == "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
         f"PATH={lines[3] if len(lines) > 3 else None!r}")
    rc, out, err = ssh.run(user, "echo to-out; echo to-err >&2; exit 7", password=pw)
    step("exit_status_stderr", rc == 7 and out.strip() == "to-out" and err.strip() == "to-err",
         f"rc={rc} out={out.strip()!r} err={err.strip()!r}")
    rc, out, err = ssh.run(user, "cat | wc -c", password=pw, stdin=b"x" * 100000)
    step("stdin_eof", rc == 0 and out.strip() == "100000", f"rc={rc} out={out.strip()!r}")
    rc, out, err = ssh.run(user, "tty", password=pw, extra=("-tt",))
    step("exec_pty", rc == 0 and "/dev/pts/" in out, f"rc={rc} out={out.strip()!r}")
    # sshd listens on 0.0.0.0:22 and [::]:22 (V6ONLY): both loopback addresses
    # answer with the SSH banner (lane ip6dual).
    for tag, dev in (("v4", "127.0.0.1"), ("v6", "::1")):
        rc, out, err = ssh.run(user, f"/bin/ip6test banner {dev} 22", password=pw)
        step(f"loopback_banner_{tag}", rc == 0 and out.startswith("SSH-"), f"rc={rc} out={out.strip()!r} err={err.strip()[-120:]!r}")
    utmp(ssh, user, pw)
    rc, out, err = ssh.run(user, "cat /proc/self/cgroup", password=pw)
    step("session_cgroup", rc == 0 and "/user.slice/user-" in out and "/session-" in out,
         f"rc={rc} out={out.strip()!r}")


def utmp(ssh, user, pw):
    """utmpx/wtmp/lastlog (lane utmp). Alpine busybox reads them: `who` through
    the utmps socket (served by /bin/utmpd), `last` straight from wtmp."""
    bb = "/bin/busybox.static"
    # An ssh pty session is a login: `who` run inside it lists itself, and the
    # console root session the harness logged in on is listed too (/bin/login).
    rc, out, err = ssh.run(user, f"{bb} who", password=pw, extra=("-tt",))
    who = [l.split() for l in out.replace("\r", "").splitlines() if l.strip()]
    step("utmp_who_ssh", any(w[0] == user and w[1].startswith("pts/") for w in who),
         f"rc={rc} out={out.strip()!r} err={err.strip()[-120:]!r}")
    # Native readers (lane utmpread): w / users inside a pty session list it.
    rc, out, err = ssh.run(user, "/bin/w; /bin/users", password=pw, extra=("-tt",))
    o = out.replace("\r", "")
    step("utmp_w_users_ssh", rc == 0 and "load average:" in o and "LOGIN@" in o
         and any(l.split()[:2] and l.split()[0] == user and l.split()[1].startswith("pts/") for l in o.splitlines())
         and o.strip().splitlines()[-1].split().count(user) >= 1, f"rc={rc} out={o.strip()[-400:]!r}")
    step("utmp_who_console_login", any(w[0] == "root" and (w[1].startswith("tty") or w[1] == "console") for w in who),
         f"out={out.strip()!r}")
    # The first session has ended: DEAD_PROCESS, so a plain exec (no pty, never
    # recorded) sees only the current console and ssh-less state.
    rc, out, err = ssh.run(user, f"{bb} who", password=pw)
    lines = [l.split() for l in out.splitlines() if l.strip()]
    step("utmp_dead_after_exit", rc == 0 and not any(w[0] == user for w in lines),
         f"rc={rc} out={out.strip()!r}")
    rc, out, err = ssh.run(user, f"{bb} last", password=pw)
    # busybox `last` lists logins only (no boot rows); the BOOT_TIME record
    # (type 2, first word of wtmp) is checked on the raw file.
    rc2, wt, _ = ssh.run(user, f"{bb} od -An -tx2 -N2 /var/log/wtmp", password=pw)
    step("utmp_last_history", rc == 0 and any(l.split()[:1] == [user] and "pts/" in l for l in out.splitlines())
         and wt.split() == ["0002"], f"rc={rc} out={out.strip()[-300:]!r} wtmp0={wt.strip()!r}")
    rc, out, err = ssh.run(user, f"/bin/lastlog -u {user}", password=pw)
    step("utmp_lastlog_reader", rc == 0 and any(l.split()[:1] == [user] and "pts/" in l and "Never" not in l
         for l in out.splitlines()), f"rc={rc} out={out.strip()!r}")
    rc, out, err = ssh.run(user, "ls -l /var/log/lastlog /var/log/wtmp /run/utmps/utmp", password=pw)
    step("utmp_files", rc == 0 and out.count("/var/log/") == 2, f"rc={rc} out={out.strip()!r}")


def full(ssh, user, pw, tmp):
    # root by password: refused (PermitRootLogin prohibit-password)
    rc, out, err = ssh.run("root", "true", password="root")
    step("root_password_refused", rc == 255, f"rc={rc} err={err.strip()[-120:]!r}")
    # wrong password
    rc, out, err = ssh.run(user, "true", password="wrong-" + pw)
    step("bad_password_refused", rc == 255, f"rc={rc}")

    # public key: install, then BatchMode login
    if not os.path.exists(ssh.key):  # options() already made it
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", ssh.key], check=True)
    pub = open(ssh.key + ".pub", "rb").read()
    rc, out, err = ssh.run(user, "umask 077; mkdir -p .ssh && cat > .ssh/authorized_keys && echo ok",
                           password=pw, stdin=pub)
    step("install_key", rc == 0 and "ok" in out, f"rc={rc} err={err.strip()[-200:]!r}")
    rc, out, err = ssh.run(user, "id -un", key=True)
    step("pubkey_login", rc == 0 and out.strip() == user, f"rc={rc} out={out.strip()!r} err={err.strip()[-200:]!r}")

    # interactive pty: tty, window size before and after a resize
    out, status = pty_session(ssh, user, pw,
                              ["tty", "stty size", "RESIZE", "stty size", "exit 0"],
                              rows=30, cols=100, resize=(41, 132))
    step("pty_shell", "/dev/pts/" in out, repr(out[-300:]))
    step("pty_winsize", "30 100" in out, "")
    step("pty_window_change", "41 132" in out, "")

    # sftp + scp (scp speaks SFTP by default since OpenSSH 9.0)
    src = os.path.join(tmp, "blob.bin")
    with open(src, "wb") as f:
        f.write(os.urandom(300000))
    back = os.path.join(tmp, "blob.back")
    batch = os.path.join(tmp, "sftp.batch")
    with open(batch, "w") as f:
        f.write(f"put {src} blob.bin\nget blob.bin {back}\nrm blob.bin\n")
    r = subprocess.run(["sftp", *ssh.key_opts(), "-P", str(ssh.port), "-b", batch, f"{user}@{ssh.host}"],
                       capture_output=True, timeout=180)
    step("sftp_roundtrip", r.returncode == 0 and os.path.exists(back) and open(back, "rb").read() == open(src, "rb").read(),
         f"rc={r.returncode} {r.stderr.decode(errors='replace')[-200:]!r}")
    back2 = os.path.join(tmp, "blob.scp")
    r1 = subprocess.run(["scp", *ssh.key_opts(), "-P", str(ssh.port), src, f"{user}@{ssh.host}:blob2.bin"],
                        capture_output=True, timeout=180)
    r2 = subprocess.run(["scp", *ssh.key_opts(), "-P", str(ssh.port), f"{user}@{ssh.host}:blob2.bin", back2],
                        capture_output=True, timeout=180)
    step("scp_roundtrip", r1.returncode == 0 and r2.returncode == 0 and os.path.exists(back2)
         and open(back2, "rb").read() == open(src, "rb").read(),
         f"rc={r1.returncode},{r2.returncode} {r1.stderr.decode(errors='replace')[-200:]!r}")

    # git in the guest, as the user
    script = ("set -e; git --version; rm -rf /tmp/gt-$$ && mkdir -p /tmp/gt-$$ && cd /tmp/gt-$$ && "
              "git init -q r && cd r && git config user.email t@leandros && git config user.name t && "
              "echo hello > a.txt && git add a.txt && git commit -q -m first && git log --oneline && "
              "git status --short && echo GIT-LOCAL-OK")
    rc, out, err = ssh.run(user, script, key=True, timeout=300)
    step("guest_git_local", rc == 0 and "GIT-LOCAL-OK" in out and "first" in out,
         f"rc={rc} out={out.strip()[-200:]!r} err={err.strip()[-300:]!r}")
    rc, out, err = ssh.run(user, "cd /tmp && rm -rf hello-world && "
                           "git clone -q https://github.com/octocat/Hello-World.git hello-world && "
                           "git -C hello-world log --oneline -1 && ls hello-world", key=True, timeout=600)
    step("guest_git_clone_https", rc == 0 and "README" in out,
         f"rc={rc} out={out.strip()[-200:]!r} err={err.strip()[-300:]!r}")

    # git over ssh: clone a repo that lives in the guest, push a commit back
    rc, out, err = ssh.run(user, "rm -rf srv.git src && git init -q --bare srv.git && git init -q src && cd src && "
                           "git config user.email t@leandros && git config user.name t && "
                           "echo one > f && git add f && git commit -q -m one && git push -q ../srv.git HEAD:main && "
                           "echo SRV-OK", key=True, timeout=300)
    step("guest_bare_repo", rc == 0 and "SRV-OK" in out, f"rc={rc} err={err.strip()[-300:]!r}")
    gitssh = " ".join(["ssh", *ssh.key_opts()])
    genv = dict(os.environ, GIT_SSH_COMMAND=gitssh, GIT_TERMINAL_PROMPT="0")
    wc = os.path.join(tmp, "wc")
    url = f"ssh://{user}@{ssh.host}:{ssh.port}/home/{user}/srv.git"
    r = subprocess.run(["git", "clone", "-q", url, wc], capture_output=True, env=genv, timeout=300)
    ok = r.returncode == 0 and os.path.exists(os.path.join(wc, "f"))
    step("git_clone_over_ssh", ok, f"rc={r.returncode} {r.stderr.decode(errors='replace')[-300:]!r}")
    if ok:
        with open(os.path.join(wc, "g"), "w") as f:
            f.write("two\n")
        subprocess.run(["git", "-C", wc, "add", "g"], check=True)
        subprocess.run(["git", "-C", wc, "-c", "user.email=h@host", "-c", "user.name=h", "commit", "-q", "-m", "two"], check=True)
        r = subprocess.run(["git", "-C", wc, "push", "-q", "origin", "HEAD:main"], capture_output=True, env=genv, timeout=300)
        rc, out, err = ssh.run(user, "git -C srv.git log --oneline main", key=True)
        step("git_push_over_ssh", r.returncode == 0 and "two" in out,
             f"rc={r.returncode} log={out.strip()!r} {r.stderr.decode(errors='replace')[-300:]!r}")


def set_keys(ssh, user, pw, line):
    """Install `line` as the user's whole authorized_keys (over a password login)."""
    rc, out, err = ssh.run(user, "umask 077; mkdir -p .ssh && cat > .ssh/authorized_keys && echo ok",
                           password=pw, stdin=line.encode() + b"\n")
    return rc == 0 and "ok" in out


def options(ssh, user, pw, tmp):
    """authorized_keys options (command=, from=, no-pty, restrict) and MaxStartups."""
    if not os.path.exists(ssh.key):
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", ssh.key], check=True)
    pub = open(ssh.key + ".pub").read().strip()

    def with_opts(opts):
        return set_keys(ssh, user, pw, f"{opts} {pub}" if opts else pub)

    # command=: forced, the client's command arrives in SSH_ORIGINAL_COMMAND
    ok = with_opts('command="echo FORCED[$SSH_ORIGINAL_COMMAND]"')
    rc, out, err = ssh.run(user, "echo hi there", key=True)
    step("akopt_command", ok and rc == 0 and out.strip() == "FORCED[echo hi there]", f"rc={rc} out={out.strip()!r} err={err.strip()[-120:]!r}")
    # sftp is refused for a command= key
    rc, out, err = ssh.run(user, "true", key=True, extra=("-s",))
    # (ssh -s sftp: the forced command key must not hand out the subsystem)
    step("akopt_command_no_subsystem", rc != 0 or "FORCED" not in out, f"rc={rc}")

    # from=: a non-matching list refuses the key, a matching/negated one accepts it
    ok = with_opts('from="192.0.2.*,198.51.100.0/24"')
    rc, out, err = ssh.run(user, "id -un", key=True)
    step("akopt_from_refused", ok and rc == 255, f"rc={rc}")
    ok = with_opts('from="!192.0.2.1,*"')
    rc, out, err = ssh.run(user, "id -un", key=True)
    step("akopt_from_allowed", ok and rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-120:]!r}")
    ok = with_opts('from="0.0.0.0/0,::/0"')
    rc, out, err = ssh.run(user, "id -un", key=True)
    step("akopt_from_cidr", ok and rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-120:]!r}")

    # no-pty / restrict: -tt gets no tty
    for opt in ("no-pty", "restrict"):
        ok = with_opts(opt)
        rc, out, err = ssh.run(user, "tty", key=True, extra=("-tt",))
        step(f"akopt_{opt.replace('-', '_')}", ok and "/dev/pts/" not in out
             and "PTY allocation request failed" in err, f"rc={rc} out={out.strip()!r} err={err.strip()[-120:]!r}")
    # an option this server does not implement: the line is ignored, never half-applied
    ok = with_opts('tunnel="0"')
    rc, out, err = ssh.run(user, "id -un", key=True)
    step("akopt_unknown_skipped", ok and rc == 255, f"rc={rc}")
    set_keys(ssh, user, pw, pub)

    # MaxStartups (default 10:30:100): 130 idle connections cannot all be held
    import socket
    socks, banners = [], 0
    for _ in range(130):
        try:
            c = socket.create_connection((ssh.host, ssh.port), timeout=10)
            c.settimeout(3)
            socks.append(c)
        except OSError:
            continue
    for c in socks:
        try:
            if c.recv(4).startswith(b"SSH-"):
                banners += 1
        except OSError:
            pass
    for c in socks:
        c.close()
    step("maxstartups_cap", 0 < banners <= 100, f"banners={banners}/{len(socks)}")
    # The server counts a connection until its process is gone, so right after the flood (up to 100 children still
    # starting up or tearing down) a new connection is dropped with a probability that falls as they drain. Retry until
    # one gets through and report how long that took; more than 60 s is a real failure to recover.
    t0 = time.time()
    tries = 0
    while True:
        tries += 1
        rc, out, err = ssh.run(user, "id -un", key=True)
        if (rc == 0 and out.strip() == user) or time.time() - t0 > 60:
            break
        time.sleep(1)
    step("maxstartups_recovers", rc == 0 and out.strip() == user, f"after {time.time() - t0:.1f}s tries={tries} rc={rc} err={err.strip()[-120:]!r}")
    # ... then the server must settle: 12 connections in a row all get through (the flood's children have all gone,
    # so the next tests do not meet a random MaxStartups drop). Dropped ones are retried; 90 s without 12 in a row fails.
    t0, run, drops = time.time(), 0, 0
    while run < 12 and time.time() - t0 < 90:
        rc, out, err = ssh.run(user, "true", key=True)
        if rc == 0:
            run += 1
        else:
            run, drops = 0, drops + 1
            time.sleep(1)
    step("maxstartups_drained", run >= 12, f"12 in a row after {time.time() - t0:.1f}s, dropped={drops}")


def free_port():
    import socket
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def fwd_client(ssh, user, *fwd):
    """ssh -N with -L/-R specs; ExitOnForwardFailure so a refused forward ends it."""
    # LogLevel=INFO: at ERROR the client does not print "channel N: open failed: administratively prohibited" for a refused -L
    argv = ["ssh", *["LogLevel=INFO" if o == "LogLevel=ERROR" else o for o in ssh.key_opts()], "-N", "-o", "ExitOnForwardFailure=yes", *fwd,
            "-p", str(ssh.port), f"{user}@{ssh.host}"]
    return subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)


def stop(p):
    if p.poll() is None:
        p.terminate()
    try:
        p.wait(timeout=10)
    except subprocess.TimeoutExpired:
        p.kill()


def errwatch(p):
    """Collect a client's stderr in the background (p.errbuf) so a refusal message can be seen while it runs."""
    import threading
    p.errbuf = []

    def drain():
        for line in iter(p.stderr.readline, b""):
            p.errbuf.append(line)

    p.errthread = threading.Thread(target=drain, daemon=True)
    p.errthread.start()
    return p


def errtxt(p):
    return b"".join(p.errbuf).decode(errors="replace")


def wait_remote_fwd(p, secs=25):
    """Block until the -R client (errwatch'd, -v) logged 'remote forward success', or it exited / timed out.
    A -L client started earlier can race a slirp-reset connection to a half-set-up session."""
    end = time.time() + secs
    while time.time() < end and p.poll() is None:
        if "remote forward success" in errtxt(p):
            return True
        time.sleep(0.1)
    return "remote forward success" in errtxt(p)


# What a refused forward looks like to the ssh client: -L gets "channel N: open failed: administratively prohibited"
# (any other open failure, e.g. a connect failure to a missing target, is NOT a refusal), -R gets "remote port forwarding failed".
L_REFUSED = re.compile(r"administratively prohibited")
# ssh2 reaches its sshd through the first one (-W): a key with no-port-forwarding there ends it with this message
STDIO_REFUSED = re.compile(r"stdio forwarding failed")
R_REFUSED = re.compile(r"forwarding failed|Could not request (?:local|remote) forwarding")


# What the guest's sshd logs when it, or the kernel below it, lost a connection. Not "handshake failed" and
# the exit status 1 that follows it: a client that went away gives them too.
SSHD_FAULT = re.compile(r"ended abnormally: signal|ended abnormally \(status 0x(?!100\))|killing the connection process|dropping connection|direct-tcpip to \S+ failed"
                        r"|(?:socketpair|fork|accept|F_DUPFD_CLOEXEC)(?:: | failed)|cannot (?:start|hand over|confine|install)")


def sshd_faults(log, since):
    """The lines of an sshd log ("[seconds] sshd[pid]: ...") from `since` on that show a fault of the guest."""
    out = []
    for line in log.splitlines():
        m = re.match(r"\[(\d+)\] ", line)
        if m and int(m.group(1)) >= since and SSHD_FAULT.search(line):
            out.append(line)
    return out


def nref(p, pat):
    return len(pat.findall(errtxt(p)))


L_TIMES = 3  # a refused -L is refused on every connection; one failed open can be a transient (seen: "send failed: Bad file descriptor")


def refused_by(p, pat, n=1, grace=8.0):
    """Positive evidence of refusal: the client's stderr (ssh logs it as the refusal arrives) matches `pat` at least n times."""
    end = time.time() + grace
    while True:
        if nref(p, pat) >= n:
            return True
        # the client exited and its stderr is fully drained: no further refusal message can arrive
        th = getattr(p, "errthread", None)
        if p.poll() is not None and th is not None and not th.is_alive():
            return nref(p, pat) >= n
        if time.time() >= end:
            return False
        time.sleep(0.05)


def fwd_outcome(ok, refused):
    """True = forwarded, False = refused with evidence, None = neither (a timeout is not evidence of refusal)."""
    return True if ok else (False if refused else None)


def tcp_exchange(port, payload=b"", want=b"", wait=25, abort=None):
    """Connect to 127.0.0.1:port until `want` shows up in the reply (or timeout, or abort() says stop)."""
    import socket
    end = time.time() + wait
    got = b""
    while time.time() < end and not (abort and abort()):
        try:
            c = socket.create_connection(("127.0.0.1", port), timeout=5)
            c.settimeout(5)
            if payload:
                c.sendall(payload)
            got = b""
            try:
                while want not in got:
                    d = c.recv(256)
                    if not d:
                        break
                    got += d
            except OSError:
                pass
            c.close()
            if want in got:
                return got
        except OSError:
            pass
        time.sleep(0.25)
    return got


def forwarding(ssh, user, pw, tmp):
    """TCP forwarding: -L (direct-tcpip), -R (tcpip-forward), no-port-forwarding, permitopen, permitlisten."""
    import socket
    import threading
    pub = open(ssh.key + ".pub").read().strip()

    def with_opts(opts):
        return set_keys(ssh, user, pw, f"{opts} {pub}" if opts else pub)

    # host-side echo server, the target of the -R tests
    srv = socket.socket()
    srv.bind(("127.0.0.1", 0))
    srv.listen(8)
    echo_port = srv.getsockname()[1]

    def serve():
        while True:
            try:
                c, _ = srv.accept()
            except OSError:
                return
            def one(c=c):
                try:
                    c.settimeout(10)
                    c.sendall(c.recv(256))
                except OSError:
                    pass
                c.close()
            threading.Thread(target=one, daemon=True).start()
    threading.Thread(target=serve, daemon=True).start()

    # -L to the guest's own sshd banner
    with_opts("")
    lp = free_port()
    p = fwd_client(ssh, user, "-L", f"{lp}:127.0.0.1:22")
    got = tcp_exchange(lp, want=b"SSH-")
    stop(p)
    step("fwd_local", got.startswith(b"SSH-"), f"got={got[:20]!r}")

    # -R back to the host echo server, read through a second -L to the guest's remote port
    rp = free_port() % 1000 + 17100
    # -v on both clients: a failure shows where the data stopped (forwarded-tcpip open, echo connect, -L channel)
    p1 = errwatch(fwd_client(ssh, user, "-R", f"127.0.0.1:{rp}:127.0.0.1:{echo_port}", "-v"))
    wait_remote_fwd(p1)
    lp2 = free_port()
    p2 = errwatch(fwd_client(ssh, user, "-L", f"{lp2}:127.0.0.1:{rp}", "-v"))
    got = tcp_exchange(lp2, payload=b"ping-R\n", want=b"ping-R")
    r1, r2 = p1.poll(), p2.poll()  # -R client already gone = the forward was refused (e.g. guest port busy), not a data-path failure
    ok = b"ping-R" in got
    e1, e2 = errtxt(p1)[-700:], errtxt(p2)[-700:]
    stop(p1)
    stop(p2)
    if not ok:
        _, sl, _ = sudo_sh(ssh, user, pw, "tail -40 /var/log/sshd.log")
        print(f"DIAG fwd_remote sshd.log: {sl[-3000:]!r}", flush=True)
    step("fwd_remote", ok, f"got={got[:20]!r} rp={rp} -R_rc={r1} -L_rc={r2}" + ("" if ok else f" -R_err={e1!r} -L_err={e2!r}"))

    # -R with port 0: the server picks a port and reports it
    p = errwatch(fwd_client(ssh, user, "-R", f"0:127.0.0.1:{echo_port}", "-v"))
    t0 = time.time()
    while time.time() - t0 < 30 and p.poll() is None and "Allocated port" not in errtxt(p):
        time.sleep(0.1)
    alive = p.poll() is None
    stop(p)
    p.errthread.join(5)
    err = errtxt(p)
    step("fwd_remote_dynamic_port", alive and "Allocated port" in err, f"alive={alive} err={err.strip()[-120:]!r}")

    # -R on a privileged port as a non-root user: refused (OpenSSH rule); a high port still works
    p = fwd_client(ssh, user, "-R", f"127.0.0.1:1023:127.0.0.1:{echo_port}")
    try:
        rc = p.wait(timeout=25)
    except subprocess.TimeoutExpired:
        rc = None
    stop(p)
    step("fwd_remote_privport_refused", rc not in (None, 0), f"rc={rc}")

    # no-port-forwarding / restrict: both directions refused
    for opt in ("no-port-forwarding", "restrict"):
        with_opts(opt)
        lp = free_port()
        p = errwatch(fwd_client(ssh, user, "-L", f"{lp}:127.0.0.1:22"))
        got = tcp_exchange(lp, want=b"SSH-", wait=40, abort=lambda: nref(p, L_REFUSED) >= L_TIMES)
        ref = not got.startswith(b"SSH-") and refused_by(p, L_REFUSED, L_TIMES)
        stop(p)
        step(f"fwd_local_denied_{opt.replace('-', '_')}", ref, f"got={got[:20]!r} err={errtxt(p)[-150:]!r}")
        p = fwd_client(ssh, user, "-R", f"127.0.0.1:{rp}:127.0.0.1:{echo_port}")
        try:
            rc = p.wait(timeout=25)
        except subprocess.TimeoutExpired:
            rc = None
        stop(p)
        step(f"fwd_remote_denied_{opt.replace('-', '_')}", rc not in (None, 0), f"rc={rc}")

    # permitopen: only the listed destination
    with_opts('permitopen="127.0.0.1:22"')
    lp = free_port()
    p = fwd_client(ssh, user, "-L", f"{lp}:127.0.0.1:22")
    got = tcp_exchange(lp, want=b"SSH-")
    stop(p)
    step("fwd_permitopen_allowed", got.startswith(b"SSH-"), f"got={got[:20]!r}")
    lp = free_port()
    p = errwatch(fwd_client(ssh, user, "-L", f"{lp}:127.0.0.1:{echo_port}"))
    got = tcp_exchange(lp, payload=b"x\n", want=b"x", wait=40, abort=lambda: nref(p, L_REFUSED) >= L_TIMES)
    ref = b"x" not in got and refused_by(p, L_REFUSED, L_TIMES)
    stop(p)
    step("fwd_permitopen_refused", ref, f"got={got[:20]!r} err={errtxt(p)[-150:]!r}")

    # permitlisten: only the listed remote port
    with_opts(f'permitlisten="{rp}"')
    p = fwd_client(ssh, user, "-R", f"127.0.0.1:{rp + 1}:127.0.0.1:{echo_port}")
    try:
        rc = p.wait(timeout=25)
    except subprocess.TimeoutExpired:
        rc = None
    stop(p)
    step("fwd_permitlisten_refused", rc not in (None, 0), f"rc={rc}")
    p = errwatch(fwd_client(ssh, user, "-R", f"127.0.0.1:{rp}:127.0.0.1:{echo_port}", "-v"))
    wait_remote_fwd(p)
    lp2 = free_port()
    p2 = fwd_client(ssh, user, "-L", f"{lp2}:127.0.0.1:{rp}")
    got = tcp_exchange(lp2, payload=b"ping-P\n", want=b"ping-P")
    stop(p)
    stop(p2)
    if b"ping-P" not in got:
        _, sl, _ = sudo_sh(ssh, user, pw, "tail -40 /var/log/sshd.log")
        print(f"DIAG permitlisten -R_rc={p.returncode} -L_rc={p2.returncode} -R_err={errtxt(p)[-600:]!r} sshd.log: {sl[-3000:]!r}", flush=True)
    step("fwd_permitlisten_allowed", b"ping-P" in got, f"got={got[:20]!r}")
    srv.close()
    set_keys(ssh, user, pw, pub)


def sudo_sh(ssh, user, pw, script):
    # key login: a password login would itself trigger the rehash being tested
    return ssh.run(user, f"sudo -S -p '' sh -c \"{script}\"", key=True, stdin=(pw + "\n").encode())


def write_cmd(path, text):
    """Shell fragment replacing `path` with `text` (single-quoted printf args; '$' escaped for the outer double quotes)."""
    args = " ".join("'" + l.replace("'", "'\\''") + "'" for l in text.splitlines())
    return ("printf '%s\\n' " + args + f" > {path}").replace("$", "\\$")


def sudo_write(ssh, user, pw, path, text, then=""):
    """Replace `path` with `text` as root.
    `then` is more shell (no '$' or double quotes) run in the SAME sudo: with real PAM (musl crypt) a
    legacy $sha256$ hash cannot authenticate sudo, so nothing may need a second sudo while one is planted."""
    return sudo_sh(ssh, user, pw, write_cmd(path, text) + (f"; {then}" if then else ""))


def accounts_extra(ssh, user, pw, tmp):
    """keyboard-interactive, legacy $sha256$ rehash on login, expiry-time=, environment=."""
    import hashlib
    pub = open(ssh.key + ".pub").read().strip()

    def with_opts(opts):
        return set_keys(ssh, user, pw, f"{opts} {pub}" if opts else pub)

    # keyboard-interactive: one hidden Password prompt through the conversation
    argv = ["ssh", *ssh.kbd_opts(), "-p", str(ssh.port), f"{user}@{ssh.host}", "id -un"]
    r = subprocess.run(argv, capture_output=True, timeout=60, env=ssh.env(pw), stdin=subprocess.DEVNULL)
    step("kbdint_login", r.returncode == 0 and r.stdout.decode().strip() == user,
         f"rc={r.returncode} err={r.stderr.decode()[-120:]!r}")
    r = subprocess.run(argv, capture_output=True, timeout=60, env=ssh.env("wrong-" + pw), stdin=subprocess.DEVNULL)
    step("kbdint_wrong_password", r.returncode == 255, f"rc={r.returncode}")

    # expiry-time=
    ok = with_opts('expiry-time="20200101"')
    rc, out, err = ssh.run(user, "id -un", key=True)
    step("akopt_expired", ok and rc == 255, f"rc={rc}")
    ok = with_opts('expiry-time="20990101Z"')
    rc, out, err = ssh.run(user, "id -un", key=True)
    step("akopt_not_expired", ok and rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")

    # environment= is ignored while PermitUserEnvironment is no (the default)
    ok = with_opts('environment="SSHSMOKE_ENV=leaked"')
    rc, out, err = ssh.run(user, "echo [$SSHSMOKE_ENV]", key=True)
    step("akopt_environment_default_no", ok and rc == 0 and out.strip() == "[]", f"rc={rc} out={out.strip()!r}")
    set_keys(ssh, user, pw, pub)

    # legacy $sha256$ shadow field: verifies, and a successful login rewrites it to $6$
    rc, orig, err = sudo_sh(ssh, user, pw, "cat /etc/shadow")
    if rc != 0 or f"\n{user}:" not in "\n" + orig:
        step("rehash_legacy", False, f"cannot read /etc/shadow via sudo rc={rc} err={err.strip()[-100:]!r}")
        return
    legacy = "$sha256$lnd0$" + hashlib.sha256(b"lnd0" + pw.encode()).hexdigest()
    lines = [(f"{user}:{legacy}:" + l.split(":", 2)[2]) if l.startswith(user + ":") else l for l in orig.splitlines()]
    rc, mid, err = sudo_write(ssh, user, pw, "/etc/shadow", "\n".join(lines) + "\n", then="cat /etc/shadow")
    primed = rc == 0 and f"{user}:$sha256$" in mid
    rc, out, err = ssh.run(user, "id -un", password=pw)
    login_ok = rc == 0 and out.strip() == user
    time.sleep(1)
    rc3, after, _ = sudo_sh(ssh, user, pw, "cat /etc/shadow")
    new = [l for l in after.splitlines() if l.startswith(user + ":")]
    others_same = [l for l in after.splitlines() if not l.startswith(user + ":")] == \
                  [l for l in orig.splitlines() if not l.startswith(user + ":")]
    step("rehash_legacy", primed and login_ok and new and new[0].split(":")[1].startswith("$6$") and others_same,
         f"primed={primed} login={login_ok} field={(new[0][:30] if new else None)!r} others_same={others_same}")
    rc, out, err = ssh.run(user, "id -un", password=pw)
    step("rehash_login_again", rc == 0 and out.strip() == user, f"rc={rc}")
    sudo_write(ssh, user, pw, "/etc/shadow", orig)


SSHD2_PORT = 2222
SSHD2_BIN = os.environ.get("SSHDCFG_BIN", "/usr/sbin/sshd")


def sshd2_start(ssh, user, pw, conf, env="", flags=""):
    """(Re)start a second sshd (root, port 2222, config `conf`) in the guest; True when it listens."""
    start = "\n".join([
        "trap '' HUP",  # the ssh session's hangup must not take the daemon down (no setsid in the guest)
        "kill $(cat /tmp/sshdcfg.pid 2>/dev/null) 2>/dev/null; sleep 1",
        ": > /tmp/sshdcfg.log",
        f"{env} {SSHD2_BIN} {flags} -f /tmp/sshdcfg.conf -p {SSHD2_PORT} -e </dev/null >/tmp/sshdcfg.log 2>&1 &",
        "echo $! > /tmp/sshdcfg.pid",
        "for i in 1 2 3 4 5 6 7 8 9 10; do grep -q ready /tmp/sshdcfg.log && exit 0; sleep 1; done; exit 1",
    ])
    # one sudo round trip: write the config and the start script, run it
    rc, out, err = sudo_sh(ssh, user, pw, write_cmd("/tmp/sshdcfg.conf", conf) + "; " + write_cmd("/tmp/sshdcfg-start.sh", start)
                           + "; sh /tmp/sshdcfg-start.sh")
    if rc != 0:
        _, lg, _ = sudo_sh(ssh, user, pw, "cat /tmp/sshdcfg.log /tmp/sshdcfg-start.sh")
        print(f"sshdcfg: second sshd did not start: rc={rc} out={out.strip()[-200:]!r} err={err.strip()[-200:]!r} log={lg[-600:]!r}", flush=True)
    return rc == 0


def with_base(base, extra):
    """`base` + `extra` without the base lines whose keyword `extra` sets before its first Match: the first value counts."""
    own = {l.split()[0].lower() for l in re.split(r"(?m)^Match ", extra)[0].splitlines() if l.strip()}
    return "".join(l + "\n" for l in base.splitlines() if l.split()[0].lower() not in own) + extra


def cert_run(ssh2, user, ukey, cert, cmd, extra=()):
    argv = ["ssh", *ssh2.base_opts(), "-o", "PreferredAuthentications=publickey", "-o", "BatchMode=yes",
            "-o", "IdentitiesOnly=yes", "-i", ukey, *(["-o", f"CertificateFile={cert}"] if cert else []), *extra,
            "-p", str(ssh2.port), f"{user}@{ssh2.host}", cmd]
    r = subprocess.run(argv, capture_output=True, timeout=90, stdin=subprocess.DEVNULL)
    return r.returncode, r.stdout.decode(errors="replace"), r.stderr.decode(errors="replace")


def sshdcfg(ssh, user, pw, tmp):
    """sshd_config Match blocks, ForceCommand, AllowTcpForwarding and user certificates
    (TrustedUserCAKeys, authorized_keys cert-authority), AuthorizedPrincipalsFile, RevokedKeys (plain + KRL),
    Match Host/LocalAddress/RDomain, PermitUserEnvironment and the read-only /etc rehash, on a second sshd (port 2222) reached
    through the first one with ProxyCommand -W."""
    import socket
    import threading
    pub = open(ssh.key + ".pub").read().strip()
    set_keys(ssh, user, pw, pub)
    global SSHD2_BIN
    if os.environ.get("SSHDCFG_UPLOAD"):  # fail-first runs: test another sshd build as the second daemon
        with open(os.environ["SSHDCFG_UPLOAD"], "rb") as f:
            ssh.run(user, "cat > /tmp/sshd-under-test && chmod 755 /tmp/sshd-under-test", key=True, stdin=f.read(), timeout=300)
        SSHD2_BIN = "/tmp/sshd-under-test"
    ssh2 = Ssh("127.0.0.1", SSHD2_PORT, tmp)
    ssh2.key = ssh.key
    ssh2.known = os.path.join(tmp, "known_hosts2")
    ssh2.askpass = ssh.askpass
    ssh2.proxy = " ".join(["ssh", *ssh.key_opts(), "-p", str(ssh.port), "-W", "%h:%p", f"{user}@{ssh.host}"])
    base = "HostKey /etc/ssh/ssh_host_ed25519_key\nPermitRootLogin no\nPasswordAuthentication yes\nPubkeyAuthentication yes\n"

    def conf(extra):
        ok = sshd2_start(ssh, user, pw, with_base(base, extra))
        if not ok:
            step("cfg_second_sshd_starts", False, extra[:80].replace("\n", "|"))
        return ok

    def login(cmd="id -un", password=False):
        if password:
            return ssh2.run(user, cmd, password=pw)
        return ssh2.run(user, cmd, key=True)

    rc, gname, _ = ssh.run(user, "id -gn", key=True)
    gname = gname.strip() or user

    def put(path, data):
        r = ssh.run(user, f"cat > {path}", key=True, stdin=data if isinstance(data, bytes) else data.encode())
        return r[0] == 0

    if section_on("match"):
        # --- Match blocks, ForceCommand ---------------------------------------
        if not conf("Match User nobody-such\n  PasswordAuthentication no\n"):
            return
        rc, out, err = login(password=True)
        step("cfg_match_user_other_keeps_password", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        conf("Match User " + user + "\n  PasswordAuthentication no\n")
        rc, out, err = login(password=True)
        step("cfg_match_user_disables_password", rc == 255, f"rc={rc}")
        rc, out, err = login()
        step("cfg_match_user_pubkey_still_ok", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        conf("Match User !" + user + "\n  PasswordAuthentication no\n")
        rc, out, err = login(password=True)
        step("cfg_match_user_negation", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        conf("PasswordAuthentication no\nMatch User " + user + "\n  PasswordAuthentication yes\n")
        rc, out, err = login(password=True)
        step("cfg_match_overrides_global", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        conf("PubkeyAuthentication no\nMatch User " + user + "\n  PubkeyAuthentication yes\n")
        rc, out, err = login()
        step("cfg_match_enables_pubkey", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")

        conf(f"Match Group {gname}\n  ForceCommand echo grp-forced\n")
        rc, out, err = login()
        step("cfg_match_group", out.strip() == "grp-forced", f"rc={rc} out={out.strip()!r}")
        conf("Match Address 127.0.0.0/8\n  ForceCommand echo addr-forced\n")
        rc, out, err = login()
        step("cfg_match_address", out.strip() == "addr-forced", f"rc={rc} out={out.strip()!r}")
        conf("Match Address 10.99.*,!10.99.1.1\n  ForceCommand echo addr-forced\n")
        rc, out, err = login()
        step("cfg_match_address_miss", rc == 0 and out.strip() == user, f"rc={rc} out={out.strip()!r}")
        conf(f"Match User {user} LocalPort {SSHD2_PORT}\n  ForceCommand echo lp-forced\nMatch User {user} LocalPort 1\n  ForceCommand echo wrong\n")
        rc, out, err = login()
        step("cfg_match_localport_all_criteria", out.strip() == "lp-forced", f"rc={rc} out={out.strip()!r}")
        conf(f"Match User {user} LocalPort 1\n  ForceCommand echo wrong\nMatch all\n  ForceCommand echo all-forced\n")
        rc, out, err = login()
        step("cfg_match_all", out.strip() == "all-forced", f"rc={rc} out={out.strip()!r}")
        conf(f"Match User {user}\n  ForceCommand echo first\nMatch all\n  ForceCommand echo second\n")
        rc, out, err = login()
        step("cfg_match_first_value_wins", out.strip() == "first", f"rc={rc} out={out.strip()!r}")
        conf("ForceCommand echo orig=$SSH_ORIGINAL_COMMAND\n")
        rc, out, err = login("hello world")
        step("cfg_forcecommand_original_command", out.strip() == "orig=hello world", f"rc={rc} out={out.strip()!r}")
        rc, out, err = sudo_sh(ssh, user, pw, f"printf 'Match Bogus x\\\\n' > /tmp/sshdcfg-bad.conf; {SSHD2_BIN} -t -f /tmp/sshdcfg-bad.conf")
        step("cfg_match_bad_criterion_rejected", rc != 0, f"rc={rc} err={err.strip()[-100:]!r}")

    if section_on("access"):
        # --- AllowUsers, DenyUsers, AllowGroups, DenyGroups, unsupported keywords ----
        for name, extra, want in (
                ("allowusers_listed", f"AllowUsers nobody-such {user}\n", True),
                ("allowusers_pattern", f"AllowUsers {user[:3]}*\n", True),
                ("allowusers_other", "AllowUsers nobody-such\n", False),
                ("allowusers_lines_add_up", f"AllowUsers nobody-such\nAllowUsers {user}\n", True),
                ("allowusers_address", f"AllowUsers {user}@127.0.0.0/8\n", True),
                ("allowusers_other_address", f"AllowUsers {user}@192.0.2.0/24\n", False),
                ("denyusers", f"AllowUsers {user}\nDenyUsers {user}\n", False),
                ("allowgroups", f"AllowGroups {gname}\n", True),
                ("allowgroups_other", "AllowGroups nobody-such\n", False),
                ("denygroups", f"DenyGroups {gname}\n", False),
                ("allowusers_in_match", f"AllowUsers nobody-such\nMatch User {user}\n  AllowUsers {user}\n", True),
                ("first_value_counts", "PubkeyAuthentication no\nPubkeyAuthentication yes\n", False)):
            if conf(extra):
                rc, out, err = login()
                step(f"cfg_{name}", (rc == 0 and out.strip() == user) if want else rc == 255, f"rc={rc} err={err.strip()[-100:]!r}")
        if conf("DenyUsers nobody-such\nAllowGroups nobody-such\n"):
            rc, out, err = login(password=True)
            step("cfg_rules_apply_to_passwords", rc == 255, f"rc={rc}")
        for name, line, good in (
                ("unknown", "AlowUsers x", False), ("authenticationmethods", "AuthenticationMethods publickey,password", False),
                ("chroot", "ChrootDirectory /srv", False), ("include", "Include /etc/ssh/sshd_conf*", False), ("include_of_nothing", "Include /etc/ssh/no-such-dir/*.conf", True),
                ("in_match", "Match all\n  PermitTTY no", False), ("grace_time", "LoginGraceTime=2m", True),
                ("limits_keep_default", "LoginGraceTime soon\nMaxAuthTries many\nMaxStartups x:y", True), ("harmless", "X11Forwarding no\nUsePAM yes", True)):
            rc, out, err = sudo_sh(ssh, user, pw, write_cmd("/tmp/sshdcfg-kw.conf", line) + f"; {SSHD2_BIN} -t -f /tmp/sshdcfg-kw.conf")
            step(f"cfg_keyword_{name}", rc == 0 if good else (rc == 1 and "line " in out + err), f"rc={rc} err={(out + err).strip()[-120:]!r}")
        # A restriction that cannot be enforced refuses logins; the server keeps running and counts a changed file.
        for name, extra, want in (("restriction", "ChrootDirectory /srv\n", False), ("unknown", "AlowUsers x\n", False),
                                  ("in_this_match", f"Match User {user}\n  ChrootDirectory /srv\n", False),
                                  ("in_another_match", "Match User nobody-such\n  ChrootDirectory /srv\n", True),
                                  ("bad_list", "AllowUsers\n", False), ("global_in_match", "Match all\n  MaxStartups 5\n", True)):
            if conf(extra):
                rc, out, err = login()
                step(f"cfg_refuse_{name}", (rc == 0 and out.strip() == user) if want else rc == 255, f"rc={rc} err={err.strip()[-100:]!r}")
        # --- development password: accepted here, because this image was built for a VM ----
        rc, out, err = ssh.run(user, "cat /proc/cmdline", key=True)
        step("cfg_vm_image_mark", "leandros.vmimage=1" in out.split(), f"cmdline={out.strip()[-160:]!r}")
        if pw == user and conf("DevPasswordAuthentication no\n"):
            rc, out, err = login(password=True)
            step("cfg_dev_password_no", rc == 255, f"rc={rc}")
        # --- key files: only a regular file of a sane size, a refusal comes at once ----
        conf("AuthorizedKeysFile .ssh/sshsmoke_keys\n")
        for name, make, want in (("regular", f"cp .ssh/authorized_keys {{f}}; chmod 600 {{f}}", True),
                                 ("device", "ln -s /dev/zero {f}", False), ("fifo", "mkfifo {f}; chmod 600 {f}", False),
                                 ("large", "cp .ssh/authorized_keys {f}; chmod 600 {f}; dd if=/dev/zero of={f} bs=1M seek=2 count=1", False)):
            f = ".ssh/sshsmoke_keys"
            ssh.run(user, f"rm -f {f}; " + make.format(f=f), key=True)
            t0 = time.time()
            rc, out, err = login()
            took = time.time() - t0
            step(f"cfg_keyfile_{name}", (rc == 0) if want else (rc == 255 and took < 60), f"rc={rc} {took:.1f}s err={err.strip()[-100:]!r}")
        ssh.run(user, "rm -f .ssh/sshsmoke_keys", key=True)

    if section_on("forward"):
        # --- AllowTcpForwarding -----------------------------------------------
        srv = socket.socket()
        srv.bind(("127.0.0.1", 0))
        srv.listen(8)
        echo_port = srv.getsockname()[1]

        def echo():
            while True:
                try:
                    c, _ = srv.accept()
                except OSError:
                    return
                try:
                    c.sendall(c.recv(256))
                except OSError:
                    pass
                c.close()

        threading.Thread(target=echo, daemon=True).start()

        lastl = [""]
        lastr = [""]  # what the -R client said when it neither forwarded nor was refused

        def can_local(pat=L_REFUSED, n=L_TIMES):  # -L to the guest's own port 22 (the target is resolved by the guest); True / False (refused) / None
            lp = free_port()
            p = errwatch(fwd_client(ssh2, user, "-L", f"{lp}:127.0.0.1:22"))
            got = tcp_exchange(lp, want=b"SSH-", wait=40, abort=lambda: nref(p, pat) >= n)
            ok = got.startswith(b"SSH-")
            ref = not ok and refused_by(p, pat, n)
            stop(p)
            lastl[:] = [errtxt(p)[-200:]]
            return fwd_outcome(ok, ref)

        def can_remote():  # -R on the second sshd, read back through a -L on the first; True / False (refused) / None
            rp, lp = free_port(), free_port()
            p = errwatch(fwd_client(ssh2, user, "-R", f"127.0.0.1:{rp}:127.0.0.1:{echo_port}"))
            p2 = fwd_client(ssh, user, "-L", f"{lp}:127.0.0.1:{rp}")
            got = tcp_exchange(lp, payload=b"ping-R\n", want=b"ping-R", wait=40, abort=lambda: p.poll() is not None)
            ok = b"ping-R" in got
            ref = not ok and p.poll() is not None and refused_by(p, R_REFUSED)  # ExitOnForwardFailure ended the client
            rc = p.poll()  # None = still running when the exchange ended
            stop(p)
            stop(p2)
            lastr[:] = [f" -R client rc={rc} got={got!r} err={errtxt(p)[-400:]!r}" if not ok and not ref else ""]
            return fwd_outcome(ok, ref)

        for mode, want_l, want_r in (("yes", True, True), ("all", True, True), ("local", True, False),
                                     ("remote", False, True), ("no", False, False)):
            conf(f"AllowTcpForwarding {mode}\n")
            l, r = can_local(), can_remote()  # a refused case ends at once on the client's refusal message
            step(f"cfg_allowtcpforwarding_{mode}", (l, r) == (want_l, want_r), f"local={l} remote={r}{lastr[0]}")
        conf(f"AllowTcpForwarding yes\nMatch User {user}\n  AllowTcpForwarding local\n")
        l, r = can_local(), can_remote()
        step("cfg_allowtcpforwarding_match", (l, r) == (True, False), f"local={l} remote={r}{lastr[0]}")
        set_keys(ssh, user, pw, pub)
        conf("AllowTcpForwarding no\n")  # the key allows forwarding, the config does not
        l, r = can_local(), can_remote()
        set_keys(ssh, user, pw, f"no-port-forwarding {pub}")
        conf("AllowTcpForwarding yes\n")  # the key forbids it, the config allows
        l2 = can_local(STDIO_REFUSED, 1)  # the key blocks the -W hop of the second sshd's client
        set_keys(ssh, user, pw, pub)
        step("cfg_allowtcpforwarding_most_restrictive", l is False and r is False and l2 is False, f"cfg_no: l={l} r={r} key_no: l={l2} err={lastl[0]!r}{lastr[0]}")
        srv.close()

    # --- user certificates --------------------------------------------------
    def keygen(*a):
        return subprocess.run(["ssh-keygen", "-q", "-N", "", *a], capture_output=True).returncode == 0

    ca, ca2, uk = (os.path.join(tmp, n) for n in ("ca", "ca2", "ukey"))
    ok = keygen("-t", "ed25519", "-f", ca) and keygen("-t", "ed25519", "-f", ca2) and keygen("-t", "ed25519", "-f", uk)

    def sign(n, caf=ca, principals=user, *opts):
        cp = os.path.join(tmp, f"{n}.pub")
        shutil.copy(uk + ".pub", cp)
        r = subprocess.run(["ssh-keygen", "-q", "-s", caf, "-I", n, "-n", principals, *opts, cp], capture_output=True)
        return os.path.join(tmp, f"{n}-cert.pub") if r.returncode == 0 else None

    if not ok:
        step("cert_keygen", False, "ssh-keygen failed")
        return
    cap = open(ca + ".pub").read().strip()
    sudo_write(ssh, user, pw, "/tmp/sshdcfg-ca.pub", cap)
    if section_on("certs"):
        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nAuthorizedKeysFile /dev/null\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("ok"), "id -un")
        step("cert_trusted_ca_login", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, None, "id -un")
        step("cert_bare_key_refused", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("badp", ca, "someoneelse"), "id -un")
        step("cert_wrong_principal", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("two", ca, f"x,{user},y"), "id -un")
        step("cert_principal_in_list", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("exp", ca, user, "-V", "20200101:20200102"), "id -un")
        step("cert_expired", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("future", ca, user, "-V", "20990101:20991231"), "id -un")
        step("cert_not_yet_valid", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("other", ca2), "id -un")
        step("cert_untrusted_ca", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("fc", ca, user, "-O", "force-command=echo cert-forced"), "id -un")
        step("cert_force_command", out.strip() == "cert-forced", f"rc={rc} out={out.strip()!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("srcno", ca, user, "-O", "source-address=10.99.0.0/16"), "id -un")
        step("cert_source_address_refused", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("srcok", ca, user, "-O", "source-address=127.0.0.0/8"), "id -un")
        step("cert_source_address_allowed", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("unk", ca, user, "-O", "critical:xyz=1"), "id -un")
        step("cert_unknown_critical_option", rc == 255, f"rc={rc}")
        c = sign("hostc", ca, user, "-h")
        rc, out, err = cert_run(ssh2, user, uk, c, "id -un") if c else (255, "", "")
        step("cert_host_cert_refused", rc == 255, f"rc={rc}")
        for kt in ("ecdsa", "rsa"):
            k2 = os.path.join(tmp, "uk-" + kt)
            if keygen("-t", kt, "-f", k2):
                subprocess.run(["ssh-keygen", "-q", "-s", ca, "-I", kt, "-n", user, k2 + ".pub"], capture_output=True)
                rc, out, err = cert_run(ssh2, user, k2, k2 + "-cert.pub", "id -un")
                step(f"cert_{kt}_user_key", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")

        # authorized_keys cert-authority
        conf("")
        set_keys(ssh, user, pw, f"{pub}\ncert-authority {cap}")
        rc, out, err = cert_run(ssh2, user, uk, sign("ak1"), "id -un")
        step("cert_authority_line_login", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, ca, None, "id -un")
        step("cert_authority_key_is_not_a_login_key", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("ak2", ca2), "id -un")
        step("cert_authority_other_ca_refused", rc == 255, f"rc={rc}")
        set_keys(ssh, user, pw, f'{pub}\ncert-authority,principals="deploy,ops-*" {cap}')
        rc, out, err = cert_run(ssh2, user, uk, sign("ak3", ca, "deploy"), "id -un")
        step("cert_authority_principals_option", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("ak4", ca, user), "id -un")
        step("cert_authority_principals_excludes_username", rc == 255, f"rc={rc}")
        set_keys(ssh, user, pw, f'{pub}\ncert-authority,from="10.99.*" {cap}')
        rc, out, err = cert_run(ssh2, user, uk, sign("ak5"), "id -un")
        step("cert_authority_from_option", rc == 255, f"rc={rc}")
        set_keys(ssh, user, pw, f'{pub}\ncommand="echo line-forced",cert-authority {cap}')
        rc, out, err = cert_run(ssh2, user, uk, sign("ak6"), "id -un")
        step("cert_authority_command_option", out.strip() == "line-forced", f"rc={rc} out={out.strip()!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("ak7", ca, user, "-O", "force-command=echo other"), "id -un")
        step("cert_force_command_conflict", rc == 255, f"rc={rc}")
    if section_on("matchhost"):
        # --- Match Host / LocalAddress / RDomain ---------------------------------
        set_keys(ssh, user, pw, pub)

        def match_case(name, crit, forced):
            conf(f"Match {crit}\n  ForceCommand echo mx\n")
            rc, out, err = login()
            want = "mx" if forced else user
            step(name, rc == 0 and out.strip() == want, f"rc={rc} out={out.strip()!r} want={want!r}")

        match_case("cfg_match_host_pattern", "Host 127.0.0.*", True)
        match_case("cfg_match_host_other", "Host 10.*,192.168.*", False)
        match_case("cfg_match_host_negated", "Host !127.0.0.1,*", False)
        match_case("cfg_match_host_star_negated_other", "Host *,!10.1.1.1", True)
        match_case("cfg_match_host_and_user", f"Host 127.0.0.1 User {user}", True)
        match_case("cfg_match_localaddress_cidr", "LocalAddress 127.0.0.0/8", True)
        match_case("cfg_match_localaddress_other_cidr", "LocalAddress 10.0.0.0/8", False)
        match_case("cfg_match_localaddress_list", "LocalAddress 192.168.0.0/16,127.0.0.1", True)
        match_case("cfg_match_localaddress_negated", "LocalAddress 127.0.0.0/8,!127.0.0.1", False)
        match_case("cfg_match_localaddress_exact", "LocalAddress 127.0.0.1", True)
        match_case("cfg_match_rdomain_default", "RDomain default", True)
        match_case("cfg_match_rdomain_other", "RDomain blue", False)
        match_case("cfg_match_rdomain_negated", "RDomain !default", False)
        match_case("cfg_match_rdomain_star", "RDomain *", True)
        match_case("cfg_match_and_mismatch", "Host 127.0.0.1 LocalAddress 10.0.0.0/8", False)
        # UseDNS no: the "host name" is the client address, so a name never matches.
        match_case("cfg_match_host_name_not_resolved", "Host localhost", False)
        match_case("cfg_match_host_negated_name", "Host *,!localhost", True)
        match_case("cfg_match_host_dns_suffix_not_resolved", "Host *.localdomain", False)
        match_case("cfg_match_and_all_match", f"Host 127.0.0.1 LocalAddress 127.0.0.0/8 RDomain default LocalPort {SSHD2_PORT}", True)

    if section_on("principals"):
        # --- AuthorizedPrincipalsFile (certificates signed by a TrustedUserCAKeys CA) ----
        sudo_sh(ssh, user, pw, "mkdir -p /etc/ssh/principals; chmod 755 /etc/ssh/principals")
        sudo_write(ssh, user, pw, f"/etc/ssh/principals/{user}", "# principals\ndeploy\n\nops\nrelease")
        sudo_sh(ssh, user, pw, f"chmod 644 /etc/ssh/principals/{user}")
        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nAuthorizedKeysFile /dev/null\nAuthorizedPrincipalsFile /etc/ssh/principals/%u\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf1", ca, "deploy"), "id -un")
        step("cfg_principals_file_listed", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf2", ca, "x,release"), "id -un")
        step("cfg_principals_file_second_cert_principal", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf3", ca, user), "id -un")
        step("cfg_principals_file_username_not_implicit", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf4", ca, "stranger"), "id -un")
        step("cfg_principals_file_unlisted", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf5", ca, "# principals"), "id -un")
        step("cfg_principals_file_comment_not_a_name", rc == 255, f"rc={rc}")
        sudo_sh(ssh, user, pw, f"chmod 664 /etc/ssh/principals/{user}")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf6", ca, "deploy"), "id -un")
        step("cfg_principals_file_strict_modes", rc == 255, f"rc={rc}")
        sudo_sh(ssh, user, pw, f"chmod 644 /etc/ssh/principals/{user}")
        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nAuthorizedKeysFile /dev/null\nAuthorizedPrincipalsFile /etc/ssh/principals/missing-%u\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf7", ca, user), "id -un")
        step("cfg_principals_file_missing_refuses", rc == 255, f"rc={rc}")
        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nAuthorizedKeysFile /dev/null\nAuthorizedPrincipalsFile none\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf8", ca, user), "id -un")
        step("cfg_principals_file_none_uses_username", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nAuthorizedKeysFile /dev/null\nAuthorizedPrincipalsFile %h/.sshd-principals\n")
        put(".sshd-principals", 'viahome\ncommand="echo princ-forced" cmdname\nfrom="10.99.*" remote-only\n')
        sudo_sh(ssh, user, pw, f"chmod 600 ~{user}/.sshd-principals 2>/dev/null; chown {user} ~{user}/.sshd-principals 2>/dev/null; true")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf9", ca, "viahome"), "id -un")
        step("cfg_principals_file_home_token", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf10", ca, "cmdname"), "id -un")
        step("cfg_principals_file_line_command_option", rc == 0 and out.strip() == "princ-forced", f"rc={rc} out={out.strip()!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf11", ca, "remote-only"), "id -un")
        step("cfg_principals_file_line_from_option", rc == 255, f"rc={rc}")
        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nAuthorizedKeysFile /dev/null\nAuthorizedPrincipalsFile %u/%q\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf12", ca, user), "id -un")
        step("cfg_principals_file_unknown_token", rc == 255, f"rc={rc}")
        sudo_write(ssh, user, pw, f"/etc/ssh/principals/%{user}", "pct")
        sudo_sh(ssh, user, pw, f"chmod 644 /etc/ssh/principals/%{user}")
        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nAuthorizedKeysFile /dev/null\nAuthorizedPrincipalsFile /etc/ssh/principals/%%%u\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf13", ca, "pct"), "id -un")
        step("cfg_principals_file_percent_token", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        # not consulted for a cert-authority line of authorized_keys (that has principals=)
        conf("AuthorizedPrincipalsFile /etc/ssh/principals/missing-%u\n")
        set_keys(ssh, user, pw, f"{pub}\ncert-authority {cap}")
        rc, out, err = cert_run(ssh2, user, uk, sign("pf14", ca, user), "id -un")
        step("cfg_principals_file_not_for_cert_authority_line", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        set_keys(ssh, user, pw, pub)
        sudo_sh(ssh, user, pw, "rm -rf /etc/ssh/principals")

    if section_on("revoked"):
        # --- RevokedKeys: plain list ------------------------------------------------
        cabits = open(ca + ".pub").read()
        ca2bits = open(ca2 + ".pub").read()
        ukbits = open(uk + ".pub").read()
        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nRevokedKeys /tmp/sshdcfg-revoked\n")
        put("/tmp/sshdcfg-revoked", "# nothing revoked yet\n" + ca2bits)
        rc, out, err = login()
        step("cfg_revoked_plain_other_key_listed_login_ok", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        c1 = sign("rv1")
        rc, out, err = cert_run(ssh2, user, uk, c1, "id -un")
        step("cfg_revoked_plain_cert_ok", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        put("/tmp/sshdcfg-revoked", "# the login key\n" + pub + "\n")
        rc, out, err = login()
        step("cfg_revoked_plain_key_refused", rc == 255, f"rc={rc}")
        put("/tmp/sshdcfg-revoked", cabits)
        rc, out, err = cert_run(ssh2, user, uk, sign("rv2"), "id -un")
        step("cfg_revoked_plain_ca_refused", rc == 255, f"rc={rc}")
        rc, out, err = login()
        step("cfg_revoked_plain_ca_leaves_plain_key", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        put("/tmp/sshdcfg-revoked", ukbits)
        rc, out, err = cert_run(ssh2, user, uk, sign("rv3"), "id -un")
        step("cfg_revoked_plain_cert_subject_key_refused", rc == 255, f"rc={rc}")
        put("/tmp/sshdcfg-revoked", open(c1).read())
        rc, out, err = cert_run(ssh2, user, uk, c1, "id -un")
        step("cfg_revoked_plain_cert_itself_refused", rc == 255, f"rc={rc}")
        sudo_sh(ssh, user, pw, "rm -f /tmp/sshdcfg-revoked")
        rc, out, err = login()
        step("cfg_revoked_unreadable_refuses_key", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("rv4"), "id -un")
        step("cfg_revoked_unreadable_refuses_cert", rc == 255, f"rc={rc}")
        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nRevokedKeys none\n")
        rc, out, err = login()
        step("cfg_revoked_none_login_ok", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")

        # --- RevokedKeys: OpenSSH binary KRL (ssh-keygen -k) -------------------------
        def krl(name, spec, ca_pub=None):
            sp, out = os.path.join(tmp, name + ".spec"), os.path.join(tmp, name + ".krl")
            with open(sp, "w") as f:
                f.write("\n".join(spec) + "\n")
            if os.path.exists(out):
                os.unlink(out)
            r = subprocess.run(["ssh-keygen", "-q", "-k", "-f", out, *(["-s", ca_pub] if ca_pub else []), sp], capture_output=True)
            if r.returncode != 0:
                print(f"sshdcfg: ssh-keygen -k {name}: {r.stderr.decode(errors='replace')[-200:]!r}", flush=True)
                return None
            return open(out, "rb").read()

        def use_krl(data):
            return data is not None and put("/tmp/sshdcfg-revoked", data)

        conf("TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nRevokedKeys /tmp/sshdcfg-revoked\n")
        ok = use_krl(krl("k1", ["key: " + ca2bits.strip()]))
        rc, out, err = login()
        step("cfg_krl_unrelated_key_login_ok", ok and rc == 0 and out.strip() == user, f"ok={ok} rc={rc} err={err.strip()[-100:]!r}")
        ok = use_krl(krl("k2", ["key: " + pub]))
        rc, out, err = login()
        step("cfg_krl_explicit_key_refused", ok and rc == 255, f"ok={ok} rc={rc}")
        ok = use_krl(krl("k3", ["sha256: " + pub]))
        rc, out, err = login()
        step("cfg_krl_sha256_key_refused", ok and rc == 255, f"ok={ok} rc={rc}")
        ok = use_krl(krl("k4", ["key: " + ca2bits.strip()]))
        ok = use_krl(krl("k4b", ["sha256: " + ca2bits.strip()])) and ok
        rc, out, err = login()
        step("cfg_krl_sha256_other_key_login_ok", ok and rc == 0 and out.strip() == user, f"ok={ok} rc={rc} err={err.strip()[-100:]!r}")
        ok = use_krl(krl("k4s", ["sha1: " + ca2bits.strip()]))
        rc, out, err = login()
        step("cfg_krl_sha1_other_key_login_ok", ok and rc == 0 and out.strip() == user, f"ok={ok} rc={rc} err={err.strip()[-100:]!r}")
        ok = use_krl(krl("k3s", ["sha1: " + pub]))
        rc, out, err = login()
        step("cfg_krl_sha1_key_refused", ok and rc == 255, f"ok={ok} rc={rc}")
        ok = use_krl(krl("k5", ["key: " + cabits.strip()]))
        rc, out, err = cert_run(ssh2, user, uk, sign("kr1"), "id -un")
        step("cfg_krl_ca_key_refuses_cert", ok and rc == 255, f"ok={ok} rc={rc}")
        ok = use_krl(krl("k6", ["key: " + ukbits.strip()]))
        rc, out, err = cert_run(ssh2, user, uk, sign("kr2"), "id -un")
        step("cfg_krl_cert_subject_key_refused", ok and rc == 255, f"ok={ok} rc={rc}")
        ok = use_krl(krl("k7", ["serial: 1234", "serial: 2000-2005", "serial: 3001", "serial: 3003", "serial: 3005", "serial: 3007", "id: revoked-id"], ca + ".pub"))
        for n, serial, expect in (("ser", "1234", False), ("rng_lo", "2000", False), ("rng_mid", "2003", False), ("rng_hi", "2005", False),
                                  ("rng_after", "2006", True), ("bm_hit", "3005", False), ("bm_gap", "3004", True), ("bm_last", "3007", False),
                                  ("unlisted", "77", True)):
            rc, out, err = cert_run(ssh2, user, uk, sign("ks_" + n, ca, user, "-z", serial), "id -un")
            step(f"cfg_krl_serial_{n}", ok and (rc == 0 and out.strip() == user if expect else rc == 255), f"ok={ok} serial={serial} rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("revoked-id"), "id -un")
        step("cfg_krl_key_id_refused", ok and rc == 255, f"ok={ok} rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("other-id", ca, user, "-z", "55"), "id -un")
        step("cfg_krl_other_key_id_ok", ok and rc == 0 and out.strip() == user, f"ok={ok} rc={rc} err={err.strip()[-100:]!r}")
        ok = use_krl(krl("k8", ["serial: 4000"], ca2 + ".pub"))
        rc, out, err = cert_run(ssh2, user, uk, sign("kc1", ca, user, "-z", "4000"), "id -un")
        step("cfg_krl_serial_is_scoped_to_its_ca", ok and rc == 0 and out.strip() == user, f"ok={ok} rc={rc} err={err.strip()[-100:]!r}")
        put("/tmp/sshdcfg-revoked", b"SSHKRL\n\x00\x00\x00\x00\x01garbage")
        rc, out, err = login()
        step("cfg_krl_malformed_refuses_key", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("kc2"), "id -un")
        step("cfg_krl_malformed_refuses_cert", rc == 255, f"rc={rc}")

    if section_on("env"):
        # --- PermitUserEnvironment yes + environment= (second config) ----------------
        envkeys = f'environment="SSHSMOKE_ENV=seen",environment="SSHSMOKE_B=two words" {pub}'
        set_keys(ssh, user, pw, envkeys)
        conf("PermitUserEnvironment yes\n")
        rc, out, err = login("echo [$SSHSMOKE_ENV][$SSHSMOKE_B]")
        step("cfg_environment_option_permitted", rc == 0 and out.strip() == "[seen][two words]", f"rc={rc} out={out.strip()!r}")
        rc, out, err = login("echo [$HOME][$USER]")
        step("cfg_environment_option_keeps_login_env", rc == 0 and out.strip() != "[][]", f"rc={rc} out={out.strip()!r}")
        conf("PermitUserEnvironment no\n")
        rc, out, err = login("echo [$SSHSMOKE_ENV]")
        step("cfg_environment_option_denied_when_no", rc == 0 and out.strip() == "[]", f"rc={rc} out={out.strip()!r}")
        conf(f"PermitUserEnvironment no\nMatch User {user}\n  PermitUserEnvironment yes\n")
        rc, out, err = login("echo [$SSHSMOKE_ENV]")
        step("cfg_environment_option_via_match", rc == 0 and out.strip() == "[seen]", f"rc={rc} out={out.strip()!r}")
        conf(f"PermitUserEnvironment yes\nMatch User {user}\n  PermitUserEnvironment no\n")
        rc, out, err = login("echo [$SSHSMOKE_ENV]")
        step("cfg_environment_option_match_turns_off", rc == 0 and out.strip() == "[]", f"rc={rc} out={out.strip()!r}")
        set_keys(ssh, user, pw, pub)
        conf("PermitUserEnvironment yes\n")
        rc, out, err = login("echo [$SSHSMOKE_ENV]")
        step("cfg_environment_permitted_but_none_set", rc == 0 and out.strip() == "[]", f"rc={rc} out={out.strip()!r}")

        # --- ~/.ssh/environment (PermitUserEnvironment) --------------------------------
        set_keys(ssh, user, pw, f'environment="SSHSMOKE_ENV=key",environment="SSHSMOKE_K=keyonly" {pub}')
        ssh.run(user, "printf '# comment\\nSSHSMOKE_F=fromfile\\n\\nSSHSMOKE_ENV=file\\nnoequalsline\\n' > ~/.ssh/environment", key=True)
        show = "echo [$SSHSMOKE_F][$SSHSMOKE_ENV][$SSHSMOKE_K]"
        conf("PermitUserEnvironment no\n")
        rc, out, err = login(show)
        step("cfg_envfile_ignored_when_no", rc == 0 and out.strip() == "[][][]", f"rc={rc} out={out.strip()!r}")
        conf("PermitUserEnvironment yes\n")
        rc, out, err = login(show)
        step("cfg_envfile_read_and_overrides_key_option", rc == 0 and out.strip() == "[fromfile][file][keyonly]", f"rc={rc} out={out.strip()!r}")
        conf("PermitUserEnvironment SSHSMOKE_F,SSHSMOKE_K\n")
        rc, out, err = login(show)
        step("cfg_envfile_pattern_list_filters_names", rc == 0 and out.strip() == "[fromfile][][keyonly]", f"rc={rc} out={out.strip()!r}")
        conf("PermitUserEnvironment yes\nSetEnv SSHSMOKE_F=admin\n")
        rc, out, err = login(show)
        step("cfg_envfile_setenv_wins", rc == 0 and out.strip() == "[admin][file][keyonly]", f"rc={rc} out={out.strip()!r}")
        ssh.run(user, "rm -f ~/.ssh/environment", key=True)
        set_keys(ssh, user, pw, pub)

    if section_on("rehash"):
        # --- $sha256$ rehash with a read-only root (/etc is on it) ---------------------
        import hashlib
        rc, orig, err = sudo_sh(ssh, user, pw, "cat /etc/shadow")
        if rc != 0 or f"\n{user}:" not in "\n" + orig:
            step("cfg_rehash_readonly_etc", False, f"cannot read /etc/shadow rc={rc}")
        else:
            legacy = "$sha256$lnd0$" + hashlib.sha256(b"lnd0" + pw.encode()).hexdigest()
            lines = [(f"{user}:{legacy}:" + l.split(":", 2)[2]) if l.startswith(user + ":") else l for l in orig.splitlines()]
            conf("")
            # The guest script remounts / read-only for a window, records what it sees, and remounts it read-write.
            sudo_write(ssh, user, pw, "/tmp/sshdcfg-ro.sh", "\n".join([
                "trap '' HUP",
                "rm -f /tmp/sshdcfg-ro-*",
                "sleep 3",
                "mount -o remount,ro,f2fs_ro=force /",  # a running root has files open, and mapped, for writing
                "touch /etc/sshdcfg-ro-probe 2>/dev/null; echo $? > /tmp/sshdcfg-ro-probe",
                "sleep 14",
                f"grep '^{user}:' /etc/shadow | cut -d: -f2 | cut -c1-8 > /tmp/sshdcfg-ro-field",
                "ls /etc/shadow.sshd-new > /tmp/sshdcfg-ro-new 2>&1; echo $? >> /tmp/sshdcfg-ro-new",
                "cp /tmp/sshdcfg.log /tmp/sshdcfg-ro-log",
                "mount -o remount,rw /",
                "rm -f /etc/sshdcfg-ro-probe",
                "chmod 644 /tmp/sshdcfg-ro-*",
                "echo done > /tmp/sshdcfg-ro-done",
            ]))
            # One sudo plants the legacy hash and starts the script (sudo cannot authenticate against it afterwards).
            sudo_write(ssh, user, pw, "/etc/shadow", "\n".join(lines) + "\n",
                       then="chmod 755 /tmp/sshdcfg-ro.sh; sh /tmp/sshdcfg-ro.sh > /dev/null 2>&1 < /dev/null &")
            time.sleep(7)  # the root is read-only from here on
            rc, out, err = login(password=True)
            step("cfg_rehash_readonly_login_still_works", rc == 0 and out.strip() == user, f"rc={rc} out={out.strip()!r} err={err.strip()[-100:]!r}")
            for _ in range(40):
                rc, done, _ = ssh.run(user, "cat /tmp/sshdcfg-ro-done", key=True)
                if rc == 0 and "done" in done:
                    break
                time.sleep(3)
            rc, got, _ = ssh.run(user, "cd /tmp; cat sshdcfg-ro-probe sshdcfg-ro-field sshdcfg-ro-new sshdcfg-ro-log", key=True)
            parts = got.splitlines()
            step("cfg_rehash_etc_was_readonly", bool(parts) and parts[0].strip() not in ("", "0"), f"got={got[:200]!r}")
            step("cfg_rehash_readonly_keeps_legacy_hash", len(parts) > 2 and parts[1].strip() == "$sha256$" and "No such file" in got, f"got={got[:300]!r}")
            step("cfg_rehash_readonly_failure_logged", "shadow hash upgrade failed" in got and "upgraded from" not in got, f"got={got[-300:]!r}")
            rc, out, err = login(password=True)
            time.sleep(1)
            rc2, after, _ = sudo_sh(ssh, user, pw, "cat /etc/shadow")
            new = [l for l in after.splitlines() if l.startswith(user + ":")]
            step("cfg_rehash_after_remount_rw_upgrades", rc == 0 and bool(new) and new[0].split(":")[1].startswith("$6$"), f"rc={rc} field={(new[0][:30] if new else None)!r}")
            sudo_write(ssh, user, pw, "/etc/shadow", orig)
    set_keys(ssh, user, pw, pub)
    sudo_sh(ssh, user, pw, "mount -o remount,rw / 2>/dev/null; kill $(cat /tmp/sshdcfg.pid); rm -f /tmp/sshdcfg*; rm -rf /etc/ssh/principals")


def _short_sock(d, name):
    path = os.path.join(d, name)
    assert len(path) <= 107, f"unix socket path too long ({len(path)}): {path}"
    return path


def unix_exchange(path, payload=b"", want=b"", wait=25, abort=None):
    """Connect to the unix socket `path` until `want` shows up in the reply (or timeout, or abort() says stop)."""
    import socket
    end = time.time() + wait
    got = b""
    while time.time() < end and not (abort and abort()):
        try:
            c = socket.socket(socket.AF_UNIX)
            c.settimeout(5)
            c.connect(path)
            if payload:
                c.sendall(payload)
            got = b""
            try:
                while want not in got:
                    d = c.recv(256)
                    if not d:
                        break
                    got += d
            except OSError:
                pass
            c.close()
            if want in got:
                return got
        except OSError:
            pass
        time.sleep(0.25)
    return got


def sshdcfg2(ssh, user, pw, tmp):
    """AuthorizedPrincipalsCommand, unix-socket (streamlocal) forwarding, -D and Match Host without DNS,
    on a second sshd (port 2222) reached through the first one."""
    import socket
    import threading
    pub = open(ssh.key + ".pub").read().strip()
    set_keys(ssh, user, pw, pub)
    ssh2 = Ssh("127.0.0.1", SSHD2_PORT, tmp)
    ssh2.key = ssh.key
    ssh2.known = os.path.join(tmp, "known_hosts2b")
    ssh2.askpass = ssh.askpass
    ssh2.proxy = " ".join(["ssh", *ssh.key_opts(), "-p", str(ssh.port), "-W", "%h:%p", f"{user}@{ssh.host}"])
    base = "HostKey /etc/ssh/ssh_host_ed25519_key\nPermitRootLogin no\nPasswordAuthentication yes\nPubkeyAuthentication yes\n"

    def conf(extra, flags=""):
        ok = sshd2_start(ssh, user, pw, with_base(base, extra), flags=flags)
        if not ok:
            step("cfg2_second_sshd_starts", False, extra[:80].replace("\n", "|"))
        return ok

    def login(cmd="id -un"):
        return ssh2.run(user, cmd, key=True)

    if section_on("dflag"):
        # --- -D (foreground; sshd never detaches) ---------------------------------
        if conf("", flags="-D"):
            rc, out, err = login()
            step("cfg2_dflag_serves", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = sudo_sh(ssh, user, pw, f"{SSHD2_BIN} -D -t -f /dev/null 2>&1; echo rc=\\$?")
        step("cfg2_dflag_accepted_by_test_mode", "rc=0" in out and "usage" not in out, f"out={out.strip()[-120:]!r}")
        rc, out, err = sudo_sh(ssh, user, pw, f"{SSHD2_BIN} -Z 2>&1; echo rc=\\$?")
        step("cfg2_unknown_flag_still_usage", "usage" in out and "rc=2" in out, f"out={out.strip()[-120:]!r}")

    if section_on("apc"):
        # --- AuthorizedPrincipalsCommand -------------------------------------------
        def keygen(*a):
            return subprocess.run(["ssh-keygen", "-q", "-N", "", *a], capture_output=True).returncode == 0

        ca, uk = os.path.join(tmp, "ca3"), os.path.join(tmp, "ukey3")
        if not (keygen("-t", "ed25519", "-f", ca) and keygen("-t", "ed25519", "-f", uk)):
            step("cfg2_keygen", False, "ssh-keygen failed")
            return

        def sign(n, principals=user, *opts):
            cp = os.path.join(tmp, f"{n}.pub")
            shutil.copy(uk + ".pub", cp)
            r = subprocess.run(["ssh-keygen", "-q", "-s", ca, "-I", n, "-n", principals, "-z", "4242", *opts, cp], capture_output=True)
            return os.path.join(tmp, f"{n}-cert.pub") if r.returncode == 0 else None

        sudo_write(ssh, user, pw, "/tmp/sshdcfg-ca.pub", open(ca + ".pub").read().strip())
        # uploaded through stdin: the script holds double quotes that sudo_sh's quoting cannot carry
        apc_text = "#!/bin/sh\necho \"$@\" > /tmp/apc.args\necho deploy\necho 'command=\"echo apc-forced\" cmdp'\n"
        ssh.run(user, "cat > /tmp/apc.sh.new", key=True, stdin=apc_text.encode())
        sudo_sh(ssh, user, pw, "cp /tmp/apc.sh.new /etc/ssh/apc.sh; chown 0:0 /etc/ssh/apc.sh; chmod 755 /etc/ssh/apc.sh; rm -f /tmp/apc.args")
        ca_opts = "TrustedUserCAKeys /tmp/sshdcfg-ca.pub\nAuthorizedKeysFile /dev/null\n"
        apc = "/etc/ssh/apc.sh"
        conf(f"{ca_opts}AuthorizedPrincipalsCommand {apc} %u\nAuthorizedPrincipalsCommandUser {user}\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc1", "deploy"), "id -un")
        step("cfg2_principals_command_listed", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc2", "stranger"), "id -un")
        step("cfg2_principals_command_unlisted", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc3", user), "id -un")
        step("cfg2_principals_command_username_not_implicit", rc == 255, f"rc={rc}")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc4", "cmdp"), "id -un")
        step("cfg2_principals_command_line_option", rc == 0 and out.strip() == "apc-forced", f"rc={rc} out={out.strip()!r}")
        conf(f"{ca_opts}AuthorizedPrincipalsCommand {apc} %u %i %s %U %% %t %D\nAuthorizedPrincipalsCommandUser {user}\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc5", "deploy"), "id -un")
        rc2, args, _ = ssh.run(user, "cat /tmp/apc.args; id -u", key=True)
        a = args.split()
        step("cfg2_principals_command_tokens", rc == 0 and a[:5] == [user, "apc5", "4242", a[-1], "%"] and "default" in a and any("cert-v01" in x for x in a),
             f"rc={rc} args={args.strip()!r}")
        conf(f"{ca_opts}AuthorizedPrincipalsCommand {apc} %u\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc6", "deploy"), "id -un")
        step("cfg2_principals_command_needs_user", rc == 255, f"rc={rc}")
        conf(f"{ca_opts}AuthorizedPrincipalsCommand {apc} %q\nAuthorizedPrincipalsCommandUser {user}\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc7", "deploy"), "id -un")
        step("cfg2_principals_command_unknown_token", rc == 255, f"rc={rc}")
        conf(f"{ca_opts}AuthorizedPrincipalsCommand {apc} %u\nAuthorizedPrincipalsCommandUser nobody-such\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc8", "deploy"), "id -un")
        step("cfg2_principals_command_bad_user", rc == 255, f"rc={rc}")
        sudo_sh(ssh, user, pw, "chmod 777 /etc/ssh/apc.sh")
        conf(f"{ca_opts}AuthorizedPrincipalsCommand {apc} %u\nAuthorizedPrincipalsCommandUser {user}\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc9", "deploy"), "id -un")
        step("cfg2_principals_command_unsafe_modes", rc == 255, f"rc={rc}")
        sudo_sh(ssh, user, pw, "chmod 755 /etc/ssh/apc.sh")
        sudo_write(ssh, user, pw, "/etc/ssh/apc-fail.sh", "#!/bin/sh\necho deploy\nexit 3")
        sudo_sh(ssh, user, pw, "chown 0:0 /etc/ssh/apc-fail.sh; chmod 755 /etc/ssh/apc-fail.sh")
        conf(f"{ca_opts}AuthorizedPrincipalsCommand /etc/ssh/apc-fail.sh\nAuthorizedPrincipalsCommandUser {user}\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc10", "deploy"), "id -un")
        step("cfg2_principals_command_failure_refuses", rc == 255, f"rc={rc}")
        conf(f"{ca_opts}AuthorizedPrincipalsCommand /etc/ssh/missing.sh\nAuthorizedPrincipalsCommandUser {user}\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc11", "deploy"), "id -un")
        step("cfg2_principals_command_missing_refuses", rc == 255, f"rc={rc}")
        r = ssh.run(user, "echo viafile > ~/.apc-pf; chmod 600 ~/.apc-pf", key=True)
        conf(f"{ca_opts}AuthorizedPrincipalsFile %h/.apc-pf\nAuthorizedPrincipalsCommand {apc} %u\nAuthorizedPrincipalsCommandUser {user}\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc12", "viafile"), "id -un")
        step("cfg2_principals_file_and_command_file_hit", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc13", "deploy"), "id -un")
        step("cfg2_principals_file_and_command_command_hit", rc == 0 and out.strip() == user, f"rc={rc} err={err.strip()[-100:]!r}")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc14", "neither"), "id -un")
        step("cfg2_principals_file_and_command_neither", rc == 255, f"rc={rc}")
        conf(f"{ca_opts}AuthorizedPrincipalsCommand {apc} %u\nAuthorizedPrincipalsCommandUser {user}\nMatch User {user}\n  AuthorizedPrincipalsCommand none\n")
        rc, out, err = cert_run(ssh2, user, uk, sign("apc15", "deploy"), "id -un")
        step("cfg2_principals_command_match_none", rc == 255, f"rc={rc}")
        sudo_sh(ssh, user, pw, "rm -f /etc/ssh/apc.sh /etc/ssh/apc-fail.sh /tmp/apc.args")

    if section_on("stream"):
        # --- streamlocal forwarding --------------------------------------------------
        srv = socket.socket()
        srv.bind(("127.0.0.1", 0))
        srv.listen(8)
        echo_port = srv.getsockname()[1]

        def echo():
            while True:
                try:
                    c, _ = srv.accept()
                except OSError:
                    return
                try:
                    c.sendall(c.recv(256))
                except OSError:
                    pass
                c.close()

        threading.Thread(target=echo, daemon=True).start()
        gs = lambda n: f"/tmp/sd2-{n}.sock"  # guest sockets
        # host sockets live in a short private dir: TMPDIR (<out>/sN/tmp, sharded) can be long enough to push a
        # socket path past the 107-byte sun_path limit, and ssh -L then rejects the spec ("Bad local forwarding specification")
        sockdir = tempfile.mkdtemp(prefix="s2-", dir="/tmp")
        atexit.register(shutil.rmtree, sockdir, True)
        hs = lambda n: _short_sock(sockdir, f"sd2-{n}.sock")  # host sockets

        def client_gone(p, what):  # a client that already exited cannot forward: say why at once instead of timing out
            if p.poll() is None:
                return False
            diag.append(f"{what} client exited rc={p.returncode}: {errtxt(p)[-300:]!r}")
            return True

        def clean(*names):
            ssh.run(user, "rm -f " + " ".join(gs(n) for n in names), key=True)
            for n in names:
                try:
                    os.unlink(hs(n))
                except OSError:
                    pass

        diag = []

        def died(msg):  # a client that was started again must show in the log of a passing run too
            print(f"  note: {msg}", flush=True)
            diag.append(msg)

        def wait_fwd(p, path, limit=60):
            """Until the -R listener's socket exists in the guest, or the client gave up (ExitOnForwardFailure)."""
            t0 = time.time()
            while time.time() - t0 < limit and p.poll() is None:
                if ssh.run(user, f"test -S {path}", key=True)[0] == 0:
                    break
                time.sleep(1)

        def wait_sock(p, path, limit):
            """Until `path` is a socket in the guest, or the client exited (a refusal ends it)."""
            t0 = time.time()
            while time.time() - t0 < limit and p.poll() is None:
                if ssh.run(user, f"test -S {path}", key=True)[0] == 0:
                    return True
                time.sleep(0.25)
            return False

        # How far the hop to the second sshd came (connected, authenticated) is in a client's stderr when it dies.
        ssh2.proxy = ssh2.proxy.replace("LogLevel=ERROR", "LogLevel=VERBOSE")

        def refused_here(p, pat, grace=8.0):
            """refused_by, but the hop's own failure is none: no test here has the first sshd refuse it."""
            return refused_by(p, pat, grace=grace) and not nref(p, STDIO_REFUSED)

        def guest_lost_it(p, what, k):
            """A client exited without a refusal: it died at the connection stage. Always say so, with what the client, its
            ProxyCommand hop and both sshds have to tell. True: the guest's sshd logged a fault of its own. That is a
            finding, and starting the client again would hide it."""
            age = time.time() - p.started
            text = sudo_sh(ssh, user, pw, "date +%s; tail -n 25 /var/log/sshd.log; echo; echo second:; tail -n 25 /tmp/sshdcfg.log")[1]
            m = re.search(r"(?m)^(\d+)\s*$", text)
            since = int(m.group(1)) - int(age) - 2 if m else 0
            faults = sshd_faults(text, since)
            recent = [ln for ln in text.splitlines() if ln == "second:" or ((t := re.match(r"\[(\d+)\] ", ln)) and int(t.group(1)) >= since)]
            died(f"{what} client exited without a refusal (try {k + 1}): rc={p.returncode} {errtxt(p)[-600:]!r} "
                 f"{'guest fault ' + repr(faults) if faults else 'no fault in the sshd logs'}: {' | '.join(recent)[-1500:]}")
            return bool(faults)

        def start_fwd(cl, *fwd, path, limit, tries=4):
            """(client, up): a -R client whose guest socket exists, or one that was refused. One that died at the connection
            stage is started again; see guest_lost_it."""
            for k in range(tries):
                p = errwatch(fwd_client(cl, user, *fwd))
                p.started = time.time()
                up = wait_sock(p, path, limit)
                if p.poll() is None or refused_here(p, R_REFUSED, grace=3) or guest_lost_it(p, "-R", k):
                    break
            return p, up and p.poll() is None

        def start_R(cl, spec, *opts, path, tries=4):
            """A -R client that is up (its guest socket exists) or refused with evidence. A client that exits with no refusal
            message died at the connection stage (the ProxyCommand/slirp hop reset under load): that says nothing about the
            forwarding policy under test, so start it again instead of reporting 'neither'."""
            for k in range(tries):
                p = errwatch(fwd_client(cl, user, *opts, "-R", spec))
                p.started = time.time()
                wait_fwd(p, path)
                if p.poll() is None or refused_here(p, R_REFUSED, grace=3) or guest_lost_it(p, "-R", k):
                    return p
            return p

        def start_L(cl, spec, *opts, path, payload, want, abort_extra=lambda p: False, tries=4, wait=40):
            """-L client plus an exchange over its socket; restart the client when it exits without refusal evidence."""
            for k in range(tries):
                try:
                    os.unlink(path)
                except OSError:
                    pass
                p = errwatch(fwd_client(cl, user, *opts, "-L", spec))
                p.started = time.time()
                got = unix_exchange(path, payload=payload, want=want, wait=wait, abort=lambda: abort_extra(p) or client_gone(p, "-L"))
                if want in got or p.poll() is None or refused_here(p, L_REFUSED, grace=3) or guest_lost_it(p, "-L", k):
                    return p, got
            return p, got

        def can_local():  # ssh2 -L host-socket:guest-socket, the guest socket made by -R on the first sshd; True / False (refused) / None
            clean("a", "ha")
            g = start_R(ssh, f"{gs('a')}:127.0.0.1:{echo_port}", path=gs("a"))
            def refused_now(p):  # the client's message AND sshd's own refusal line (a failed open for another reason, e.g.
                # "send failed: Bad file descriptor", is also reported to the client as "administratively prohibited")
                return nref(p, L_REFUSED) >= 1 and not nref(p, STDIO_REFUSED) and sudo_sh(ssh, user, pw, "grep -c 'forwarding disabled' /tmp/sshdcfg.log")[1].strip() not in ("", "0")

            p, got = start_L(ssh2, f"{hs('ha')}:{gs('a')}", path=hs("ha"), payload=b"ping-L\n", want=b"ping-L",
                             abort_extra=refused_now)
            ok = b"ping-L" in got
            ref = not ok and g.poll() is None and refused_now(p)  # the guest socket is there: only ssh2 can have refused
            stop(p)
            stop(g)
            diag.append(f"L:{got!r} p={errtxt(p)[-150:]!r} g={errtxt(g)[-150:]!r}")
            return fwd_outcome(ok, ref)

        def can_remote():  # ssh2 -R guest-socket, read back through a -L on the first sshd; True / False (refused) / None
            clean("b", "hb")
            p = start_R(ssh2, f"{gs('b')}:127.0.0.1:{echo_port}", "-o", "LogLevel=DEBUG1", path=gs("b"))
            p2, got = start_L(ssh, f"{hs('hb')}:{gs('b')}", "-o", "LogLevel=DEBUG1", path=hs("hb"), payload=b"ping-R\n", want=b"ping-R",
                              abort_extra=lambda q: p.poll() is not None)
            ok = b"ping-R" in got
            ref = not ok and p.poll() is not None and refused_here(p, R_REFUSED)  # ExitOnForwardFailure ended the client
            diag.append("first sshd: " + sudo_sh(ssh, user, pw, "tail -n 6 /var/log/sshd.log")[1].replace("\n", "|"))
            stop(p)
            stop(p2)
            diag.append(f"R:{got!r} p={errtxt(p)[-700:]!r} p2={errtxt(p2)[-700:]!r}")
            return fwd_outcome(ok, ref)

        def both():  # the two directions use disjoint sockets: run them side by side
            res = {}
            th = threading.Thread(target=lambda: res.update(r=can_remote()))
            th.start()
            l = can_local()
            th.join()
            return (l, res["r"])

        for mode, want in (("yes", (True, True)), ("all", (True, True)), ("local", (True, False)),
                           ("remote", (False, True)), ("no", (False, False))):
            conf(f"AllowStreamLocalForwarding {mode}\n")
            got = both()
            lg = sudo_sh(ssh, user, pw, "grep -c . /dev/null; tail -n 12 /tmp/sshdcfg.log")[1].replace("\n", "|") if got != want else ""
            _l = sudo_sh(ssh, user, pw, "cat /tmp/sshdcfg.log")[1]
            rt = f"retry={_l.count('fdpass-retry')} ebadf={_l.count('Bad file descriptor')}"
            step(f"cfg2_streamlocal_{mode}", got == want, f"got={got} want={want} fdpass-retry/EBADF={rt} {lg}" + (" " + " ".join(diag[-2:]) if got != want else ""))
        conf("AllowTcpForwarding no\nAllowStreamLocalForwarding yes\n")
        got = both()
        lg = sudo_sh(ssh, user, pw, "tail -c 1500 /tmp/sshdcfg.log")[1].replace("\n", "|") + " ".join(diag[-3:]) if got != (True, True) else ""
        step("cfg2_streamlocal_independent_of_tcp_no", got == (True, True), f"got={got} {lg}")
        conf("AllowTcpForwarding yes\nAllowStreamLocalForwarding no\n")
        got = both()
        step("cfg2_streamlocal_no_while_tcp_yes", got == (False, False), f"got={got}")
        conf(f"AllowStreamLocalForwarding yes\nMatch User {user}\n  AllowStreamLocalForwarding no\n")
        got = both()
        step("cfg2_streamlocal_match_no", got == (False, False), f"got={got}")
        sudo_write(ssh, user, pw, "/tmp/sshdcfg.conf", base + "AllowStreamLocalForwarding bogus\n")
        rc, out, err = sudo_sh(ssh, user, pw, f"{SSHD2_BIN} -t -f /tmp/sshdcfg.conf 2>&1; echo rc=\\$?")
        step("cfg2_streamlocal_bad_value_rejected", "rc=0" not in out, f"out={out.strip()[-120:]!r}")
        conf("AllowStreamLocalForwarding yes\n")
        ssh.run(user, f"echo 'no-port-forwarding {pub}' > ~/.sd2-ak; chmod 600 ~/.sd2-ak", key=True)
        conf("AllowStreamLocalForwarding yes\nAuthorizedKeysFile %h/.sd2-ak\n")  # only this sshd's key has the option
        clean("k")
        p, up = start_fwd(ssh2, "-R", f"{gs('k')}:127.0.0.1:{echo_port}", path=gs("k"), limit=40)
        refused = not up and p.poll() is not None and refused_here(p, R_REFUSED)
        stop(p)
        ssh.run(user, "rm -f ~/.sd2-ak ~/.apc-pf", key=True)
        step("cfg2_streamlocal_key_no_port_forwarding", refused, "-R accepted although the key has no-port-forwarding")

        # StreamLocalBindMask / StreamLocalBindUnlink
        def mode_of(n):
            rc, out, _ = ssh.run(user, f"ls -l {gs(n)} | cut -c1-10", key=True)
            return out.strip()

        for tag, extra, want in (("default", "", "srw-------"), ("0", "StreamLocalBindMask 0\n", "srwxrwxrwx"),
                                 ("077", "StreamLocalBindMask 077\n", "srwx------"), ("0117", "StreamLocalBindMask 0117\n", "srw-rw----")):
            conf("AllowStreamLocalForwarding yes\n" + extra)
            clean("m")
            p, _ = start_fwd(ssh2, "-R", f"{gs('m')}:127.0.0.1:{echo_port}", path=gs("m"), limit=15)
            got = mode_of("m")
            stop(p)
            step(f"cfg2_streamlocal_bindmask_{tag}", got == want, f"got={got!r} want={want!r}")
        sudo_write(ssh, user, pw, "/tmp/sshdcfg.conf", base + "StreamLocalBindMask 08\n")
        rc, out, err = sudo_sh(ssh, user, pw, f"{SSHD2_BIN} -t -f /tmp/sshdcfg.conf 2>&1; echo rc=\\$?")
        step("cfg2_streamlocal_bindmask_bad_rejected", "rc=0" not in out, f"out={out.strip()[-120:]!r}")

        def stale_forward(extra):
            conf("AllowStreamLocalForwarding yes\n" + extra)
            clean("u")
            ssh.run(user, f"touch {gs('u')}", key=True)  # a stale file in the way
            p, up = start_fwd(ssh2, "-R", f"{gs('u')}:127.0.0.1:{echo_port}", path=gs("u"), limit=15)
            got = "forwarded" if up else "refused" if refused_here(p, R_REFUSED, grace=3) else "neither"
            stop(p)
            return got

        for tag, extra, want in (("default_refuses", "", "refused"), ("no_refuses", "StreamLocalBindUnlink no\n", "refused"),
                                 ("yes_replaces", "StreamLocalBindUnlink yes\n", "forwarded")):
            got = stale_forward(extra)
            step(f"cfg2_streamlocal_bindunlink_{tag}_stale", got == want, f"got={got} want={want}")
        conf("AllowStreamLocalForwarding yes\n")
        clean("n")
        p, up = start_fwd(ssh2, "-R", f"/tmp/sd2-no-such-dir/x.sock:127.0.0.1:{echo_port}", path="/tmp/sd2-no-such-dir/x.sock", limit=15)
        refused = p.poll() is not None and refused_here(p, R_REFUSED)
        step("cfg2_streamlocal_bind_missing_dir_refused", refused, f"up={up} rc={p.returncode} err={errtxt(p)[-300:]!r}")
        stop(p)
        # the -R socket file goes away when the forward ends (cancel-streamlocal-forward) or the session closes
        def gone(path, limit=15):
            t0 = time.time()
            while time.time() - t0 < limit:
                if ssh.run(user, f"test ! -e {path}", key=True)[0] == 0:
                    return True
                time.sleep(0.25)
            return False

        clean("c")
        ctl = os.path.join(sockdir, "ctl")
        p, made = start_fwd(ssh2, "-o", "ControlMaster=yes", "-o", f"ControlPath={ctl}", "-R", f"{gs('c')}:127.0.0.1:{echo_port}", path=gs("c"), limit=20)
        rc = subprocess.run(["ssh", "-S", ctl, "-O", "cancel", "-R", f"{gs('c')}:127.0.0.1:{echo_port}", f"{user}@{ssh2.host}"],
                            capture_output=True, timeout=30).returncode
        removed = made and gone(gs("c"))
        still = p.poll() is None
        stop(p)
        step("cfg2_streamlocal_socket_removed_on_cancel", made and rc == 0 and removed and still, f"made={made} cancel_rc={rc} removed={removed} session_alive={still} err={errtxt(p)[-600:]!r}")
        clean("d")
        p, made = start_fwd(ssh2, "-R", f"{gs('d')}:127.0.0.1:{echo_port}", path=gs("d"), limit=20)
        stop(p)
        removed = made and gone(gs("d"))
        step("cfg2_streamlocal_socket_removed_on_session_close", made and removed, f"made={made} removed={removed}")
        # a file that is not ours (not a socket any more) is never removed
        clean("e")
        p, made = start_fwd(ssh2, "-o", "ControlMaster=yes", "-o", f"ControlPath={ctl}", "-R", f"{gs('e')}:127.0.0.1:{echo_port}", path=gs("e"), limit=20)
        ssh.run(user, f"rm -f {gs('e')}; echo keep > {gs('e')}", key=True)
        subprocess.run(["ssh", "-S", ctl, "-O", "cancel", "-R", f"{gs('e')}:127.0.0.1:{echo_port}", f"{user}@{ssh2.host}"], capture_output=True, timeout=30)
        time.sleep(1)
        kept = ssh.run(user, f"cat {gs('e')}", key=True)[1].strip() == "keep"
        stop(p)
        clean("e")
        step("cfg2_streamlocal_cancel_keeps_non_socket", made and kept, f"made={made} kept={kept}")
        clean("ho")
        p = errwatch(fwd_client(ssh2, user, "-L", f"{hs('ho')}:/tmp/sd2-no-listener.sock"))
        t0 = time.time()
        while time.time() - t0 < 15 and p.poll() is None and not os.path.exists(hs("ho")):
            time.sleep(0.1)
        alive = p.poll() is None  # the client must be up with its -L socket: a client that never started proves nothing
        got = unix_exchange(hs("ho"), payload=b"x\n", want=b"x", wait=6) if alive else b""
        err = "" if alive else errtxt(p)[-300:]
        stop(p)
        step("cfg2_streamlocal_direct_no_listener_closed", alive and b"x" not in got, f"alive={alive} got={got!r} err={err!r}")
        # a session that exits late must not unlink the socket a NEWER session bound at the same path
        def sshd_pids():
            o = sudo_sh(ssh, user, pw, "grep -la '[s]shdcfg.conf' /proc/[0-9]*/cmdline 2>/dev/null")[1]
            return {int(m) for m in re.findall(r"/proc/(\d+)/cmdline", o)}

        clean("sa", "hsa")
        before = sshd_pids()
        pa, made_a = start_fwd(ssh2, "-R", f"{gs('sa')}:127.0.0.1:{echo_port}", path=gs("sa"), limit=20)
        a_pids = sorted(sshd_pids() - before)
        pl = " ".join(map(str, a_pids))
        sudo_sh(ssh, user, pw, f"kill -STOP {pl}")
        ssh.run(user, f"rm -f {gs('sa')}", key=True)
        pb, made_b = start_fwd(ssh2, "-R", f"{gs('sa')}:127.0.0.1:{echo_port}", path=gs("sa"), limit=20)
        stop(pa)
        sudo_sh(ssh, user, pw, f"kill -CONT {pl}")
        time.sleep(4)  # session A's monitor now runs its exit cleanup
        keeps = ssh.run(user, f"test -S {gs('sa')}", key=True)[0] == 0
        pc = errwatch(fwd_client(ssh2, user, "-L", f"{hs('hsa')}:{gs('sa')}"))
        got = unix_exchange(hs("hsa"), payload=b"stale\n", want=b"stale", wait=20, abort=lambda: pc.poll() is not None) if keeps else b""
        stop(pc)
        stop(pb)
        step("cfg2_streamlocal_stale_session_keeps_new_socket", made_a and made_b and bool(a_pids) and keeps and b"stale" in got,
             f"made_a={made_a} made_b={made_b} a_pids={a_pids} keeps={keeps} got={got!r}")
        clean("sa", "hsa")
        srv.close()
        clean("a", "b", "ha", "hb", "m", "u", "n", "ho")
    set_keys(ssh, user, pw, pub)
    sudo_sh(ssh, user, pw, "kill $(cat /tmp/sshdcfg.pid); rm -f /tmp/sshdcfg*")


PS_SSHD = r"""for p in /proc/[0-9]*; do
read k n < $p/status
m=${n#sshd}
if [ x$m != x$n ]; then pp=$(grep PPid $p/status); echo ${p#/proc/} $pp $n; fi
done"""


def sshd_procs(ssh, user, pw):
    """[(pid, ppid, comm)] of every sshd* process in the guest."""
    # /proc/*/status is world readable: no sudo (with real PAM each sudo costs seconds of
    # sha512-crypt on TCG, longer than the 4 s LoginGraceTime the probes below race against).
    ssh.run(user, "cat > /tmp/sshps-u.sh", key=True, stdin=PS_SSHD.encode())
    rc, out, err = ssh.run(user, "sh /tmp/sshps-u.sh", key=True)
    if not out.strip():
        sudo_write(ssh, user, pw, "/tmp/sshps.sh", PS_SSHD)
        rc, out, err = sudo_sh(ssh, user, pw, "sh /tmp/sshps.sh")
    res = []
    if not out.strip():
        print(f"sshd_procs: empty listing rc={rc} out={out[-200:]!r} err={err.strip()[-200:]!r}", flush=True)
    for ln in out.splitlines():
        p = ln.split()
        if len(p) == 4 and p[1] == "PPid:" and p[0].isdigit() and p[2].isdigit():
            res.append((int(p[0]), int(p[2]), p[3]))
    return res


def listener_pid(procs):
    pids = {p for p, _, _ in procs}
    c = [p for p, pp, n in procs if n == "sshd" and pp not in pids]
    return c[0] if c else None


def probe_open(ssh):
    s = socket.create_connection((ssh.host, ssh.port), timeout=10)
    banner = s.recv(256)
    s.sendall(b"SSH-2.0-sshsmoke-probe\r\n")
    return s, banner.startswith(b"SSH-")


def probe_eof(s, secs):
    """True when the peer closes the probe socket within `secs`."""
    end = time.time() + secs
    while time.time() < end:
        s.settimeout(max(0.2, end - time.time()))
        try:
            if s.recv(4096) == b"":
                return True
        except socket.timeout:
            pass
        except OSError:
            return True
    return False


def new_preauth(ssh, user, pw, before, limit=20):
    """Open a probe; return (sock, pid of the new sshd-preauth or None, found). The listener forks the connection
    process after accept, which lags well over 1 s on a loaded host (HVF farm next to builds), so poll up to `limit`
    seconds. Never fall back to the listener's pid: callers signal the victim, and a SEGV sent to the listener (which
    is what a missed fork used to do) takes the sshd restart, and with it the other sessions, down."""
    s, ok = probe_open(ssh)
    known = {p for p, _, _ in before}
    end = time.time() + limit
    while True:
        time.sleep(1)
        procs = sshd_procs(ssh, user, pw)
        pre = [p for p, _, n in procs if n == "sshd-preauth" and p not in known]
        if pre or time.time() > end:
            return s, (pre[0] if pre else None), bool(pre)


PS_DETAIL = r"""for p in /proc/[0-9]*; do
read k n < $p/status
m=${n#sshd}
if [ x$m != x$n ]; then
pp=; uid=; nnp=; sc=
while read k v w; do
case $k in PPid:) pp=$v;; Uid:) uid=$v,$w;; NoNewPrivs:) nnp=$v;; Seccomp:) sc=$v;; esac
done < $p/status
rt=$(readlink $p/root)
kf=0
for f in $p/fd/*; do case $(readlink $f) in /etc/ssh*|/etc/shadow*) kf=$((kf+1));; esac; done
echo ${p#/proc/}\\|$pp\\|$n\\|$uid\\|$nnp\\|$sc\\|$rt\\|$kf
fi
done"""


def sshd_detail(ssh, user, pw):
    """[dict(pid, ppid, comm, uid, nnp, seccomp, root, keyfds)] for every sshd* process."""
    sudo_write(ssh, user, pw, "/tmp/sshdet.sh", PS_DETAIL)
    _, out, _ = sudo_sh(ssh, user, pw, "sh /tmp/sshdet.sh")
    res = []
    for ln in out.splitlines():
        f = ln.split("|")
        if len(f) == 8 and f[0].isdigit():
            res.append(dict(pid=int(f[0]), ppid=int(f[1] or 0), comm=f[2], uid=f[3], nnp=f[4], seccomp=f[5],
                            root=f[6], keyfds=int(f[7] or 0)))
    return res


def privsep_isolation(ssh, user, pw):
    """The pre-auth network child is unprivileged, jailed, NNP and seccomp'd, and holds no host-key fd."""
    s, ok = probe_open(ssh)
    time.sleep(1)
    d = sshd_detail(ssh, user, pw)
    pre = [p for p in d if p["comm"] == "sshd-preauth"]
    det = f"preauth={[(p['pid'], p['uid']) for p in pre]} all={[(p['pid'], p['comm'], p['uid']) for p in d]}"
    step("privsep_preauth_uid", ok and bool(pre) and all(
        all(u != "0" for u in p["uid"].split(",")) for p in pre), det)
    step("privsep_preauth_chroot_nnp", bool(pre) and all(p["nnp"] == "1" and p["root"] == "/var/empty" for p in pre),
         str([(p["nnp"], p["root"]) for p in pre]))
    step("privsep_preauth_seccomp", bool(pre) and all(p["seccomp"] == "2" for p in pre),
         str([p["seccomp"] for p in pre]))
    step("privsep_no_hostkey_fd", bool(pre) and all(p["keyfds"] == 0 for p in d if p["comm"].startswith("sshd-")),
         str([(p["comm"], p["keyfds"]) for p in d]))
    s.close()
    # Post-auth: the network process stays uid 22; a root monitor (not the listener) is its parent.
    pid, fd = pty.fork()
    if pid == 0:
        os.execvpe("ssh", ["ssh", *ssh.pw_opts(), "-tt", "-p", str(ssh.port), f"{user}@{ssh.host}", "cat"], ssh.env(pw))
    try:
        time.sleep(4)
        d = sshd_detail(ssh, user, pw)
        byp = {p["pid"]: p for p in d}
        nets = [p for p in d if p["comm"] == "sshd-net"]
        good = [p for p in nets if p["uid"].split(",")[0] == "22" and byp.get(p["ppid"], {}).get("uid", "x").split(",")[0] == "0"
                and byp.get(p["ppid"], {}).get("comm") == "sshd" and byp[p["ppid"]]["ppid"] in byp]
        step("privsep_postauth_uid", bool(good), f"nets={[(p['pid'], p['uid'], p['ppid']) for p in nets]}")
    finally:
        try:
            os.write(fd, b"\x04")
            os.close(fd)
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
        except OSError:
            pass


def privsep_hooks(ssh, user, pw, tmp):
    """Test-only hooks (env SSHD_TEST_HOOK, honoured by the net child): a forbidden syscall kills only that
    connection, and a forged 'auth OK' from the child is refused by the monitor."""
    conf = "PasswordAuthentication yes\nPubkeyAuthentication yes\n"
    for hook, name in (("badsyscall", "privsep_forbidden_syscall_kills_conn"), ("forgeauth", "privsep_forged_auth_refused")):
        if not sshd2_start(ssh, user, pw, conf, env=f"SSHD_TEST_HOOK={hook}"):
            step(name, False, "second sshd did not start")
            continue
        lp = free_port()
        tun = subprocess.Popen(["ssh", *ssh.pw_opts(), "-N", "-L", f"{lp}:127.0.0.1:{SSHD2_PORT}", "-p", str(ssh.port),
                                f"{user}@{ssh.host}"], env=ssh.env(pw), stdin=subprocess.DEVNULL,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(3)
        key = os.path.join(tmp, "hookkey")
        if not os.path.exists(key):
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key], check=True)
        # The key must be authorized so the child reaches the signature step (where forgeauth tampers).
        set_keys(ssh, user, pw, open(key + ".pub").read().strip() + "\n" + open(ssh.key + ".pub").read().strip())
        r = subprocess.run(["ssh", "-i", key, "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=no",
                            "-o", "UserKnownHostsFile=/dev/null", "-o", "ConnectTimeout=20", "-p", str(lp), f"{user}@127.0.0.1", "id -u"],
                           capture_output=True, text=True, errors="replace", timeout=60)
        _, lg, _ = sudo_sh(ssh, user, pw, "cat /tmp/sshdcfg.log")
        procs = sshd_procs(ssh, user, pw)
        listener_up = listener_pid(procs) is not None
        if hook == "badsyscall":
            ok = r.returncode != 0 and "uid=" not in r.stdout and listener_up and ssh.run(user, "id -un", pw, timeout=30)[0] == 0
        else:
            ok = r.returncode != 0 and r.stdout.strip() != "0" and "forged" in lg
        step(name, ok, f"rc={r.returncode} out={r.stdout.strip()!r} listener={listener_up} log={lg[-200:]!r}")
        stop(tun)
        sudo_sh(ssh, user, pw, "kill $(cat /tmp/sshdcfg.pid) 2>/dev/null; true")
    if os.path.exists(ssh.key + ".pub"):
        set_keys(ssh, user, pw, open(ssh.key + ".pub").read().strip())


def grace_for(ssh, user, pw):
    """LoginGraceTime for the probes: the STOP/KILL sudos run inside the window, so it must outlast
    the guest's sudo latency (seconds on aarch64 TCG with real PAM). Never below the old 4 s."""
    t0 = time.time()
    sudo_sh(ssh, user, pw, "true")
    lat = time.time() - t0
    g = min(30, max(4, int(3 * lat) + 4))
    print(f"grace_for: sudo latency {lat:.1f} s -> LoginGraceTime {g}", flush=True)
    return g


def wait_preauth(ssh, user, pw, grace, limit=12):
    """The sshd-preauth process list once the listener has forked it (it may lag well over 1 s on a loaded TCG
    host); polled until it appears. The listener's LoginGraceTime clock started at connect, and the STOP and
    KILL sudos (about lat = (grace - 4) / 3 each, see grace_for) must still fit inside it, so the poll is
    bounded by min(limit, grace - 2 * lat - 3) with a 2 s floor."""
    lat = max(1.0, (grace - 4) / 3.0)
    limit = min(limit, max(2.0, grace - 2 * lat - 3))
    t0 = time.time()
    while True:
        pre = [x for x in sshd_procs(ssh, user, pw) if x[2] == "sshd-preauth"]
        if pre or time.time() - t0 > limit:
            return pre
        time.sleep(0.5)


def privsep_grace(ssh, user, pw, tmp):
    """A connection process that hangs pre-auth is killed by the listener after LoginGraceTime."""
    grace = grace_for(ssh, user, pw)
    conf = f"LoginGraceTime {grace}\nPasswordAuthentication yes\n"
    if not sshd2_start(ssh, user, pw, conf):
        step("privsep_grace_kill", False, "second sshd did not start")
        return
    lp = free_port()
    tun = subprocess.Popen(["ssh", *ssh.pw_opts(), "-N", "-L", f"{lp}:127.0.0.1:{SSHD2_PORT}", "-p", str(ssh.port),
                            f"{user}@{ssh.host}"], env=ssh.env(pw), stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(40):
        try:
            s = socket.create_connection(("127.0.0.1", lp), timeout=5)
            if s.recv(256).startswith(b"SSH-"):
                break
            s.close()
        except OSError:
            time.sleep(0.5)
    else:
        stop(tun)
        step("privsep_grace_kill", False, "cannot reach the second sshd through the tunnel")
        return
    s.sendall(b"SSH-2.0-sshsmoke-probe\r\n")
    pre = wait_preauth(ssh, user, pw, grace)
    pre = [p for p, _, n in pre]
    if pre:
        sudo_sh(ssh, user, pw, f"kill -STOP {pre[0]}")  # hung: it cannot disconnect itself
    ok = bool(pre) and probe_eof(s, grace + 21)
    if pre:
        sudo_sh(ssh, user, pw, f"kill -KILL {pre[0]} 2>/dev/null; true")
    s.close()
    stop(tun)
    sudo_sh(ssh, user, pw, "kill $(cat /tmp/sshdcfg.pid) 2>/dev/null; true")
    step("privsep_grace_kill", ok, "" if ok else f"preauth child {'found' if pre else 'missing'}, no EOF within {grace + 21} s")


def second_tunnel(ssh, user, pw, conf, env=""):
    """Start the second sshd and an ssh -L tunnel to it; return (tunnel Popen, local port) or (None, why)."""
    if not sshd2_start(ssh, user, pw, conf, env=env):
        return None, "second sshd did not start"
    lp = free_port()
    tun = subprocess.Popen(["ssh", *ssh.pw_opts(), "-N", "-L", f"{lp}:127.0.0.1:{SSHD2_PORT}", "-p", str(ssh.port),
                            f"{user}@{ssh.host}"], env=ssh.env(pw), stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(40):
        try:
            s = socket.create_connection(("127.0.0.1", lp), timeout=5)
            if s.recv(256).startswith(b"SSH-"):
                s.close()
                return tun, lp
            s.close()
        except OSError:
            time.sleep(0.5)
    stop(tun)
    return None, "cannot reach the second sshd through the tunnel"


def privsep_stalled_monitor(ssh, user, pw):
    """A monitor that stops (SIGSTOP) pre-auth cannot enforce LoginGraceTime itself: the listener's backstop
    kills the connection process after LoginGraceTime + 10 s and the client sees EOF."""
    grace = grace_for(ssh, user, pw)
    tun, lp = second_tunnel(ssh, user, pw, f"LoginGraceTime {grace}\nPasswordAuthentication yes\n")
    if tun is None:
        step("privsep_stalled_monitor_backstop", False, lp)
        return
    s = socket.create_connection(("127.0.0.1", lp), timeout=10)
    s.recv(256)
    s.sendall(b"SSH-2.0-sshsmoke-probe\r\n")
    pre = [(p, pp) for p, pp, n in wait_preauth(ssh, user, pw, grace)]
    if pre:
        sudo_sh(ssh, user, pw, f"kill -STOP {pre[0][1]}")  # only the monitor hangs; the child stays live
    ok = bool(pre) and probe_eof(s, grace + 36)
    if pre:
        sudo_sh(ssh, user, pw, f"kill -KILL {pre[0][1]} {pre[0][0]} 2>/dev/null; true")
    s.close()
    stop(tun)
    sudo_sh(ssh, user, pw, "kill $(cat /tmp/sshdcfg.pid) 2>/dev/null; true")
    step("privsep_stalled_monitor_backstop", ok, "" if ok else f"preauth {'found' if pre else 'missing'}, no EOF within {grace + 36} s")


def privsep_highfd(ssh, user, pw):
    """An fd above 1023 open in the monitor (hook highfd) must not survive into the net child."""
    tun, lp = second_tunnel(ssh, user, pw, "PasswordAuthentication yes\n", env="SSHD_TEST_HOOK=highfd")
    if tun is None:
        step("privsep_confine_closes_high_fds", False, lp)
        return
    s = socket.create_connection(("127.0.0.1", lp), timeout=10)
    s.recv(256)
    s.sendall(b"SSH-2.0-sshsmoke-probe\r\n")
    time.sleep(2)
    det = [d for d in sshd_detail(ssh, user, pw) if d["comm"] == "sshd-preauth"]
    ok = bool(det) and all(d["keyfds"] == 0 for d in det)
    s.close()
    stop(tun)
    sudo_sh(ssh, user, pw, "kill $(cat /tmp/sshdcfg.pid) 2>/dev/null; true")
    step("privsep_confine_closes_high_fds", ok, f"preauth={[(d['pid'], d['keyfds']) for d in det]}")


PS_RSS = r"""for p in /proc/[0-9]*; do
read k n < $p/status
m=${n#sshd}
if [ x$m != x$n ]; then
pp=; rss=; uid=
while read k v w; do
case $k in PPid:) pp=$v;; VmRSS:) rss=$v;; esac
done < $p/status
echo ${p#/proc/}\\|$pp\\|$n\\|$rss
fi
done"""


def privsep_perf(ssh, user, pw, tmp):
    """Measurements, not gates: RSS (kB) of the listener, a monitor and a net child with one authenticated
    session open, and ssh pipe / scp throughput over the forwarded QEMU port. Printed as PERF lines."""
    sudo_write(ssh, user, pw, "/tmp/sshrss.sh", PS_RSS)
    holders = [subprocess.Popen(["ssh", *ssh.pw_opts(), "-p", str(ssh.port), f"{user}@{ssh.host}", "sleep 60"],
                                env=ssh.env(pw), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL) for _ in range(4)]
    time.sleep(6)
    rc_, out, err_ = sudo_sh(ssh, user, pw, "sh /tmp/sshrss.sh")
    if not out.strip():
        print(f"PERF rss script empty: rc={rc_} err={err_.strip()[-200:]!r}", flush=True)
    rows = [ln.split("|") for ln in out.splitlines() if ln.count("|") == 3]
    pids = {r[0] for r in rows}
    lis = [r for r in rows if r[2] == "sshd" and r[1] not in pids]
    mon = [r for r in rows if r[2] == "sshd" and r[1] in {x[0] for x in lis}]
    pre = [r for r in rows if r[2] in ("sshd-preauth", "sshd-net")]
    def kb(rs):
        v = [int(r[3].split()[0]) for r in rs if r[3].split()]
        return f"{min(v)}..{max(v)}" if v else "n/a"
    print(f"PERF rss_kB listener={kb(lis)} monitor_or_session={kb(mon)} netchild={kb(pre)} connections=4 rows={len(rows)}", flush=True)
    print("PERF rows " + " ".join(f"{r[0]}:{r[1]}:{r[2]}:{r[3].split()[0] if r[3].split() else 0}" for r in rows), flush=True)
    for h in holders:
        stop(h)
    mb = 16
    src = os.path.join(tmp, "perf.bin")
    with open(src, "wb") as f:
        f.write(os.urandom(1 << 20) * mb)
    t0 = time.time()
    r1 = subprocess.run(["ssh", *ssh.pw_opts(), "-p", str(ssh.port), f"{user}@{ssh.host}", "cat > /tmp/perf.bin"],
                        env=ssh.env(pw), stdin=open(src, "rb"), capture_output=True, timeout=300)
    up = time.time() - t0
    t0 = time.time()
    r2 = subprocess.run(["ssh", *ssh.pw_opts(), "-p", str(ssh.port), f"{user}@{ssh.host}", "cat /tmp/perf.bin"],
                        env=ssh.env(pw), stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    down = time.time() - t0
    ok = r1.returncode == 0 and r2.returncode == 0 and len(r2.stdout) == mb << 20
    print(f"PERF ssh_pipe MiB/s up={mb / up:.2f} down={mb / down:.2f} size={mb}MiB ok={ok}", flush=True)
    t0 = time.time()
    r4 = subprocess.run(["scp", *ssh.pw_opts(), "-P", str(ssh.port), src, f"{user}@{ssh.host}:/tmp/perf3.bin"],
                        env=ssh.env(pw), stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    sc = time.time() - t0
    print(f"PERF scp(sftp) MiB/s up={mb / sc:.2f} rc={r4.returncode} {r4.stderr.decode()[-80:]!r}", flush=True)
    sudo_sh(ssh, user, pw, "rm -f /tmp/perf.bin /tmp/perf2.bin /tmp/perf3.bin")
    step("privsep_perf_measured", ok and bool(pre), f"rows={len(rows)} netchild_found={bool(pre)}")


def privsep_crash(ssh, user, pw):
    """Crash isolation: a SEGV in one connection's process must not take the listener or other sessions down."""
    pid, fd = pty.fork()
    if pid == 0:
        opts = ["LogLevel=DEBUG1" if o == "LogLevel=ERROR" else o for o in ssh.pw_opts()]
        os.execvpe("ssh", ["ssh", *opts, "-E", f"/tmp/sshdie-B-{os.getppid()}.log", "-tt", "-p", str(ssh.port), f"{user}@{ssh.host}",
                           "stty -echo; echo B-READY; cat"], ssh.env(pw))

    b_log = []  # everything the B client printed, with timestamps (its stderr lands on the pty)
    t_start = time.time()

    def say(line, want, secs=10):
        try:
            os.write(fd, line.encode() + b"\n")
        except OSError as e:
            # The B client is gone (pty slave closed): report how it ended instead of a bare traceback.
            time.sleep(0.5)
            try:
                wp, wst = os.waitpid(pid, os.WNOHANG)
            except OSError:
                wp, wst = -1, -1
            print(f"DIAG B client dead at +{time.time() - t_start:.1f}s on write {line!r}: {e}; waitpid={wp} "
                  f"status={wst} exit={os.waitstatus_to_exitcode(wst) if wp > 0 else None}; "
                  f"output={b''.join(b_log)[-600:]!r}", flush=True)
            return False
        end, got = time.time() + secs, b""
        while time.time() < end and want.encode() not in got:
            r, _, _ = select.select([fd], [], [], 0.5)
            if r:
                try:
                    chunk = os.read(fd, 4096)
                except OSError:
                    break
                got += chunk
                b_log.append(f"[+{time.time() - t_start:.1f}s]".encode() + chunk)
        return want.encode() in got

    try:
        # B must be a live remote session before the victim is picked: wait for the remote's
        # own marker (the host pty's cooked-mode echo of our input proves nothing).
        b_ready = say("", "B-READY", 20)
        if not b_ready:
            try:
                bl = open(f"/tmp/sshdie-B-{os.getpid()}.log", "rb").read()[-2500:]
            except OSError as e:
                bl = repr(e).encode()
            step("privsep_crash_isolated", False, f"session B never became ready: out={b''.join(b_log)[-300:]!r} -E log={bl!r}")
            return
        b_ok = say("hello-b", "hello-b", 20)
        before = sshd_procs(ssh, user, pw)
        lpid = listener_pid(before)
        a, victim, isolated = new_preauth(ssh, user, pw, before)
        if victim:
            # A Rust process survives the first user-sent SIGSEGV exactly as on Linux: std's
            # stack-overflow handler (installed in every Rust main) is not fatal for a signal that
            # is not a guard-page fault, resets the disposition to SIG_DFL and returns. The second
            # one is then the real crash.
            sig = os.environ.get("CRASH_SIG", "SEGV")
            sudo_sh(ssh, user, pw, f"kill -{sig} {victim}; sleep 1; kill -{sig} {victim} 2>/dev/null; true")
        t0 = time.time()
        a_eof = probe_eof(a, 8)
        eof_s = time.time() - t0
        if not a_eof and victim:
            _, dg, _ = sudo_sh(ssh, user, pw, f"grep -E '^(Name|State|PPid|SigPnd|ShdPnd|SigBlk|SigCgt)' /proc/{victim}/status; cat /proc/{victim}/wchan; ls -l /proc/{lpid}/fd | wc -l; ls -l /proc/{lpid}/fd | grep -c pidfd; ls /proc/{victim}/fd 2>&1 | wc -l")
            print(f"DIAG victim={victim} listener={lpid}: {dg.strip()!r}", flush=True)
        a.close()
        after = sshd_procs(ssh, user, pw)
        gone = victim not in {p for p, _, _ in after}
        same = listener_pid(after) == lpid and lpid is not None
        b_still = say("hello-b2", "hello-b2")
        rc, out, _ = ssh.run(user, "id -un", pw, timeout=30)
        login = rc == 0 and user in out
        if not (b_ok and isolated and same and b_still and login and a_eof):
            try:
                bl = open(f"/tmp/sshdie-B-{os.getpid()}.log", "rb").read()[-2500:]
            except OSError as e:
                bl = repr(e).encode()
            print(f"DIAG B -E log: {bl!r}", flush=True)
            _, sl, _ = sudo_sh(ssh, user, pw, "tail -60 /var/log/sshd.log")
            print(f"DIAG sshd.log: {sl[-4000:]!r}", flush=True)
            print(f"DIAG B pty saw remote echo: {b''.join(b_log).count(b'hello-b') >= 2}", flush=True)
        step("privsep_crash_isolated", b_ok and isolated and same and b_still and login and a_eof,
             f"procs={after} victim={victim} gone={gone} eof_s={eof_s:.1f} session_b={b_ok} preauth_child={isolated} probe_eof={a_eof} listener_unchanged={same} b_survives={b_still} new_login={login}")
    finally:
        try:
            os.write(fd, b"\x04")
            os.close(fd)
        except OSError:
            pass
        try:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
        except OSError:
            pass


def privsep_count(ssh, user, pw):
    """Six crashes (init gives up after 5 restarts in 60 s): the listener must outlive them all. Run LAST."""
    procs = sshd_procs(ssh, user, pw)
    lpid = listener_pid(procs)
    for _ in range(6):
        s, victim, _iso = new_preauth(ssh, user, pw, sshd_procs(ssh, user, pw))
        if victim:
            # A Rust process survives the first user-sent SIGSEGV exactly as on Linux: std's
            # stack-overflow handler (installed in every Rust main) is not fatal for a signal that
            # is not a guard-page fault, resets the disposition to SIG_DFL and returns. The second
            # one is then the real crash.
            sig = os.environ.get("CRASH_SIG", "SEGV")
            sudo_sh(ssh, user, pw, f"kill -{sig} {victim}; sleep 1; kill -{sig} {victim} 2>/dev/null; true")
        probe_eof(s, 5)
        s.close()
        time.sleep(0.5)
    time.sleep(2)
    r = subprocess.run(["ssh-keyscan", "-T", "5", "-p", str(ssh.port), ssh.host], capture_output=True, timeout=30)
    same = listener_pid(sshd_procs(ssh, user, pw)) == lpid and lpid is not None
    step("privsep_listener_survives_count", b"ssh-" in r.stdout and same,
         f"keyscan={b'ssh-' in r.stdout} listener_unchanged={same}")


def privsep_bulk(ssh, user, pw, tmp):
    """Regression (lane sshbulk): `cat big | ssh host 'cat > f'` died with "Connection closed by remote
    host" after ~30 MB. Channel data was queued in an unbounded channel with the window adjusted
    regardless, so a slow writer grew the net child without bound. Stream SSHBULK_MB (default 256) MiB
    into a writer that is blocked for 20 s: the net child's RSS must stay bounded and every byte must
    arrive."""
    mb = int(os.environ.get("SSHBULK_MB", "256"))
    sudo_write(ssh, user, pw, "/tmp/sshrss.sh", PS_RSS)
    chunk = os.urandom(1 << 20)
    cmd = "sleep 20; cat > /tmp/bulk.bin; wc -c < /tmp/bulk.bin; rm -f /tmp/bulk.bin"
    p = subprocess.Popen(["ssh", *ssh.pw_opts(), "-p", str(ssh.port), f"{user}@{ssh.host}", cmd],
                         env=ssh.env(pw), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    import threading
    def feed():
        try:
            for _ in range(mb):
                p.stdin.write(chunk)
            p.stdin.close()
        except OSError:
            pass
    th = threading.Thread(target=feed, daemon=True)
    th.start()
    time.sleep(15)  # the writer is still asleep: everything sent so far sits in queues
    rc_, out, _ = sudo_sh(ssh, user, pw, "sh /tmp/sshrss.sh")
    rows = [ln.split("|") for ln in out.splitlines() if ln.count("|") == 3]
    peak = max([int(r[3].split()[0]) for r in rows if r[2] == "sshd-net" and r[3].split()] or [0])
    th.join(1800)  # the feeder owns stdin; communicate() would close it under the feeder's feet
    try:
        p.wait(timeout=600)
    except subprocess.TimeoutExpired:
        p.kill()
    so, se = p.stdout.read(), p.stderr.read()
    got = so.decode(errors="replace").strip()
    step("bulk_stream_complete", p.returncode == 0 and got == str(mb << 20),
         f"rc={p.returncode} got={got!r} want={mb << 20} err={se.decode(errors='replace')[-200:]!r}")
    step("bulk_backpressure_rss", 0 < peak < 65536, f"sshd-net peak RSS {peak} kB while writer blocked ({mb} MiB offered)")


# Independent groups of cases, in run order. `--phases a,b` runs only those (runtests splits the
# merge-queue run into parts this way, each on its own VM); no flag runs all of them. privsep_count
# must stay the last phase of whatever runs: on a tree without per-connection processes it leaves the
# guest without sshd.
PHASES = [
    ("quick", lambda ssh, u, p, t: quick(ssh, u, p)),
    ("options", lambda ssh, u, p, t: options(ssh, u, p, t)),
    ("forwarding", lambda ssh, u, p, t: forwarding(ssh, u, p, t)),
    ("accounts_extra", lambda ssh, u, p, t: accounts_extra(ssh, u, p, t)),
    ("sshdcfg", lambda ssh, u, p, t: sshdcfg(ssh, u, p, t)),
    ("sshdcfg2", lambda ssh, u, p, t: sshdcfg2(ssh, u, p, t)),
    ("full", lambda ssh, u, p, t: full(ssh, u, p, t)),  # only with --full
    ("privsep_isolation", lambda ssh, u, p, t: privsep_isolation(ssh, u, p)),
    ("privsep_hooks", lambda ssh, u, p, t: privsep_hooks(ssh, u, p, t)),
    ("privsep_grace", lambda ssh, u, p, t: privsep_grace(ssh, u, p, t)),
    ("privsep_stalled_monitor", lambda ssh, u, p, t: privsep_stalled_monitor(ssh, u, p)),
    ("privsep_highfd", lambda ssh, u, p, t: privsep_highfd(ssh, u, p)),
    ("privsep_perf", lambda ssh, u, p, t: privsep_perf(ssh, u, p, t)),
    ("privsep_bulk", lambda ssh, u, p, t: privsep_bulk(ssh, u, p, t)),
    ("privsep_crash", lambda ssh, u, p, t: privsep_crash(ssh, u, p)),
    ("privsep_count", lambda ssh, u, p, t: privsep_count(ssh, u, p)),
]
PHASE_FN = dict(PHASES)


def main(argv):
    global SECTIONS
    full_mode = "--full" in argv
    if "--sections" in argv:
        SECTIONS = set(argv[argv.index("--sections") + 1].split(","))
    user, pw = "leandro", "leandro"
    if "--user" in argv:
        user = argv[argv.index("--user") + 1]
    if "--password" in argv:
        pw = argv[argv.index("--password") + 1]
    if shutil.which("ssh") is None:
        print("sshsmoke: no ssh client on the host")
        return 2
    host, port = target()
    print(f"sshsmoke: target {host}:{port} user {user}", flush=True)
    tmp = tempfile.mkdtemp(prefix="sshsmoke-")
    ssh = Ssh(host, port, tmp)
    # sshd starts with init; give it a moment after the login prompt.
    deadline = time.time() + 60
    while time.time() < deadline:
        r = subprocess.run(["ssh-keyscan", "-T", "5", "-p", str(port), host], capture_output=True, timeout=30)
        if b"ssh-" in r.stdout:
            break
        time.sleep(2)
    if not os.path.exists(ssh.key):  # options() made it first; every phase may run alone (--phases)
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", ssh.key], check=True)
    if "--only-crash" in argv:
        for name, fn in PHASES[:6]:  # as before: the setup phases first, then only the crash case
            fn(ssh, user, pw, tmp)
        for _ in range(int(os.environ.get("CRASH_REPEAT", "1"))):
            privsep_crash(ssh, user, pw)
        bad = [n for n, ok in RESULTS if not ok]
        print(f"SSHSMOKE summary: {len(RESULTS) - len(bad)}/{len(RESULTS)} passed" + (f"; failed: {' '.join(bad)}" if bad else ""), flush=True)
        return 0 if not bad else 1
    chosen = argv[argv.index("--phases") + 1].split(",") if "--phases" in argv else [n for n, _ in PHASES]
    if "--phases" in argv:  # a part on a fresh guest: the phases after options() expect the key to be installed
        set_keys(ssh, user, pw, open(ssh.key + ".pub").read().strip())
    for name in chosen:
        if name == "full" and not full_mode:
            continue
        PHASE_FN[name](ssh, user, pw, tmp)
    shutil.rmtree(tmp, ignore_errors=True)
    bad = [n for n, ok in RESULTS if not ok]
    print(f"SSHSMOKE summary: {len(RESULTS) - len(bad)}/{len(RESULTS)} passed"
          + (f"; failed: {' '.join(bad)}" if bad else ""), flush=True)
    return 0 if not bad else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
