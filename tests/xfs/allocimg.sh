#!/usr/bin/env bash
# allocimg.sh [OUT [KIND]] -- the xa image of lane xfsalloc: 1 KiB blocks (a bnobt leaf holds 121
# records, an rmapbt leaf 40, so a few hundred extents split every tree), populated with 240
# empty files through a Linux loop mount of the image file only (clean unmount).
. "$(dirname "$0")/lib.sh"
out="${1:-$XFS_IMG_DIR/xa.img}"
"$XFS_HERE/mkimg.sh" "${2:-xa}" "$out" >/dev/null || xfs_die "mkimg xa failed"
xfs_guard_image "$out"
[ -z "$(losetup -j "$out" 2>/dev/null)" ] || xfs_die "stale loop device on $out"
mnt="$(mktemp -d "${TMPDIR:-/tmp}/xfsmnt.XXXXXX")"
sudo mount -o loop,noatime "$out" "$mnt" || xfs_die "mount failed"
trap 'sudo umount "$mnt" 2>/dev/null; rmdir "$mnt" 2>/dev/null' EXIT
sudo bash -c 'mkdir -p "$1/a" && cd "$1/a" && seq 1 240 | sed "s/^/f/" | xargs touch' _ "$mnt"
sudo umount "$mnt" && trap - EXIT && rmdir "$mnt"
echo "$out"
