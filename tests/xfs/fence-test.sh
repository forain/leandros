#!/usr/bin/env bash
# Static half of the XFS server's write fence (lane xfsrosrv). The dynamic half (rw mount refused,
# creates refused, raw device writes under a live mount refused, image hash unchanged) is the
# `xfsro` suite of runtests.py (userland/xfsrotest).
#
# 1. servers/xfs names no block-layer write path: no write/flush/discard function of drivers::blkdev.
# 2. The only device trait the server implements reads: xfs-core/xfs-log BlockDev have `read` only.
# 3. The mount raises the fence (fence_ro) and unmount drops it; mutating VFS requests answer EROFS first.
set -u
cd "$(dirname "$0")/../.."
fail=0
ck() { if [[ $2 == ok ]]; then echo "PASS $1"; else echo "FAIL $1"; fail=1; fi; }

if grep -HnE 'write_block|write_blocks|raw_write|write_sectors|try_write|raw_flush|blkdev::flush|discard|set_rw|BLKWRWIN' servers/xfs/src/*.rs \
     | grep -vE '^\S+:[0-9]+:\s*(//|///|//!)'; then
  ck "servers/xfs names no block write path" bad
else ck "servers/xfs names no block write path" ok; fi

for f in lib/xfs-core/src/read.rs lib/xfs-log/src/lib.rs; do
  n=$(awk '/pub trait BlockDev/{t=1} t&&/fn /{c++} t&&/^}/{print c; exit}' "$f")
  [[ ${n:-0} == 1 ]] && ck "$f BlockDev has one method (read)" ok || ck "$f BlockDev has one method (read)" bad
done

grep -q 'blkdev::fence_ro(dev_idx)' servers/xfs/src/lib.rs && grep -q 'blkdev::unfence(m.dev)' servers/xfs/src/lib.rs \
  && ck "mount raises the fence, unmount drops it" ok || ck "mount raises the fence, unmount drops it" bad
grep -n 'if is_mutating(msg.tag) { return e(EROFS); }' servers/xfs/src/lib.rs >/dev/null \
  && ck "mutating requests answer EROFS before decoding" ok || ck "mutating requests answer EROFS before decoding" bad
grep -q 'fence_hits(idx, byte_off, buf.len())' drivers/src/blkdev.rs && grep -q '|| is_fenced(idx)' drivers/src/blkdev.rs \
  && ck "block layer refuses fenced writes (raw_write, write_block(s))" ok || ck "block layer refuses fenced writes" bad
exit $fail
