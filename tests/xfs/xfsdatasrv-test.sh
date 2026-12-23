#!/usr/bin/env bash
# xfsdatasrv-test.sh [SEEDS] [CUTS] -- file data of a read-write mount (`xfs.rw_data=1`): the server itself (servers/xfs, feature `host`)
# over a page cache on the heap (servers/xfs/tests/data.rs). A byte model, many threads, a full disk, unnamed files, and a power loss
# at CUTS random requests of each of SEEDS runs, recovered to the disk (`xfs.rw_recover=1`). `xfs_repair -n` checks what is left.
# Data that is made visible before it is written must be noticed. No root, no VM, no mount by Linux.
. "$(dirname "$0")/lib.sh"
export XFS_DATA_SEEDS="${1:-6}" XFS_DATA_CUTS="${2:-60}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsdatasrv-work}"; mkdir -p "$W"
export XFS_NAMES_IMG="$W/xg.img" TMPDIR="$W"
"$XFS_HERE/mkimg.sh" xg "$XFS_NAMES_IMG" >/dev/null || xfs_die "mkimg xg"
host="$(rustc -vV | sed -n 's/^host: //p')"
cd "$XFS_HERE/../.." || exit 1
ulimit -v 8000000 # the disks are in memory: a test that does not end must not take the machine with it
cargo test -p xfs-server --release --no-default-features --features host --target "$host" --test data -- --nocapture || xfs_die "failed"
echo "PASS xfsdatasrv-test"
