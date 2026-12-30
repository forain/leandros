#!/usr/bin/env python3
"""hostcratetest - `cargo test` on the host of the crates that are also part of the system (lib/*, servers/*, userland/*).

hostunittest.py has the stand-alone test crates (*-tests); these here are built for the system by every build, but their
tests by none. A crate with a #[test] that is in none of the lists below fails, so a new one cannot be forgotten.
Host only, no boot, x86_64 runs only (HOST_ARCH_ONLY in runtests.py). Needs dosfstools, exfatprogs, mtools and xfsprogs.
Warnings are errors, as in every build.
Usage: hostcratetest.py [arch] [--part N/M | crate directory ...]   (arch ignored; default: all but SLOW, which are
       commands of their own in the default run; --part: every M-th of them, from the N-th on, and part 1 also checks the
       lists; HOSTUNIT_TARGET_DIR for the build output, default target/host-crates)
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
CARGO = os.path.join(HERE, "../../../scripts/lib/deny-warnings/cargo")   # shows a denied warning as an error

# crate directory: more arguments for cargo test
CRATES = {d: [] for d in (
    "arch/x86_64", "boot", "kvm", "lib/abi-noop", "lib/bt-host", "lib/cputopo",
    "lib/ebpf-cgdev", "lib/fat-core", "lib/fscrc", "lib/hevcparse",
    "lib/instsetup", "lib/kmod-abi", "lib/kmod-elf", "lib/kmod-fs", "lib/lockdep-core", "lib/mntopts", "lib/modconf", "lib/netctl-abi", "lib/nfs4",
    "lib/seccomp-bpf", "lib/sockfilter", "mm", "ports/sysbus", "servers/fscore", "servers/memfs",
    "servers/overlay", "servers/vfs", "userland/espctl", "userland/grep", "userland/leandros-install",
    "userland/shadowfix", "userland/sshd", "userland/sshd/unit")}
CRATES["drivers"] = ["--lib"]   # not its examples in comments, they are no tests; drivers/*-tests have the drivers behind features
CRATES["servers/fuse"] = ["--no-default-features", "--features", "hosttest"]
CRATES["servers/nfs"] = ["--no-default-features", "--features", "hosttest"]   # without the kernel's own crates
CRATES["lib/nfs4"] = ["--features", "mock"]   # the client's tests need the server in there
CRATES["drivers/usb"] = ["--features", "uvc"]   # its test is in the camera driver
SLOW = {"lib/ext4-core": [], "lib/xfs-core": [], "lib/xfs-log": [], "servers/f2fs": []}
# Not run here, and why.
NOT_HERE = {
    "sched": "does not link on the host; sched/wedge-tests and sched/exepath-tests run the tests of wedge.rs and exepath.rs",
    "servers/xfs": "needs an XFS image; tests/xfs/xfsnames-test.sh makes it and runs the tests",
    "userland/login": "built without std; userland/session-tests runs the tests of acct.rs",
    "userland/init": "built without std; userland/init/rootspec-tests runs the tests of rootspec.rs, memguard.rs and session.rs",
    "servers/net": "does not link on the host; servers/net/host-tests includes its files",
    "lib": "batpolicy.rs and shadowhash.rs: ports/sysbus and userland/shadowfix include them and run their tests",
    "servers/net/vendor/smoltcp": "vendored", "userland/espctl/vendor/fatfs": "vendored",
    "userland/sshd/vendor/russh": "vendored", "vendor/spin": "vendored",
}


def with_tests():
    """Every crate directory with a #[test] in it, but for those of hostunittest.py."""
    def git(*a):
        return subprocess.run(["git", *a], cwd=REPO, capture_output=True, text=True, errors="replace").stdout.split("\n")
    dirs = {os.path.dirname(p) for p in git("ls-files", "*Cargo.toml") if p}
    found = set()
    for f in git("grep", "-lF", "#[test]", "--", "*.rs"):
        d = os.path.dirname(f)
        while d and d not in dirs:
            d = os.path.dirname(d)
        if d and not d.endswith("-tests") and d != "kernel/memtest":
            found.add(d)
    return found


def ram_dir(base="/dev/shm", need=4 << 30):
    """A new directory in memory for the tests' disk images, or None. They write a 64 MB image for every cut they check: on a
    slow disk servers/f2fs took over 30 minutes for the 6 of a fast one. Removes those of runs that were killed."""
    try:
        for n in os.listdir(base):
            m = re.fullmatch(r"hostcrate-(\d+)-\w+", n)
            if m and not os.path.exists(f"/proc/{m[1]}") and os.stat(os.path.join(base, n)).st_uid == os.getuid():
                shutil.rmtree(os.path.join(base, n), ignore_errors=True)
        with open("/proc/meminfo") as f:
            avail = int(re.search(r"^MemAvailable:\s+(\d+) kB", f.read(), re.M)[1]) << 10
        if min(avail, shutil.disk_usage(base).free) < need:
            return None
        return tempfile.mkdtemp(prefix=f"hostcrate-{os.getpid()}-", dir=base)
    except (OSError, TypeError):
        return None


def main():
    args = [a for a in sys.argv[1:] if a not in ("x86_64", "aarch64")]
    bad = 0
    part, parts = 1, 1
    if args[:1] == ["--part"]:
        part, parts = map(int, args[1].split("/"))
        args = args[2:]
        if args or not 1 <= part <= parts:
            sys.exit("hostcratetest: --part N/M stands alone, with N from 1 to M")

    def result(name, ok, n, text=""):
        nonlocal bad
        print(f"{'PASS' if ok else 'FAIL'} hostcrate_{name} ({n} passed)", flush=True)
        if not ok:
            bad += 1
            print(text)

    if not args and part == 1:
        known = {**CRATES, **SLOW, **NOT_HERE}
        have = with_tests()
        result("list", have and have <= set(known), len(have),
               f"in no list of hostcratetest.py: {sorted(have - set(known)) or 'no crate found, not a git checkout?'}")
    host = re.search(r"^host: (\S+)", subprocess.run(["rustc", "-vV"], cwd=REPO, capture_output=True, text=True, errors="replace").stdout, re.M)[1]
    target = os.environ.get("HOSTUNIT_TARGET_DIR", os.path.join(REPO, "target/host-crates"))
    # optimised, with the overflow and debug checks of a debug build: the XFS tests take minutes otherwise
    env = {"CARGO_BUILD_WARNINGS": "deny", "CARGO_PROFILE_DEV_OPT_LEVEL": "2", **os.environ, "CARGO_UNSTABLE_WARNINGS": "true"}
    ram = ram_dir()
    if ram:
        env["TMPDIR"] = ram
    print(f"hostcratetest: test files in {ram or 'the usual place, too little memory'}", flush=True)
    for c in args or list(CRATES)[part - 1::parts]:
        r = subprocess.run([CARGO, "test", "--manifest-path", os.path.join(REPO, c, "Cargo.toml"), "--target", host, "--target-dir", target,
                            *{**CRATES, **SLOW}.get(c, [])], cwd=REPO, env=env, capture_output=True, text=True, errors="replace")
        n = sum(int(x) for x in re.findall(r"^test result: \w+\. (\d+) passed", r.stdout, re.M))
        result(c.replace("/", "_"), r.returncode == 0 and n > 0, n, r.stdout[-2500:] + r.stderr[-3000:])
    if ram:
        shutil.rmtree(ram, ignore_errors=True)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
