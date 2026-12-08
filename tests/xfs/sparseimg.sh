#!/usr/bin/env bash
# sparseimg.sh [OUT] -- the xp image of lane xfsinode: the xa image (1 KiB blocks, 240 empty files)
# whose free space Linux fragmented: files take the whole free space (fallocate), then every block
# but one of each 32 is punched out again. No 32-block run is left, so no full inode chunk fits,
# while every 32-block span still holds a 16-block aligned run (a sparse granule fits).
# Made through a Linux loop mount of the image FILE only (clean unmount).
. "$(dirname "$0")/lib.sh"
out="${1:-$XFS_IMG_DIR/xp.img}"
"$XFS_HERE/allocimg.sh" "$out" >/dev/null || xfs_die "allocimg failed"
xfs_guard_image "$out"
[ -z "$(losetup -j "$out" 2>/dev/null)" ] || xfs_die "stale loop device on $out"
mnt="$(mktemp -d "$(dirname "$out")/xpmnt.XXXXXX")"
sudo mount -o loop,noatime "$out" "$mnt" || xfs_die "mount failed"
trap 'sudo umount "$mnt" 2>/dev/null; rmdir "$mnt" 2>/dev/null' EXIT
punch="$out.punch"
for f in 1 2 3; do
  read -r avail bs < <(stat -f -c '%a %S' "$mnt")
  n=$(( (avail - 6000) / 32 * 32 ))
  [ "$n" -ge 64 ] || break
  sudo xfs_io -f -c "falloc 0 $((n * bs))" "$mnt/frag$f" || xfs_die "falloc failed"
  awk -v n="$n" -v bs="$bs" 'BEGIN{for(k=0;k<n;k+=32) printf "fpunch %d %d\n", (k+1)*bs, 31*bs}' > "$punch"
  sudo bash -c 'xfs_io "$1" < "$2"' _ "$mnt/frag$f" "$punch" >/dev/null || xfs_die "punch failed"
done
rm -f "$punch"
sudo umount "$mnt" && trap - EXIT && rmdir "$mnt"
big="$(xfs_db -r -c 'freesp -s' "$out" | awk '$1 ~ /^[0-9]+$/ && $2 >= 32 {n+=$3} END{print n+0}')"
[ "$big" = 0 ] || xfs_die "free extents of 32 blocks or more remain: $big"
echo "$out"
