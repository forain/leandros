#!/usr/bin/env bash
# Static half of the XFS server's write fence (lane xfsrosrv). The dynamic half (rw mount refused,
# creates refused, raw device writes under a live mount refused, image hash unchanged) is the
# `xfsro` suite of runtests.py (userland/xfsrotest).
#
# 1. servers/xfs names no block-layer write path: no write/flush/discard function of drivers::blkdev.
# 2. The only device trait the server implements reads: xfs-core/xfs-log BlockDev have `read` only.
# 3. The generic serve-mount (kernel/src/fstype.rs) raises the fence (fence_ro) and unmount drops it; xfs mounts read-only (every mutation answers EROFS from the trait impl).
set -u
cd "$(dirname "$0")/../.."
fail=0
ck() { if [[ $2 == ok ]]; then echo "PASS $1"; else echo "FAIL $1"; fail=1; fi; }

if grep -HnE 'write_block|write_blocks|raw_write|write_sectors|try_write|raw_flush|blkdev::flush|discard|set_rw|BLKWRWIN' servers/xfs/src/*.rs \
     | grep -vE '^\S+:[0-9]+:\s*(//|///|//!)'; then
  ck "servers/xfs names no block write path" bad
else ck "servers/xfs names no block write path" ok; fi

# 1b. The kernel seam: only servers/xfs/src/kenv.rs names a kernel crate, and the block layer is reached through
#     its blk_read/blk_has_xfs alone (lane fscoresplit: the same sources build as a module over a kmod-kapi kenv).
leak=$(grep -HnE '(drivers|vfs_server|mm|sched|ipc)::' servers/xfs/src/*.rs | grep -v 'servers/xfs/src/kenv.rs' | grep -vE '^\S+:[0-9]+:\s*(//|///|//!)' || true)
if [[ -z $leak ]] && ! grep -E 'blkdev::' servers/xfs/src/kenv.rs | grep -vE 'blkdev::(raw_read|has_xfs)\(' | grep -vE '^\s*//' | grep -q .; then
  ck "servers/xfs reaches the kernel only through kenv (blkdev::raw_read, has_xfs)" ok
else ck "servers/xfs reaches the kernel only through kenv (blkdev::raw_read, has_xfs)" bad; fi

for f in lib/xfs-core/src/read.rs lib/xfs-log/src/lib.rs; do
  n=$(awk '/pub trait BlockDev/{t=1} t&&/fn /{c++} t&&/^}/{print c; exit}' "$f")
  [[ ${n:-0} == 1 ]] && ck "$f BlockDev has one method (read)" ok || ck "$f BlockDev has one method (read)" bad
done

grep -q 'drivers::blkdev::fence_ro(dev.unwrap())' kernel/src/fstype.rs && grep -q 'drivers::blkdev::unfence(d)' kernel/src/fstype.rs \
  && ck "generic serve-mount raises the fence, unmount drops it" ok || ck "generic serve-mount raises the fence, unmount drops it" bad
grep -q 'mount(&MountCall' kernel/src/syscall.rs && grep -q 'xfs_server::get_tree' kernel/src/syscall.rs && grep -q 'serve_mount(&ty, Some(dev_idx), mount_point, true, true' kernel/src/syscall.rs \
  && ck "xfs mounts read-only with the fence through the registry" ok || ck "xfs mounts read-only with the fence through the registry" bad
grep -q 'fence_hits(idx, byte_off, buf.len())' drivers/src/blkdev.rs && grep -q '|| is_fenced(idx)' drivers/src/blkdev.rs \
  && ck "block layer refuses fenced writes (raw_write, write_block(s))" ok || ck "block layer refuses fenced writes" bad
exit $fail
