#!/usr/bin/env bash
# factory.sh -- G0 end-to-end: build xs and xm, populate xs, make N dirty variants,
# run every oracle. Images land in $XFS_IMG_DIR (default ~/xfsimg), never in the repo.
#   factory.sh [NDIRTY=3]      env XFS_XL=1 also builds xl (1.4 TiB sparse, mkfs only)
. "$(dirname "$0")/lib.sh"
n="${1:-3}"; here="$XFS_HERE"
"$here/mkimg.sh" xs >/dev/null; "$here/mkimg.sh" xm >/dev/null
[ "${XFS_XL:-0}" = 1 ] && "$here/mkimg.sh" xl >/dev/null
"$here/populate.sh" "$XFS_IMG_DIR/xs.img"
"$here/oracle.sh" all "$XFS_IMG_DIR/xs.img" || xfs_die "clean xs failed oracles"
"$here/oracle.sh" dump "$XFS_IMG_DIR/xs.img"; "$here/oracle.sh" tree "$XFS_IMG_DIR/xs.img"
for ((s=1;s<=n;s++)); do
  d="$XFS_IMG_DIR/xdirty-$s.img"
  cp --reflink=auto --sparse=always "$XFS_IMG_DIR/xs.img" "$d"
  "$here/dirty.sh" "$d" "$s"
  [ "$("$here/oracle.sh" logstate "$d")" = dirty ] || xfs_die "$d log is not dirty"
  "$here/oracle.sh" log "$d"; "$here/oracle.sh" replay "$d"
done
echo "factory OK"
