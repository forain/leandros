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
SECTIONS = {".text": BASE, ".rodata": BASE + 0x10000, ".data": BASE + 0x20000, ".bss": BASE + 0x30000}

def elf(path, syms):
    """syms: [(name, section, offset, size)]; size 0 is a mark."""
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
        heads.append(struct.pack("<IIQQQQIIQQ", at[n], 1, 2, a, 0, 0, 0, 0, 1, 0))
    heads.append(struct.pack("<IIQQQQIIQQ", at[".symtab"], 2, 0, 0, 64, len(table), len(SECTIONS) + 2, 0, 8, 24))
    heads.append(struct.pack("<IIQQQQIIQQ", at[".strtab"], 3, 0, 0, 64 + len(table), len(strtab), 0, 0, 1, 0))
    heads.append(struct.pack("<IIQQQQIIQQ", 0, 3, 0, 0, 64 + len(table) + len(strtab), len(shstr), 0, 0, 1, 0))
    top = b"\x7fELF\x02\x01\x01" + b"\0" * 9 + struct.pack("<HHIQQQIHHHHHH", 2, 62, 1, 0, 0, 64 + len(body), 0, 64, 0, 0, 64,
                                                          len(heads), len(heads) - 1)
    with open(path, "wb") as f:
        f.write(top + body + b"".join(heads))
    return path

try:
    asm = ("__uaccess_ld_fault", ".text", 0x100, 0)
    base = elf(f"{tmp}/base", [asm, ("a", ".text", 0x200, 0x40), ("grown", ".text", 0x240, 0x100), ("c", ".text", 0x340, 0x40),
                               ("gone", ".text", 0x380, 0x40), ("str.7", ".data", 0, 8), ("lock", ".bss", 0x40, 8)])
    head = elf(f"{tmp}/head", [asm, ("a", ".text", 0x200, 0x40), ("new", ".text", 0x240, 0x40), ("grown", ".text", 0x280, 0x80),
                               ("c", ".text", 0x300, 0x40), ("str.9", ".data", 0x80, 8), ("lock", ".bss", 0x80, 8)])
    for arch in ("x86_64", "aarch64"):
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
        check(f"{arch}: functions lie where the head has them", (at.get("a"), at.get("c")) == (t + 0x200, t + 0x300), at)
        check(f"{arch}: one longer than its gap, or without a twin, is left to the linker", not {"grown", "gone"} & set(at), at)
        check(f"{arch}: data too, numbered names by their order", (at.get("str.7"), at.get("lock")) == (d + 0x80, b + 0x80), at)
        rest = [text.count(f"*({s} {s}.*)") for s in (".text", ".data", ".bss")]
        check(f"{arch}: what has no address is still linked", rest == [1, 1, 1], rest)
        lines = lambda x: {l.strip() for l in x.splitlines()}
        check(f"{arch}: nothing of the original is lost", lines(original) <= lines(text), lines(original) - lines(text))
        r = subprocess.run([sys.executable, TOOL, arch, base, head, tree], capture_output=True, text=True, errors="replace")
        check(f"{arch}: a script that was rewritten already is refused", r.returncode == 1 and open(ld).read() == text, r.stdout)
    r = subprocess.run([sys.executable, TOOL, "--check", base, head, head], capture_output=True, text=True, errors="replace")
    check("--check counts", "base: 1 of 3 " in r.stdout and "control: 4 of 4 " in r.stdout, r.stdout + r.stderr)
    stripped = elf(f"{tmp}/stripped", [])
    r = subprocess.run([sys.executable, TOOL, "x86_64", stripped, head, f"{tmp}/x86_64"], capture_output=True, text=True, errors="replace")
    check("a stripped kernel is an error, not an empty control", r.returncode == 1 and "stripped" in r.stderr, r.stderr)
finally:
    shutil.rmtree(tmp, ignore_errors=True)
print("speedcontroltest:", "PASS" if not fails else f"FAIL ({fails})")
sys.exit(1 if fails else 0)
