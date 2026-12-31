#!/usr/bin/env python3
"""A disk that looks like a Windows PC's, for scripts/dualboot-windows-test.sh. No Windows and no NTFS tools are needed.

  windows-disk.py make IMG clean|hibernated   ESP with Windows' boot manager (a dummy), MSR, an NTFS volume, 26 GiB free
  windows-disk.py make IMG refused            the same with three volumes nobody may install next to: one Windows wants to check,
                                              one in use by a hibernated Windows elsewhere, one encrypted with BitLocker;
                                              and after them a swap partition with the mark of a hibernated Linux
  windows-disk.py hibernate IMG               the Windows volume of a disk made before is now that of a hibernated Windows
  windows-disk.py check IMG BEFORE            after an install: Windows' partitions, their bytes and its ESP files are the
                                              same as in BEFORE, and only LeandrOS' own were added
  windows-disk.py boot IMG                    LeandrOS becomes what the firmware starts by itself (for a scratch copy)

The NTFS volume is the one of the unit tests: userland/leandros-install/test/ntfs-*.hex.
"""
import hashlib, os, struct, subprocess, sys, tempfile, uuid, zlib

HERE = os.path.dirname(os.path.abspath(__file__))
VOLUMES = os.path.join(HERE, "..", "..", "userland", "leandros-install", "test")
MIB = 2048  # sectors
REFUSED = ("dirty", "other", "bitlocker")
SWAP_TYPE = "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f"
TOTAL = 28 * 1024 * MIB
ESP, MSR, WIN = (2 * MIB, 300 * MIB), (302 * MIB, 16 * MIB), (318 * MIB, 1024 * MIB)
TYPES = ("c12a7328-f81f-11d2-ba4b-00a0c93ec93b", "e3c9e316-0b5c-4db8-817d-f92df00215ae", "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7")
NAMES = ("EFI system partition", "Microsoft reserved partition", "Basic data partition")
FILES = {"EFI/Microsoft/Boot/bootmgfw.efi": b"a stand-in for Windows' boot manager\n" * 2000,
         "EFI/Microsoft/Boot/BCD": b"a stand-in for Windows' boot settings\n" * 50}
ENV = dict(os.environ, MTOOLS_SKIP_CHECK="1")


def run(*a):
    return subprocess.run(a, check=True, env=ENV, stdout=subprocess.PIPE).stdout


def crc(b):
    return zlib.crc32(b) & 0xFFFFFFFF


def make(img, state):
    if os.path.exists(img):
        sys.exit(f"{img} exists")
    ents = bytearray(128 * 128)
    volumes = REFUSED if state == "refused" else (state,)
    wins = [(WIN[0] + i * WIN[1], WIN[1]) for i in range(len(volumes))]
    more = len(volumes) - 1
    swap = [(wins[-1][0] + WIN[1], 64 * MIB)] if state == "refused" else []
    types = TYPES + TYPES[2:] * more + (SWAP_TYPE,) * len(swap)
    names = NAMES + NAMES[2:] * more + ("swap",) * len(swap)
    for i, (t, n, (first, length)) in enumerate(zip(types, names, (ESP, MSR, *wins, *swap))):
        ents[i * 128:(i + 1) * 128] = struct.pack("<16s16sQQQ72s", uuid.UUID(t).bytes_le, uuid.uuid4().bytes_le, first, first + length - 1,
                                                  0, n.encode("utf-16-le"))
    disk = uuid.uuid4().bytes_le

    def header(me, other, at):
        h = struct.pack("<8sIIIIQQQQ16sQIII", b"EFI PART", 0x10000, 92, 0, 0, me, other, 34, TOTAL - 34, disk, at, 128, 128, crc(bytes(ents)))
        return h[:16] + struct.pack("<I", crc(h)) + h[20:]

    with open(img, "wb") as f:
        f.truncate(TOTAL * 512)
        mbr = bytearray(512)
        mbr[446:462] = struct.pack("<B3sB3sII", 0, b"\0\2\0", 0xEE, b"\xff\xff\xff", 1, min(TOTAL - 1, 0xFFFFFFFF))
        mbr[510:] = b"\x55\xaa"
        for at, b in ((0, mbr), (1, header(1, TOTAL - 1, 2)), (2, ents), (TOTAL - 33, ents), (TOTAL - 1, header(TOTAL - 1, 1, TOTAL - 33))):
            f.seek(at * 512)
            f.write(b)
        for volume, (first, _) in zip(volumes, wins):
            if volume == "bitlocker":
                f.seek(first * 512)
                f.write(b"\xeb\x58\x90-FVE-FS-".ljust(510, b"\0") + b"\x55\xaa")
                continue
            ntfs(f, first, volume)
        for first, _ in swap:
            f.seek(first * 512 + 4086)
            f.write(b"S1SUSPEND\0")
        with tempfile.TemporaryDirectory(dir=os.path.dirname(os.path.abspath(img))) as d:
            fat = os.path.join(d, "esp.img")
            run("mkfs.fat", "-C", fat, str(ESP[1] // 2), "-F", "32", "-n", "SYSTEM")
            run("mmd", "-i", fat, "::/EFI", "::/EFI/Microsoft", "::/EFI/Microsoft/Boot")
            for name, data in FILES.items():
                src = os.path.join(d, "file")
                with open(src, "wb") as o:
                    o.write(data)
                run("mcopy", "-i", fat, src, "::/" + name)
            f.seek(ESP[0] * 512)
            with open(fat, "rb") as e:
                while b := e.read(1 << 20):
                    f.seek(len(b), 1) if b.count(0) == len(b) else f.write(b)


def ntfs(f, first, volume):
    for line in open(os.path.join(VOLUMES, f"ntfs-{volume}.hex")):
        off, data = line.split()
        f.seek(first * 512 + int(off, 16))
        f.write(bytes.fromhex(data))


def hibernate(img):
    with open(img, "r+b") as f:
        # The rows of a volume are those that are not zero.
        f.seek(WIN[0] * 512)
        f.write(bytes(1 << 20))
        ntfs(f, WIN[0], "hibernated")


def table(img):
    with open(img, "rb") as f:
        f.seek(1024)
        e = f.read(128 * 128)
    return [e[i:i + 128] for i in range(0, len(e), 128) if any(e[i:i + 16])]


def digest(img, first, length):
    h = hashlib.sha256()
    with open(img, "rb") as f:
        f.seek(first * 512)
        for _ in range(length // MIB):
            h.update(f.read(1 << 20))
    return h.hexdigest()


def esp(img):
    return f"{img}@@{ESP[0] * 512}"


def check(img, before):
    old, new = table(before), table(img)
    assert new[:3] == old, "a partition of Windows changed in the table"
    assert len(new) == 7, f"{len(new)} partitions, not Windows' 3 and our 4"
    for what, (first, length) in (("MSR", MSR), ("Windows volume", WIN)):
        assert digest(img, first, length) == digest(before, first, length), f"the {what} was written to"
    for name, data in FILES.items():
        assert run("mtype", "-i", esp(img), "::/" + name) == data, f"{name} changed"
    names = [n for n in run("mdir", "-b", "-/", "-a", "-i", esp(img), "::/").decode().split("\n") if n and not n.endswith("/")]
    ours = sorted(n for n in names if n[3:] not in FILES)
    assert ours and all(n.startswith("::/EFI/leandros/") for n in ours), f"files outside EFI/leandros: {ours}"
    print("ok: Windows' partitions, bytes and ESP files are the same; added:", " ".join(ours))


def boot(img):
    with tempfile.TemporaryDirectory(dir=os.path.dirname(os.path.abspath(img))) as d:
        run("mcopy", "-i", esp(img), "::/EFI/leandros/*", d)
        run("mmd", "-i", esp(img), "::/EFI/BOOT")
        for n in os.listdir(d):
            run("mcopy", "-i", esp(img), os.path.join(d, n), "::/EFI/BOOT/" + n)


{"make": make, "hibernate": hibernate, "check": check, "boot": boot}[sys.argv[1]](*sys.argv[2:])
