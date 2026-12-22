#!/usr/bin/env python3
"""Write the build tag into a linked kernel (kernel/src/buildtag.rs holds the field).

  kernel-tag.py set <in-elf> <out> <tag> [modules]
                                           copy <in-elf> to <out> with its tag field set to <tag>; `modules` (a digest
                                           of the loadable modules' sources) is mixed into the GNU build-id
  kernel-tag.py get <file>                 print the tag of a kernel (ELF, ELF32 or flat binary)
  kernel-tag.py pick <kernel> <state> <revision> <time>
                                           print the tag for a build: <revision>-<time>, or the tag recorded in
                                           <state> when the same revision already got one for this very kernel

The tag is not a compile input: a commit that leaves the kernel's code alone links nothing. The linker computes the
GNU build-id before the tag is written, so the build-id names the kernel's code, not the commit: two builds with the
same code have the same build-id and accept each other's modules (their exported symbols sit at the same addresses).
Modules live in /lib/modules/<build-id>/ on the root disk. A build with loadable modules mixes the digest of their
sources into the id, so that changed modules of an unchanged kernel get a directory of their own and a device does not
go on using the old files. Without modules the id is the linker's.
"""
import hashlib
import json
import os
import sys

MARKER = b"\x7fLEANDROS-BUILD-TAG\x01==\x02:"  # same bytes as MARKER in kernel/src/buildtag.rs
MARKER_LEN = 24
TEXT_LEN = 104  # NUL-padded, at least one NUL
NOTE = b"\x04\0\0\0\x14\0\0\0\x03\0\0\0GNU\0"  # header of the GNU build-id note: 20 bytes (sha1) follow


def field(blob, path):
    """Offset of the tag text. The marker must be there exactly once."""
    assert len(MARKER) == MARKER_LEN
    at = blob.find(MARKER)
    if at < 0:
        sys.exit(f"kernel-tag: {path} has no build tag field")
    if blob.find(MARKER, at + 1) >= 0:
        sys.exit(f"kernel-tag: {path} has more than one build tag field")
    at += MARKER_LEN
    text = blob[at:at + TEXT_LEN]
    if len(text) != TEXT_LEN or text[-1] != 0 or text.rstrip(b"\0").find(b"\0") >= 0:
        sys.exit(f"kernel-tag: {path} has a damaged build tag field")
    return at


def write_if_changed(path, data, mode):
    """Replace `path` atomically; leave an identical file (and its time) alone."""
    try:
        with open(path, "rb") as f:
            if f.read() == data and os.stat(path).st_mode & 0o777 == mode:
                return
    except FileNotFoundError:
        pass
    tmp = f"{path}.tmp{os.getpid()}"
    with open(tmp, "wb") as f:
        f.write(data)
    os.chmod(tmp, mode)
    os.replace(tmp, path)


def cmd_set(src, dst, tag, modules=""):
    raw = tag.encode()
    if not raw or len(raw) >= TEXT_LEN or any(c < 0x20 or c > 0x7e for c in raw):
        sys.exit(f"kernel-tag: the tag must be 1 to {TEXT_LEN - 1} printable ASCII characters: {tag!r}")
    with open(src, "rb") as f:
        blob = bytearray(f.read())
    at = field(blob, src)
    blob[at:at + TEXT_LEN] = raw.ljust(TEXT_LEN, b"\0")
    if modules:
        if blob.count(NOTE) != 1:
            sys.exit(f"kernel-tag: {src} has {blob.count(NOTE)} GNU build-id notes, want one")
        at = blob.find(NOTE) + len(NOTE)
        blob[at:at + 20] = hashlib.sha1(bytes(blob[at:at + 20]) + modules.encode()).digest()
    write_if_changed(dst, bytes(blob), os.stat(src).st_mode & 0o777)


def cmd_get(path):
    with open(path, "rb") as f:
        blob = f.read()
    at = field(blob, path)
    print(blob[at:at + TEXT_LEN].rstrip(b"\0").decode())


def cmd_pick(kernel, state, revision, time):
    with open(kernel, "rb") as f:
        code = hashlib.sha256(f.read()).hexdigest()
    try:
        with open(state) as f:
            tags = [t for t in json.load(f) if {"code", "revision", "tag"} <= t.keys()]
    except (OSError, ValueError, AttributeError):
        tags = []
    for t in tags:
        if t["code"] == code and t["revision"] == revision:
            print(t["tag"])
            return
    tag = f"{revision}-{time}"
    tags = [{"code": code, "revision": revision, "tag": tag}] + tags[:7]   # one per kernel variant of this tree
    write_if_changed(state, (json.dumps(tags) + "\n").encode(), 0o644)
    print(tag)


COMMANDS = {"set": (cmd_set, (3, 4)), "get": (cmd_get, (1,)), "pick": (cmd_pick, (4,))}

if __name__ == "__main__":
    fn, n = COMMANDS.get(sys.argv[1] if len(sys.argv) > 1 else "", (None, ()))
    if fn is None or len(sys.argv) - 2 not in n:
        sys.exit(__doc__)
    fn(*sys.argv[2:])
