#!/usr/bin/env bash
# fmt-test.sh -- host tests of lib/xfs-core (design: orch/designs/xfs.md, lane xfsfmt).
# Makes the factory images if they are missing (factory.sh: sudo loop mounts of OWN images
# only), then runs the crate's tests on the host. Linux tools are black-box oracles only.
#   fmt-test.sh [cargo test args]
. "$(dirname "$0")/lib.sh"
for need in xfs_db mkfs.xfs; do command -v "$need" >/dev/null || xfs_die "$need not installed"; done
if [ ! -f "$XFS_IMG_DIR/xs.img" ] || [ ! -f "$XFS_IMG_DIR/oracle-xs/tree.txt" ] || [ ! -f "$XFS_IMG_DIR/xm.img" ]; then
  "$XFS_HERE/factory.sh" || xfs_die "image factory failed"
fi
export XFS_IMG_DIR XFS_TEST_IMG="$XFS_IMG_DIR/xs.img" XFS_TEST_XM="$XFS_IMG_DIR/xm.img" \
       XFS_TEST_ORACLE="$XFS_IMG_DIR/oracle-xs"
host="$(rustc -vV | sed -n 's/^host: //p')"
cd "$XFS_HERE/../.." && exec cargo test -p xfs-core --target "$host" "$@"
