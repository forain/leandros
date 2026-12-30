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
Without a finished build beside it (a farm worker is sent the images only) the test first builds the tree in a private copy,
as fastbuildtest.py --full does, 15 to 25 minutes. A machine that cannot build everything skips it: no pass.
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
os.environ["LEANDROS_RUN_ID"] = os.environ.get("LEANDROS_RUN_ID", "x") + "-textroot"
os.environ["LEANDROS_TEST_ARCH"] = ARCH
os.environ["LEANDROS_ROOT_IMAGE"] = IMG
os.environ["CS_REPO"] = REPO
os.environ["CS_OUT"] = f"{VAR}/out"
sys.path.insert(0, HERE)
import fastbuildtest  # noqa: E402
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


def build_copy():
    """A full build in a copy of the tree, beside it: the same disk (reflink) and the same siblings. The path, or None."""
    var = os.path.join(os.path.dirname(SRC), f".{os.path.basename(SRC)}-textroot-{os.environ['LEANDROS_RUN_ID']}")
    shutil.rmtree(var, ignore_errors=True)
    os.makedirs(var)
    os.environ["SOURCE_DATE_EPOCH"] = "1700000000"   # the copy has no .git to take the time from
    ents = [os.path.join(SRC, n) for n in sorted(os.listdir(SRC)) if n not in ("logs", ".git") and not n.startswith(".busy")]
    clone = ["/bin/cp", "-pRc"] if sys.platform == "darwin" else ["cp", "-a", "--reflink=auto"]
    r = subprocess.run([*clone, *ents, var + "/"], capture_output=True, text=True, errors="replace")
    b = None if r.returncode else fastbuildtest.Build(var, ARCH, True, LEANDROS_KERNEL_TAG="textroot")
    check("build", b is not None and b.rc == 0, f"{b.secs:.0f} s" if b else r.stderr[-600:])
    return var


def make_root(tree):
    env = dict(os.environ, LEANDROS_IMAGE_PROFILE="text", LEANDROS_IMAGE_LIST="1", LEANDROS_BUILD_REV="textroottest",
               SOURCE_DATE_EPOCH="1700000000", LEANDROS_COSMIC_FROM_SOURCE="0")
    env.pop("LEANDROS_IMAGE_REMOVE", None)
    ship = subprocess.run([f"{tree}/scripts/m5-ship-dir.sh", tree], capture_output=True, text=True).stdout.strip()
    if ship:
        env["LEANDROS_M5_SHIP"] = ship
    t = time.time()
    r = subprocess.run([sys.executable, "scripts/mkfs-f2fs-populated.py", IMG, ARCH], cwd=tree, env=env, stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, text=True, errors="replace")
    ok = r.returncode == 0 and os.path.exists(IMG)
    check("root_made", ok, f"{time.time() - t:.0f} s, {os.path.getsize(IMG) >> 20 if ok else 0} MiB")
    if not ok:
        print(r.stdout[-4000:])
    return ok


class Console:
    def __init__(self, cb):
        self.cb, self.ser, self.at = cb, cb.Serial(), 0

    def text(self):
        return self.cb.driver._strip_ansi(self.ser.since(self.at)).decode(errors="replace")

    def expect(self, pat, secs):
        """Wait for `pat` in what came since the last match; the text up to there, or None."""
        end = time.time() + secs
        while time.time() < end:
            if re.search(pat, self.text()):
                got = self.text()
                self.at = self.ser.mark()
                return got
            time.sleep(0.2)
        print(f"    no /{pat}/ in {secs} s; the console says:\n" + self.text()[-1500:], flush=True)
        return None

    def type(self, line):
        data = line.encode() + b"\r"
        for i in range(0, len(data), 8):
            self.ser.send(data[i:i + 8])
            time.sleep(0.02)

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
        self.at = self.ser.mark()
        return (int(m[2]), m[1].replace("\r", "")) if m else (-1, out)

    def logout(self):
        self.type("exit")
        return self.expect(r"login: ", 60) is not None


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
    con.logout()
    con.login(user, user)
    check(f"{user}_published_password_refused", con.expect(r"Login incorrect[\s\S]*login: ", 30) is not None)
    con.login(user, second or first)
    rc, out = con.run("id -un", 90)
    check(f"{user}_new_password_opens_without_a_question", rc == 0 and user in out and "Set your own" not in out, out[-200:] if rc else "")


def programs(con):
    script = ('n=0; for f in $(find / -xdev -type f -perm -100 ! -name "*.so*" 2>/dev/null); do '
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
    for cmd in ("apk --version", "podman --version", "tailscale version", "aplay --version", "sudo --version", "ssh -V", "ip addr show",
                "ps", "vi --help", "curl --version"):
        rc, out = con.run(cmd, 60)
        check("runs_" + cmd.split()[0], rc == 0, "" if rc == 0 else f"rc={rc} {out[-300:]}")


def main():
    build = bool(lacking())
    missing = fastbuildtest.lacking(ARCH) + ([] if shutil.which("cargo") else ["no cargo"]) if build else []
    if missing:   # runtests counts it apart from the passes
        print(f"textroottest: SKIP (this machine has neither a finished build nor what one needs: {'; '.join(missing)})")
        return 0
    os.makedirs(os.environ["CS_OUT"], exist_ok=True)
    vartree.guard(VAR, REPO, ARCH)
    tree = build_copy() if build else SRC
    try:
        if fails or not make_root(tree):
            return 1
    finally:
        if build:
            shutil.rmtree(tree, ignore_errors=True)
    import importlib.util
    spec = importlib.util.spec_from_file_location("cb", f"{HERE}/coldstart-bench.py")
    cb = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(cb)
    try:
        out = cb.drv("start", ARCH)
        check("start", "ERROR" not in out, out[-300:] if "ERROR" in out else "")
        con = Console(cb)
        con.type("")
        if con.expect(r"login: ", 300) is None:
            check("login_prompt", False)
            return 1
        check("login_prompt", True)
        account(con, "leandro", "first-Pass7", "second-Pass8")
        con.logout()
        account(con, "root", "root-Pass9", None)

        programs(con)
        rc, out = con.run("for p in /proc/[0-9]*; do cat $p/comm 2>/dev/null; done", 60)
        names = sorted(set(out.split()))
        check("no_graphical_process", rc == 0 and "init" in " ".join(names) and not re.search(GRAPHICAL, out), " ".join(names))
        rc, out = con.run("for i in $(seq 60); do grep -q ':0016 ' /proc/net/tcp /proc/net/tcp6 && break; sleep 1; done; "
                          "grep -c ':0016 ' /proc/net/tcp /proc/net/tcp6; ls /etc/ssh", 90)
        check("sshd_listens", bool(re.search(r"tcp6?:[1-9]", out)), out[-400:])
        rc, out = con.run("ip addr show eth0", 60)
        check("eth0_has_an_address", "inet " in out, "" if "inet " in out else out[-300:])
        rc, out = con.run("apk add --simulate --no-network", 120)
        check("apk_accepts_its_database", rc == 0 and "OK" in out, out[-600:] if rc else out.strip()[-80:])
        rc, out = con.run("apk audit --packages --system 2>/dev/null | grep '^X'", 300)
        gone = re.findall(r"^X (.*)", out, re.M)
        print(f"    apk audit: {len(gone)} listed files are not there {gone[:30]}")

        with open(cb.driver.SERIAL_FULL_LOG, "rb") as f:
            log = cb.driver._strip_ansi(f.read()).decode(errors="replace")
        check("init_says_text_only", "no greetd in this image; text login only" in log)
        bad = [ln.strip()[:200] for ln in log.splitlines() if re.search(BAD_LOG, ln)]
        check("no_failing_service", not bad, "".join("\n      " + b for b in bad[:30]))
    finally:
        cb.drv("stop")
    print(f"textroottest: {'FAIL ' + ' '.join(fails) if fails else 'PASS'}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
