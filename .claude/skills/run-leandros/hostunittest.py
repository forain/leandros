#!/usr/bin/env python3
"""hostunittest - `cargo test` of every stand-alone host test crate (drivers/*-tests, servers/*-tests, ...), and
harnesstest.py, the unit tests of the harness itself, and the tests of the build and device scripts (SCRIPTS, SCRIPT_TESTS).

These crates include kernel sources verbatim and are in no workspace, so no build compiles them: four of them had
stopped compiling unnoticed. Host only, no boot; the script tests need no container and no other machine.
Usage: hostunittest.py [arch] [crate directory ...]   (arch ignored; default: all; REPO=<checkout> for another tree,
       HOSTUNIT_TARGET_DIR for the build output, default target/host-unit)
"""
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
CARGO = os.path.join(HERE, "../../../scripts/lib/deny-warnings/cargo")   # shows a denied warning as an error

# Python unittest files of scripts that are installed in the image
SCRIPT_TESTS = ["ports/apk/claude_code_install_test.py"]


# Below scripts/, with arguments. Not here: stepcache_test.py and test-build-guards.sh (fastbuildtest.py runs them); the *-test.sh
# that boot or build images; usbprofile-test.sh (needs sfdisk and tries the refusals on the disks of the machine);
# test-smoltcp.sh (fetches crates).
# release/rpi5/image-test.sh: the Raspberry Pi 5 release image tools with made-up parts (mkfs.vfat and mtools, which every build machine has).
SCRIPTS = ("alloclint.py", "alpine_dev_test.py", "alpine_pins_test.py", "appstream_cache_test.sh", "battery_trial_test.py", "clonecp-test.sh", "ec2-image-test.sh dryrun", "ec2bench/test-dryrun.sh", "hw_trial_test.py", "idle_power_test.py", "imgmanifest_test.py",
           "kernel_order_test.py", "laptop_display_trial_test.py", "m5-ship-dir-test.sh", "netretry-test.sh", "nvidia/seamcheck.sh selftest", "pi-display-report-test.sh", "pi_card_test.py", "ping_gaps_test.py", "pi_trial_kexec_check_test.py", "pi_sync_owner_test.py", "pi_sync_test.py",
           "pkgcache-test.sh", "release/inputs-test.sh", "release/rpi5/image-test.sh", "remote_persist_test.py", "remote_via_linux_test.py", "selfhost/farmvm-build-test.sh", "selfhost/scaling-test.sh", "farmhost/qemuhost-shard-test.sh", "run-qemu-audio-test.sh", "sparseimg_gpt_test.py", "stale_check_test.py",
           "test_pi_sync_gate.py", "toolchain/tclock_test.py", "../.claude/skills/run-leandros/runtestsfiltertest.py")


def crates():
    out = subprocess.run(["git", "ls-files", "*-tests/Cargo.toml", "kernel/memtest/Cargo.toml"], cwd=REPO,
                         capture_output=True, text=True, errors="replace", check=True).stdout.split()
    return sorted(os.path.dirname(p) for p in out)


def main():
    args = [a for a in sys.argv[1:] if a not in ("x86_64", "aarch64")]
    host = re.search(r"^host: (\S+)", subprocess.run(["rustc", "-vV"], cwd=REPO, capture_output=True, text=True, errors="replace").stdout, re.M)[1]
    target = os.environ.get("HOSTUNIT_TARGET_DIR", os.path.join(REPO, "target/host-unit"))
    todo = args or crates()
    if not todo:
        print("FAIL hostunit: no test crate found (not a git checkout?)")
        return 1
    # a compiler warning fails the test (see scripts/lib/deny-warnings.sh): no build compiles these crates
    env = {"CARGO_BUILD_WARNINGS": "deny", **os.environ, "CARGO_UNSTABLE_WARNINGS": "true"}
    bad = 0
    for c in todo:
        r = subprocess.run([CARGO, "test", "--manifest-path", os.path.join(REPO, c, "Cargo.toml"), "--target", host,
                            "--target-dir", target], cwd=REPO, env=env, capture_output=True, text=True, errors="replace")
        n = sum(int(x) for x in re.findall(r"^test result: \w+\. (\d+) passed", r.stdout, re.M))
        ok = r.returncode == 0 and n > 0
        print(f"{'PASS' if ok else 'FAIL'} hostunit_{c.replace('/', '_')} ({n} passed)", flush=True)
        if not ok:
            bad += 1
            print(r.stdout[-2500:] + r.stderr[-3000:])
    if not args:
        r = subprocess.run([sys.executable, os.path.join(HERE, "harnesstest.py")], capture_output=True, text=True, errors="replace")
        print(f"{'PASS' if r.returncode == 0 else 'FAIL'} hostunit_harnesstest ({r.stdout.count(chr(10) + 'PASS ')} passed)", flush=True)
        if r.returncode:
            bad += 1
            print(r.stdout[-2500:] + r.stderr[-1500:])
        for t in SCRIPTS:
            f, *more = t.split()
            r = subprocess.run([sys.executable if f.endswith(".py") else "bash", os.path.join(REPO, "scripts", f), *more], cwd=REPO,
                               stdin=subprocess.DEVNULL, capture_output=True, text=True, errors="replace")
            print(f"{'PASS' if r.returncode == 0 else 'FAIL'} hostunit_scripts_{re.sub('[^A-Za-z0-9_]', '_', t.rsplit('../', 1)[-1])}", flush=True)
            if r.returncode:
                bad += 1
                print(r.stdout[-2500:] + r.stderr[-1500:])
        for t in SCRIPT_TESTS:
            r = subprocess.run([sys.executable, os.path.join(REPO, t)], capture_output=True, text=True, errors="replace")
            n = re.search(r"^Ran (\d+) test", r.stderr, re.M)
            ok = r.returncode == 0 and n is not None and int(n[1]) > 0
            print(f"{'PASS' if ok else 'FAIL'} hostunit_{os.path.basename(t)[:-3]} ({n[1] if n else 0} run)", flush=True)
            if not ok:
                bad += 1
                print(r.stdout[-1500:] + r.stderr[-2500:])
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
