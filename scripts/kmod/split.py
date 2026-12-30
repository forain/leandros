#!/usr/bin/env python3
"""split.py: CONFIG_MODULES_ON_ROOT. kmod-build.sh stages every module into the initrd tree and the root tree; this
leaves in the initrd tree only what is needed before the root file system is there.

  split.py boot <arch> <y|n> [FILE]   the names of modules/BOOT (or FILE) that count for a build of <arch>, in order;
                                      y: with CONFIG_MODULES_ON_ROOT
  split.py apply <initrd dir> <root dir> --names "a b" [--boot "v w"] [--load "x y"] [--extra "p q"]
        <initrd dir>, <root dir>: the two lib/modules/<build-id>/ directories of one kernel variant.
        --names  every module that was built (underscore names)
        --boot   the names `split.py boot` printed; --load: further names of modules.load ($KMOD_AUTOLOAD);
        --extra  CONFIG_INITRD_MODULES
  split.py selftest

The initrd keeps: the modules of BOOT that were built, those of --load and --extra, the module of the root's file
system (ROOT_FS) when it was built, and everything these name in modules.softdep, with the lines of modules.alias and
modules.softdep that belong to them. It also keeps every `devnode` line of modules.alias: the kernel makes those nodes at
the start and nobody makes them later, and opening one loads its module. The root tree keeps every module. Both get a modules.dep (Linux layout: a module
and what has to be loaded before it, taken from modules.softdep; a module links against the kernel alone, so there
is no other dependency). The initrd's modules.root names the modules that only the root has: the kernel reads it to
know that devices found before the root file system have to be asked for again (kernel/src/kmod/coldplug.rs).
A name of --load or --extra that was not built is an error, and so is a module of the initrd whose file is not there.
A name of BOOT may be missing (the driver can be built in, or not be there for this machine): it is printed.
"""
import os, sys

# Every image of this repository has an F2FS root: its module has to be there before the root is.
ROOT_FS = ("f2fs",)


def norm(n):
    return n.replace("-", "_")


def read_softdep(text):
    deps = {}
    for line in text.splitlines():
        if ":" in line:
            n, rest = line.split(":", 1)
            deps.setdefault(norm(n.strip()), []).extend(norm(d) for d in rest.split())
    return deps


def closure(start, deps, names):
    """`start` and all that its members need, in the order found; only modules that were built."""
    out = []
    todo = list(start)
    while todo:
        n = todo.pop(0)
        if n in out or n not in names:
            continue
        out.append(n)
        todo.extend(deps.get(n, []))
    return out


def plan(names, boot, load, extra, deps):
    """(modules of the initrd, modules of the root alone), each in a fixed order."""
    names = [norm(n) for n in names]
    missing = [n for n in map(norm, load) if n not in names]
    if missing:
        raise SystemExit("split: KMOD_AUTOLOAD names %s, which is not built as a module" % " ".join(missing))
    missing = [n for n in map(norm, extra) if n not in names]
    if missing:
        raise SystemExit("split: CONFIG_INITRD_MODULES names %s, which is not built as a module" % " ".join(missing))
    start = [norm(n) for n in boot if norm(n) in names] + [norm(n) for n in load] + [norm(n) for n in extra]
    start += [n for n in ROOT_FS if n in names]
    early = closure(start, deps, names)
    return early, sorted(n for n in names if n not in early)


def dep_text(mods, deps, names):
    """modules.dep of a directory that holds `mods`."""
    lines = []
    for m in sorted(mods):
        need = [d for d in closure(deps.get(m, []), deps, names) if d != m]
        lines.append("%s.kmod:%s\n" % (m, "".join(" %s.kmod" % d for d in need)))
    return "".join(lines)


def read(path):
    try:
        with open(path) as f:
            return f.read()
    except FileNotFoundError:
        return ""


def write(path, text):
    """Write `text`; an empty file is no file."""
    if text:
        with open(path, "w") as f:
            f.write(text)
    elif os.path.exists(path):
        os.remove(path)


def apply(initrd, root, names, boot, load, extra):
    names = [norm(n) for n in names]
    soft = read(os.path.join(root, "modules.softdep"))
    deps = read_softdep(soft)
    # kmodtest is staged by its own script (testblob.sh): it is there, but not among --names, and stays where it is.
    load = [n for n in load if norm(n) in names or not os.path.exists(os.path.join(initrd, norm(n) + ".kmod"))]
    early, late = plan(names, boot, load, extra, deps)
    missing = [n for n in early if not os.path.exists(os.path.join(initrd, n + ".kmod"))]
    if missing:
        raise SystemExit("split: the initrd needs %s, and there is no such file" % " ".join(n + ".kmod" for n in missing))
    for n in late:
        p = os.path.join(initrd, n + ".kmod")
        if os.path.exists(p):
            os.remove(p)
    built = [n for n in names if os.path.exists(os.path.join(root, n + ".kmod"))]
    keep = set(early)
    alias = read(os.path.join(root, "modules.alias"))
    write(os.path.join(initrd, "modules.alias"),
          "".join(l + "\n" for l in alias.splitlines()
                  if l.split() and (l.split()[0] == "devnode" or norm(l.split()[-1]) in keep)))
    write(os.path.join(initrd, "modules.softdep"),
          "".join(l + "\n" for l in soft.splitlines() if ":" in l and norm(l.split(":", 1)[0].strip()) in keep))
    write(os.path.join(initrd, "modules.dep"), dep_text([n for n in built if n in keep], deps, built))
    write(os.path.join(root, "modules.dep"), dep_text(built, deps, built))
    write(os.path.join(initrd, "modules.root"), "".join(n + "\n" for n in late if n in built))
    print("split: initrd: %s" % " ".join(early))
    unbuilt = [norm(n) for n in boot if norm(n) not in names]
    if unbuilt:
        print("split: of modules/BOOT, not built as modules: %s" % " ".join(unbuilt))
    print("split: root file system only: %s" % " ".join(n for n in late if n in built))


# Architectures where the boot loader's framebuffer is the console until the root file system is there.
FIRMWARE_CONSOLE = ("x86_64",)
BOOT_WORDS = ("optional", "console")


def boot_list(path):
    """[(name, words after it)] of a boot list, in order."""
    out = []
    for no, line in enumerate(read(path).splitlines(), 1):
        w = line.split("#", 1)[0].split()
        if not w:
            continue
        bad = [x for x in w[1:] if x not in BOOT_WORDS]
        if bad:
            raise SystemExit("%s line %d: unknown word %s (known: %s)" % (path, no, " ".join(bad), ", ".join(BOOT_WORDS)))
        out.append((norm(w[0]), w[1:]))
    return out


def boot_names(path, arch, on_root):
    """The names that count for a build: without the consoles that wait for the root file system."""
    return [n for n, w in boot_list(path) if not ("console" in w and on_root and arch in FIRMWARE_CONSOLE)]


def boot_file():
    return os.environ.get("LEANDROS_BOOT_FILE") or os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "modules", "BOOT")


def on_root(arch):
    """This build has CONFIG_MODULES_ON_ROOT (build-all.sh writes the file for such a build only)."""
    root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..")
    return os.path.isfile(os.path.join(root, "target", "kconfig-%s" % arch, "kmod-split"))


def selftest():
    deps = read_softdep("iwlwifi: wifi_stack\nacpi_thermal: thermal\nsdx: helper-a\nhelper_a: helper_b\nloop_a: loop_b\nloop_b: loop_a\n")
    names = ["nvme", "virtio_blk", "usb_storage", "e1000e", "iwlwifi", "wifi_stack", "thermal", "acpi_thermal", "f2fs",
             "sdx", "helper_a", "helper_b", "loop_a", "loop_b"]
    boot = ["virtio_blk", "nvme", "usb_storage", "sdhci", "sdx"]
    early, late = plan(names, boot, [], [], deps)
    # BOOT order, a BOOT name that is not built is left out, dependencies follow, the root's file system is added.
    assert early == ["virtio_blk", "nvme", "usb_storage", "sdx", "f2fs", "helper_a", "helper_b"], early
    assert late == ["acpi_thermal", "e1000e", "iwlwifi", "loop_a", "loop_b", "thermal", "wifi_stack"], late
    early, late = plan(names, boot, ["loop-a"], ["iwlwifi"], deps)
    assert early[4:] == ["loop_a", "iwlwifi", "f2fs", "helper_a", "loop_b", "wifi_stack", "helper_b"], early
    assert "thermal" in late and "wifi_stack" not in late
    # without the root's file system as a module nothing is added
    assert plan(["nvme", "e1000e"], boot, [], [], {}) == (["nvme"], ["e1000e"])
    try:
        plan(names, boot, [], ["nosuch"], deps)
        raise AssertionError("an unknown name was accepted")
    except SystemExit as e:
        assert "nosuch" in str(e)
    try:
        plan(names, boot, ["nvmee"], [], deps)
        raise AssertionError("an unknown name to load was accepted")
    except SystemExit as e:
        assert "nvmee" in str(e)
    d = dep_text(["iwlwifi", "sdx", "loop_a", "nvme"], deps, names)
    assert d == "iwlwifi.kmod: wifi_stack.kmod\nloop_a.kmod: loop_b.kmod\nnvme.kmod:\nsdx.kmod: helper_a.kmod helper_b.kmod\n", d
    import tempfile
    with tempfile.TemporaryDirectory() as t:
        ini, root = os.path.join(t, "i"), os.path.join(t, "r")
        for d_ in (ini, root):
            os.mkdir(d_)
            for n in names + ["kmodtest"]:
                open(os.path.join(d_, n + ".kmod"), "w").close()
            with open(os.path.join(d_, "modules.alias"), "w") as f:
                f.write("pci 8086 10d3 e1000e\npci * * 010802 ffffff nvme\nfs f2fs f2fs\nof x,y sdx\n"
                        "char 10 229 e1000e\ndevnode fuse 10 229 0666\n")
            with open(os.path.join(d_, "modules.softdep"), "w") as f:
                f.write("iwlwifi: wifi_stack\nacpi_thermal: thermal\nsdx: helper_a\nhelper_a: helper_b\n")
        with open(os.path.join(ini, "modules.load"), "w") as f:
            f.write("virtio_blk\nnvme\nusb_storage\nsdx\n")
        apply(ini, root, names, boot, ["kmodtest"], [])
        got = sorted(os.listdir(ini))
        want = sorted([n + ".kmod" for n in ["virtio_blk", "nvme", "usb_storage", "sdx", "f2fs", "helper_a", "helper_b", "kmodtest"]]
                      + ["modules.alias", "modules.softdep", "modules.dep", "modules.load", "modules.root"])
        assert got == want, got
        assert read(os.path.join(ini, "modules.alias")) == \
            "pci * * 010802 ffffff nvme\nfs f2fs f2fs\nof x,y sdx\ndevnode fuse 10 229 0666\n"
        assert read(os.path.join(ini, "modules.softdep")) == "sdx: helper_a\nhelper_a: helper_b\n"
        assert read(os.path.join(ini, "modules.root")).split() == ["acpi_thermal", "e1000e", "iwlwifi", "loop_a", "loop_b", "thermal", "wifi_stack"]
        assert len(os.listdir(root)) == len(names) + 1 + 3 and "e1000e.kmod:" in read(os.path.join(root, "modules.dep"))
        assert not os.path.exists(os.path.join(root, "modules.root"))
        # everything in the initrd: no modules.root, so the kernel asks for nothing again
        apply(ini, root, ["nvme"], boot, [], [])
        assert not os.path.exists(os.path.join(ini, "modules.root"))
        # a module of the initrd whose file is missing
        os.remove(os.path.join(ini, "nvme.kmod"))
        try:
            apply(ini, root, names, boot, [], [])
            raise AssertionError("a missing file was accepted")
        except SystemExit as e:
            assert "nvme.kmod" in str(e)
        bl = os.path.join(t, "BOOT")
        with open(bl, "w") as f:
            f.write("# c\nvirtio_blk\nnvme  # first\nahci optional\n\nvirtio-gpu console\n")
        assert boot_list(bl) == [("virtio_blk", []), ("nvme", []), ("ahci", ["optional"]), ("virtio_gpu", ["console"])]
        assert boot_names(bl, "x86_64", False) == ["virtio_blk", "nvme", "ahci", "virtio_gpu"]
        assert boot_names(bl, "aarch64", True) == ["virtio_blk", "nvme", "ahci", "virtio_gpu"]
        assert boot_names(bl, "x86_64", True) == ["virtio_blk", "nvme", "ahci"]
        with open(bl, "w") as f:
            f.write("nvme sometimes\n")
        try:
            boot_list(bl)
            raise AssertionError("an unknown word was accepted")
        except SystemExit as e:
            assert "sometimes" in str(e)
    print("split selftest: ok")


def main():
    a = sys.argv[1:]
    if a == ["selftest"]:
        return selftest()
    if len(a) in (3, 4) and a[0] == "boot" and a[2] in ("y", "n"):
        print(" ".join(boot_names(a[3] if len(a) == 4 else boot_file(), a[1], a[2] == "y")))
        return
    if len(a) < 3 or a[0] != "apply":
        sys.exit(__doc__)
    opt = {"--names": "", "--boot": "", "--load": "", "--extra": ""}
    i = 3
    while i < len(a):
        if a[i] not in opt or i + 1 >= len(a):
            sys.exit(__doc__)
        opt[a[i]] = a[i + 1]
        i += 2
    apply(a[1], a[2], opt["--names"].split(), opt["--boot"].split(), opt["--load"].split(), opt["--extra"].split())


if __name__ == "__main__":
    main()
