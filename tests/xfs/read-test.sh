#!/usr/bin/env bash
# read-test.sh -- host tree walk of lib/xfs-core's read path (lane xfsread) against Linux.
# Needs the factory images (factory.sh) plus the extra ones (readimg.sh xsp / xr).
#   read-test.sh [cargo test args]
. "$(dirname "$0")/lib.sh"
for i in xsp xr; do [ -f "$XFS_IMG_DIR/$i.img" ] || "$XFS_HERE/readimg.sh" "$i" || xfs_die "readimg $i failed"; done
export XFS_IMG_DIR
host="$(rustc -vV | sed -n 's/^host: //p')"
cd "$XFS_HERE/../.." && exec cargo test -p xfs-core --target "$host" --release --test walk "$@" -- --nocapture
