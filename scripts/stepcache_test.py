#!/usr/bin/env python3
"""Host test of stepcache.py: every kind of input and every kind of damage to an output runs the step again, and nothing
else does. Works in a small tree of its own. A check that this system cannot do is printed as NOT RUN with the reason.
Usage: stepcache_test.py"""
import concurrent.futures
import contextlib
import glob
import io
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import traceback

HERE = os.path.dirname(os.path.abspath(__file__))
fails = 0


def check(name, ok, detail=""):
    global fails
    print(("PASS " if ok else "FAIL ") + name + ("" if ok else ": " + (str(detail).strip()[-400:] or "no output")), flush=True)
    fails += not ok


def not_run(name, reason):
    print(f"NOT RUN {name}: {reason}", flush=True)


class Tree:
    def __init__(self, top):
        self.top = top
        self.ext = ext = os.path.realpath(top) + "-machine"   # what is outside the tree: compilers and the sysroot
        self.env = {"PATH": f"{ext}/tools:{ext}/bin", "HOME": ext, "LLVM_BIN": ext + "/tools", "LLD": ext + "/tools/ld.lld", "LEANDROS_TOOLCHAIN": ext + "/tc", "RUSTUP_HOME": ext + "/rustup"}
        os.makedirs(ext + "/bin")
        for f in ("bash", "sh", "ldd", "cat", "cut", "dirname", "uname", "sha256sum", "shasum", "otool"):   # few: quick to look at
            if shutil.which(f):
                os.symlink(shutil.which(f), ext + "/bin/" + f)
        for f in ("stepcache.py", "toolchain/sysroot_guard.py", "toolchain/env.sh"):
            self.write("scripts/" + f, open(os.path.join(HERE, f)).read())
        self.write("scripts/build-all.sh", "# the build script\n")
        self.write("rust-toolchain.toml", '[toolchain]\nchannel = "nightly-test"\n')
        self.write(ext + "/rustup/toolchains/nightly-test-host/bin/rustc", "#!/bin/sh\necho rustc 1\n", 0o755)
        self.write(ext + "/tools/clang", "#!/bin/sh\n", 0o755)
        self.write(ext + "/tools/ld.lld", "#!/bin/sh\necho lld 1\n", 0o755)
        self.write(ext + "/include/stdarg.h", "1\n")
        self.write("app/Cargo.toml", '[package]\nname = "app"\n[dependencies]\ndep = { path = "../lib/dep" }\nlinked = { path = "crates/linked" }\n')
        self.write("app/Cargo.lock", "lock 1\n")
        self.write("app/src/main.rs", "fn main() {}\n")
        self.write("app/src/inc.h", "#define A 1\n")
        self.write("app/own/Cargo.toml", '[package]\nname = "own"\n')
        self.write("lib/dep/Cargo.toml", '[package]\nname = "dep"\n')
        self.write("lib/dep/src/lib.rs", "// dep\n")
        self.write("lib/linked/Cargo.toml", '[package]\nname = "linked"\n')
        self.write("lib/linked/src/lib.rs", "// linked\n")
        os.makedirs(self.path("app/crates"))
        os.symlink("../../lib/linked", self.path("app/crates/linked"))
        self.write("data/golden.txt", "golden\n")      # known only through the dep-info file
        self.write("extra/build.sh", "# extra\n")
        self.write("other/unrelated.txt", "x\n")
        os.symlink("golden.txt", self.path("data/link"))
        self.sysroot = None

    def path(self, p):
        return os.path.join(self.top, p)

    def real(self, p):
        return os.path.join(os.path.realpath(self.top), p)

    def write(self, p, text, mode=0o644):
        os.makedirs(os.path.dirname(self.path(p)), exist_ok=True)
        with open(self.path(p), "w") as f:
            f.write(text)
        os.chmod(self.path(p), mode)

    def tool(self, *args, **env):
        return subprocess.run([sys.executable, self.path("scripts/stepcache.py"), *args], capture_output=True, text=True,
                              errors="replace", env={**self.env, **env})

    OPTS = ("--crate", "app", "--except", "app/own", "--in", "extra", "--in", "maybe/config", "--env", "MY_KNOB",
            "--depinfo", "app/target/*.d", "--out", "app/target/app", "--out", "out dir")

    def step(self, words=("build", "app"), opts=OPTS, work=None, **env):
        """What build-all.sh's step() does; -> (ran, output)."""
        p = self.tool("check", "s", *opts, "--", *words, **env)
        if p.returncode == 0:
            return False, p.stdout
        if p.returncode != 10:
            return None, p.stdout + p.stderr
        self.write("app/target/app", "binary\n", 0o755)
        self.write("app/target/app.d", f"{self.path('app/target/app')}: {self.real('app/src/main.rs')} {self.real('data/link')}\n")
        self.write("out dir/a", "a\n")
        if work:
            work()
        r = self.tool("record", "s", **env)
        return True, p.stdout + r.stdout + r.stderr


def main():
    global fails
    with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR")) as d:
        d = os.path.realpath(d)
        os.makedirs(d + "/a/plain")
        # The farm enters a tree through a link: the steps get that name, cargo and getcwd() give the real one.
        os.makedirs(d + "/b/real")
        os.symlink("real", d + "/b/link")
        with concurrent.futures.ProcessPoolExecutor(2) as pool:   # nearly all the time is Python starting
            for title, r in [(None, pool.submit(told, d + "/a/plain")),
                             ("the same in a tree behind a link:", pool.submit(told, d + "/b/link"))]:
                text, bad = r.result()
                print("\n".join(filter(None, (title, text.rstrip()))), flush=True)
                fails += bad
    print("stepcache_test: " + ("FAIL" if fails else "PASS"))
    return 1 if fails else 0


def told(top):
    """rules() in a process of its own -> (what it printed, number of failures)"""
    with contextlib.redirect_stdout(io.StringIO()) as out:
        try:
            rules(top)
        except Exception:   # what was printed until then must not be lost
            check("rules_run_to_the_end", False, traceback.format_exc())
    return out.getvalue(), fails


def rules(top):
    t = Tree(top)
    sys.path.insert(0, t.path("scripts/toolchain"))
    lock = t.path("ports/alpine/toolchain.lock")
    t.write("ports/alpine/toolchain.lock", "musl 1\n")
    import hashlib
    libc = t.ext + "/tc/lock-" + hashlib.sha256(open(lock, "rb").read()).hexdigest()[:12] + "/x86_64/sysroot/usr/lib/libc.a"
    t.write(libc, "libc 1")
    ran, out = t.step()
    check("first_build_runs", ran is True, out)
    ran, out = t.step()
    check("second_build_is_skipped", ran is False, out)

    def edit(p, text="changed\n"):
        return lambda: t.write(p, text, 0o755 if "/tools/" in p or "/bin/" in p else 0o644)

    def older(p):
        def do():   # another content with the time of the old one
            st = os.stat(t.path(p))
            old = open(t.path(p)).read()
            t.write(p, old[:-2] + "~\n")
            os.utime(t.path(p), ns=(st.st_atime_ns, st.st_mtime_ns))
        return do

    def retarget():
        os.unlink(t.path("data/link"))
        shutil.copy(t.path("data/golden.txt"), t.path("data/golden2.txt"))   # same content, another file
        os.symlink("golden2.txt", t.path("data/link"))

    changes = {
        "source": edit("app/src/main.rs"),
        "source_same_size_and_time": older("app/src/main.rs"),
        "header": edit("app/src/inc.h"),
        "lock_file": edit("app/Cargo.lock"),
        "manifest": edit("app/Cargo.toml", '[package]\nname = "app"\nversion = "2"\n[dependencies]\ndep = { path = "../lib/dep" }\nlinked = { path = "crates/linked" }\n'),
        "path_dependency": edit("lib/dep/src/lib.rs"),
        "path_dependency_behind_a_link": edit("lib/linked/src/lib.rs"),
        "new_source_file": edit("app/src/new.rs"),
        "removed_source_file": lambda: os.unlink(t.path("app/src/new.rs")),
        "mode_of_a_source": lambda: os.chmod(t.path("extra/build.sh"), 0o755),
        "step_script": edit("extra/build.sh"),
        "build_script": edit("scripts/build-all.sh"),
        "wrapper_script": edit("scripts/toolchain/new-wrapper.sh"),
        "file_from_depinfo": edit("data/golden.txt"),
        "link_target": retarget,
        "absent_input_appears": edit("maybe/config"),
        "absent_input_goes": lambda: os.unlink(t.path("maybe/config")),
        "toolchain_channel": edit("rust-toolchain.toml", '[toolchain]\nchannel = "nightly-other"\n'),
        "toolchain_channel_back": edit("rust-toolchain.toml", '[toolchain]\nchannel = "nightly-test"\n'),
        "rustc_binary": edit(t.ext + "/rustup/toolchains/nightly-test-host/bin/rustc", "#!/bin/sh\necho rustc 2\n"),
        "clang_binary": edit(t.ext + "/tools/clang", "#!/bin/sh\n#2\n"),
        "sysroot_library": edit(libc, "libc 2"),
        "output_missing": lambda: os.unlink(t.path("app/target/app")),
        "output_changed": edit("app/target/app", "other\n"),
        "output_directory_changed": edit("out dir/b"),
    }
    for name, change in changes.items():
        change()
        ran, out = t.step()
        check(f"runs_after_{name}", ran is True, out)
        if name == "output_directory_changed":
            os.unlink(t.path("out dir/b"))
            t.step()
        ran, out = t.step()
        check(f"then_skipped_again_{name}", ran is False, out)

    # The compiler is a small program that loads libLLVM: a program from this system stands for it, with one library of its own.
    if sys.platform.startswith("linux"):
        victim, lib = None, None
        for cand in ("ls", "grep", "sed", "curl", "git"):
            r = subprocess.run(["ldd", shutil.which(cand) or "/nothing"], capture_output=True, text=True, errors="replace")
            found = [x for x in re.findall(r"=> (/\S+) \(0x", r.stdout) if not re.search(r"/(libc|libm|libdl|libpthread|ld-)", x)]
            if found:
                victim, lib = shutil.which(cand), found[0]
                break
        check("a_program_with_a_library_was_found", lib is not None)
        if lib:
            os.makedirs(t.ext + "/lib", exist_ok=True)
            mine = os.path.join(t.ext, "lib", os.path.basename(lib))
            shutil.copy(lib, mine)
            os.unlink(t.ext + "/tools/clang")
            shutil.copy(victim, t.ext + "/tools/clang")
            t.env["LD_LIBRARY_PATH"] = t.ext + "/lib"
            t.step()
            check("skipped_with_a_real_program", t.step()[0] is False)
            with open(mine, "ab") as f:
                f.write(b"\0")
            ran, out = t.step()
            check("runs_after_a_library_of_the_compiler_changed", ran is True and "compiler" in out, out)
            check("then_skipped_again_library", t.step()[0] is False)
    else:   # a program cannot be copied away from its libraries here: otool says what it is told
        t.write(t.ext + "/lib/libLLVM.dylib", "1")
        t.write(t.ext + "/tools/otool", f"#!/bin/sh\necho \"$2:\"\ncase \"$2\" in */clang) printf '\\t{t.ext}/lib/libLLVM.dylib (compatibility version 1.0.0)\\n';; esac\n", 0o755)
        t.step()
        check("skipped_with_a_library", t.step()[0] is False)
        t.write(t.ext + "/lib/libLLVM.dylib", "2")
        ran, out = t.step()
        check("runs_after_a_library_of_the_compiler_changed", ran is True and "compiler" in out, out)
        check("then_skipped_again_library", t.step()[0] is False)
    real = subprocess.run(["rustup", "which", "rustc"], cwd=os.path.dirname(HERE), capture_output=True, text=True, errors="replace").stdout.strip() if shutil.which("rustup") else ""
    if real:
        r = subprocess.run([sys.executable, "-c", f"import sys; sys.path.insert(0, {HERE!r}); import stepcache; print(stepcache.loaded_libraries({os.path.realpath(real)!r}))"],
                           capture_output=True, text=True, errors="replace")
        check("the_libraries_of_the_real_rustc_are_found", "librustc_driver" in r.stdout, r.stdout + r.stderr)
        # A toolchain either ships LLVM as a library of its own or has it inside librustc_driver.
        if glob.glob(glob.escape(os.path.dirname(os.path.dirname(os.path.realpath(real)))) + "/lib/libLLVM*"):
            check("the_llvm_of_the_real_rustc_is_found", "libLLVM" in r.stdout, r.stdout + r.stderr)
        else:
            not_run("the_llvm_of_the_real_rustc_is_found", "this toolchain ships no libLLVM")
    else:
        not_run("the_libraries_of_the_real_rustc_are_found", "no rustup")
    t.write(t.ext + "/fake/otool", "#!/bin/sh\necho \"$2:\"\ncase \"$2\" in */prog) printf '\\t@rpath/libA.dylib (compatibility version 1.0.0)\\n"
            "\\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\\n';; */libA.dylib) printf '\\t@loader_path/libB.dylib (compatibility version 1.0.0)\\n';; esac\n", 0o755)
    for f in ("mac/bin/prog", "mac/lib/libA.dylib", "mac/lib/libB.dylib"):
        t.write(t.ext + "/" + f, "x")
    r = subprocess.run([sys.executable, "-c", "import sys; sys.path.insert(0, 'scripts'); import stepcache; "
                        f"print(sorted(p.rsplit('/', 1)[1] for p in stepcache.loaded_libraries({t.ext + '/mac/bin/prog'!r}, 'darwin')))"],
                       cwd=t.top, capture_output=True, text=True, env={**t.env, "PATH": t.ext + "/fake:" + t.env["PATH"]})
    check("libraries_of_a_macos_program", r.stdout.strip() == "['libA.dylib', 'libB.dylib']", r.stdout + r.stderr)

    lister = "otool" if sys.platform == "darwin" else "ldd"
    t.write(t.ext + "/noldd/" + lister, "#!/bin/sh\nexit 1\n", 0o755)
    p = t.tool("toolchain", PATH=t.ext + "/noldd:" + t.env["PATH"])
    check("warns_when_ldd_names_nothing", p.returncode == 0 and f"WARNING: {lister} names no library" in p.stderr, p.stderr)

    # a sibling checkout behind an entry link: another target is another sibling
    beside = os.path.dirname(os.path.realpath(top))
    for n in ("sib1", "sib2"):
        os.makedirs(f"{beside}/{n}", exist_ok=True)
        with open(f"{beside}/{n}/f", "w") as f:
            f.write(n)
    entry = os.path.join(beside, "sib-" + os.path.basename(top))
    os.symlink("sib1", entry)
    sib = (*t.OPTS, "--in", "../" + os.path.basename(entry))
    t.step(opts=sib)
    check("skipped_with_a_sibling", t.step(opts=sib)[0] is False)
    os.unlink(entry)
    os.symlink("sib2", entry)
    ran, out = t.step(opts=sib)
    check("runs_after_the_sibling_link_changed", ran is True and "../sib-" in out, out)
    t.step()

    for name, env in (("prefixed_variable", {"CARGO_PROFILE_RELEASE_LTO": "off"}), ("named_variable", {"MY_KNOB": "1"}), ("include_path_of_clang", {"CPATH": "/x"}), ("library_path_of_the_linker", {"LIBRARY_PATH": "/x"})):
        check(f"runs_after_{name}", t.step(**env)[0] is True)
        check(f"then_skipped_again_{name}", t.step(**env)[0] is False)
        check(f"runs_after_{name}_is_unset", t.step()[0] is True)
    check("runs_with_other_words", t.step(words=("build", "app", "--fast"))[0] is True)
    check("runs_with_other_options", t.step(opts=(*t.OPTS, "--in", "other"))[0] is True)
    t.step()

    t.write("app/own/Cargo.toml", "x\n")
    t.write("other/unrelated.txt", "y\n")
    t.write("app/target/debris.o", "z\n")
    for p in ("app/src/main.rs", "lib/dep/src/lib.rs"):
        os.utime(t.path(p))
    ran, out = t.step(LEANDROS_KERNEL_TAG="t", CARGO_BUILD_JOBS="3")
    check("skipped_after_unrelated_changes_and_new_times", ran is False, out)
    check("skipped_output_is_newer_than_its_sources", os.stat(t.path("app/target/app")).st_mtime_ns >= os.stat(t.path("app/src/main.rs")).st_mtime_ns)
    check("switched_off", t.step(LEANDROS_STEP_CACHE="0")[0] is True)
    ran, out = t.step()
    check("skipped_after_a_forced_run", ran is False, out)

    t.write("app/src/main.rs", "one\n")
    ran, out = t.step(work=edit("app/src/main.rs", "two\n"))
    check("change_during_the_run_is_not_recorded", "not recorded" in out, out)
    check("so_the_next_build_runs", t.step()[0] is True)
    t.write("app/src/main.rs", "three\n")
    t.tool("check", "s", *t.OPTS, "--", "build", "app")   # the step starts and never ends
    check("runs_after_an_interrupted_run", t.step()[0] is True)
    ran, out = t.step(opts=(*t.OPTS, "--out", "never"))
    check("missing_output_is_not_recorded", "not recorded, no output never" in out, out)

    # a copy of the tree is judged by its own files, not by those of the tree it was copied from
    t.write("app/src/main.rs", "four\n")
    t.step()
    copy = Tree.__new__(Tree)
    copy.top, copy.env = os.path.realpath(top) + "-copy", t.env
    shutil.copytree(top, copy.top, symlinks=True)
    p = copy.tool("check", "s", *t.OPTS, "--", "build", "app")
    check("copied_tree_is_skipped_too", p.returncode == 0, p.stdout)
    copy.write("data/golden2.txt", "other\n")
    p = copy.tool("check", "s", *t.OPTS, "--", "build", "app")
    check("copied_tree_sees_its_own_change", p.returncode == 10 and "data/" in p.stdout, p.stdout)
    check("and_the_original_is_not_touched_by_it", t.step()[0] is False)

    # a traced Python step: files read, looked for and listed, links, variables
    t.write("packer.py", "import os, sys\nsys.path.insert(0, 'scripts')\nimport stepcache\nstepcache.trace()\n"
            "a = open('data/a').read()\nb = os.path.exists('data/b') and open('data/b').read()\n"
            "c = os.listdir('data/list')\nd = os.environ.get('PACK')\nos.path.exists('report') and open('report').read()\nopen('report.new', 'w').write('r')\nos.replace('report.new', 'report')\ntry: open('data/never')\nexcept OSError: pass\nopen('image', 'w').write(repr((a, b, c, d)))\n")
    t.write("data/a", "a\n")
    t.write("data/list/x", "x\n")

    def pack(meanwhile=None, **env):
        opts = ("--trace", "yes", "--out", "image")
        p = t.tool("check", "pack", *opts, "--", "pack", **env)
        if p.returncode == 0:
            return False
        subprocess.run([sys.executable, "packer.py"], cwd=t.top, check=True,
                       env={**t.env, **env, "LEANDROS_STEP_TRACE": t.path("target/steps/pack.trace")})
        if meanwhile:
            meanwhile()
        r = t.tool("record", "pack", **env)
        return r.returncode or r.stdout + r.stderr   # what `record` said, "" when all is well

    def packs(name, **env):
        said = pack(**env)
        check(name, said is not False and not str(said).strip(), "the step was skipped" if said is False else said)
    packs("traced_first_run")
    check("traced_second_is_skipped", pack() is False)
    for name, change in (("read_file", edit("data/a", "2\n")), ("absent_file_appears", edit("data/b")),
                         ("directory_listing", edit("data/list/y")), ("own_source", lambda: open(t.path("packer.py"), "a").write("#\n"))):
        change()
        packs(f"traced_runs_after_{name}")
        check(f"traced_skipped_again_{name}", pack() is False)
    t.write("data/a", "3\n")
    check("traced_change_during_the_run_is_not_recorded", "not recorded" in str(pack(meanwhile=edit("data/a", "4\n"))))
    check("traced_removal_during_the_run_is_not_recorded", "not recorded" in str(pack(meanwhile=lambda: os.unlink(t.path("data/a")))))
    t.write("data/a", "3\n")
    packs("traced_run_after_that")
    packs("traced_runs_after_variable", PACK="1")

    if sys.platform == "darwin":
        not_run("audit_*", "strace is Linux only, and so is LEANDROS_STEP_AUDIT; steps are recorded without it")
    elif not shutil.which("strace"):
        check("audit_*", False, "strace is not installed: a Linux machine that builds needs it")
    else:   # the audit names what a step read and did not declare, and only that
        def audited(cmd, *opts):
            t.tool("check", "au", *opts, "--out", "au.out", "--", cmd)
            log = t.path("target/steps/au.strace")
            subprocess.run(["strace", "-f", "-qq", "-y", "-s", "4096", "-e", "signal=none", "-e",
                            "trace=chdir,fchdir,clone,clone3,fork,vfork,open,openat,creat,execve,rename,renameat,renameat2,link,linkat,symlink,symlinkat,mkdir,mkdirat,"
                                "stat,lstat,newfstatat,statx,access,faccessat,faccessat2,readlink,readlinkat",
                            "-o", log, "bash", "-c", cmd], cwd=t.top, check=True)
            t.tool("record", "au")
            r = t.tool("audit", "au", log)
            return r.returncode, r.stdout
        cmd = "mkdir -p tmpd; cat extra/build.sh data/golden.txt > tmpd/x; mv tmpd/x tmpd/y; cat tmpd/y > au.out; cat nowhere 2>/dev/null || true"
        rc, out = audited(cmd, "--in", "extra")
        check("audit_finds_an_undeclared_input", rc == 1 and "2 of them undeclared" in out and "input: data/golden.txt (opened)" in out
                  and "input: nowhere (looked for)" in out, out)
        rc, out = audited(cmd, "--in", "extra", "--in", "data/golden.txt", "--in", "nowhere")
        check("audit_accepts_declared_and_own_files", rc == 0, out)
        rc, out = audited("cd data && cat golden.txt > ../au.out")
        t.write("data/both", "x\n")
        rc2, out2 = audited("cat data/both > au.out; echo y > data/both")
        check("audit_finds_a_file_read_and_then_written", rc2 == 1 and "input: data/both" in out2, out2)
        rc2, out2 = audited("test -e data/list; test -e data/golden.txt; echo y > au.out")
        check("audit_finds_an_existence_check", rc2 == 1 and "input: data/golden.txt (looked at)" in out2, out2)
        t.write("extra2/tool.sh", f"#!{shutil.which('bash')}\necho z\n", 0o755)
        rc2, out2 = audited("(cd data && ../extra2/tool.sh) > au.out")
        check("audit_finds_a_program_named_relative_to_another_directory", rc2 == 1 and "input: extra2/tool.sh" in out2, out2)
        check("audit_follows_a_change_of_directory", rc == 1 and "input: data/golden.txt" in out, out)

    big = t.path("data/big")   # hashed in pieces
    with open(big, "wb") as f:
        f.truncate(300 << 20)
    a = t.tool("digest", "--in", "data/big").stdout
    with open(big, "r+b") as f:
        f.seek(290 << 20)
        f.write(b"x")
    check("big_file_change_is_seen", a and a != t.tool("digest", "--in", "data/big").stdout)



if __name__ == "__main__":
    t0 = time.time()
    rc = main()
    print("%.1f s" % (time.time() - t0))
    sys.exit(rc)
