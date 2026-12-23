#!/usr/bin/env bash
# xfsnames-test.sh [RUNS] [ROUNDS] -- the names of a read-write mount under load: the server itself (servers/xfs, feature `host`)
# with many threads that create, link, rename, remove, look up, list, open and sync at once (servers/xfs/tests/names.rs).
# Each run ends with `xfs_repair -n` and a second mount that must show the same tree. No root, no VM, no mount by Linux.
. "$(dirname "$0")/lib.sh"
RUNS="${1:-3}"; export XFS_NAMES_ROUNDS="${2:-2500}"
export XFS_NAMES_IMG="$XFS_IMG_DIR/names.img"
"$XFS_HERE/mkimg.sh" xg "$XFS_NAMES_IMG" >/dev/null || xfs_die "mkimg xg"
host="$(rustc -vV | sed -n 's/^host: //p')"
cd "$XFS_HERE/../.." || exit 1
for r in $(seq "$RUNS"); do
  cargo test -p xfs-server --no-default-features --features host --target "$host" --test names -q || xfs_die "run $r failed"
done
echo "PASS xfsnames-test ($RUNS runs)"
