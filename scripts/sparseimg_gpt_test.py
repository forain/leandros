"""Check sparseimg.py gpt: structure and CRCs always; against sgdisk when installed."""
import os, struct, subprocess, sys, tempfile, zlib, shutil
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sparseimg

SIZES = [512 << 20, (512 << 20) + 5 * 512, (512 << 20) - 512, (512 << 20) - 3 * 512]


def check(path):
    d = open(path, "rb").read()
    n = len(d) // 512
    assert d[510:512] == b"\x55\xaa" and d[450] == 0xEE
    for lba, other in ((1, n - 1), (n - 1, 1)):
        h = d[lba * 512:lba * 512 + 92]
        assert h[:8] == b"EFI PART"
        crc = struct.unpack_from("<I", h, 16)[0]
        assert zlib.crc32(h[:16] + b"\0\0\0\0" + h[20:]) == crc
        cur, oth, fu, lu = struct.unpack_from("<QQQQ", h, 24)
        assert (cur, oth) == (lba, other) and fu == 34 and lu == n - 34
        el = struct.unpack_from("<Q", h, 72)[0]
        arr = d[el * 512:el * 512 + 128 * 128]
        assert zlib.crc32(arr) == struct.unpack_from("<I", h, 88)[0]
        s, e = struct.unpack_from("<QQ", arr, 32)
        assert (s, e) == (2048, n - 34)


def main():
    tmp = tempfile.mkdtemp()
    try:
        for sz in SIZES:
            b = os.path.join(tmp, "b.img")
            with open(b, "wb") as f:
                f.truncate(sz)
            sparseimg.write_gpt(b)
            check(b)
            if shutil.which("sgdisk"):
                a = os.path.join(tmp, "a.img")
                if os.path.exists(a):
                    os.remove(a)
                with open(a, "wb") as f:
                    f.truncate(sz)
                subprocess.run(["sgdisk", "-n", "1:2048:0", "-t", "1:ef00", a], check=True, capture_output=True)
                v = subprocess.run(["sgdisk", "-v", b], capture_output=True, text=True, errors="replace").stdout
                assert "No problems found" in v, v
                keep = lambda p: [l for l in subprocess.run(["sgdisk", "-i", "1", p], capture_output=True, text=True, errors="replace").stdout.splitlines()
                                  if "GUID:" not in l or "type" in l]
                assert keep(a) == keep(b), (keep(a), keep(b))
        s1 = os.path.join(tmp, "s1.img"); s2 = os.path.join(tmp, "s2.img")
        for p in (s1, s2):
            with open(p, "wb") as f:
                f.truncate(64 << 20)
            sparseimg.write_gpt(p, seed="x")
        assert open(s1, "rb").read() == open(s2, "rb").read()
        print("ok")
    finally:
        shutil.rmtree(tmp)


main()
