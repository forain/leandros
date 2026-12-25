#!/usr/bin/env python3
"""An unchanged tree builds in seconds, and a change builds only what depends on it (lane fastbuild). Host only, no boot.

In a private copy of the tree (the tree under test is not touched):
  * scripts/stepcache_test.py: every kind of input and output damage runs a step again
  * a build, then a second one: it compiles nothing, runs no step, leaves every image as it was and stays under LIMIT
  * a new build tag (what a commit of tests or docs changes): no compile and no link
  * one kernel source touched: only the kernel crate compiles, only the images that hold the kernel are made again
  * each kind of kernel input (source, assembly, embedded file, both linker scripts, target spec, linker wrapper, a
    dependency's manifest) compiles the kernel again, also when the changed file has an old time, and a
    changed direct-boot linker script reaches the shipped file; a new time alone, a
    document or a program does not. The compile is stopped at once
  * the build-id of a build with modules follows every kind of module input; a missing direct-boot kernel is linked again
  * with --full also: one line in one program: only that program and the root image are built, and for one file of each
    kind exactly the expected steps would run
The default form uses KMOD_ONLY=1 (kernel, modules, initrd, boot image), which any machine with a built tree can do;
--full builds everything and needs what a build machine has: brush (LEANDROS_BRUSH_DIR, else beside the tree), its fork of
crossterm and coreutils beside the tree, and the base files of the dynamic sysroot (LEANDROS_ARTIFACTS). Without them it says
which is missing and is a skip, no pass.
Usage: fastbuildtest.py [--full] [aarch64|x86_64]
"""
import hashlib
import os
import json
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
SRC = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))   # REPO may be a view of links into it
LIMIT = 60        # seconds for a build with nothing to do; it takes under 10 on an idle machine
fails = 0


def check(name, ok, detail=""):
    global fails
    print(("PASS " if ok else "FAIL ") + name + ("" if ok or not detail else ": " + str(detail)[-600:]), flush=True)
    fails += not ok


class Build:
    n = 0

    def __init__(self, var, arch, full, **env):
        Build.n += 1
        log = os.path.join(var, f"fastbuild-{Build.n}.log")
        e = dict(os.environ, LEANDROS_APK_LOCKED="1", BUILD_JOBS="2", **env)
        for k in ("KMOD_ONLY", "KMOD_TEST", "KMOD_EXTRA", "LEANDROS_STEP_CACHE"):
            e.pop(k, None)
        if not full:
            e["KMOD_ONLY"] = "1"
        t = time.time()
        with open(log, "w") as f:
            self.rc = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=var, env=e, stdout=f,
                                     stderr=subprocess.STDOUT).returncode
        self.secs = time.time() - t
        with open(log, errors="replace") as f:
            self.log = f.read()
        self.crates = sorted(set(re.findall(r"^ +Compiling (\S+) v", self.log, re.M)))
        self.steps = sorted(set(re.findall(rf"^  (\S+)-{arch}: runs \(", self.log, re.M)))
        print(f"  build {Build.n}: rc {self.rc}, {self.secs:.0f} s, compiled {self.crates}, steps {self.steps}", flush=True)
        if Build.n > 1 and self.steps:   # why each ran: what a failed check has to say
            print("\n".join("   " + x[:400] for x in re.findall(rf"^  \S+-{arch}: runs \(.*", self.log, re.M)), flush=True)
        if self.rc:
            print(self.log[-4000:])   # (a package that cannot be had is named well above the end)


def digest(f):
    h = hashlib.sha256()
    for block in iter(lambda: f.read(1 << 20), b""):
        h.update(block)
    return h.hexdigest()


def images(var, arch):
    out = {}
    for f in (f"target/final-{arch}/kernel", f"target/final-{arch}/kernel-direct", f"target/final-{arch}/kernel-direct.bin",
              f"initrd-{arch}.cpio", f"leandros-limine-{arch}.img", f"f2fs-data0-{arch}.img"):
        p = os.path.join(var, f)
        if os.path.isfile(p):
            with open(p, "rb") as fh:
                out[f] = digest(fh)
    return out


def changed_images(before, now):
    return sorted(f for f in {*before, *now} if before.get(f) != now.get(f))


def commit_time():
    """The time that build-all.sh gives the root image is the one of the commit, so that a second build of it has no step to run."""
    with open(os.path.join(SRC, "scripts/build-all.sh")) as f:
        lines = [l for l in f if l.startswith("KTAG_EPOCH=")]
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_") and k != "SOURCE_DATE_EPOCH"}
    with tempfile.TemporaryDirectory() as d:
        env.update(ROOT_DIR=d, HOME=d, GIT_CONFIG_NOSYSTEM="1", GIT_COMMITTER_DATE="1234567890 +0000", GIT_AUTHOR_DATE="1111111111 +0000")
        subprocess.run(["git", "init", "-q", d], env=env, check=True)
        subprocess.run(["git", "-C", d, "-c", "user.name=test", "-c", "user.email=test@localhost", "commit", "-q", "--allow-empty", "-m", "x"],
                       env=env, check=True)
        r = subprocess.run(["bash", "-c", "".join(lines) + 'echo "$KTAG_EPOCH"'], env=env, capture_output=True, text=True, errors="replace")
    check("root_image_has_the_time_of_the_commit", len(lines) == 1 and r.stdout.strip() == "1234567890", r.stdout + r.stderr)


def lacking(arch):
    """What a full build needs from outside the tree and this machine does not have, found the way build-all.sh finds it."""
    beside = os.path.dirname(SRC)
    art = os.environ.get("LEANDROS_ARTIFACTS") or os.path.expanduser("~/code/leandros-artifacts")
    need = [("brush (LEANDROS_BRUSH_DIR)", os.environ.get("LEANDROS_BRUSH_DIR") or os.path.join(beside, "brush")),
            ("crossterm", os.path.join(beside, "crossterm")), ("coreutils", os.path.join(beside, "coreutils"))]
    if not os.environ.get("DYN_S3"):
        need.append(("the base files of the dynamic sysroot (LEANDROS_ARTIFACTS)", os.path.join(art, "m3-gl-stack", "sysroot-" + arch)))
    return [f"no {what} at {path}" for what, path in need if not os.path.isdir(path)]


def append(var, path, text):
    with open(os.path.join(var, path), "a") as f:
        f.write(text)


def kernel_inputs(arch):
    """(kind, file, text to append, does the kernel depend on it)"""
    return [("source", "kernel/src/kmod/buildid.rs", "\n// x\n", True),
            ("dependency_source", "mm/src/lib.rs", "\n// x\n", True),
            ("assembly", f"kernel/src/entry_{arch}.s", "\n", True),
            ("embedded_file", "drivers/data/wide-glyphs.bin", "x", True),
            ("linker_script", f"linkers/{arch}.ld", "\n/* x */\n", True),
            ("direct_linker_script", f"linkers/{arch}-direct.ld", "\n/* x */\n", True),
            ("target_spec", f"targets/{arch}-unknown-kernel.json", "\n", True),
            ("linker_wrapper", "scripts/kernel-link.sh", "\n# x\n", True),
            ("function_order", "linkers/hot-order.txt", "\n# x\n", True),
            ("dependency_manifest", "mm/Cargo.toml", "\n[features]\nzz = []\n", True),
            ("aged_source", "kernel/src/kmod/buildid.rs", "\n// x\n", True),
            ("aged_dependency_source", "mm/src/lib.rs", "\n// x\n", True),
            ("aged_linker_script", f"linkers/{arch}.ld", "\n/* x */\n", True),
            ("time_of_a_source", "mm/src/lib.rs", "", False),
            ("time_of_a_linker_script", f"linkers/{arch}.ld", "", False),
            ("document", "docs/kernel/boot.md", "\n", False),
            ("program", "userland/init/src/main.rs", "\n// x\n", False)]


class Edited:
    """A file with `text` at its end; afterwards it is as before, times included. old: the edited file has an old time."""
    def __init__(self, var, path, text, old=False):
        self.path, self.text, self.aged = os.path.join(var, path), text, old

    def __enter__(self):
        self.st = os.stat(self.path)
        with open(self.path, "rb") as f:
            self.old = f.read()
        with open(self.path, "ab") as f:
            f.write(self.text.encode())
        if self.aged:
            os.utime(self.path, (1_500_000_000, 1_500_000_000))

    def __exit__(self, *exc):
        with open(self.path, "wb") as f:
            f.write(self.old)
        os.utime(self.path, ns=(self.st.st_atime_ns, self.st.st_mtime_ns))


def kernel_triggers(var, arch, env, clone):
    """Start a build after each edit and stop it when cargo begins with the kernel crate."""
    target = os.path.join(var, f"target/build-{arch}-standard")
    e = dict(os.environ, LEANDROS_APK_LOCKED="1", KMOD_ONLY="1", **env)
    subprocess.run([*clone, target, target + ".kept"], check=True)
    for kind, path, text, want in kernel_inputs(arch):
        with Edited(var, path, text, old=kind.startswith("aged_")):
            p = subprocess.Popen(["./scripts/build-all.sh", "--arch", arch], cwd=var, env=e, stdout=subprocess.PIPE,
                                 stderr=subprocess.STDOUT, text=True, errors="replace", start_new_session=True)
            hit, tail = False, ""
            for line in p.stdout:
                tail = (tail + line)[-600:]
                if re.match(r" +Compiling kernel v", line):
                    hit = True
                    os.killpg(p.pid, signal.SIGTERM)
                    break
            p.stdout.close()
            rc = p.wait()
        check(f"kernel_{'rebuilt_after' if want else 'kept_after'}_{kind}_change", hit == want and (hit or rc == 0), tail)
        if hit:   # the stopped compile left the crate dirty
            shutil.rmtree(target)
            subprocess.run([*clone, target + ".kept", target], check=True)
    shutil.rmtree(target + ".kept")


def module_digest(var, arch):
    """The part of the build-id that names the modules follows every kind of module input. (That no input is missing is
    checked by scripts/kmod/kmod-build.sh itself, against what the compiler read, for each module it builds.)"""
    nvrm = os.path.join(var, "nvrm-test")
    os.makedirs(nvrm, exist_ok=True)

    def digest_with(*args, **env):
        r = subprocess.run(["scripts/kmod/digest.sh", arch, *args], cwd=var, capture_output=True, text=True, errors="replace",
                           env={**{k: v for k, v in os.environ.items() if not k.startswith("KMOD_")}, "NVRM_LIB_DIR": nvrm, **env})
        out = r.stdout.strip()
        if not args and not re.fullmatch(r"[0-9a-f]{64}", out):   # an error is no digest, and must not pass for a changed one
            raise SystemExit(f"FAIL digest.sh: rc {r.returncode} {out[-200:]} {r.stderr[-300:]}")
        return out if not args else (r.returncode, r.stderr)
    base = digest_with()
    check("module_digest_is_stable", base == digest_with(), base)
    for kind, path, text in (("module_source", "modules/kvm/src/lib.rs", "\n"), ("driver_source", "drivers/src/lib.rs", "\n"),
                             ("source_of_another_crate", "arch/aarch64/src/kvm/vgic_hw.rs", "\n"),
                             ("module_file_of_another_crate", "kernel/src/kvm/mod.rs", "\n"),
                             ("boot_list", "modules/BOOT", "\n# x\n"), ("module_linker_script", "scripts/kmod/kmod.ld", "\n"),
                             ("target_spec", f"targets/{arch}-unknown-kernel.json", "\n"), ("toolchain_pin", "rust-toolchain.toml", "\n")):
        with Edited(var, path, text, old=True):
            check(f"module_digest_follows_{kind}", digest_with() != base)
    lib = os.path.join(nvrm, "libnvrm.a")
    with open(lib, "w") as f:
        f.write("1")
    one = digest_with()
    with open(lib, "w") as f:
        f.write("2")
    check("module_digest_follows_the_nvidia_archive", len({base, one, digest_with()}) == 3)
    os.unlink(lib)
    check("module_digest_follows_the_module_choice", digest_with(KMOD_EXTRA="hello") != base)
    with Edited(var, "docs/kernel/boot.md", "\n"):
        check("module_digest_ignores_a_document", digest_with() == base)
    dep = os.path.join(var, "target", "fastbuild-test.d")
    for name, path, want in (("accepts_a_covered_source", "kernel/src/kvm/mod.rs", 0), ("names_an_uncovered_source", "userland/init/src/main.rs", 1)):
        with open(dep, "w") as f:
            f.write(f"x: {os.path.join(var, path)}\n")
        rc, err = digest_with("--covers", dep)
        check(f"module_coverage_check_{name}", rc == want and (path in err) == bool(want), err)
    # FleetCI enters a tree through a link, and cargo writes real paths: the check must still see the tree's files.
    link = var + ".link"
    os.symlink(var, link)
    try:
        for name, path, want in (("covered", "kernel/src/kvm/mod.rs", 0), ("uncovered", "userland/init/src/main.rs", 1)):
            with open(dep, "w") as f:
                f.write(f"x: {os.path.realpath(os.path.join(var, path))}\n")
            r = subprocess.run(["scripts/kmod/digest.sh", arch, "--covers", dep], cwd=link, capture_output=True, text=True, errors="replace",
                               env={**os.environ, "PWD": link})
            r2 = subprocess.run([f"{link}/scripts/kmod/digest.sh", arch, "--covers", dep], capture_output=True, text=True, errors="replace")
            check(f"module_coverage_check_through_a_link_{name}", r.returncode == r2.returncode == want
                  and (path in r2.stderr) == bool(want), r2.stderr)
        same = subprocess.run([f"{link}/scripts/kmod/digest.sh", arch], capture_output=True, text=True, errors="replace").stdout
        check("module_digest_is_the_same_through_a_link", same == subprocess.run(["scripts/kmod/digest.sh", arch], cwd=var, capture_output=True,
                                                                                 text=True, errors="replace").stdout and len(same) == 65, same)
    finally:
        os.unlink(link)
    with open(dep, "w") as f:
        f.write("x: /somewhere/else/lib.rs\n")
    check("module_coverage_check_fails_when_it_sees_no_file_of_the_tree", digest_with("--covers", dep)[0] not in (0, 10))


def kept_tree_modules(var, arch):
    """A module that is no longer built leaves its dep-info file behind; a correct build must not trip over it."""
    release = os.path.join(var, f"target/kmod-build/{arch}-unknown-kernel/release")
    env = {**os.environ, "KMOD_EXTRA": "hello", "KMOD_OUT": os.path.join(var, "target/kmod-test")}

    def build(**more):
        r = subprocess.run(["scripts/kmod/kmod-build.sh", arch], cwd=var, env={**env, **more}, stdout=subprocess.PIPE,
                           stderr=subprocess.STDOUT, text=True, errors="replace")
        return r.returncode, r.stdout
    rc, out = build()
    check("module_builds", rc == 0 and "hello" in out, out)
    with open(os.path.join(release, "libkmod_removed.d"), "w") as f:
        f.write(f"x: {os.path.realpath(var)}/userland/init/src/main.rs\n")
    rc, out = build()
    check("module_removed_in_a_kept_tree_is_no_error", rc == 0, out)
    with Edited(var, "modules/hello/src/lib.rs", '\nconst _: &str = include_str!(concat!("../../../userland/init/", "Cargo.toml"));\n'):
        rc, out = build()
        check("module_with_an_undeclared_source_fails", rc != 0 and "userland/init/Cargo.toml" in out, out)


def nvidia_archive(var):
    """drivers/nvidia compiles again when libnvrm.a has other content, whatever its time, and only then."""
    lib = os.path.join(var, "nvrm-test", "libnvrm.a")
    env = {**os.environ, "NVRM_LIB_DIR": os.path.dirname(lib), "CARGO_UNSTABLE_CHECKSUM_FRESHNESS": "true"}

    def archive(member, when):
        with open(lib, "wb") as f:   # an ar file with one member
            f.write(b"!<arch>\n" + f"{'x.txt/':16}{0:<12}{0:<6}{0:<6}{100644:<8}{len(member):<10}`\n".encode() + member)
        os.utime(lib, (when, when))

    def compiles():
        env["LEANDROS_NVRM_SUM"] = subprocess.run(["ports/openrm/libnvrm-paths.sh", "x86_64", "--sum"], cwd=var, env=env,
                                                  capture_output=True, text=True, errors="replace", check=True).stdout
        r = subprocess.run(["cargo", "build", "-p", "nvidia-rm", "--release", "--target", "targets/x86_64-unknown-kernel.json",
                            "--target-dir", "target/nvrm-test", "-Zbuild-std=core,alloc", "-Zjson-target-spec"], cwd=var, env=env,
                           capture_output=True, text=True, errors="replace")
        if r.returncode:
            raise SystemExit("FAIL nvidia-rm does not build: " + r.stderr[-600:])
        return bool(re.search(r"^ +Compiling nvidia-rm v", r.stderr, re.M))
    archive(b"1234", 1_700_000_000)
    check("nvidia_crate_first_build", compiles())
    check("nvidia_crate_kept_when_nothing_changed", not compiles())
    archive(b"1234", time.time())
    check("nvidia_crate_kept_after_a_new_time", not compiles())
    archive(b"5678", 1_600_000_000)
    check("nvidia_crate_rebuilt_after_other_content_with_an_old_time", compiles())


def step_triggers(var, arch):
    """Which recorded steps would run after one file changed, against what depends on that file."""
    every = sorted(f[:-5] for f in os.listdir(os.path.join(var, "target/steps")) if f.endswith(f"-{arch}.json"))

    def due():
        out = set()
        for n in every:
            with open(os.path.join(var, "target/steps", n + ".json")) as f:
                rec = json.load(f)["inputs"]["env"]
            env = {k: v for k, v in os.environ.items() if not k.startswith(("LEANDROS_", "CARGO_", "RUST", "CC"))}
            env.update({k: v for k, v in rec.items() if v is not None})
            r = subprocess.run([sys.executable, "scripts/stepcache.py", "why", n], cwd=var, env=env, capture_output=True, text=True,
                               errors="replace")
            if r.stdout.strip() != "nothing changed":
                out.add(n[:-len(arch) - 1])
        return out
    check("no_step_is_due_after_a_build", not due(), due())
    patch = "ports/busd/" + sorted(f for f in os.listdir(os.path.join(var, "ports/busd")) if f.endswith(".patch"))[0]
    names = {n[:-len(arch) - 1] for n in every}
    for kind, path, want in (
            ("program_source", "userland/sshd/src/main.rs", {"sshd"}),
            ("program_lock_file", "userland/nmtest/Cargo.lock", {"nmtest"}),
            ("program_build_script", "userland/blanktest/build.sh", {"blanktest"}),
            ("shared_library_source", "lib/instsetup/src/lib.rs", {"leandros-install", "userland"}),
            ("c_source", "userland/tcpresv/tcpresv.c", {"userland"}),
            ("c_header", "userland/vcpucanary.h", {"userland"}),
            ("c_source_elsewhere", "scripts/ec2bench/ec2bench.c", {"userland"}),
            ("embedded_file_elsewhere", "drivers/src/rpi_hevc/testdata/intra.crc", {"userland"}),
            ("patch", patch, {"dbus", "root"}),
            ("session_bus_file", "ports/dbus/session-pkg/session.conf", {"dbus", "root"}),
            ("sysbus_source", "ports/sysbus/src/main.rs", {"dbus", "root"}),
            ("package_lock", f"ports/alpine/{arch}.lock", {"root"}),
            ("packer", "scripts/apkdb.py", {"root"}),
            ("packed_file", "ports/sudo-rs/data/sudoers", {"root"}),
            ("kernel_file", f"target/final-{arch}/kernel", {"disk", "root"}),
            ("initrd", f"initrd-{arch}.cpio", {"disk", "root"}),
            ("boot_config", "limine/limine.conf", {"disk"}),
            ("linker_wrapper", f"scripts/linker-{arch}-musl.sh", names),
            ("toolchain_pin", "rust-toolchain.toml", names),
            ("build_script", "scripts/build-all.sh", names),
            ("kernel_source", "kernel/src/syscall.rs", set()),
            ("document", "docs/kernel/boot.md", set()),
            ("host_test", ".claude/skills/run-leandros/harnesstest.py", set())):
        with Edited(var, path, "\n"):
            got = due()
        check(f"steps_due_after_{kind}_change", got == want, f"due {sorted(got)}, want {sorted(want)}")


def rules_result(proc):
    out = proc.communicate()[0].splitlines()
    for l in out:
        if l.startswith("NOT RUN"):
            print(l, flush=True)
    check("step_cache_rules", proc.returncode == 0, "\n".join(l for l in out if not l.startswith(("PASS", "NOT RUN"))))


def main(argv):
    full = "--full" in argv
    rest = [a for a in argv if a != "--full"]
    arch = rest[0] if rest else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    missing = lacking(arch) if full else []
    if missing:   # runtests counts it apart from the passes
        print(f"fastbuildtest: SKIP (this machine has not what a full build needs: {'; '.join(missing)})")
        return 0
    commit_time()
    rules = subprocess.Popen([sys.executable, os.path.join(SRC, "scripts/stepcache_test.py")], stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, text=True, errors="replace")   # beside the first build
    r = subprocess.run([os.path.join(SRC, "scripts/test-build-guards.sh")], capture_output=True, text=True, errors="replace")
    check("build_script_guards", r.returncode == 0, r.stdout + r.stderr)

    # The copy has no .git, and the root image carries the time of the commit: without one it would be the time of each build.
    # In the environment, so that every build of this test has it: it is an input of the recorded steps.
    os.environ["SOURCE_DATE_EPOCH"] = "1700000000"
    # beside the tree: on the same disk (reflink) and with the same siblings
    var = os.path.join(os.path.dirname(SRC), f".{os.path.basename(SRC)}-fastbuild-{os.environ.get('LEANDROS_RUN_ID', os.getpid())}")
    shutil.rmtree(var, ignore_errors=True)
    os.makedirs(var)
    try:
        ents = [os.path.join(SRC, n) for n in sorted(os.listdir(SRC)) if n not in ("logs", ".git") and not n.startswith(".busy")]
        clone = ["/bin/cp", "-pRc"] if sys.platform == "darwin" else ["cp", "-a", "--reflink=auto"]   # PATH may have GNU cp on a Mac
        r = subprocess.run([*clone, *ents, var + "/"], capture_output=True, text=True, errors="replace")
        check("copy_of_the_tree", r.returncode == 0, r.stderr)
        if r.returncode:
            return 1
        env = {"LEANDROS_KERNEL_TAG": "fastbuild-1"}
        b = Build(var, arch, full, **env)
        check("first_build", b.rc == 0)
        rules_result(rules)
        if b.rc:
            return 1
        before = images(var, arch)
        b = Build(var, arch, full, **env)
        check("second_build_compiles_nothing", b.rc == 0 and not b.crates, b.crates)
        check("second_build_runs_no_step", not b.steps, b.steps)
        check(f"second_build_under_{LIMIT}_s", b.secs < LIMIT, f"{b.secs:.0f} s")
        diff = changed_images(before, images(var, arch))
        check("second_build_leaves_the_images", not diff, diff)

        holders = ["disk"] + (["root"] if full else [])   # the images with a kernel in them
        env["LEANDROS_KERNEL_TAG"] = "fastbuild-2"
        append(var, "docs/kernel/boot.md", "\n")
        append(var, ".claude/skills/run-leandros/harnesstest.py", "\n")
        b = Build(var, arch, full, **env)
        check("new_tag_compiles_nothing", b.rc == 0 and not b.crates, b.crates)
        check("new_tag_makes_only_images", b.steps == holders, b.steps)
        with open(os.path.join(var, f"target/final-{arch}/kernel"), "rb") as f:
            check("new_tag_is_in_the_kernel", b"fastbuild-2\0" in f.read())

        if not full:
            # From here on without link-time optimisation: a kernel takes 5 to 15 s in place of 50. What cargo and the build
            # script compile and link again does not depend on it. --full keeps the shipped profile all the way.
            env["CARGO_PROFILE_RELEASE_LTO"] = "off"
            check("build_without_lto", Build(var, arch, full, **env).rc == 0)
        append(var, "kernel/src/buildtag.rs", "\n// touched\n")
        b = Build(var, arch, full, **env)
        check("kernel_change_compiles_only_the_kernel", b.rc == 0 and b.crates == ["kernel"], b.crates)
        check("kernel_change_makes_only_images", set(b.steps) <= set(holders), b.steps)
        kernel_triggers(var, arch, env, clone)
        module_digest(var, arch)
        kept_tree_modules(var, arch)
        if arch == "x86_64":
            nvidia_archive(var)
        before = images(var, arch)
        deps = os.path.join(var, f"target/build-{arch}-standard/{arch}-unknown-kernel/release/deps")
        for f in [f for f in os.listdir(deps) if f.endswith(".direct")]:
            os.unlink(os.path.join(deps, f))
        b = Build(var, arch, full, **env)
        diff = changed_images(before, images(var, arch))
        check("missing_direct_kernel_is_linked_again", b.rc == 0 and b.crates == ["kernel"] and not diff, f"compiled {b.crates}, changed {diff}")
        if full:
            step_triggers(var, arch)
            append(var, "userland/grep/src/main.rs", "\n// touched\n")
            b = Build(var, arch, full, **env)
            check("program_change_compiles_only_the_program", b.rc == 0 and len(b.crates) == 1, b.crates)
            check("program_change_runs_only_its_steps", set(b.steps) <= {"grep", "root"} and "grep" in b.steps, b.steps)
        # The standard kernel stays the same here: the shipped direct kernel has to be the one of the new script all the same.
        direct = f"target/final-{arch}/kernel-direct"
        with Edited(var, f"linkers/{arch}-direct.ld", "\nfastbuild_probe = 0x1234;\n"):
            b = Build(var, arch, full, **env)
            now = images(var, arch)
            want = sorted([direct, direct + ".bin"] + ([f"f2fs-data0-{arch}.img"] if full else []))   # its build-id changes too
            changed = sorted(f for f in before if now.get(f) != before[f])
            with open(os.path.join(var, direct), "rb") as f:
                check("direct_linker_script_change_reaches_the_shipped_kernel", b.rc == 0 and b"fastbuild_probe" in f.read()
                      and changed == want, changed)
    finally:
        if rules.returncode is None:
            rules.kill()
            rules.wait()
        shutil.rmtree(var, ignore_errors=True)
    print("fastbuildtest: " + ("FAIL" if fails else "PASS"))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
