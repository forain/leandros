#!/usr/bin/env python3
"""pinsservedtest.py -- are all pinned Alpine packages still on the mirror (scripts/alpine-pins.py status)?

Edge deletes a version when the next one comes. The farm builds the committed locks exactly, from its caches, so nobody
notices until a machine with an empty cache builds. Also FAIL: Alpine no longer has something one of our own packages needs.
Remedy: scripts/alpine-pins.py follow, as a commit of its own. Fresh indexes in a directory of its own, nothing else is
written; no guest needed.
"""
import os
import subprocess
import sys
import tempfile

REPO = os.environ.get("REPO", os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../..")))


def main():
    with tempfile.TemporaryDirectory(prefix="pins-") as d:
        r = subprocess.run([sys.executable, os.path.join(REPO, "scripts/alpine-pins.py"), "status"], capture_output=True, text=True, errors="replace",
                           env=dict(os.environ, LEANDROS_APK_CACHE=d))
    print(r.stdout + r.stderr, end="")
    behind = "own package behind" in r.stderr
    why = {0: "our own packages have to be rebuilt" if behind else "", 1: "pinned versions are gone: scripts/alpine-pins.py follow",
           3: "no answer from the mirror, nothing is known"}.get(r.returncode, f"alpine-pins.py ended with {r.returncode}")
    print(f"FAIL pins_served: {why}" if why else "PASS pins_served")
    return 1 if why else 0


if __name__ == "__main__":
    sys.exit(main())
