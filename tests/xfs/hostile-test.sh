#!/usr/bin/env bash
# hostile-test.sh [ITERS] [SEED] -- host regression tests of the dirty-log recovery against hostile
# input (lane xfsharden): the crafted logs of the xfsint review (inode forkoff=255, wrapping
# ICREATE, blf_len=65535 buffers, forged record sizes), the attr-fork btree root conversion, the
# quadratic-cost probe, the 693 MiB-log memory probe, and the CRC-recomputing mutation fuzzer over
# the factory dirty images. Each crafted log must be refused with an error and bounded peak RSS;
# the fuzzer must see no panic, no hang (per-iteration time bound + watchdog) and no OOM.
# Needs the factory images (xs, xm, xdirty-1..3 in $XFS_IMG_DIR); nothing is written to them.
. "$(dirname "$0")/lib.sh"
iters="${1:-10000}"; seed="${2:-1}"
host="$(rustc -vV | sed -n 's/^host: //p')"
for f in xs xm xdirty-1 xdirty-2 xdirty-3; do [ -f "$XFS_IMG_DIR/$f.img" ] || xfs_die "missing $XFS_IMG_DIR/$f.img (run factory.sh)"; done
cd "$XFS_HERE/../.." || exit 1
XFS_TEST_IMG="$XFS_IMG_DIR/xs.img" XFS_TEST_XM="$XFS_IMG_DIR/xm.img" \
XFS_FUZZ_IMGS="$XFS_IMG_DIR/xdirty-1.img:$XFS_IMG_DIR/xdirty-2.img:$XFS_IMG_DIR/xdirty-3.img" \
XFS_FUZZ_ITERS="$iters" XFS_FUZZ_SEED="$seed" \
  cargo test -p xfs-log --release --target "$host" --test hostile -- --nocapture --test-threads=1 2>&1 | tee "$XFS_IMG_DIR/hostile.log" | grep -E '^test |refused|fuzz:|big log|quadratic|panicked|FUZZ HANG|test result'
grep -q '^test result: ok' "$XFS_IMG_DIR/hostile.log" && ! grep -q -E 'panicked|FUZZ HANG' "$XFS_IMG_DIR/hostile.log"
