#!/usr/bin/env python3
"""speedcontroltest - scripts/speed-control.py puts the base's code at the head's addresses (host-only, no boot).

The kernels are small ELF files made here; the linker scripts are the real ones of this tree, so that a change to them that
the tool does not know fails here and not in a speed test. Usage: speedcontroltest.py [arch] (ignored)
"""
import importlib.util, os, re, shutil, struct, subprocess, sys, tempfile
HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
TOOL = os.path.join(ROOT, "scripts", "speed-control.py")
spec = importlib.util.spec_from_file_location("speed_control", TOOL)
sc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sc)
tmp = tempfile.mkdtemp(prefix="speedcontroltest-")

fails = 0
def check(name, ok, info=""):
    global fails
    print(("PASS " if ok else "FAIL ") + name + ("" if ok else f" {info}"))
    fails += not ok

BASE = 0xffffffff80100000
ALL = SECTIONS = {".text": BASE, ".rodata": BASE + 0x10000, ".data": BASE + 0x20000, ".bss": BASE + 0x30000}

def elf(path, syms, text=0x1000, sizes={}):
    """syms: [(name, section, offset, size)]; size 0 is a mark. sizes: of sections; one that is bigger moves those behind it."""
    SECTIONS, up = {}, 0
    for n, a in ALL.items():
        SECTIONS[n] = a + up
        up += sizes.get(n, 0)
    names = list(SECTIONS) + [".symtab", ".strtab"]
    shstr, at = b"\0", {}
    for n in names:
        at[n] = len(shstr)
        shstr += n.encode() + b"\0"
    strtab, table = b"\0", b"\0" * 24
    for name, sec, off, size in syms:
        kind = 2 if sec == ".text" else 1
        table += struct.pack("<IBBHQQ", len(strtab), (1 << 4) | (kind if size else 0), 0, 1 + list(SECTIONS).index(sec),
                             SECTIONS[sec] + off, size)
        strtab += name.encode() + b"\0"
    body = table + strtab + shstr
    heads = [struct.pack("<IIQQQQIIQQ", *[0] * 10)]
    for n, a in SECTIONS.items():
        heads.append(struct.pack("<IIQQQQIIQQ", at[n], 1, 2, a, 0, text if n == ".text" else sizes.get(n, 0x1000), 0, 0, 1, 0))
    heads.append(struct.pack("<IIQQQQIIQQ", at[".symtab"], 2, 0, 0, 64, len(table), len(SECTIONS) + 2, 0, 8, 24))
    heads.append(struct.pack("<IIQQQQIIQQ", at[".strtab"], 3, 0, 0, 64 + len(table), len(strtab), 0, 0, 1, 0))
    heads.append(struct.pack("<IIQQQQIIQQ", 0, 3, 0, 0, 64 + len(table) + len(strtab), len(shstr), 0, 0, 1, 0))
    top = b"\x7fELF\x02\x01\x01" + b"\0" * 9 + struct.pack("<HHIQQQIHHHHHH", 2, 62, 1, 0, 0, 64 + len(body), 0, 64, 0, 0, 64,
                                                          len(heads), len(heads) - 1)
    with open(path, "wb") as f:
        f.write(top + body + b"".join(heads))
    return path

try:
    # Names: _R... is a Rust function (linkers/hot-order.txt names only such), anything else is assembly.
    a, grown, c, gone, new, hot, hot2 = ("_RNvC1k1a", "_RNvC1k5grown", "_RNvC1k1c", "_RNvC1k4gone", "_RNvC1k3new",
                                         "_RNvC1k3hot", "_RNvC1k4hot2")
    for arch in ("x86_64", "aarch64"):
        # The layout of a kernel: start-up, the hot functions, the assembly, all other functions.
        anchor, block = sc.ASM[arch]
        asm = [("_start", ".text", 0, 0), ("first_stub", ".text", 0xc0, 0), (anchor, ".text", 0x100, 0)]
        base = elf(f"{tmp}/base", asm + [(hot, ".text", 0x40, 0x40), (hot2, ".text", 0x80, 0x40), (a, ".text", 0x200, 0x40),
                                        (grown, ".text", 0x240, 0x100), (c, ".text", 0x340, 0x40), (gone, ".text", 0x380, 0x40),
                                        ("str.7", ".data", 0, 8), ("lock", ".bss", 0x40, 8)])
        head = elf(f"{tmp}/head", asm + [(hot2, ".text", 0x40, 0x40), (hot, ".text", 0x80, 0x40), (a, ".text", 0x200, 0x40),
                                        (new, ".text", 0x240, 0x40), (grown, ".text", 0x280, 0x80), (c, ".text", 0x300, 0x40),
                                        ("str.9", ".data", 0x80, 8), ("lock", ".bss", 0x80, 8)])
        tree = f"{tmp}/{arch}"
        os.makedirs(f"{tree}/linkers")
        ld = f"{tree}/linkers/{arch}.ld"
        shutil.copy(f"{ROOT}/linkers/{arch}.ld", ld)
        original = open(ld).read()
        r = subprocess.run([sys.executable, TOOL, arch, base, head, tree], capture_output=True, text=True, errors="replace")
        check(f"{arch}: the linker script of this tree is understood", r.returncode == 0, r.stderr)
        text = open(ld).read()
        at = {m[2]: int(m[1], 16) for m in re.finditer(r"\. = 0x([0-9a-f]+); \*\(\.\w+\.([\w.]+?)(?: [^)]*)?\)", text)}
        t, d, b = SECTIONS[".text"], SECTIONS[".data"] + 2 * sc.STEP, SECTIONS[".bss"] + 3 * sc.STEP
        check(f"{arch}: functions lie where the head has them", (at.get(a), at.get(c)) == (t + 0x200, t + 0x300), at)
        check(f"{arch}: the hot ones in front of the assembly too", (at.get(hot2), at.get(hot)) == (t + 0x40, t + 0x80), at)
        where = [text.find(f".text.{hot} "), text.find(f". = 0x{t + 0xc0:x};\n        {block}"), text.find(f".text.{a} ")]
        check(f"{arch}: the assembly lies where the head has it, between them", -1 < where[0] < where[1] < where[2], where)
        check(f"{arch}: a rarely run function is found by its other section name", f".text.unlikely.{a})" in text)
        check(f"{arch}: one longer than its gap, or without a twin, is left to the linker", not {grown, gone} & set(at), at)
        check(f"{arch}: data too, numbered names by their order", (at.get("str.7"), at.get("lock")) == (d + 0x80, b + 0x80), at)
        rest = [text.count(f"*({s} {s}.*)") for s in (".text", ".data", ".bss")]
        check(f"{arch}: what has no address is still linked", rest == [1, 1, 1], rest)
        lines = lambda x: {l.strip() for l in x.splitlines()}
        check(f"{arch}: nothing of the original is lost", lines(original) <= lines(text), lines(original) - lines(text))
        r = subprocess.run([sys.executable, TOOL, arch, base, head, tree], capture_output=True, text=True, errors="replace")
        check(f"{arch}: a script that was rewritten already is refused", r.returncode == 1 and open(ld).read() == text, r.stdout)

        # More code without an address than 2 MiB holds (a kernel built for speed): .rodata and the data move further.
        big = 3 << 20
        base = elf(f"{tmp}/big", asm + [(a, ".text", 0x200, 0x40), (gone, ".text", 0x240, big)], text=0x240 + big)
        small = elf(f"{tmp}/small", asm + [(a, ".text", 0x200, 0x40)], text=0x240)
        out, told = sc.script(arch, original, sc.Kernel(base), sc.Kernel(small))
        moved = {s: int(m[1], 16) - SECTIONS[s]
                 for s in (".rodata", ".data", ".bss") for m in [re.search(rf"\. = 0x([0-9a-f]+);\n    \{s} : AT", out)]}
        check(f"{arch}: what follows the code lies behind all of it", SECTIONS[".rodata"] + moved[".rodata"] > t + 0x240 + big,
              (moved, told))
        check(f"{arch}: by whole large pages, one more for each section behind", moved[".rodata"] % sc.STEP == 0
              and [moved[s] - moved[".rodata"] for s in (".data", ".bss")] == [sc.STEP, 2 * sc.STEP], moved)

        # The same for data that has no address in the head.
        base = elf(f"{tmp}/bigdata", asm + [(a, ".text", 0x200, 0x40), ("table", ".data", 0, 8)], sizes={".data": big})
        small = elf(f"{tmp}/smalldata", asm + [(a, ".text", 0x200, 0x40), ("table", ".data", 0x40, 8)])
        out, told = sc.script(arch, original, sc.Kernel(base), sc.Kernel(small))
        start = {s: int(m[1], 16) for s in (".data", ".bss") for m in [re.search(rf"\. = 0x([0-9a-f]+);\n    \{s} : AT", out)]}
        check(f"{arch}: .bss lies behind all of a bigger .data", start[".bss"] > start[".data"] + big, (start, told))

        lost = elf(f"{tmp}/lost", [(a, ".text", 0x200, 0x40)])
        r = subprocess.run([sys.executable, TOOL, arch, lost, lost, tree], capture_output=True, text=True, errors="replace")
        open(ld, "w").write(original)
        r = subprocess.run([sys.executable, TOOL, arch, lost, lost, tree], capture_output=True, text=True, errors="replace")
        check(f"{arch}: a kernel with another layout is refused and named", r.returncode == 1 and anchor in r.stderr
              and open(ld).read() == original, r.stderr)

    # An impl block added in front renumbers the ones behind it.
    was, now = "_RNvMsi_NtC1k5serveNtB5_5Serve6handle", "_RNvMsj_NtC1k5serveNtB5_5Serve6handle"
    other, third = "_RNvMs0_NtC1k4roomNtB5_4Room4take", "_RNvMs1_NtC1k4roomNtB5_4Room4take"
    pairs = sc.twins({was: 0, other: 0, third: 0}, {now: 0, "_RNvMs2_NtC1k4roomNtB5_4Room4take": 0})
    check("a method whose impl block has another number is the same one, where only one can be meant", pairs == {was: now}, pairs)

    # Other compiler options change the hash of every crate, also inside a name; two versions of a crate stay apart.
    was, now = "_RNvXs_NtCsaB1_4mainNtB4_1TNtCs9z_4core5Clone5clone", "_RNvXs_NtCsq7_4mainNtB4_1TNtCsk_4core5Clone5clone"
    pairs = sc.twins({was: 0, "_RNvCsa1_3dep1f": 0, "_RNvCsa2_3dep1f": 0}, {now: 0, "_RNvCsb1_3dep1f": 0, "_RNvCsb2_3dep1f": 0})
    check("a function of a crate with another hash is the same one, where only one can be meant", pairs == {was: now}, pairs)

    base = elf(f"{tmp}/base", [("__uaccess_ld_fault", ".text", 0x100, 0), (a, ".text", 0x200, 0x40), (grown, ".text", 0x240, 0x100),
                               (c, ".text", 0x340, 0x40)])
    head = elf(f"{tmp}/head", [("__uaccess_ld_fault", ".text", 0x100, 0), (a, ".text", 0x200, 0x40), (grown, ".text", 0x280, 0x80),
                               (c, ".text", 0x300, 0x40)])
    r = subprocess.run([sys.executable, TOOL, "--check", base, head, head], capture_output=True, text=True, errors="replace")
    check("--check counts", "base: 1 of 3 " in r.stdout and "control: 3 of 3 " in r.stdout, r.stdout + r.stderr)
    stripped = elf(f"{tmp}/stripped", [])
    r = subprocess.run([sys.executable, TOOL, "x86_64", stripped, head, f"{tmp}/x86_64"], capture_output=True, text=True, errors="replace")
    check("a stripped kernel is an error, not an empty control", r.returncode == 1 and "stripped" in r.stderr, r.stderr)
finally:
    shutil.rmtree(tmp, ignore_errors=True)
print("speedcontroltest:", "PASS" if not fails else f"FAIL ({fails})")
sys.exit(1 if fails else 0)
