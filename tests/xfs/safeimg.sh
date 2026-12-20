#!/usr/bin/env bash
# safeimg.sh OUT -- an image for tests/readverify.rs with the block types attrimg.sh and dirimg.sh do not hold, made by Linux
# through a loop mount of the image file only: a remote symlink, a file with an extent btree, free space in more than one
# btree block (bno, cnt, rmap trees with two levels), and inode clusters whose first inode has a uid with the high half
# 0x3df1 (the number of a directory leaf block magic, at the offset where such a block keeps it).
. "$(dirname "$0")/lib.sh"
out="${1:?usage: safeimg.sh OUT}"
"$XFS_HERE/mkimg.sh" xg "$out" >/dev/null || xfs_die "mkimg xg failed"
xfs_guard_image "$out"
[ -z "$(losetup -j "$out" 2>/dev/null)" ] || xfs_die "stale loop device on $out"
mnt="$(mktemp -d "$(dirname "$out")/smnt.XXXXXX")"
sudo mount -o loop,noatime "$out" "$mnt" || xfs_die "mount failed"
trap 'sudo umount "$mnt" 2>/dev/null; rmdir "$mnt" 2>/dev/null' EXIT
sudo python3 - "$mnt" <<'P' || xfs_die "populate failed"
import os, sys, subprocess
m = sys.argv[1]
os.mkdir(m + "/u"); os.chown(m + "/u", 0x3df10000 + 1000, 4242)
for i in range(192):
    p = f"{m}/u/f{i:03}"; open(p, "w").close(); os.chown(p, 0x3df10000 + i, 4242)
os.symlink("t" * 1000, m + "/rsl")
os.mkdir(m + "/d")
def frag(p, n):
    subprocess.run(["fallocate", "-l", str(2 * n * 4096), p], check=True)
    a = ["xfs_io"]
    for k in range(n): a += ["-c", f"fpunch {(2 * k + 1) * 4096} 4096"]
    subprocess.run(a + [p], check=True)
frag(m + "/d/holes", 60)
frag(m + "/frag", 1500)
P
sudo umount "$mnt" && trap - EXIT && rmdir "$mnt"
xfs_repair -n "$out" >/dev/null 2>&1 || xfs_die "the image is not clean"
echo "$out"
