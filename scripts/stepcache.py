#!/usr/bin/env python3
"""Content hashes of build inputs (scripts/build-all.sh).

  stepcache.py digest [--covers GLOB]... [--in PATH]... [--crate DIR]... [--env NAME]...
                              print one hash over the content of these inputs
      --in PATH      file or directory. In a directory every file counts, except build output (target, out, .work,
                     .git, __pycache__). An absent path is an input too: its appearing counts.
      --crate DIR    like --in for a cargo package or workspace, plus every `path = "..."` dependency and every file its
                     sources name with #[path], include!, include_str! or include_bytes!, recursively
      --env NAME     environment variable
      --covers GLOB  cargo dep-info files (<artifact>.d) of what was built from these inputs: fail (exit 1) and name the
                     files of this tree that the compiler read and the options above do not cover

A file is not read again while its size, inode, modification and change time are those of the time it was hashed
(target/steps/files.json).
"""
import concurrent.futures
import functools
import glob
import hashlib
import json
import os
import re
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REAL_ROOT = os.path.realpath(ROOT)   # a tree may be entered through a link; cargo writes real paths
STATE = os.path.join(ROOT, "target", "steps")
FORMAT = 1
SKIP_DIRS = {"target", "out", ".work", ".git", "__pycache__"}
SKIP_SUFFIXES = (".pyc", ".swp", "~")


class Files:
    """Content hashes, remembered per file identity (size, inode, mtime, ctime)."""

    def __init__(self):
        self.path = os.path.join(STATE, "files.json")
        try:
            with open(self.path) as f:
                d = json.load(f)
            self.known = d["files"] if d.get("format") == FORMAT else {}
        except (OSError, ValueError, KeyError):
            self.known = {}
        self.new = {}

    @staticmethod
    def ident(st):
        return [st.st_size, st.st_ino, st.st_mtime_ns, st.st_ctime_ns]

    def hash_all(self, paths):
        """{path: digest}; a path that is no file gives its kind."""
        out, todo = {}, []
        for p in paths:
            try:
                st = os.stat(p)
            except OSError:
                out[p] = "absent"
                continue
            if not os.path.isfile(p):
                out[p] = "not a file"
                continue
            mode = "x" if st.st_mode & 0o100 else "-"
            k = self.new.get(p) or self.known.get(p)
            if k and k[0] == self.ident(st):
                self.new[p] = k
                out[p] = mode + k[1]
            else:
                todo.append((p, mode))
        if todo:
            with concurrent.futures.ThreadPoolExecutor(min(8, os.cpu_count() or 1)) as ex:
                for (p, mode), (ident, digest) in zip(todo, ex.map(self.read, [p for p, _ in todo])):
                    out[p] = mode + digest
                    # A file written in the last seconds could change again without a new time stamp: read it next time.
                    if ident and time.time_ns() - max(ident[2], ident[3]) > 2_000_000_000:
                        self.new[p] = [ident, digest]
        return out

    def read(self, path):
        h = hashlib.sha256()
        try:
            with open(path, "rb") as f:
                st = os.fstat(f.fileno())
                for block in iter(lambda: f.read(1 << 20), b""):
                    h.update(block)
        except OSError as e:
            return None, "unreadable %s" % e.errno
        return self.ident(st), h.hexdigest()

    def save(self):
        try:   # other steps run beside this one: keep what they wrote
            with open(self.path) as f:
                d = json.load(f)
            merged = d["files"] if d.get("format") == FORMAT else {}
        except (OSError, ValueError, KeyError):
            merged = {}
        if all(merged.get(p) == k for p, k in self.new.items()):
            return
        merged.update(self.new)
        write_json(self.path, {"format": FORMAT, "files": merged})


def write_json(path, value):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = "%s.tmp%d" % (path, os.getpid())
    with open(tmp, "w") as f:
        json.dump(value, f, separators=(",", ":"))
    os.replace(tmp, path)


def absolute(p):
    return os.path.normpath(os.path.join(ROOT, os.path.expanduser(p)))


def short(p):
    """Relative to the tree when it is in the tree, by whichever name; other paths as they are."""
    for root in (ROOT + "/", REAL_ROOT + "/"):
        if p.startswith(root):
            return p[len(root):]
    return p


def walk(top, skip=SKIP_DIRS):
    """Files and symbolic links below `top`, sorted; `top` itself when it is a file or absent."""
    if not os.path.isdir(top):
        return [top]
    out = []
    for d, dirs, files in os.walk(top):
        dirs[:] = sorted(x for x in dirs if x not in skip)
        for x in [x for x in dirs if os.path.islink(os.path.join(d, x))]:
            files.append(x)
        out += [os.path.join(d, f) for f in sorted(files) if not f.endswith(SKIP_SUFFIXES)]
    return out


def crate_dirs(top):
    """`top` and the directories of every path dependency of the packages in it, recursively."""
    import tomllib
    seen, todo = [], [absolute(top)]
    while todo or (todo := named_sources(seen)):   # then the sources of other packages compiled as part of these
        d = todo.pop()
        if any(d == s or d.startswith(s + "/") for s in seen):
            continue
        seen.append(d)
        for f in walk(d):
            if os.path.basename(f) != "Cargo.toml" or not os.path.isfile(f):
                continue
            with open(f, "rb") as fh:
                try:
                    manifest = tomllib.load(fh)
                except tomllib.TOMLDecodeError:
                    continue   # cargo will say so
            stack = [manifest]
            while stack:
                v = stack.pop()
                for key, x in v.items():
                    if isinstance(x, dict):
                        # [lib]/[[bin]] have `path` too, those files are inside the package
                        if isinstance(x.get("path"), str) and key not in ("lib", "package"):
                            todo.append(os.path.normpath(os.path.join(os.path.dirname(f), x["path"])))
                        stack.append(x)
    # A workspace member takes profile, patches and lock file from the manifests above it.
    above = []
    for s in seen:
        p = os.path.dirname(s)
        while p == ROOT or p.startswith(ROOT + "/"):
            above += [os.path.join(p, n) for n in ("Cargo.toml", "Cargo.lock", ".cargo/config.toml")]
            p = os.path.dirname(p)
    return seen + sorted(set(above))


NAMED = re.compile(r'\bpath\s*=\s*"([^"]+\.rs)"|\binclude(?:_str|_bytes)?!\s*\(\s*"([^"]+)"\s*,?\s*\)')


@functools.cache
def names_in(source):
    """[(is it a module, path)] of the files one Rust source names."""
    try:
        with open(source, encoding="utf-8", errors="replace") as f:
            found = NAMED.finditer(f.read())
    except OSError:
        return []
    return [(bool(m.group(1)), os.path.normpath(os.path.join(os.path.dirname(source), m.group(1) or m.group(2)))) for m in found]


def named_sources(tops):
    """What the Rust files below `tops` name outside them. A module file stands for its submodules too: mod.rs for its
    directory, x.rs for x/."""
    out = set()
    for f in {f for t in tops for f in walk(t) if f.endswith(".rs")}:
        for module, p in names_in(f):
            if any(p == t or p.startswith(t + "/") for t in tops):
                continue
            if module and os.path.basename(p) == "mod.rs":
                out.add(os.path.dirname(p))
            else:
                out.add(p)
                if module and os.path.isdir(p[:-3]):
                    out.add(p[:-3])
    return sorted(out)


def depinfo_files(patterns):
    """Files named by cargo's <artifact>.d ("target: dep dep ...", spaces escaped)."""
    out = set()
    for pat in patterns:
        for d in glob.glob(absolute(pat)):
            with open(d) as f:
                for line in f:
                    _, sep, deps = line.partition(": ")
                    if sep:
                        out.update(x.replace("\\ ", " ") for x in re.findall(r"(?:\\ |\S)+", deps))
    return {absolute(p) for p in out}


def main(argv):
    if argv[:1] != ["digest"]:
        sys.exit(__doc__)
    opts = {"in": [], "crate": [], "env": [], "covers": []}
    it = iter(argv[1:])
    for a in it:
        if a[:2] != "--" or a[2:] not in opts:
            sys.exit("stepcache: unknown option %s" % a)
        opts[a[2:]].append(next(it))
    files = Files()
    tops = [absolute(p) for p in opts["in"]] + [d for c in opts["crate"] for d in crate_dirs(c)]
    paths = {f for t in tops for f in walk(t)}
    if opts["covers"]:
        read = {short(p) for p in depinfo_files(opts["covers"])}
        known = {short(p) for p in paths}
        ours = {p for p in read if not p.startswith(("/", "target/"))}
        if not ours:
            sys.exit("stepcache: %s names no file of this tree" % " ".join(opts["covers"]))
        missing = sorted(p for p in ours - known if os.path.exists(absolute(p)))
        for p in missing:
            print("stepcache: the compiler read %s, which is no declared input" % p, file=sys.stderr)
        return 1 if missing else 0
    found = files.hash_all(sorted(paths))
    files.save()
    env = {k: os.environ.get(k, "") for k in opts["env"]}
    text = json.dumps([{short(p): h for p, h in found.items()}, env], sort_keys=True)
    print(hashlib.sha256(text.encode()).hexdigest())
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
