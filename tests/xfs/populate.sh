#!/usr/bin/env bash
# populate.sh IMG [seed] -- deterministic tree via a Linux loop mount (sudo, own image only),
# clean unmount (clean log). Covers dir forms (shortform..btree), extent forms, sparse and
# unwritten extents, xattrs (local/extent/remote), symlinks, hardlinks, reflinks, specials.
. "$(dirname "$0")/lib.sh"
img="${1:?usage: populate.sh IMG [seed]}"; seed="${2:-1}"
xfs_guard_image "$img"
mnt="$(mktemp -d "${TMPDIR:-/tmp}/xfsmnt.XXXXXX")"
# Two tiny static ELF executables (exit(0), one per guest arch) for the exec / demand-paging tests.
stage="$(mktemp -d "${TMPDIR:-/tmp}/xfself.XXXXXX")"
python3 - "$stage" <<'PY'
import struct, sys
def elf(machine, code):
    base, hdr = 0x400000, 64 + 56
    body = code
    size = hdr + len(body)
    eh = b"\x7fELF" + bytes([2, 1, 1, 0]) + bytes(8)
    eh += struct.pack("<HHIQQQIHHHHHH", 2, machine, 1, base + hdr, 64, 0, 0, 64, 56, 1, 0, 0, 0)
    ph = struct.pack("<IIQQQQQQ", 1, 5, 0, base, base, size, size, 0x1000)
    return eh + ph + body
x86 = bytes.fromhex("b83c000000" "31ff" "0f05")                      # mov eax,60; xor edi,edi; syscall
a64 = struct.pack("<III", 0xd2800ba8, 0xd2800000, 0xd4000001)      # mov x8,#93; mov x0,#0; svc #0
open(sys.argv[1] + "/exec_x86_64", "wb").write(elf(62, x86))
open(sys.argv[1] + "/exec_aarch64", "wb").write(elf(183, a64))
PY
sudo mount -o loop,noatime "$img" "$mnt" || xfs_die "mount failed"
trap 'sudo umount "$mnt" 2>/dev/null; rmdir "$mnt" 2>/dev/null; rm -rf "$stage"' EXIT
sudo bash -s "$mnt" "$seed" "$stage" <<'IN'
set -e
cd "$1"; seed="$2"; stage="$3"
mkdir -p d/{empty,short,block,leaf,node,btree} files attr link
for i in 1 2 3 4; do : > d/short/f$i; done
for i in $(seq 1 60); do : > d/block/file_with_a_longish_name_$i; done
for i in $(seq 1 400); do : > d/leaf/file_with_a_longish_name_$i; done
for i in $(seq 1 6000); do : > d/node/file_with_a_longer_name_to_fill_blocks_$i; done
seq 1 40000 | sed 's/^/n_/' | (cd d/btree && xargs touch)
# regular files: inline (tiny), one extent, many extents (btree fork), holes, unwritten
printf 'hi' > files/tiny
install -m 755 "$stage/exec_x86_64" "$stage/exec_aarch64" files/
head -c 100000 /dev/urandom > files/rand100k
xfs_io -f -c "pwrite -S 7 0 1m" files/big1m >/dev/null
xfs_io -f -c "truncate 64m" -c "pwrite 0 4k" -c "pwrite 32m 4k" -c "pwrite 64m 0" files/sparse >/dev/null
xfs_io -f -c "falloc 0 8m" files/unwritten >/dev/null
xfs_io -f -c "pwrite 0 4k" files/frag >/dev/null
for i in $(seq 1 1500); do xfs_io -c "pwrite $((i*8192)) 4096" files/frag >/dev/null; done
# xattrs in each form
touch attr/local attr/extent attr/remote
setfattr -n user.a -v 1 attr/local
for i in $(seq 1 120); do setfattr -n user.k$i -v "value number $i padding padding padding" attr/extent; done
setfattr -n user.big -v "$(head -c 20000 /dev/zero | tr '\0' x)" attr/remote
# symlinks short and remote
ln -s short_target link/short
ln -s "$(printf 'a/%.0s' $(seq 1 120))end" link/long
ln files/tiny link/hard
mkfifo link/fifo; mknod link/chr c 1 3; mknod link/blk b 7 0
# reflinks: whole file and ranges
cp --reflink=always files/big1m files/big1m.clone
xfs_io -f -c "reflink files/rand100k 0 0 100000" files/rand.clone >/dev/null
xfs_io -f -c "pwrite -S 9 0 4m" files/ranges >/dev/null
xfs_io -f -c "reflink files/ranges 0 0 1m" -c "reflink files/ranges 0 2m 1m" files/ranges.clone >/dev/null
xfs_io -c "pwrite -S 1 0 4096" files/big1m.clone >/dev/null
# bigtime extremes, modes
touch -d @0 files/epoch; touch -d '2100-01-01' files/future; chmod 4755 files/tiny
sync
IN
sudo umount "$mnt" && trap - EXIT && rmdir "$mnt" && rm -rf "$stage"
echo "populated $img"
