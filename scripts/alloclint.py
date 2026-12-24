#!/usr/bin/env python3
"""Counts allocations of a variable size that cannot fail, per crate, against scripts/alloclint.txt.

Such an allocation stops the kernel when memory is short or fragmented and the size comes from a program. A crate may
only get better: more sites than its number in the file is an error, fewer asks for `--update`. A site whose size is
bounded by a small constant says so in a comment on its line, `bounded: <why>`, and is not counted; the copy of a
literal is not counted either. scripts/build-all.sh runs this.

  scripts/alloclint.py            compare
  scripts/alloclint.py --list X   the sites of crate X
  scripts/alloclint.py --update   write the present numbers
"""
import pathlib, re, sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
BASE = ROOT / "scripts/alloclint.txt"
CRATES = ["kernel", "sched", "ipc", "servers/vfs", "servers/net", "servers/fscore", "servers/fuse", "servers/memfs",
          "servers/overlay", "servers/tty", "servers/drm", "drivers"]
# A copy of a literal has the size of the literal, whatever a program does.
LITERAL = re.compile(r'b"(?:[^"\\]|\\.)*"(?:\[\.\.\])?\.to_vec\(\)')
# A size with a lower-case letter in it is not a constant.
SITES = [re.compile(p) for p in (
    r"\bvec!\[[^;\]]*;\s*[^\]]*[a-z]", r"\bwith_capacity\([^)]*[a-z]", r"\.reserve(_exact)?\([^)]*[a-z]", r"\.to_vec\(\)")]


def sites(crate):
    for f in sorted((ROOT / crate / "src").rglob("*.rs")):
        if "test" in f.name: continue
        for n, line in enumerate(f.read_text().splitlines(), 1):
            if line.strip() == "mod tests {": break
            code, _, note = LITERAL.sub("", line).partition("//")
            if "bounded:" not in note and any(p.search(code) for p in SITES): yield f"{f.relative_to(ROOT)}:{n}: {line.strip()[:120]}"


def main(a):
    if a[:1] == ["--list"]: return print("\n".join(sites(a[1])))
    now = {c: sum(1 for _ in sites(c)) for c in CRATES if (ROOT / c / "src").is_dir()}
    if a == ["--update"]: BASE.write_text("".join(f"{c} {n}\n" for c, n in now.items())); return
    old = {c: int(n) for c, n in (l.split() for l in BASE.read_text().splitlines())}
    bad = [c for c, n in now.items() if n > old.get(c, 0)]
    for c, n in now.items():
        if n != old.get(c, 0): print(f"{'WORSE' if c in bad else 'better, run --update'}: {c}: {old.get(c, 0)} -> {n}")
    print(f"alloclint: {sum(now.values())} sites, {'FAIL' if bad else 'OK'}")
    sys.exit(bool(bad))


main(sys.argv[1:])
