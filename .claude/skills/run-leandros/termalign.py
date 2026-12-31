#!/usr/bin/env python3
"""termalign.py: do the glyphs that `btm` draws keep the columns straight in a terminal? Judged from two pictures.

SCRIPT, a shell script for the guest, prints one row per glyph kind (letters, braille, box drawing, blocks, arrows). Each row
is a bar, CELLS glyphs and a bar. A glyph that is drawn wider or narrower than its cell moves the right bar of its row.
The script draws the bars magenta (argument m) or green (argument g) and waits (second argument, seconds); only pixels that are magenta in the first picture and
green in the second are bars, so wallpaper, theme and text colours do not matter.

  termalign.py MAGENTA.ppm GREEN.ppm    judge two pictures (exit 0: straight)
  termalign.py selftest                 judge made pictures: straight, one row moved, one bar painted over, no bars
  termalign.py script                   print the guest script
"""
import sys

CELLS = 24
ROWS = ["MiW0", "\u28ff\u2801\u2847\u28b8", "\u2500\u253c\u251c\u2524", "\u250c\u2510\u2514\u2518",
        "\u256d\u256e\u2570\u256f", "\u2588\u2584\u2591\u2581", "\u25b2\u25bc\u2190\u2192", "MiW0"]


def script():
    out = ["case $1 in m) c='255;0;255' ;; *) c='0;200;0' ;; esac",
           "b=\"$(printf '\\033[38;2;%sm' \"$c\")\u2502$(printf '\\033[0m')\"", "printf '\\033[2J\\033[H'"]
    out += [f"echo \"${{b}}{(r * CELLS)[:CELLS]}${{b}}\"" for r in ROWS]
    return "\n".join(out + ["sleep \"${2:-1}\"", ""])


def read_ppm(path):
    d = open(path, "rb").read()
    f, i = [], 0
    while len(f) < 4:
        while d[i:i + 1].isspace():
            i += 1
        if d[i:i + 1] == b"#":
            i = d.index(b"\n", i)
            continue
        j = i
        while not d[j:j + 1].isspace():
            j += 1
        f.append(d[i:j])
        i = j
    w, h = int(f[1]), int(f[2])
    px = d[i + 1:]
    if f[0] != b"P6" or f[3] != b"255" or len(px) < w * h * 3:
        raise ValueError(f"{path}: not a whole 8-bit P6 picture")
    return w, h, px


def judge(a, b):
    """(ok, text) for the magenta and the green picture, each (w, h, rgb)."""
    w, h, pa = a
    if (w, h) != b[:2]:
        return False, "the two pictures differ in size"
    pb = b[2]
    cols = {}
    for y in range(h):
        for x in range(w):
            i = (y * w + x) * 3
            if pa[i] > pa[i + 1] + 60 and pa[i + 2] > pa[i + 1] + 60 and pb[i + 1] > pb[i] + 60 and pb[i + 1] > pb[i + 2] + 60:
                cols.setdefault(x, set()).add(y)
    if not cols:
        return False, "no bars in the pictures"
    groups = []
    for x in sorted(cols):
        if groups and x - groups[-1][-1] <= 1:
            groups[-1].append(x)
        else:
            groups.append([x])
    where = " ".join(f"{g[0]}..{g[-1]}" for g in groups[:12])
    if len(groups) != 2:
        return False, f"{len(groups)} columns of bars instead of 2: x {where}"
    left, right = groups
    cell = (right[0] - left[0]) / (CELLS + 1)
    if len(right) > len(left) + 1:
        return False, f"right bars moved by up to {len(right) - len(left)} pixels, cell {cell:.1f}: x {where}"
    ln, rn = (len(set().union(*(cols[x] for x in g))) for g in groups)
    if abs(ln - rn) > max(2, ln // 50):
        return False, f"bars differ in height: left {ln}, right {rn} pixels"
    # every row must have its bar: with one row missing on both sides the heights would still agree
    ys = sorted(set().union(*(cols[x] for x in left)))
    gap = max([q - p for p, q in zip(ys, ys[1:])] or [0])
    if cell < 3 or ln < cell * len(ROWS) or gap > 2 * cell:
        return False, f"bars incomplete: {ln} pixels high, largest gap {gap}, cell {cell:.1f}"
    return True, f"both bars straight: x {where}, {ln} pixels high, cell {cell:.1f}"


def made(colour, move=0, cover=False, bars=True):
    """A picture with 8 x 16 cells and a magenta patch that is not a bar."""
    w, h = 320, 200
    p = bytearray(b"\x20\x20\x30" * (w * h))

    def put(x, y, c):
        p[(y * w + x) * 3:(y * w + x) * 3 + 3] = bytes(c)
    for y in range(5):
        for x in range(9):
            put(300 + x, y, (255, 0, 255))
    for r in range(len(ROWS) if bars else 0):
        for y in range(16):
            for x in (10, 11):
                put(x, 20 + r * 16 + y, colour)
                if not (cover and r == 3):
                    put(x + 8 * (CELLS + 1) + (move if r == 1 else 0), 20 + r * 16 + y, colour)
    return w, h, bytes(p)


def selftest():
    bad = 0
    for name, want, kw in (("straight", True, {}), ("moved by 5", False, {"move": 5}), ("moved by 2", False, {"move": 2}),
                           ("covered", False, {"cover": True}), ("no bars", False, {"bars": False})):
        ok, text = judge(made((255, 0, 255), **kw), made((0, 200, 0), **kw))
        bad += ok != want
        print(f"termalign selftest {name}: {'PASS' if ok == want else 'FAIL'} ({text})")
    return bad


if __name__ == "__main__":
    if sys.argv[1:] == ["selftest"]:
        sys.exit(1 if selftest() else 0)
    if sys.argv[1:] == ["script"]:
        sys.stdout.write(script())
        sys.exit(0)
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    good, msg = judge(read_ppm(sys.argv[1]), read_ppm(sys.argv[2]))
    print(f"termalign: {'PASS' if good else 'FAIL'} {msg}")
    sys.exit(0 if good else 1)
