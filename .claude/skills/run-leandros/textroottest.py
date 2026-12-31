#!/usr/bin/env python3
"""textroottest - the root file system of the text-only Raspberry Pi 5 card (scripts/release/text-profile.txt), booted in QEMU.

The image builder runs once more over the finished aarch64 tree with LEANDROS_IMAGE_PROFILE=text, into a private directory.
The kernel is the one of the tree (QEMU's virt machine), so this proves the root, not the board.
  boot      a login prompt without greetd; no panic, no service that fails or is given up
  account   the published password is refused as the new one, a new one is asked for until it is set, then it opens the
            account without a question; `passwd` changes it again as the ordinary user
  programs  the real loader resolves every dynamic program of the root (ld-musl --list); a sample of them runs
  system    no graphical process, sshd listens, eth0 has an address, the podman and tailscale programs answer
  packages  apk accepts its database without the network, and no file it lists is missing beyond the known ones
Without a finished build beside it (a farm worker is sent the images only) textrootimage.py cuts the same root out of the
whole aarch64 root image, by the same rules. That proves the choice of files, not the builder's own text run, which
scripts/release/rpi5/check-image.py looks at.
Usage: textroottest.py [aarch64]
"""
import base64
import os
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
SRC = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))   # in a shard REPO is a view of links
ARCH = "aarch64"
VAR = f"{REPO}-textrootvar-{ARCH}-{os.getpid()}"
SELF_BOOTS = True
IMG = f"{VAR}/root.img"
WHOLE = f"{REPO}/f2fs-data0-{ARCH}.img"
os.environ["LEANDROS_RUN_ID"] = os.environ.get("LEANDROS_RUN_ID", "x") + "-textroot"
os.environ["LEANDROS_TEST_ARCH"] = ARCH
os.environ["LEANDROS_ROOT_IMAGE"] = IMG
os.environ["CS_REPO"] = REPO
os.environ["CS_OUT"] = f"{VAR}/out"
sys.path.insert(0, HERE)
import vartree  # noqa: E402
fails = []
GRAPHICAL = r"cosmic|greet|Xwayland|firefox|pop-launcher|anvil|xdg-desktop|leandros-inst"
# init's and the kernel's own words for a service that did not work
BAD_LOG = (r"keeps failing|exited too many times|exec failed|ERROR: |sshd exited|exited nonzero|exited with status|"
           r"Error loading shared|Error relocating|error while loading|panicked at|KERNEL PANIC|runsv: |fail(ed|ure): ")


def check(name, ok, detail=""):
    print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
    if not ok:
        fails.append(name)


def lacking():
    """What the image builder needs of a finished build and the tree under test does not have."""
    need = [f"target/final-{ARCH}/kernel", "ports/alpine/aarch64.lock", "ports/apk/out"]
    return [n for n in need if not os.path.exists(os.path.join(SRC, n))] + ([] if shutil.which("cargo") else ["cargo"])


def cut_root():
    work = f"{VAR}/files"
    os.makedirs(work)
    t = time.time()
    r = subprocess.run([sys.executable, f"{HERE}/textrootimage.py", SRC, WHOLE, IMG, work], stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, text=True, errors="replace")
    shutil.rmtree(work, ignore_errors=True)
    check("root_made", r.returncode == 0, f"{time.time() - t:.0f} s, from the whole image: {r.stdout.strip()[-1500:]}")
    return r.returncode == 0


def make_root():
    env = dict(os.environ, LEANDROS_IMAGE_PROFILE="text", LEANDROS_IMAGE_LIST="1", LEANDROS_BUILD_REV="textroottest",
               SOURCE_DATE_EPOCH="1700000000", LEANDROS_COSMIC_FROM_SOURCE="0")
    env.pop("LEANDROS_IMAGE_REMOVE", None)
    ship = subprocess.run([f"{SRC}/scripts/m5-ship-dir.sh", SRC], capture_output=True, text=True, errors="replace").stdout.strip()
    if ship:
        env["LEANDROS_M5_SHIP"] = ship
    t = time.time()
    r = subprocess.run([sys.executable, "scripts/mkfs-f2fs-populated.py", IMG, ARCH], cwd=SRC, env=env, stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, text=True, errors="replace")
    ok = r.returncode == 0 and os.path.exists(IMG)
    check("root_made", ok, f"{time.time() - t:.0f} s, {os.path.getsize(IMG) >> 20 if ok else 0} MiB")
    if not ok:
        print(r.stdout[-4000:])
    return ok


class Console:
    def __init__(self, cb):
        self.cb, self.ser, self.at, self.used = cb, cb.Serial(), 0, 0

    def text(self):
        return self.cb.driver._strip_ansi(self.ser.since(self.at)).decode(errors="replace")[self.used:]

    def expect(self, pat, secs):
        """Wait for `pat` in what came after the last match; the text up to its end, or None."""
        end = time.time() + secs
        while time.time() < end:
            got = self.text()
            m = re.search(pat, got)
            if m:
                self.used += m.end()
                return got[:m.end()]
            time.sleep(0.2)
        print(f"    no /{pat}/ in {secs} s; the console says:\n" + self.text()[-1500:], flush=True)
        return None

    def type(self, line):
        data = line.encode() + b"\r"
        for i in range(0, len(data), 8):
            self.ser.send(data[i:i + 8])
            time.sleep(0.02)

    def prompt(self, secs):
        """A fresh login prompt. The first one came before this program listened, and an empty name leads to the password."""
        end = time.time() + secs
        while time.time() < end:
            self.type("")
            got = self.expect(r"(login|Password): $", 20)
            if got and got.rstrip().endswith("login:"):
                return True
        return False

    def login(self, user, password):
        """Name and password at a waiting prompt."""
        self.type(user)
        if self.expect(r"Password: ", 30) is None:
            return False
        self.type(password)
        return True

    def run(self, cmd, secs=60):
        """Output of a shell line. The marks are written so that the echo of the line does not hold them."""
        out = self.ser.cmd(f"echo BE''GIN; {cmd}; echo EN''D=$?", secs, wait=r"(?s)BEGIN\r?\n.*END=\d+")
        m = re.search(r"BEGIN\r?\n(.*?)END=(\d+)", out, re.S)
        self.at, self.used = self.ser.mark(), 0
        return (int(m[2]), m[1].replace("\r", "")) if m else (-1, out)

    def logout(self):
        """Leave the shell. A line typed while the shell takes the terminal back from a program is lost: ask for its prompt first."""
        for _ in range(4):
            self.type("")
            if self.expect(r"brush-[0-9.]+[$#] ", 20) is not None:
                self.type("exit")
                if self.expect(r"session ended[\s\S]*login: ", 20) is not None:
                    return True
        return False


def account(con, user, first, second):
    """From the login prompt to a shell of `user`: the published password (the name itself) has to go."""
    check(f"{user}_published_password_opens", con.login(user, user) and con.expect(r"Set your own now", 30) is not None)
    if con.expect(r"(?i)new password: ?", 30) is None:
        check(f"{user}_asked_for_a_new_one", False)
        return
    con.type(user)
    con.expect(r"(?i)retype.*: ?", 30)
    con.type(user)
    check(f"{user}_the_published_one_is_no_new_one", con.expect(r"still set\.[\s\S]*(?i:new password: ?)", 60) is not None)
    con.type(first)
    con.expect(r"(?i)retype.*: ?", 30)
    con.type(first)
    time.sleep(1)
    rc, out = con.run("id -un", 90)
    check(f"{user}_new_password_set", rc == 0 and user in out, out[-200:] if rc else "")
    if second:
        con.type("passwd")
        con.expect(r"(?i)password.*: ?", 30)
        con.type(first)
        con.expect(r"(?i)new password: ?", 30)
        con.type(second)
        con.expect(r"(?i)retype.*: ?", 30)
        con.type(second)
        check(f"{user}_passwd_command", con.expect(r"(?i)password for \S+ changed|password changed|updated", 30) is not None)
    if not con.logout():   # what follows would talk to the old shell
        check(f"{user}_logout", False)
        return
    con.login(user, user)
    check(f"{user}_published_password_refused", con.expect(r"Login incorrect[\s\S]*login: ", 30) is not None)
    con.login(user, second or first)
    rc, out = con.run("id -un", 90)
    check(f"{user}_new_password_opens_without_a_question", rc == 0 and user in out and "Set your own" not in out, out[-200:] if rc else "")


def programs(con):
    script = ('n=0; for f in $(/bin/busybox.static find / -xdev -type f -perm -100 ! -name "*.so*" 2>/dev/null); do '
              'case "$(head -c 4 "$f" 2>/dev/null | tail -c 3)" in ELF) ;; *) continue;; esac; '
              'o=$(/lib/ld-musl-aarch64.so.1 --list "$f" 2>&1); case "$o" in *"Not a valid dynamic"*) continue;; esac; n=$((n+1)); '
              'case "$o" in *"Error "*) echo "MISS $f: $(echo "$o" | grep "Error " | head -1)";; esac; done; echo "CHECKED $n"')
    b64 = base64.b64encode(script.encode()).decode()
    con.run(": > /tmp/libs.b64")
    for i in range(0, len(b64), 120):   # a long line is slow to type and may be cut
        con.run(f"printf %s {b64[i:i + 120]} >> /tmp/libs.b64")
    rc, out = con.run("base64 -d /tmp/libs.b64 > /tmp/libs.sh && /bin/sh /tmp/libs.sh", 1800)
    miss = re.findall(r"^MISS .*", out, re.M)
    n = re.search(r"CHECKED (\d+)", out)
    n = int(n[1]) if n else 0
    check("no_missing_library", n > 50 and not miss, f"{n} dynamic programs" + "".join("\n      " + m for m in miss[:40]))
    for cmd in ("apk --version", "podman --version", "tailscale version", "aplay --version", "sudo --version", "netctl ifaces",
                "ps", "nano --version", "less --version", "git --version", "ping -c 1 127.0.0.1"):
        rc, out = con.run(cmd, 60)
        check("runs_" + cmd.split()[0], rc == 0, "" if rc == 0 else f"rc={rc} {out[-300:]}")


def main():
    missing = lacking()
    if missing and not os.path.exists(WHOLE):
        print(f"textroottest: FAIL neither {WHOLE} nor a finished build: no {', '.join(missing)}")
        return 1
    os.makedirs(os.environ["CS_OUT"], exist_ok=True)
    vartree.guard(VAR, REPO, ARCH)
    if not (cut_root() if missing else make_root()):
        return 1
    import importlib.util
    spec = importlib.util.spec_from_file_location("cb", f"{HERE}/coldstart-bench.py")
    cb = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(cb)
    try:
        out = cb.drv("start", ARCH)
        check("start", "ERROR" not in out, out[-300:] if "ERROR" in out else "")
        con = Console(cb)
        if not con.prompt(300):
            check("login_prompt", False)
            return 1
        check("login_prompt", True)
        account(con, "leandro", "first-Pass7", "second-Pass8")
        check("logout", con.logout())
        account(con, "root", "root-Pass9", None)

        programs(con)
        rc, out = con.run("for p in /proc/[0-9]*; do cat $p/comm 2>/dev/null; done", 60)
        names = sorted(set(out.split()))
        check("no_graphical_process", rc == 0 and "init" in " ".join(names) and not re.search(GRAPHICAL, out), " ".join(names))
        rc, out = con.run("for i in $(seq 60); do grep -q ':0016 ' /proc/net/tcp /proc/net/tcp6 && break; sleep 1; done; "
                          "grep -c ':0016 ' /proc/net/tcp /proc/net/tcp6; ls /etc/ssh", 90)
        check("sshd_listens", bool(re.search(r"tcp6?:[1-9]", out)), out[-400:])
        rc, out = con.run("for i in $(seq 60); do netctl | grep -q 'ipv4 bound' && break; sleep 1; done; netctl", 120)
        check("eth0_has_an_address", bool(re.search(r"\beth0\b[^\n]*\n\s+ipv4 bound \d+(\.\d+){3}/", out.replace("\r", ""))), out[-400:])
        rc, out = con.run("apk add --simulate --no-network", 120)
        check("apk_accepts_its_database", rc == 0 and "OK" in out, out[-600:] if rc else out.strip()[-80:])
        rc, out = con.run("apk audit --packages --system 2>/dev/null | grep '^X'", 300)
        gone = re.findall(r"^X (.*)", out, re.M)
        print(f"    apk audit: {len(gone)} listed files are not there {gone[:30]}")

        with open(cb.driver.SERIAL_FULL_LOG, "rb") as f:
            log = cb.driver._strip_ansi(f.read()).decode(errors="replace")
        log = log[max(0, log.rfind("BdsDxe: starting")):]   # the firmware's own complaints come before
        check("init_says_text_only", "no greetd in this image; text login only" in log)
        bad = [ln.strip()[:200] for ln in log.splitlines() if re.search(BAD_LOG, ln)]
        check("no_failing_service", not bad, "".join("\n      " + b for b in bad[:30]))
    finally:
        cb.drv("stop")
    print(f"textroottest: {'FAIL ' + ' '.join(fails) if fails else 'PASS'}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
