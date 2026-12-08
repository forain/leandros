#!/usr/bin/env bash
# xfswrfix-break.sh -- lane xfswrfix: every write-path fix has a deliberately broken variant (XFSWR_BREAK bit,
# lib/xfs-log/src/write.rs WR_BREAK_*); its scenario must fail with the EXPECTED error, and pass unbroken:
#   1 buffer cache keeps dead overlapping buffers   inode big (xa)        "buffer length mismatch"
#   2 bmbt rebuilt whole, fixed 64 KiB reservation  bmap deep 6000 (xs)   "exceeded its log reservation"
#   4 AG locks not taken up front                   bmap multiag (xs)      "LockOrder"
#   8 no inode btree space check / reserve          inode full (xa)        "ifree: NoSpace"
# Host only; images are plain files under $XFS_IMG_DIR (the xa and xs images of allocimg.sh).
. "$(dirname "$0")/lib.sh"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsinode --example xfsbmap --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
for k in xa xs; do [ -f "$XFS_IMG_DIR/$k.img" ] || "$XFS_HERE/allocimg.sh" "$XFS_IMG_DIR/$k.img" "$k" >/dev/null; done
rc=0
run() { # BREAK WHAT EXPECT_REGEX cmd...
  local b="$1" what="$2" want="$3" out; shift 3
  out="$(XFSWR_BREAK=0 "$@" 2>&1)" || { echo "unbroken $what FAILED: $(echo "$out" | grep -m1 -E 'panicked|Error' )"; rc=1; return; }
  out="$(XFSWR_BREAK=$b "$@" 2>&1)" && { echo "break $b ($what): NOT CAUGHT"; rc=1; return; }
  echo "$out" | grep -q -E "$want" && echo "break $b ($what): caught with '$want'" || { echo "break $b ($what): failed with the WRONG error: $(echo "$out" | grep -m2 -E 'panicked|Error|Corrupt|Shutdown' | tr '\n' ' ')"; rc=1; }
}
export XFSINODE_SCEN=big; run 1 "inode big, chunk free then reuse" "buffer length mismatch" "$T/xfsinode" events "$XFS_IMG_DIR/xa.img" 1
export XFSINODE_SCEN=full; run 8 "inode full AG" "ifree: NoSpace" "$T/xfsinode" events "$XFS_IMG_DIR/xa.img" 2
unset XFSINODE_SCEN
export XFSBMAP_SCEN=deep XFSBMAP_DEEP_N=6000; run 2 "bmap 6000 extents, 4 KiB" "exceeded its log reservation" "$T/xfsbmap" selftest "$XFS_IMG_DIR/xs.img" 5
export XFSBMAP_SCEN=multiag; run 4 "bmap multi-AG" "LockOrder" "$T/xfsbmap" selftest "$XFS_IMG_DIR/xs.img" 5
exit $rc
