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

# The data sections move up by whole 2 MiB each: the control's .text can be a little longer than the head's.
STEP = 0x200000
MARK = "Speed-test control"
KINDS = {".text": "t", ".data": "d", ".bss": "b"}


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
        by_index = []
        for h in heads:
            name = text(names_at, h[0])
            by_index.append(name)
            if h[2] & 2:  # SHF_ALLOC
                self.sections[name] = h[3]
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
    both kernels have equally many."""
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
    return out


def placed(base, head, pairs, kind, lowest):
    """[(address, name)] of what can lie where the head has it, and how much cannot: it is longer than the head's gap."""
    want = sorted((head[w][0], base[s][1], s) for s, w in pairs.items()
                  if base[s][2] == kind and head[w][2] == kind and head[w][0] >= lowest)
    out, end, no_room = [], 0, 0
    for i, (at, size, name) in enumerate(want):
        after = want[i + 1][0] if i + 1 < len(want) else None
        if at < end or (after is not None and after != at and at + size > after):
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
    lowest = {k: head.sections[s] for s, k in KINDS.items()}
    first = ""
    if arch == "x86_64":
        # Assembly with section names of its own stays in front; the last of it ends with this symbol.
        last = "__uaccess_ld_fault"
        if last not in head.marks:
            raise ValueError(f"the head's kernel has no {last}: this script must learn its new layout")
        lowest["t"] = head.marks[last]
        first = "*(.text .text.msrsafe .text.pm_s3 .text.kexec_purgatory_x86 .text.uaccess)\n        "
    out, told = original, []
    for sec, up in ((".text", 0), (".data", 2 * STEP), (".bss", 3 * STEP)):
        kind = KINDS[sec]
        rest = f"*({sec} {sec}.*)"
        if out.count(rest) != 1:
            raise ValueError(f"the linker script has {rest} {out.count(rest)} times, not once")
        syms, no_room = placed(base.symbols, head.symbols, pairs, kind, lowest[kind])
        lines = []
        for at, s in syms:
            cold = f" .text.unlikely.{s}" if kind == "t" and arch == "x86_64" else ""
            lines.append(f"        . = 0x{at + up:x}; *({sec}.{s}{cold})")
        total = sum(1 for v in base.symbols.values() if v[2] == kind)
        told.append(f"{sec}: {len(syms)} of {total} placed, {no_room} do not fit")
        lead = first if kind == "t" else ""
        out = out.replace(rest, lead + "\n".join(lines).lstrip() + "\n        " + rest)
    for sec, up in ((".rodata", STEP), (".data", 2 * STEP), (".bss", 3 * STEP)):
        start = f"    {sec} : AT("
        if out.count(start) != 1:
            raise ValueError(f"the linker script has {start.strip()!r} {out.count(start)} times, not once")
        out = out.replace(start, f"    . = 0x{head.sections[sec] + up:x};\n{start}")
    note = f"/* {MARK}: the base with every function at the head's address. Never merge. */\n"
    return note + out, told


def check(base, head, control):
    """Functions of the head that the base and the control have at the head's address."""
    out = []
    for name, k in (("base", base), ("control", control)):
        both = [s for s, v in k.symbols.items() if v[2] == "t" and head.symbols.get(s, (0, 0, ""))[2] == "t"]
        same = sum(1 for s in both if k.symbols[s][0] == head.symbols[s][0])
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
