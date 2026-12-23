#!/usr/bin/env python3
"""Skip a build step when none of its inputs changed (scripts/build-all.sh, function `step`).

  stepcache.py check <name> [options] [-- word...]
                              exit 0: nothing changed, the step can be skipped. Otherwise exit 10, the step has to run
  stepcache.py record <name>  after the step ran well: remember its inputs and outputs
      --in PATH      input file or directory (repeatable). In a directory every file counts, except build output
                     (target, out, .work, .git, __pycache__). An absent path is an input too: its appearing counts.
      --crate DIR    like --in for a cargo package or workspace, plus every `path = "..."` dependency and every file its
                     sources name with #[path], include!, include_str! or include_bytes!, recursively
      --except DIR   not below this directory (packages of their own inside a workspace)
      --depinfo GLOB cargo dep-info files (<binary>.d) read after the step: what they name outside the
                     directories above (include_str!, build scripts) becomes an input as well
      --trace yes    the step is a Python program that calls trace(): every file it opened, looked for or listed and
                     every environment variable it asked for becomes an input
      --out PATH     output file, directory or glob of files (repeatable, at least one)
      --env NAME     environment variable read by the step, besides ENV_PREFIXES
      word...        anything else the step depends on (its command line)
  stepcache.py audit <name> <strace log>
                              fail when the step's processes opened a file that is no declared input (build-all.sh,
                              LEANDROS_STEP_AUDIT=1). Looked at: this tree, its siblings, the artifacts, the caches in
                              ~/.cache/leandros*. Not looked at: the system's files and ~/.cargo, ~/.rustup, which the
                              compiler identity and the lock files stand for
  stepcache.py digest [--covers GLOB]... [--in PATH]... [--crate DIR]... [--env NAME]...
                              print one hash over the content of these inputs only. --covers: cargo dep-info files
                              (<artifact>.d) of what was built from these inputs; fail (exit 1) and name the files of
                              this tree that the compiler read and the options do not cover
  stepcache.py toolchain      one digest over the compilers and the musl sysroot; $LEANDROS_STEP_TOOLCHAIN hands it to the
                              other commands, which work it out themselves without it
  stepcache.py why <name>     what differs from the last recorded run

A step is skipped when the record of its last good run (target/steps/<name>.json) has the same words, the same input
content, the same environment and the same compilers, and every output still has the content that run left. A missing or
modified output therefore always runs the step. Contents are compared by SHA-256; a file is not read again while its
size, inode, modification and change time are those of the time it was hashed (target/steps/<name>.files).

Every step depends on the common inputs too: the build scripts themselves, scripts/lib, scripts/toolchain and the
compiler wrappers, rust-toolchain.toml, .cargo/config.toml, the musl sysroot and this file. That is wider than each step
needs: a skip has to be right, a run too many only costs time (cargo and the port scripts then do nothing).
LEANDROS_STEP_CACHE=0 runs every step. A step whose inputs change while it runs is not recorded.
"""
import concurrent.futures
import fnmatch
import functools
import glob
import hashlib
import importlib.util
import json
import os
import platform
import re
import shutil
import stat
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REAL_ROOT = os.path.realpath(ROOT)   # a tree may be entered through a link; cargo writes real paths
SIBLINGS = os.path.dirname(REAL_ROOT)   # "../brush" of a tree is found from where the tree really is
STATE = os.path.join(ROOT, "target", "steps")
FORMAT = 2
RUN = 10        # exit code of `check` when the step has to run
BIG = 256 << 20  # larger files are hashed in pieces, side by side
PIECE = 64 << 20
SKIP_DIRS = {"target", "out", ".work", ".git", "__pycache__"}
SKIP_SUFFIXES = (".pyc", ".swp", "~")
COMMON = ["scripts/build-all.sh", "scripts/build-userland.sh", "scripts/stepcache.py", "scripts/container-lib.sh",
          "scripts/stage-lib.sh", "scripts/darwin-sdk.sh", "scripts/lib", "scripts/toolchain",
          "scripts/linker-aarch64-musl.sh", "scripts/linker-x86_64-musl.sh", "scripts/cc-aarch64-musl.sh",
          "scripts/cc-x86_64-musl.sh", "scripts/ar-musl.sh", "rust-toolchain.toml", "rust-toolchain", ".cargo",
          "userland/.cargo", "ports/.cargo",
          "ports/alpine/toolchain.lock"]
ENV_PREFIXES = ("LEANDROS_", "CARGO_", "RUST", "CC", "CXX", "CFLAGS", "CPPFLAGS", "LDFLAGS", "AR_", "LLVM_", "LLD",
                "CLANG", "SDKROOT", "MACOSX_", "SOURCE_DATE_EPOCH", "BINDGEN_", "PKG_CONFIG", "DYLD_", "DYN_", "TC_")
# read by the compilers and linkers themselves
ENV_NAMES = {"CPATH", "C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH", "OBJC_INCLUDE_PATH", "LIBRARY_PATH", "COMPILER_PATH", "GCC_EXEC_PREFIX",
             "LD_LIBRARY_PATH", "LD_RUN_PATH", "LD_PRELOAD", "AR", "AS", "LD", "NM", "RANLIB", "STRIP", "OBJCOPY", "CPP"}
# Not inputs: how many jobs, where the log goes, which container answered, the kernel's tag (written after its link).
ENV_IGNORED = {"CARGO_BUILD_JOBS", "CARGO_TERM_COLOR", "CARGO_TERM_VERBOSE", "CARGO_TERM_PROGRESS_WHEN",
               "CARGO_TERM_QUIET", "RUST_BACKTRACE", "LEANDROS_KERNEL_TAG", "LEANDROS_CONTAINER", "LEANDROS_STEP_CACHE",
               "LEANDROS_RUN_ID", "LEANDROS_RESET_HOME", "LEANDROS_STEP_TRACE",
               "LEANDROS_STEP_TOOLCHAIN"}
TOOLS = ("clang", "ld.lld", "llvm-ar", "llvm-objcopy", "gcc", "ld", "make")   # besides those scripts/toolchain/env.sh picks


class Files:
    """Content hashes, remembered per file identity (size, inode, mtime, ctime)."""

    def __init__(self, name):
        self.path = os.path.join(STATE, name + ".files")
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
        """{path: digest}. "<dir>/" stands for the names in a directory; other paths that are no file give their kind.
        A symbolic link counts with its target path and what is there."""
        out, todo = {}, []
        for p in paths:
            link = "->%s " % os.readlink(p) if os.path.islink(p) else ""
            if p.endswith("/"):
                try:
                    out[p] = "names " + hashlib.sha256("\0".join(sorted(os.listdir(p))).encode(errors="surrogateescape")).hexdigest()
                except OSError:
                    out[p] = "absent"
                continue
            try:
                st = os.stat(p)
            except OSError:
                out[p] = link + "absent"
                continue
            if not stat.S_ISREG(st.st_mode):
                out[p] = link + "not a file"
                continue
            mode = link + ("x" if st.st_mode & 0o100 else "-")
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
        def piece(at):
            h, left = hashlib.sha256(), PIECE
            with open(path, "rb") as g:
                g.seek(at)
                while left and (block := g.read(min(1 << 20, left))):
                    h.update(block)
                    left -= len(block)
            return h.digest()
        h = hashlib.sha256()
        try:
            with open(path, "rb") as f:
                st = os.fstat(f.fileno())
                if st.st_size > BIG:
                    with concurrent.futures.ThreadPoolExecutor(min(8, os.cpu_count() or 1)) as ex:
                        for d in ex.map(piece, range(0, st.st_size, PIECE)):
                            h.update(d)
                else:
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
    if p.startswith("../"):
        return os.path.normpath(os.path.join(SIBLINGS, p[3:]))
    return os.path.normpath(os.path.join(ROOT, os.path.expanduser(p)))


def short(p):
    """Relative to the tree when it is in the tree, by whichever name, or beside it ("../brush/..."): a copy of the tree
    elsewhere has its own siblings. Other paths as they are."""
    for root in (ROOT + "/", REAL_ROOT + "/"):
        if p.startswith(root):
            return p[len(root):]
    if SIBLINGS != "/" and p.startswith(SIBLINGS + "/"):
        return "../" + p[len(SIBLINGS) + 1:]
    return p


def named_by_root(p):
    """The same path with the tree under the name ROOT has."""
    return absolute(short(p)) if not p.endswith("/") else absolute(short(p)) + "/"


def walk(top, skip=SKIP_DIRS, without=()):
    """Files and symbolic links below `top`, sorted; `top` itself when it is a file or absent. Not below `without`."""
    if not os.path.isdir(top):
        return [top]
    out = []
    for d, dirs, files in os.walk(top):
        dirs[:] = sorted(x for x in dirs if x not in skip and os.path.join(d, x) not in without)
        for x in [x for x in dirs if os.path.islink(os.path.join(d, x))]:
            files.append(x)
        out += [os.path.join(d, f) for f in sorted(files) if not f.endswith(SKIP_SUFFIXES)]
    return out


def crate_dirs(top, without=(), named=True):
    """`top` and the directories of every path dependency of the packages in it, recursively. `without`: directories
    below `top` that are no part of it (they still count where a package names them). named: also what the sources name
    outside their package; a step with --depinfo leaves that to the compiler's own list."""
    seen, todo = [], [absolute(top)]
    while todo or (named and (todo := named_sources(seen, without))):   # then the sources of other packages compiled as part of these
        d = todo.pop()
        if any(d == s or d.startswith(s + "/") and not any(d == w or d.startswith(w + "/") for w in without) for s in seen):
            continue
        seen.append(d)
        for f in walk(d, without=without):
            if os.path.basename(f) != "Cargo.toml" or not os.path.isfile(f):
                continue
            with open(f) as fh:   # any `path = "..."`: a file of the package itself or a comment does no harm
                for p in re.findall(r'\bpath\s*=\s*"([^"]+)"', fh.read()):
                    q = os.path.normpath(os.path.join(os.path.dirname(f), p))
                    while os.path.islink(q):   # a link inside the package (ports/sysbus/crates): what it leads to counts
                        q = os.path.normpath(os.path.join(os.path.dirname(q), os.readlink(q)))
                    todo.append(q)
    # A workspace member takes profile, patches and lock file from the manifests above it.
    above = []
    for s in seen:
        p = os.path.dirname(s)
        while p == ROOT or p.startswith(ROOT + "/"):
            above += [os.path.join(p, n) for n in ("Cargo.toml", "Cargo.lock", ".cargo/config", ".cargo/config.toml")]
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


def named_sources(tops, without=()):
    """What the Rust files below `tops` name outside them. A module file stands for its submodules too: mod.rs for its
    directory, x.rs for x/."""
    out = set()
    for f in {f for t in tops for f in walk(t, without=without) if f.endswith(".rs")}:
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
    """Files named by cargo's <binary>.d ("target: dep dep ...", spaces escaped)."""
    out = set()
    for pat in patterns:
        for d in glob.glob(absolute(pat)):
            with open(d) as f:
                for line in f:
                    _, sep, deps = line.partition(": ")
                    if sep:
                        out.update(x.replace("\\ ", " ") for x in re.findall(r"(?:\\ |\S)+", deps))
    return {absolute(p) for p in out}


def toolchain():
    """One digest over the compilers and the musl sysroot. build-all.sh asks once and hands it to all steps."""
    if os.environ.get("LEANDROS_STEP_TOOLCHAIN"):
        return os.environ["LEANDROS_STEP_TOOLCHAIN"]
    files = Files("toolchain")
    found = [tools(files), {short(p): h for p, h in files.hash_all(sorted(set(sysroot_files()))).items()}]
    files.save()
    return hashlib.sha256(json.dumps(found, sort_keys=True).encode()).hexdigest()


def tools(files):
    """Identity of the compilers: the content of the programs the steps run and of every shared library those load (the
    compiler itself is libLLVM and librustc_driver; the program is a small driver), what they say about their version,
    and clang's own headers."""
    env = subprocess.run(["bash", "-c", '. "$1" >/dev/null 2>&1; printf "%s\\n" "$CLANG" "$LLD" "$LLVM_AR" "$LLVM_RANLIB" "$LLVM_STRIP" '
                          '"$LLVM_NM" "$LLVM_READELF"', "_", os.path.join(ROOT, "scripts/toolchain/env.sh")], capture_output=True, text=True,
                         errors="replace").stdout.split("\n")
    programs = {p for p in [*env, *map(shutil.which, TOOLS)] if p}
    with open(os.path.join(ROOT, "rust-toolchain.toml")) as f:
        m = re.search(r'^channel = "(.*)"', f.read(), re.M)
    home = os.environ.get("RUSTUP_HOME") or os.path.expanduser("~/.rustup")
    rust = glob.glob("%s/toolchains/%s*" % (home, glob.escape(m.group(1)))) if m else []
    programs.update(os.path.join(d, "bin", b) for d in rust for b in ("rustc", "cargo"))
    programs.update(p for d in rust for p in glob.glob(d + "/lib/rustlib/*/bin/rust-lld"))
    if not rust:
        programs.update(p for p in map(shutil.which, ("rustc", "cargo")) if p)
    paths, said, libraries = set(), {}, set()
    for p in sorted(programs):
        real = os.path.realpath(p)
        libraries |= loaded_libraries(real)
        paths.update([p, real])
        if os.path.isfile(real) and os.path.basename(p) != "rust-lld":
            try:
                said[p] = subprocess.run([p, "--version"], stdin=subprocess.DEVNULL, capture_output=True, text=True, errors="replace").stdout
            except OSError as e:
                said[p] = "does not run: %s" % e.errno
    for d in {p for p in env[:1] if os.path.isfile(p)}:
        r = subprocess.run([d, "-print-resource-dir"], capture_output=True, text=True, errors="replace")
        if os.path.isdir(r.stdout.strip() + "/include"):
            paths.update(walk(os.path.realpath(r.stdout.strip() + "/include")))
    if not libraries:
        print("stepcache: WARNING: %s names no library of any compiler, so a changed libLLVM would not run the steps again; run one "
              "build with LEANDROS_STEP_CACHE=0 after an update of the compilers" % ("otool" if sys.platform == "darwin" else "ldd"),
              file=sys.stderr)
    paths |= libraries
    return [platform.platform() if sys.platform == "darwin" else "", said, files.hash_all(sorted(paths))]


def loaded_libraries(program, system=sys.platform):
    """The shared libraries `program` loads, directly and through others. macOS keeps the system's own in no file; the
    system version stands for them."""
    if not os.path.isfile(program):
        return set()
    if system != "darwin":
        r = subprocess.run(["ldd", program], capture_output=True, text=True, errors="replace")
        found = re.findall(r"(?:=> )?(/\S+) \(0x", r.stdout) if r.returncode == 0 else []
        return {q for p in found for q in (p, os.path.realpath(p))}
    out, todo = set(), [program]
    while todo:
        p = todo.pop()
        r = subprocess.run(["otool", "-L", p], capture_output=True, text=True, errors="replace")
        for name in re.findall(r"^\s+(\S+) \(compatibility", r.stdout, re.M):
            here = os.path.dirname(p)
            for q in (name.replace("@loader_path", here).replace("@executable_path", os.path.dirname(program)),
                      name.replace("@rpath", here), name.replace("@rpath", os.path.join(here, "..", "lib"))):
                q = os.path.realpath(q)
                if os.path.isfile(q) and q != p and q not in out:
                    out.add(q)
                    todo.append(q)
    return out


def cargo_configs():
    """cargo reads a config from every directory above the package and from its home."""
    above = [ROOT, *parents(ROOT), REAL_ROOT, *parents(REAL_ROOT)]
    home = os.environ.get("CARGO_HOME") or os.path.expanduser("~/.cargo")
    return sorted({os.path.join(d, ".cargo", n) for d in above for n in ("config", "config.toml")} |
                  {os.path.join(home, n) for n in ("config", "config.toml")})


def sysroot_files():
    sys.path.insert(0, os.path.join(ROOT, "scripts", "toolchain"))
    import sysroot_guard
    top = sysroot_guard.toolchain_root(ROOT)   # libraries, headers and the compiler's resource directory
    whole = [f for a in ("aarch64", "x86_64") for f in walk(os.path.join(top, a), skip=())] if top else []
    return whole + [f for a in ("aarch64", "x86_64") for f in sysroot_guard._files(a, ROOT)]


class Step:
    def __init__(self, name, opts, words):
        self.name, self.opts, self.words = name, opts, words
        self.record_path = os.path.join(STATE, name + ".json")
        self.pending = os.path.join(STATE, name + ".pending")
        self.trace_path = os.path.join(STATE, name + ".trace")
        self.files = Files(name)
        self.last = load(self.record_path)

    def inputs(self, found, asked):
        """found: paths known only after a run; asked: the same for environment variables."""
        o = self.opts
        without = {absolute(p) for p in o["except"]}
        tops = [absolute(p) for p in COMMON + o["in"]] + cargo_configs()
        for c in o["crate"]:
            tops += crate_dirs(c, without, named=not o["depinfo"])
        paths = {f for t in tops for f in walk(t, without=without - {t})}
        paths.update(p if p.endswith("/") and os.path.isabs(p) else absolute(p) + "/" * p.endswith("/") for p in found)
        env = {k: v for k, v in os.environ.items() if (k.startswith(ENV_PREFIXES) or k in ENV_NAMES) and k not in ENV_IGNORED}
        env.update({k: os.environ.get(k) for k in [*o["env"], *asked] if k not in ENV_IGNORED})
        return {"words": self.words, "env": env, "tools": {"compiler or musl sysroot": toolchain()},
                "files": {short(p): h for p, h in self.files.hash_all(sorted(paths)).items()}}

    def outputs(self):
        paths = set()
        for p in map(absolute, self.opts["out"]):
            paths.update(f for f in glob.glob(p) if os.path.isfile(f)) if glob.has_magic(p) else paths.update(walk(p, skip=()))
        return {short(p): h for p, h in self.files.hash_all(sorted(paths)).items()}

    def difference(self):
        """Why the step has to run, or None."""
        last = self.last
        if last is None:
            return "no record of a finished run"
        if last["options"] != self.opts:
            return "the step is described differently"
        now = self.inputs(last["found"], last["asked"])
        for part in ("words", "env", "tools", "files"):
            if now[part] != last["inputs"][part]:
                return part if part == "words" else "%s: %s" % (part, first_difference(last["inputs"][part], now[part]))
        out = self.outputs()
        if out != last["outputs"]:
            return "output: " + first_difference(last["outputs"], out)
        return None

    def check(self):
        why = "LEANDROS_STEP_CACHE=0" if os.environ.get("LEANDROS_STEP_CACHE") == "0" else self.difference()
        if why is None:
            print("  %s: nothing changed" % self.name, flush=True)
            self.confirm_outputs()
            self.files.save()
            return 0
        print("  %s: runs (%s)" % (self.name, why), flush=True)
        for p in (self.record_path, self.trace_path):   # an interrupted run leaves no record
            if os.path.exists(p):
                os.unlink(p)
        write_json(self.pending, {"format": FORMAT, "options": self.opts, "words": self.words, "inputs": self.inputs([], []),
                                  "started": time.time_ns()})
        self.files.save()
        return RUN

    def confirm_outputs(self):
        """A checkout gives sources new times although their content is what was built. The checks in the packer
        (stale_check.py, the D-Bus payload) compare times: an output older than an input gets the present time, now that
        its content is known to be right. Images are left alone, nothing looks at their time."""
        def mtime(p):
            try:
                return os.stat(absolute(p)).st_mtime_ns
            except OSError:
                return 0
        newest = max(map(mtime, self.last["inputs"]["files"]))
        for p in self.last["outputs"]:
            if mtime(p) < newest and os.path.getsize(absolute(p)) < BIG:
                os.utime(absolute(p))

    def record(self, before, started):
        now = self.inputs([], [])
        if now != before:
            changed = next(p for p in ("words", "env", "tools", "files") if now[p] != before[p])
            what = first_difference(before[changed], now[changed]) if changed != "words" else changed
            print("  %s: not recorded, an input changed while it ran (%s)" % (self.name, what), flush=True)
            return
        out = self.outputs()
        gone = [p for p in self.opts["out"] if not any(fnmatch.fnmatchcase(o, p) or o == short(absolute(p)) or o.startswith(short(absolute(p)) + "/") for o in out)]
        gone += [p for p, h in out.items() if h == "absent"]
        if gone:
            print("  %s: not recorded, no output %s" % (self.name, ", ".join(sorted(set(gone)))), flush=True)
            return
        found = {short(p) for p in depinfo_files(self.opts["depinfo"])}
        asked, opened = [], set()
        if self.opts["trace"]:
            t = load(self.trace_path)
            if t is None:
                print("  %s: not recorded, it left no trace of its inputs" % self.name, flush=True)
                return
            os.unlink(self.trace_path)
            found.update(map(short, t["paths"]))
            asked, opened = t["env"], set(map(short, t["opened"]))
        found = sorted(found - before["files"].keys() - out.keys())
        # These were not known before the run: one written (or removed) since it began may not be what the step read.
        late = [p for p in found if not p.endswith("/") and changed_since(absolute(p), started)]
        late += [p for p in found if p in opened and not os.path.lexists(absolute(p))]
        if late:
            print("  %s: not recorded, an input changed while it ran (%s)" % (self.name, late[0]), flush=True)
            return
        write_json(self.record_path, {"format": FORMAT, "options": self.opts, "found": found, "asked": asked,
                                      "inputs": self.inputs(found, asked), "outputs": out})
        self.files.save()


def changed_since(path, when):
    try:
        st = os.stat(path)
    except OSError:
        return False
    return os.path.isfile(path) and max(st.st_mtime_ns, st.st_ctime_ns) >= when


# Read by a step on purpose without being an input: pattern -> reason.
AUDIT_OK = {
    ROOT + "/.git*": "revision and file lists for the port stamps",
    "*/.git": "git looks for a repository in every directory above; the revision is an input of the step that packs it",
    "*/HEAD": "the same",
    ROOT + "/target/steps/*": "this file's own records",
    **{ROOT + "/lib/" + n: "cargo loads the package lib/ when it looks for the workspace of lib/*; only its manifest counts, an input"
       for n in ("src/lib.rs", "src/main.rs", "src/bin", "build.rs", "tests", "examples", "benches", "README", "README.md", "README.txt")},
    "*/leandros-artifacts": "scripts/toolchain/env.sh: another choice gives another sysroot, which the toolchain digest sees",
    "*/.work/.cargo*": "a build directory of the port, made by it",
    "*/.work/busd-*.new": "the same",
    "*/__pycache__/*": "Python's copy of a module, which is an input",
    "*/busd-*.crate": "downloaded by name and version, which ports/busd/build.sh names",
}


def real_of(p):
    return named_by_root(os.path.realpath(p))


def parents(path):
    while (up := os.path.dirname(path)) != path:
        path = up
        yield path


def audit(name, log):
    """Every file the step's processes opened, looked at or looked for has to be a declared input, unless the step made it
    itself before."""
    record = load(os.path.join(STATE, name + ".json")) or sys.exit("stepcache: audit %s: the step was not recorded" % name)
    opts = record["options"]
    known = {absolute(p) for p in [*record["inputs"]["files"], *record["outputs"]]}
    known.update(sysroot_files())
    known |= {real_of(p) for p in known}
    above = {d for p in known for d in parents(p)}   # a directory that has to appear before a known file can
    without = {absolute(p) for p in opts["except"]}
    sys.path.insert(0, os.path.join(ROOT, "scripts", "toolchain"))
    import sysroot_guard
    sysroot = sysroot_guard.toolchain_root(ROOT) or "/nothing"
    tops = [absolute(p) for p in COMMON + opts["in"]] + [d for c in opts["crate"] for d in crate_dirs(c, without, named=not opts["depinfo"])]

    def below_a_top(p):   # a file that is not there would count as soon as it is
        if p.startswith(sysroot + "/"):
            return True
        for t in tops:
            if p.startswith(t + "/") and not SKIP_DIRS & set(p[len(t) + 1:].split("/")[:-1]):
                return not any(p.startswith(w + "/") for w in without if w.startswith(t + "/"))
        return False
    home = os.path.expanduser("~")
    cache = os.environ.get("XDG_CACHE_HOME") or os.path.join(home, ".cache")
    roots = [ROOT, SIBLINGS, os.path.join(home, "code"), os.path.join(cache, "leandros"), os.path.join(cache, "leandros-ports"),
             os.environ.get("LEANDROS_ARTIFACTS"), os.environ.get("LEANDROS_M5_SHIP"), os.environ.get("LEANDROS_PORTS_CACHE")]
    roots = tuple(os.path.join(r, "") for r in {os.path.realpath(r) for r in roots if r} | {r for r in roots if r})
    call = re.compile(r'^(\d+) +(\w+)\((.*)\) += +(\S+)(?: (\w+))?')
    split = re.compile(r'^(\d+) +(\w+)\((.*) <unfinished')
    resumed = re.compile(r'^(\d+) +<\.\.\. (\w+) resumed>(.*)\) += +(\S+)(?: (\w+))?')
    text = re.compile(r'"((?:[^"\\]|\\.)*)"')
    at = re.compile(r'(?:AT_FDCWD|\d+)<((?:[^>\\]|\\.)*)>')
    at_fd = re.compile(r'\d+<((?:[^>\\]|\\.)*)>')
    looks = {"stat", "lstat", "newfstatat", "statx", "access", "faccessat", "faccessat2", "readlink", "readlinkat"}
    opens = {"open", "openat", "execve"}
    forks = {"clone", "clone3", "fork", "vfork"}
    pending, made, used = {}, set(), {}
    cwd = {}   # process -> working directory; the step starts in the tree

    def directory(pid):
        if pid not in cwd:   # its first line can come before its parent's clone returns
            parent = next((q for q, (fn, _) in reversed(pending.items()) if fn in forks), None)
            cwd[pid] = cwd.get(parent, ROOT)
        return cwd[pid]

    def plain(p):
        return p.encode("latin1", "replace").decode("unicode_escape").encode("latin1", "replace").decode(errors="surrogateescape")
    with open(log, errors="surrogateescape") as f:
        for line in f:
            if m := split.match(line):
                pending[m.group(1)] = (m.group(2), m.group(3))
                continue
            if m := resumed.match(line):
                fn, args = pending.pop(m.group(1), (m.group(2), ""))
                args, rc, error = args + m.group(3), m.group(4), m.group(5)
            elif m := call.match(line):
                fn, args, rc, error = m.group(2), m.group(3), m.group(4), m.group(5)
            else:
                continue
            gone, pid = rc.startswith("-"), line.split(None, 1)[0]
            if fn in forks:
                if not gone:
                    cwd.setdefault(rc, directory(pid))
                continue
            if fn in ("chdir", "fchdir"):
                to = [plain(x) for x in (text if fn == "chdir" else at_fd).findall(args)]
                if to and not gone:
                    cwd[pid] = os.path.normpath(os.path.join(directory(pid), to[0]))
                continue
            if gone and (error not in ("ENOENT", "ENOTDIR") or fn not in looks | opens):
                continue
            # strace -y names the directory of a relative path and the file behind a returned descriptor
            dirs, paths = [plain(d) for d in at.findall(args)], [plain(t) for t in text.findall(args)]
            if not paths or not paths[0]:
                continue
            full = [named_by_root(os.path.normpath(os.path.join(dirs[min(i, len(dirs) - 1)] if dirs else directory(pid), p))) for i, p in enumerate(paths)]
            p = full[0]
            if fn in opens and fn != "execve" and not gone and re.search(r"O_WRONLY|O_RDWR|O_CREAT|O_TRUNC", args):
                made.update((p, real_of(p)))
            elif fn in looks | opens:
                if p.startswith(roots) and p not in used and p not in made and not any(d in made for d in parents(p)):
                    used[p] = "looked for" if gone else "opened" if fn in opens and "O_DIRECTORY" not in args else "looked at"
            elif not gone:
                made.update(full[-1:])
    bad, covered = {}, known | above
    for p, how in used.items():
        real = real_of(p)
        if {p, real} & covered or below_a_top(p) or below_a_top(real) or os.path.isdir(p):
            continue
        if not real.startswith(roots) and any(d in known for d in parents(p)):
            continue   # the system's file behind a link that is an input (the compiler's own headers)
        if how == "looked for" and {p, real} & made or any(d in made for d in parents(real)):
            continue   # not there yet, or below something this step made under another name
        if not any(fnmatch.fnmatchcase(q, pat) for q in (p, real) for pat in AUDIT_OK):
            bad[p] = how
    print("  %s: audit: %d files used, %d of them undeclared" % (name, len(used), len(bad)))
    for p in sorted(bad)[:80]:
        print("    undeclared input: %s (%s)" % (short(p), bad[p]))
    return 1 if bad else 0


def load(path):
    try:
        with open(path) as f:
            d = json.load(f)
        return d if d.get("format") == FORMAT else None
    except (OSError, ValueError, AttributeError):
        return None


def trace():
    """Called by a step's own Python program before it reads anything: at a normal end the paths and variables it asked
    for are written to $LEANDROS_STEP_TRACE. Without that variable nothing happens."""
    dest = os.environ.pop("LEANDROS_STEP_TRACE", None)
    if not dest:
        return
    import atexit
    paths, opened, env, written, failed = set(), set(), set(), set(), []
    skip = tuple(os.path.join(p, "") for p in {"/proc", "/sys", "/dev", STATE, os.path.dirname(os.__file__)})   # not Python itself
    scratch = []   # temporary directories of this run
    cwd = os.getcwd()

    def add(path, suffix="", into=paths):
        if isinstance(path, bytes):
            path = os.fsdecode(path)
        if isinstance(path, (str, os.PathLike)):
            path = named_by_root(os.path.normpath(os.path.join(cwd, os.fspath(path))))
            if "/__pycache__/" in path and path.endswith(".pyc"):   # Python read its copy of this module
                path = importlib.util.source_from_cache(path)
            if not path.startswith(skip) and "/__pycache__" not in path:
                into.add(path + suffix)

    def hook(event, args):
        if event == "open":
            path, _mode, flags = args
            if flags is not None and flags & (os.O_WRONLY | os.O_RDWR):
                if isinstance(path, (str, bytes, os.PathLike)):
                    written.add(named_by_root(os.path.normpath(os.path.join(cwd, os.fsdecode(path)))))
            else:
                add(path)
                try:   # the event comes before the open, which may fail
                    lstat(path)
                    add(path, into=opened)
                except (OSError, TypeError, ValueError):
                    pass
        elif event in ("os.listdir", "os.scandir"):
            add(args[0] if args[0] is not None else ".", "/")
        elif event == "os.rename" and isinstance(args[1], (str, bytes, os.PathLike)):   # os.replace too
            written.add(named_by_root(os.path.normpath(os.path.join(cwd, os.fsdecode(args[1])))))
        elif event == "tempfile.mkdtemp":
            scratch.append(os.path.join(named_by_root(args[0]), ""))

    def noted(fn):
        def call(path, *a, **k):
            if k.get("dir_fd") is None:
                add(path)
            return fn(path, *a, **k)
        return call

    add(sys.modules["__main__"].__file__)   # Python opened it before this and has forgotten it at the end
    lstat = os.lstat
    kind = type(os.environ)
    getitem = kind.__getitem__

    def asked(self, key):
        env.add(os.fsdecode(key))   # os.environb is of the same class
        return getitem(self, key)

    kind.__getitem__ = asked
    for name in ("stat", "lstat", "readlink", "access"):
        setattr(os, name, noted(getattr(os, name)))
    sys.addaudithook(hook)
    excepthook = sys.excepthook
    sys.excepthook = lambda *a: (failed.append(1), excepthook(*a))

    def finish():
        if failed:
            return
        for m in list(sys.modules.values()):
            if getattr(m, "__file__", None):
                add(m.__file__)
        own = {p for p in paths if p.rstrip("/") in written or (p + "/").startswith(tuple(scratch))}
        write_json(dest, {"format": FORMAT, "paths": sorted(paths - own), "opened": sorted(opened - own), "env": sorted(env - {"PWD", "OLDPWD", "TMPDIR", "SHLVL", "_", "PATH"})})
    atexit.register(finish)


def first_difference(old, new):
    keys = [k for k in sorted(set(old) | set(new)) if old.get(k) != new.get(k)]
    def word(k):
        return "%s %s" % (k, "is new" if k not in old else "is gone" if k not in new or new[k] == "absent" else "changed")
    return word(keys[0]) + (" (and %d more)" % (len(keys) - 1) if len(keys) > 1 else "")


def main(argv):
    what = argv[0] if argv else ""
    if what == "toolchain":
        print(toolchain())
        return 0
    if what == "digest":
        opts = options(argv[1:])
        files = Files("digest")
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
        print(hashlib.sha256(json.dumps([{short(p): h for p, h in found.items()}, env], sort_keys=True).encode()).hexdigest())
        return 0
    if what == "audit" and len(argv) == 3:
        return audit(argv[1], argv[2])
    if len(argv) < 2 or what not in ("check", "record", "why"):
        sys.exit(__doc__)
    name = argv[1]
    if what == "check":
        cut = argv.index("--") if "--" in argv else len(argv)
        opts = options(argv[2:cut])
        if not opts["out"]:
            sys.exit("stepcache: %s needs --out" % name)
        return Step(name, opts, argv[cut + 1:]).check()
    if what == "why":
        last = load(os.path.join(STATE, name + ".json")) or sys.exit("no record of a finished run of %s" % name)
        print(Step(name, last["options"], last["inputs"]["words"]).difference() or "nothing changed")
        return 0
    pending = load(os.path.join(STATE, name + ".pending")) or sys.exit("stepcache: record %s without check" % name)
    os.unlink(os.path.join(STATE, name + ".pending"))
    Step(name, pending["options"], pending["words"]).record(pending["inputs"], pending["started"])
    return 0


def options(argv):
    opts = {"in": [], "crate": [], "except": [], "depinfo": [], "out": [], "env": [], "covers": [], "trace": False}
    it = iter(argv)
    for a in it:
        if a == "--trace":
            opts["trace"] = next(it) == "yes"
        elif a[:2] == "--" and isinstance(opts.get(a[2:]), list):
            opts[a[2:]].append(next(it))
        else:
            sys.exit("stepcache: unknown option %s" % a)
    return opts


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
