"""ppmfind - find things in a screenshot (binary PPM, as QEMU's screendump writes it). No dependencies."""
import re


def read_ppm(path):
    """(width, height, RGB bytes) of a P6 file with 8 bits per channel."""
    with open(path, "rb") as f:
        d = f.read()
    m = re.match(rb"P6\s+(?:#[^\n]*\n\s*)*(\d+)\s+(\d+)\s+255\s", d)
    if not m:
        raise ValueError(f"{path}: not an 8-bit P6 file")
    w, h = int(m[1]), int(m[2])
    px = d[m.end():]
    if len(px) < w * h * 3:
        raise ValueError(f"{path}: {len(px)} bytes of pixels, {w}x{h} needs {w * h * 3}")
    return w, h, px


def filled_button(img, x0, y0, wmin=36, wmax=300, rows=4, want=None):
    """Centre (x, y) of the first filled button right of x0 and below y0: `rows` rows in a row that each start a run of
    wmin..wmax equal pixels at about the same place. That is the padding above the label, so the label does not
    matter; a window border is thinner or longer. want(r, g, b) says which colours count (default: a saturated one,
    which leaves out cards, separators and text on grey). None when there is no such button."""
    w, h, px = img
    want = want or (lambda r, g, b: max(r, g, b) - min(r, g, b) > 80)
    first = None    # (top row, left, right) of the run being followed
    for y in range(y0, h):
        run = None
        x = x0
        while x < w:
            o = (y * w + x) * 3
            c = px[o:o + 3]
            e = x + 1
            while e < w and px[(y * w + e) * 3:(y * w + e) * 3 + 3] == c:
                e += 1
            if wmin <= e - x <= wmax and want(*c) and (first is None or (x < first[2] and e > first[1])):
                run = (x, e, c)
                break
            x = e
        if run is None:
            first = None
            continue
        if first is None or first[3] != run[2]:
            first = (y, run[0], run[1], run[2])
        elif y - first[0] + 1 >= rows:
            cx = (run[0] + run[1]) // 2
            # the lower edge, along the button's left padding (the label is in the middle)
            lx, end = run[0] + 3, y
            while end + 1 < h and px[((end + 1) * w + lx) * 3:((end + 1) * w + lx) * 3 + 3] == run[2]:
                end += 1
            return cx, (first[0] + end) // 2
    return None
