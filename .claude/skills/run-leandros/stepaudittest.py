#!/usr/bin/env python3
"""Every build step declares what it reads (lane fastbuild). Host only, Linux, no boot; needs strace and a build machine.

Builds a private copy of the tree with LEANDROS_STEP_AUDIT=1: each step of scripts/build-all.sh starts with its own build
directories empty and runs under strace, and every file it opened, looked at or looked for in the tree, its siblings, the artifacts and the
caches has to be among the inputs scripts/stepcache.py recorded for it. A file that is not could change without the step
running again, and the image would keep the old output. About 5 minutes on 32 CPUs: for a nightly run.
Usage: stepaudittest.py [aarch64|x86_64]
"""
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
SRC = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))   # REPO may be a view of links into it


def main(argv):
    arch = argv[0] if argv else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    if not sys.platform.startswith("linux"):
        print("SKIP stepaudittest: strace is Linux only (the steps are the same on macOS)")
        return 0
    if not shutil.which("strace"):
        print("FAIL strace is not installed")
        return 1
    var = os.path.join(os.path.dirname(SRC), f".{os.path.basename(SRC)}-stepaudit-{os.environ.get('LEANDROS_RUN_ID', os.getpid())}")
    shutil.rmtree(var, ignore_errors=True)
    os.makedirs(var)
    try:
        ents = [os.path.join(SRC, n) for n in sorted(os.listdir(SRC)) if n not in ("logs", ".git") and not n.startswith(".busy")]
        subprocess.run(["cp", "-a", "--reflink=auto", *ents, var + "/"], check=True)
        env = dict(os.environ, LEANDROS_STEP_AUDIT="1", LEANDROS_APK_LOCKED="1", LEANDROS_KERNEL_TAG="stepaudit")
        for k in ("KMOD_ONLY", "KMOD_TEST", "KMOD_EXTRA", "LEANDROS_STEP_CACHE"):
            env.pop(k, None)
        if "LEANDROS_M5_SHIP" not in env:   # not the ship tree other builds write to
            env["LEANDROS_M5_SHIP"] = os.path.join(var, ".m5-ship")
            shutil.copytree(os.path.expanduser("~/code/leandros-artifacts/m5-session-ship"), env["LEANDROS_M5_SHIP"], symlinks=True)
        r = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=var, env=env, stdout=subprocess.PIPE,
                           stderr=subprocess.STDOUT, text=True, errors="replace")
        with open(os.path.join(var, "scripts/build-all.sh")) as f:
            text = f.read()
        want = len(re.findall(r"^    phase \S+ crate_step ", text, re.M)) + len(re.findall(r'\bstep "[a-z]+-\$arch"', text))
        seen = re.findall(r"^  (\S+): audit: (\d+) files used, (\d+) of them undeclared$", r.stdout, re.M)
        fails = 0
        for name, used, bad in seen:
            ok = int(bad) == 0 and int(used) > 0
            fails += not ok
            print(f"{'PASS' if ok else 'FAIL'} {name}_declares_what_it_reads ({used} files, {bad} undeclared)")
        for line in re.findall(r"^    undeclared input: .*$|^  \S+: not recorded.*$", r.stdout, re.M):
            print(line)
        for name, ok, detail in (("every_step_was_audited", len(seen) == want, f"{len(seen)} of {want}"),
                                 ("build", r.returncode == 0, r.stdout[-1500:])):
            fails += not ok
            print(f"PASS {name}" if ok else f"FAIL {name}: {detail}")
        return 1 if fails else 0
    finally:
        shutil.rmtree(var, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
