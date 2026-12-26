#!/usr/bin/env python3
"""Speed-test control: link a kernel's code at the addresses another kernel gives it.

A change moves the functions behind it, and a loop that now lies across a cache or fetch line can be some percent slower or
faster although nobody touched it. The control tells the two apart: it is the BASE's code with every function and named data
object at the address the HEAD's kernel gives it. What head and base differ in but head and control do not comes from where the
code lies, not from what it does.

  speed-control.py <arch> <base kernel> <head kernel> <tree>
      rewrites linkers/<arch>.ld of <tree>, a checkout of the base. Build that tree as usual to get the control.
      The kernels are the unstripped ELF files of target/final-<arch>/kernel.
  speed-control.py --check <base kernel> <head kernel> <control kernel>
      how much of the control lies where it should.

Symbol names contain a hash that depends on the compiler's host: all three must be built on the same kind of host.
Only the standard kernel is placed. The direct-boot kernel has a linker script of its own and stays the base's.
"""
import os
import re
import struct
import sys
from collections import defaultdict

# .rodata, .data and .bss move up by whole multiples of 2 MiB: the control's .text is longer than the head's by what has no
# address in the head's kernel, and a move of whole large pages leaves cache sets and page offsets as they are.
STEP = 0x200000
SLACK = 0x10000  # for alignment holes between the functions that the linker places itself
MARK = "Speed-test control"
KINDS = {".text": "t", ".data": "d", ".bss": "b"}
# Per architecture: a symbol of the kernel's assembly, and the linker's description of the sections the assembly lies in.
# The functions of linkers/hot-order.txt lie in front of that block, all other functions behind it.
ASM = {"x86_64": ("__uaccess_ld_fault", "*(.text .text.msrsafe .text.pm_s3 .text.kexec_purgatory_x86 .text.uaccess)"),
       "aarch64": ("__exception_vectors", "*(.text .text.el2stub .text.kexec_purgatory .text.uaccess)")}


class Kernel:
    """Sections and named, sized symbols of a 64-bit little-endian ELF file."""

    def __init__(self, path):
        with open(path, "rb") as f:
            self.raw = raw = f.read()
        if raw[:6] != b"\x7fELF\x02\x01":
            raise ValueError(f"{path}: not a 64-bit little-endian ELF file")
        shoff = struct.unpack_from("<Q", raw, 0x28)[0]
        entsize, count, names_at = struct.unpack_from("<HHH", raw, 0x3A)
        heads = [struct.unpack_from("<IIQQQQIIQQ", raw, shoff + i * entsize) for i in range(count)]
        text = lambda table, at: raw[heads[table][4] + at:raw.index(b"\0", heads[table][4] + at)].decode()
        self.sections = {}  # name -> address
        self.ends = {}  # name -> the address behind it
        by_index = []
        for h in heads:
            name = text(names_at, h[0])
            by_index.append(name)
            if h[2] & 2:  # SHF_ALLOC
                self.sections[name] = h[3]
                self.ends[name] = h[3] + h[5]
        self.symbols = {}  # name -> (address, size, kind)
        self.marks = {}  # every defined name -> address, sized or not
        for h in heads:
            if h[1] != 2:  # SHT_SYMTAB
                continue
            found = []
            for at in range(h[4], h[4] + h[5], 24):
                name, info, _, shndx, value, size = struct.unpack_from("<IBBHQQ", raw, at)
                if not name or not 0 < shndx < count:
                    continue
                name = text(h[6], name)
                self.marks[name] = value
                kind = KINDS.get(by_index[shndx])
                if size and kind and info & 15 in (1, 2):  # an object or a function
                    found.append((value, name, size, kind))
            for value, name, size, kind in sorted(found):
                self.symbols[name] = (value, size, kind)
        if not self.symbols:
            raise ValueError(f"{path}: no symbols, it is stripped")


def twins(base, head):
    """Name in the base -> name in the head. Names like foo.123 are numbered per build: those are matched by their order when
    both kernels have equally many. What is left is matched where only one of either kernel can be meant: without the hash of
    each crate, which changes with the compiler options and with every crate it depends on, then also without the number of an
    `impl` block (Msi_, Msj_), which changes where one is added before it."""
    plain = lambda s: re.sub(r"\.\d+$", "", s)
    ours, theirs = defaultdict(list), defaultdict(list)
    for s in base:
        ours[plain(s)].append(s)
    for s in head:
        theirs[plain(s)].append(s)
    out = {}
    for name, all_ours in ours.items():
        same = len(all_ours) == len(theirs[name])
        for i, s in enumerate(all_ours):
            if s in head:
                out[s] = s
            elif same:
                out[s] = theirs[name][i]
    no_hash = lambda s: re.sub(r"Cs[0-9A-Za-z]*_(?=\d)", "C", plain(s))
    no_block = lambda s: re.sub(r"([MX])s[0-9A-Za-z]*_", r"\1", no_hash(s))
    for loose in (no_hash, no_block):
        ours, theirs = defaultdict(list), defaultdict(list)
        taken = set(out.values())
        for s in base:
            if s.startswith("_R") and s not in out:
                ours[loose(s)].append(s)
        for s in head:
            if s.startswith("_R") and s not in taken:
                theirs[loose(s)].append(s)
        for name, all_ours in ours.items():
            if len(all_ours) == 1 and len(theirs.get(name, ())) == 1:
                out[all_ours[0]] = theirs[name][0]
    return out


def assembly(kernel, anchor):
    """(start, end) of the kernel's assembly in .text. The start is None when no Rust function lies in front of it."""
    if anchor not in kernel.marks:
        raise ValueError(f"the kernel has no {anchor}: this script must learn its new layout")
    low, high = kernel.sections[".text"], kernel.ends[".text"]
    at = kernel.marks[anchor]
    # ARM's mapping symbols ($x, $d) say nothing about who wrote what follows them
    rust = sorted(a for n, a in kernel.marks.items() if n.startswith("_R") and low <= a < high)
    asm = sorted(a for n, a in kernel.marks.items() if not n.startswith(("_R", "$")) and low <= a < high)
    before = max((a for a in rust if a < at), default=None)
    start = None if before is None else min(a for a in asm if a > before)
    return start, min((a for a in rust if a > at), default=high)


def placed(base, head, pairs, kind, lowest, highest=1 << 64):
    """[(address, name)] of what can lie where the head has it, and how much cannot: it is longer than the head's gap."""
    want = sorted((head[w][0], base[s][1], s) for s, w in pairs.items()
                  if base[s][2] == kind and head[w][2] == kind and lowest <= head[w][0] < highest)
    out, end, no_room = [], 0, 0
    for i, (at, size, name) in enumerate(want):
        after = want[i + 1][0] if i + 1 < len(want) else None
        if at < end or at + size > highest or (after is not None and after != at and at + size > after):
            no_room += 1
            continue
        out.append((at, name))
        end = at + size
    return out, no_room


def script(arch, original, base, head):
    """The base's linker script with an address for each symbol, and one line of numbers per section."""
    if MARK in original:
        raise ValueError("this linker script is a control's already")
    pairs = twins(base.symbols, head.symbols)
    anchor, block = ASM[arch]
    head_start, head_end = assembly(head, anchor)
    totals = {k: sum(1 for v in base.symbols.values() if v[2] == k) for k in KINDS.values()}

    # Functions. In front of the assembly lie the hot ones (where the head has any there), behind it the others.
    hot, hot_no_room, asm_len = [], 0, 0
    if head_start is not None:
        base_start, base_end = assembly(base, anchor)
        asm_len = base_end - base_start if base_start is not None else head_end - head_start
        rust = {s: v for s, v in base.symbols.items() if s.startswith("_R")}
        theirs = {s: w for s, w in pairs.items() if s in rust}
        hot, hot_no_room = placed(rust, head.symbols, theirs, "t", head.sections[".text"], head_start)
        lowest = max(head_end, head_start + asm_len)
    elif arch == "x86_64":
        lowest = head.marks[anchor]
    else:
        lowest = head.sections[".text"]
    done = {s for _, s in hot}
    rest_pairs = {s: w for s, w in pairs.items() if s not in done}
    above, no_room = placed(base.symbols, head.symbols, rest_pairs, "t", lowest)

    def lines(syms, sec, up):
        out = []
        for at, s in syms:
            cold = f" .text.unlikely.{s}" if sec == ".text" else ""
            out.append(f". = 0x{at + up:x}; *({sec}.{s}{cold})")
        return out

    # What has no address follows the last placed function; .rodata and the data must lie behind all of it.
    size_of = lambda syms: sum((base.symbols[s][1] + 63) & ~63 for _, s in syms)
    left = base.ends[".text"] - base.sections[".text"] - asm_len - size_of(hot) - size_of(above)
    top = max([head.ends[".text"]] + [at + base.symbols[s][1] for at, s in above])
    moves = max(1, -(-(top + left + SLACK - head.sections[".rodata"]) // STEP))

    text = lines(hot, ".text", 0)
    if head_start is not None:
        text += [f". = 0x{head_start:x};", block]
    elif arch == "x86_64":
        text.append(block)
    text += lines(above, ".text", 0)
    # The same for the data: each section starts behind all of the one before, what has no address there included.
    data, data_bad = placed(base.symbols, head.symbols, pairs, "d", head.sections[".data"])
    bss, bss_bad = placed(base.symbols, head.symbols, pairs, "b", head.sections[".bss"])
    behind = lambda end, sec, up: max(up + STEP, -(-(end + SLACK - head.sections[sec]) // STEP) * STEP)
    ro_up = moves * STEP
    data_up = behind(head.sections[".rodata"] + ro_up + base.sections[".data"] - base.sections[".rodata"], ".data", ro_up)
    left = base.sections[".bss"] - base.sections[".data"] - sum(base.symbols[s][1] for _, s in data)
    top = max([head.sections[".data"]] + [at + base.symbols[s][1] for at, s in data])
    bss_up = behind(top + data_up + left, ".bss", data_up)
    out, told = original, []
    for sec, up in ((".text", 0), (".data", data_up), (".bss", bss_up)):
        kind = KINDS[sec]
        rest = f"*({sec} {sec}.*)"
        if out.count(rest) != 1:
            raise ValueError(f"the linker script has {rest} {out.count(rest)} times, not once")
        if kind == "t":
            body, count, bad = text, len(hot) + len(above), hot_no_room + no_room
        else:
            syms, bad = (data, data_bad) if kind == "d" else (bss, bss_bad)
            body, count = lines(syms, sec, up), len(syms)
        told.append(f"{sec}: {count} of {totals[kind]} placed, {bad} do not fit")
        out = out.replace(rest, "\n        ".join(body + [rest]))
    for sec, up in ((".rodata", ro_up), (".data", data_up), (".bss", bss_up)):
        start = f"    {sec} : AT("
        if out.count(start) != 1:
            raise ValueError(f"the linker script has {start.strip()!r} {out.count(start)} times, not once")
        out = out.replace(start, f"    . = 0x{head.sections[sec] + up:x};\n{start}")
    told.insert(0, f"{len(hot)} hot functions in front of the assembly; the data lies {moves * 2} MiB up")
    note = f"/* {MARK}: the base with every function at the head's address. Never merge. */\n"
    return note + out, told


def check(base, head, control):
    """Functions of the head that the base and the control have at the head's address."""
    out = []
    for name, k in (("base", base), ("control", control)):
        both = [(s, w) for s, w in twins(k.symbols, head.symbols).items() if k.symbols[s][2] == head.symbols[w][2] == "t"]
        same = sum(1 for s, w in both if k.symbols[s][0] == head.symbols[w][0])
        out.append((name, same, len(both)))
    return out


def main(args):
    try:
        if len(args) == 4 and args[0] == "--check":
            for name, same, all_ in check(*(Kernel(p) for p in args[1:])):
                print(f"{name}: {same} of {all_} common functions at the head's address")
            return 0
        if len(args) != 4 or args[0] not in ("x86_64", "aarch64"):
            print(__doc__, file=sys.stderr)
            return 2
        arch, base, head, tree = args
        path = os.path.join(tree, "linkers", f"{arch}.ld")
        with open(path) as f:
            original = f.read()
        text, told = script(arch, original, Kernel(base), Kernel(head))
        with open(path + ".new", "w") as f:
            f.write(text)
        os.replace(path + ".new", path)
        print("\n".join(told))
        return 0
    except (OSError, ValueError, KeyError) as e:
        print(f"speed-control: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
