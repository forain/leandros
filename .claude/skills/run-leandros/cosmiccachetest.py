#!/usr/bin/env python3
"""scripts/lib/cosmic-cache.sh: two different builds that share one target
directory must each stage their own binary, and a repeated build is a hit.
Host only, no VM, no compiler: the "build" is a shell script. The library needs
flock, so on macOS there is nothing to test.

Usage: cosmiccachetest.py
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))

# <text>: the build writes it into the shared binary, slowly; the tree's own staging directory gets it.
BUILD = r"""
set -u
. "$REPO/scripts/stage-lib.sh"
. "$REPO/scripts/lib/cosmic-cache.sh"
M6_OUT="$T/out-$1"
cosmic_cache_build app x86_64 "$M6/src/app" "$1" "" "$M6/src/app/target/app|app-x86_64" -- \
  sh -c 'mkdir -p "$0/target"; sleep 0.3; echo "$1" > "$0/target/app"; chmod 755 "$0/target/app"; sleep 0.7; echo built >> "$0/target/count"' \
  "$M6/src/app" "$1"
"""


def main():
    if not shutil.which("flock"):
        print("cosmiccachetest: no flock on this host, nothing to test: PASS")
        return 0
    bad = []

    def check(what, ok, more=""):
        print(f"{'ok  ' if ok else 'FAIL'} {what} {more}".rstrip())
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory(prefix="cosmiccache-") as t:
        m6 = os.path.join(t, "m6")
        os.makedirs(os.path.join(m6, "src", "app"))
        with open(os.path.join(m6, "src", "app", "main.rs"), "w") as f:
            f.write("fn main() {}\n")
        env = dict(os.environ, REPO=REPO, T=t, M6=m6, DYN_S3=os.path.join(t, "none"), TMPDIR=t)

        def start(text):
            return subprocess.Popen(["bash", "-c", BUILD, "build", text], env=env, text=True, errors="replace",
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

        def staged(text):
            try:
                with open(os.path.join(t, f"out-{text}", "app-x86_64")) as f:
                    return f.read().strip()
            except OSError as e:
                return str(e)

        names = ["one", "two", "three"]
        runs = [(n, start(n)) for n in names]
        for n, p in runs:
            out = p.communicate(timeout=120)[0]
            check(f"{n}: builds", p.returncode == 0 and " miss app" in out, out.strip()[-200:])
        for n in names:
            check(f"{n}: stages its own binary", staged(n) == n, f"({staged(n)})")
        shutil.rmtree(os.path.join(t, "out-one"))
        p = start("one")
        out = p.communicate(timeout=120)[0]
        check("the same build again is a hit", p.returncode == 0 and re.search(r"\] hit app", out) is not None)
        check("the hit has the right binary", staged("one") == "one", f"({staged('one')})")
        with open(os.path.join(m6, "src", "app", "target", "count")) as f:
            check("three builds in all", len(f.readlines()) == 3)
    print("cosmiccachetest:", "FAIL" if bad else "PASS")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
