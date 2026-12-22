#!/usr/bin/env python3
"""An unchanged tree builds in seconds, and a change builds only what depends on it (lane fastbuild). Host only, no boot.

In a private copy of the tree (the tree under test is not touched):
  * a build, then a second one: it compiles nothing, leaves the kernels as they were and stays under LIMIT
  * a new build tag (what a commit of tests or docs changes): no compile and no link
  * one kernel source touched: only the kernel crate compiles
  * each kind of kernel input (source, assembly, embedded file, both linker scripts, target spec, linker wrapper, a
    dependency's manifest) compiles the kernel again, also when the changed file has an old time; a new time alone, a
    document or a program does not. The compile is stopped at once
  * the build-id of a build with modules follows every kind of module input; a missing direct-boot kernel is linked again
KMOD_ONLY=1 (kernel, modules, initrd, boot image) is what any machine with a built tree can do.
Usage: fastbuildtest.py [aarch64|x86_64]
"""
import hashlib
import os
import re
import shutil
import signal
import subprocess
import sys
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

    def __init__(self, var, arch, **env):
        Build.n += 1
        log = os.path.join(var, f"fastbuild-{Build.n}.log")
        e = dict(os.environ, LEANDROS_APK_LOCKED="1", BUILD_JOBS="2", **env)
        for k in ("KMOD_TEST", "KMOD_EXTRA"):
            e.pop(k, None)
        e["KMOD_ONLY"] = "1"
        t = time.time()
        with open(log, "w") as f:
            self.rc = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=var, env=e, stdout=f,
                                     stderr=subprocess.STDOUT).returncode
        self.secs = time.time() - t
        with open(log, errors="replace") as f:
            self.log = f.read()
        self.crates = sorted(set(re.findall(r"^ +Compiling (\S+) v", self.log, re.M)))
        print(f"  build {Build.n}: rc {self.rc}, {self.secs:.0f} s, compiled {self.crates}", flush=True)
        if self.rc:
            print(self.log[-1500:])


def digest(f):
    h = hashlib.sha256()
    for block in iter(lambda: f.read(1 << 20), b""):
        h.update(block)
    return h.hexdigest()


def images(var, arch):
    out = {}
    for f in (f"target/final-{arch}/kernel", f"target/final-{arch}/kernel-direct", f"target/final-{arch}/kernel-direct.bin"):
        p = os.path.join(var, f)
        if os.path.isfile(p):
            with open(p, "rb") as fh:
                out[f] = digest(fh)
    return out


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
    """The part of the build-id that names the modules follows every kind of module input."""
    script = ("eval \"$(awk '/^(nvrm_libs|module_digest)\\(\\) \\{/{p=1} p{print} p&&/^}/{p=0}' scripts/build-all.sh)\"; "
              f"ROOT_DIR=$PWD; module_digest {arch}")
    nvrm = os.path.join(var, "nvrm-test")
    os.makedirs(nvrm, exist_ok=True)

    def digest_with(**env):
        r = subprocess.run(["bash", "-ec", script], cwd=var, capture_output=True, text=True, errors="replace",
                           env={**{k: v for k, v in os.environ.items() if not k.startswith("KMOD_")}, "NVRM_LIB_DIR": nvrm, **env})
        return r.stdout.strip() if r.returncode == 0 else f"error {r.stderr[-200:]}"
    base = digest_with()
    check("module_digest_is_stable", len(base) == 64 and base == digest_with(), base)
    for kind, path, text in (("module_source", "modules/kvm/src/lib.rs", "\n"), ("driver_source", "drivers/src/lib.rs", "\n"),
                             ("boot_list", "modules/BOOT", "\n# x\n"), ("module_linker_script", "scripts/kmod/kmod.ld", "\n"),
                             ("target_spec", f"targets/{arch}-unknown-kernel.json", "\n"), ("toolchain_pin", "rust-toolchain.toml", "\n")):
        with Edited(var, path, text, old=True):
            check(f"module_digest_follows_{kind}", digest_with() != base)
    with open(os.path.join(nvrm, "libnvrm.a"), "w") as f:
        f.write("1")
    one = digest_with()
    with open(os.path.join(nvrm, "libnvrm.a"), "w") as f:
        f.write("2")
    check("module_digest_follows_the_nvidia_archive", base != one != digest_with() != base)
    check("module_digest_follows_the_module_choice", digest_with(KMOD_EXTRA="hello") != digest_with())
    with Edited(var, "docs/kernel/boot.md", "\n"):
        os.unlink(os.path.join(nvrm, "libnvrm.a"))
        check("module_digest_ignores_a_document", digest_with() == base)


def main(argv):
    arch = argv[0] if argv else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")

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
        b = Build(var, arch, **env)
        check("first_build", b.rc == 0)
        if b.rc:
            return 1
        before = images(var, arch)
        b = Build(var, arch, **env)
        check("second_build_compiles_nothing", b.rc == 0 and not b.crates, b.crates)
        check(f"second_build_under_{LIMIT}_s", b.secs < LIMIT, f"{b.secs:.0f} s")
        check("second_build_leaves_the_kernels", images(var, arch) == before)

        env["LEANDROS_KERNEL_TAG"] = "fastbuild-2"
        append(var, "docs/kernel/boot.md", "\n")
        append(var, ".claude/skills/run-leandros/harnesstest.py", "\n")
        b = Build(var, arch, **env)
        check("new_tag_compiles_nothing", b.rc == 0 and not b.crates, b.crates)
        with open(os.path.join(var, f"target/final-{arch}/kernel"), "rb") as f:
            check("new_tag_is_in_the_kernel", b"fastbuild-2\0" in f.read())

        append(var, "kernel/src/buildtag.rs", "\n// touched\n")
        b = Build(var, arch, **env)
        check("kernel_change_compiles_only_the_kernel", b.rc == 0 and b.crates == ["kernel"], b.crates)
        kernel_triggers(var, arch, env, clone)
        module_digest(var, arch)
        before = images(var, arch)
        deps = os.path.join(var, f"target/build-{arch}-standard/{arch}-unknown-kernel/release/deps")
        for f in [f for f in os.listdir(deps) if f.endswith(".direct")]:
            os.unlink(os.path.join(deps, f))
        b = Build(var, arch, **env)
        check("missing_direct_kernel_is_linked_again", b.rc == 0 and b.crates == ["kernel"] and images(var, arch) == before, b.crates)
    finally:
        shutil.rmtree(var, ignore_errors=True)
    print("fastbuildtest: " + ("FAIL" if fails else "PASS"))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
