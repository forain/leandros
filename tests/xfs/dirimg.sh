#!/usr/bin/env bash
# dirimg.sh OUT [KIND] -- the base image of lane xfsdir: a no-parent-pointer image (KIND xg: 4 KiB blocks; mkfs.xfs
# refuses directory blocks below 4 KiB, so 1 KiB images always have dirblklog 2, which the writer refuses) with Linux-made directories in every form the writer
# handles (short form, single block, leaf), made through a loop mount of the image file only.
. "$(dirname "$0")/lib.sh"
out="${1:?usage: dirimg.sh OUT [xg]}"; kind="${2:-xg}"
"$XFS_HERE/mkimg.sh" "$kind" "$out" >/dev/null || xfs_die "mkimg $kind failed"
xfs_guard_image "$out"
[ -z "$(losetup -j "$out" 2>/dev/null)" ] || xfs_die "stale loop device on $out"
mnt="$(mktemp -d "$(dirname "$out")/dmnt.XXXXXX")"
sudo mount -o loop,noatime "$out" "$mnt" || xfs_die "mount failed"
trap 'sudo umount "$mnt" 2>/dev/null; rmdir "$mnt" 2>/dev/null' EXIT
nb=20; nl=200
sudo bash -c 'cd "$1" && mkdir sf blk lf && (cd sf && touch a b c && ln -s a.link l && mkfifo p) && (cd blk && for i in $(seq 1 "$2"); do touch file_with_a_long_name_$i; done) && (cd lf && for i in $(seq 1 "$3"); do touch file_with_a_much_longer_name_for_leaf_form_$i; done)' _ "$mnt" "$nb" "$nl"
sudo umount "$mnt" && trap - EXIT && rmdir "$mnt"
echo "$out"
