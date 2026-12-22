#!/usr/bin/env python3
"""The kernel's build tag is written after the link (lane fastbuild).

Host part, on copies of this tree's kernels: every shipped form (ELF, direct ELF, flat binary, ELF32) holds the same
tag exactly once, a new tag changes the tag field and nothing else, the GNU build-id follows a module digest only, and
bad tags and kernels without a field are refused.
Guest part, one boot: `uname -v` and the boot banner show the tag that is in the kernel file.
Usage: LEANDROS_RUN_ID=<lane> python3 kerneltagtest.py [aarch64|x86_64]
"""
import os
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
TOOL = [sys.executable, os.path.join(REPO, "scripts/kernel-tag.py")]
sys.path.insert(0, os.path.join(REPO, "scripts/kmod"))
import bidcheck  # noqa: E402

fails = 0


def check(name, ok, detail=""):
    global fails
    print(("PASS " if ok else "FAIL ") + name + ("" if ok or not detail else ": " + str(detail)[-300:]), flush=True)
    fails += not ok


def tool(*args):
    p = subprocess.run(TOOL + list(args), capture_output=True, text=True, errors="replace")
    return p.returncode, (p.stdout + p.stderr).strip()


def drv(*args, timeout=200):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def host(arch):
    final = os.path.join(REPO, "target", f"final-{arch}")
    kernel = os.path.join(final, "kernel")
    rc, tag = tool("get", kernel)
    check("kernel_has_a_tag", rc == 0 and tag and tag != "dev", tag)
    for f in ("kernel-direct", "kernel-direct.bin") + (("kernel-direct-32.elf",) if arch == "x86_64" else ()):
        rc, t = tool("get", os.path.join(final, f))
        check(f"same_tag_in_{f}", rc == 0 and t == tag, t)
    with tempfile.TemporaryDirectory() as d:
        new = os.path.join(d, "k")
        with open(kernel, "rb") as f:
            old = f.read()
        want = "tag-test-" + "x" * 94                       # the longest tag that fits
        rc, out = tool("set", kernel, new, want)
        check("longest_tag_is_set", rc == 0 and tool("get", new) == (0, want), out)
        with open(new, "rb") as f:
            blob = f.read()
        diff = [i for i in range(len(old)) if old[i] != blob[i]] if len(old) == len(blob) else None
        check("only_the_tag_field_changes", bool(diff) and diff[-1] - diff[0] < 104, diff and (diff[0], diff[-1]))
        check("build_id_ignores_the_tag", bidcheck.build_id(new) == bidcheck.build_id(kernel))
        ids = []
        for digest in ("a", "b", "a"):
            tool("set", kernel, new, want, digest)
            ids.append(bidcheck.build_id(new))
        check("build_id_follows_the_modules", ids[0] == ids[2] != ids[1] != bidcheck.build_id(kernel) != ids[0], ids)
        for name, bad in (("empty", ""), ("too_long", "x" * 104), ("newline", "a\nb")):
            check(f"refused_{name}_tag", tool("set", kernel, new, bad)[0] != 0)
        none = os.path.join(d, "none")
        with open(none, "wb") as f:
            f.write(b"\x7fELF" + b"\0" * 1000)
        check("refused_file_without_field", tool("set", none, new, "t")[0] != 0)
        state = os.path.join(d, "state")
        a = tool("pick", kernel, state, "r1", "t1")[1]
        check("same_kernel_and_revision_keep_the_tag", (a, tool("pick", kernel, state, "r1", "t2")[1]) == ("r1-t1", "r1-t1"))
        check("new_revision_new_tag", tool("pick", kernel, state, "r2", "t2")[1] == "r2-t2")
        check("other_kernel_new_tag", tool("pick", none, state, "r1", "t3")[1] == "r1-t3")
    return tag


def guest(arch, tag):
    try:
        rc, out = drv("start", arch, timeout=300)
        if rc == 0:
            rc, out = drv("login", "root", "root", "180", timeout=400)
        check("boots", rc == 0, out)
        if rc:
            return
        out = drv("run", "uname -v", "60")[1]
        check("uname_v_shows_the_tag", ("#1 " + tag)[:64] in out, out)
        out = drv("run", "dmesg | grep -a 'Kernel starting'", "60")[1]
        check("banner_shows_the_tag", "build " + tag in out, out)
    finally:
        drv("stop")


if __name__ == "__main__":
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    guest(arch, host(arch))
    print("kerneltagtest: " + ("FAIL" if fails else "PASS"))
    sys.exit(1 if fails else 0)
