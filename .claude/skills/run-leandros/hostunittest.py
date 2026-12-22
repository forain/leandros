#!/usr/bin/env python3
"""hostunittest - `cargo test` of every stand-alone host test crate (drivers/*-tests, servers/*-tests, ...), and
harnesstest.py, the unit tests of the harness itself.

These crates include kernel sources verbatim and are in no workspace, so no build compiles them: four of them had
stopped compiling unnoticed. Host only, no boot.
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
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
