#!/usr/bin/env python3
"""A program built from the same sources in two folders is the same file. Host only, no boot.

The tracked files of the tree are copied to two folders with paths of different length, the program's build.sh runs in both,
and the two files must be equal and must not name either folder. (Cargo puts the absolute path of a dependency outside the
package into symbol names; a link inside the package avoids it.) A tree that is built somewhere else would else give another
root image for the same commit.
Usage: twofoldertest.py [aarch64|x86_64]
"""
import hashlib
import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
SRC = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))   # REPO may be a view of links into it
PROGRAMS = ("userland/leandros-install",)   # each with a build.sh that takes the architecture


def tracked():
    r = subprocess.run(["git", "ls-files", "-z"], cwd=SRC, capture_output=True, check=True)
    files = [os.fsdecode(f) for f in r.stdout.split(b"\0") if f]
    if not files:
        raise SystemExit("FAIL no tracked file in the tree")
    return [f for f in files if os.path.lexists(os.path.join(SRC, f))]


def copy(files, to):
    for f in files:
        dst = os.path.join(to, f)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        shutil.copy2(os.path.join(SRC, f), dst, follow_symlinks=False)


def build(tree, prog, arch):
    out = os.path.join(tree, prog, "target")
    # its own target folder: a kept build in a shared one would be the first folder's
    r = subprocess.run([os.path.join(tree, prog, "build.sh"), arch], env={**os.environ, "CARGO_TARGET_DIR": out},
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
    if r.returncode:
        raise SystemExit(f"FAIL {prog} does not build (rc {r.returncode})\n{r.stdout[-3000:]}")
    with open(os.path.join(out, f"{arch}-unknown-linux-musl/release", os.path.basename(prog)), "rb") as f:
        return f.read()


def main(argv):
    arch = argv[0] if argv else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    files, fails = tracked(), 0
    with tempfile.TemporaryDirectory(prefix=".twofolder-", dir=os.path.dirname(SRC)) as base:   # not in /tmp: it may be small
        trees = [os.path.join(base, d) for d in ("a", "bb/longer")]
        for t in trees:
            copy(files, t)
        for prog in PROGRAMS:
            one, two = (build(t, prog, arch) for t in trees)
            named = [t for t, b in zip(trees, (one, two)) if os.fsencode(t) in b]
            name = f"{os.path.basename(prog)}-{arch}"
            sums = " ".join(hashlib.sha256(b).hexdigest()[:16] for b in (one, two))
            for what, ok in ((f"{name}_same_from_two_folders", one == two), (f"{name}_does_not_name_its_folder", not named)):
                print(f"{'PASS' if ok else 'FAIL'} {what} ({sums})", flush=True)
                fails += not ok
    print(f"twofoldertest: {'PASS' if not fails else 'FAIL'}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
