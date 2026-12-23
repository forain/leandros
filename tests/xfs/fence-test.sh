#!/usr/bin/env bash
# Static half of the XFS server's write fence (lane xfsrosrv, rewritten for the OWNED fence in lane xfsw7a). The dynamic
# half (rw mount refused with xfs.rw=0, a rw mount that owns the fence, raw device writes and second mounts refused under
# it, image hash unchanged) is the `xfsro` and `xfsrwmnt` suites of runtests.py.
#
# The server reads the device through drivers::blkdev::raw_read and, ONLY on a read-write mount (xfs.rw=1, gate passed), writes it
# through exactly three kenv calls:
#   fence_owned   the mount takes the write fence for itself before the gate reads anything; every other writer stays refused
#   blk_write     drivers::blkdev::raw_write_flags(.., Some(owner)): the block layer admits it only for the owner of that fence
#   blk_flush     drivers::blkdev::flush
# 1. No file of servers/xfs but kenv.rs names a block-layer write path; only rw.rs (the log writer's device) calls kenv::blk_write/blk_flush.
# 2. kenv.rs names blkdev:: only for raw_read, has_xfs, read_only, fence_owned, fence_release, raw_write_flags (always with Some(o)), flush.
# 3. xfs-core's and xfs-log's BlockDev can only read (read, plus xfs-core's read_data and vmemo accessor): the parsers cannot write. xfs-log's write trait is LogDev, implemented by KDev only.
# 4. The generic serve-mount raises fence_ro for a mount that does not own its fence and lifts it at umount; xfs hands it
#    `fence: !owns_fence`. The block layer refuses writes under any fence unless the caller is the owner (fence_hits_except).
# 5. SELF-TEST (negative control): the same checks run on a copy of the tree with a violation injected; each must FAIL.
#    fence-test.sh --no-selftest skips it.
set -u
cd "$(dirname "$0")/../.."
fail=0
ck() { if [[ $2 == ok ]]; then echo "PASS $1"; else echo "FAIL $1"; fail=1; fi; }

# checks ROOT -> prints PASS/FAIL lines, returns number of failures
checks() {
  local R="$1" bad=0 f leak
  pf() { if [[ $2 == ok ]]; then echo "PASS $1"; else echo "FAIL $1"; bad=$((bad + 1)); fi; }
  # 1
  if grep -HnE 'write_block|write_blocks|raw_write|write_sectors|try_write|raw_flush|blkdev::flush|discard|set_rw|BLKWRWIN|fence_ro|unfence' "$R"/servers/xfs/src/lib.rs "$R"/servers/xfs/src/fsimpl.rs "$R"/servers/xfs/src/rw.rs "$R"/servers/xfs/src/names.rs "$R"/servers/xfs/src/data.rs \
       | grep -vE '^\S+:[0-9]+:\s*(//|///|//!)'; then
    pf "servers/xfs (but kenv.rs) names no block write path" bad
  else pf "servers/xfs (but kenv.rs) names no block write path" ok; fi
  if grep -lE 'kenv::(blk_write|blk_flush)' "$R"/servers/xfs/src/*.rs | grep -vE '/rw\.rs$' | grep -q .; then
    pf "only rw.rs calls kenv::blk_write / blk_flush" bad
  else pf "only rw.rs calls kenv::blk_write / blk_flush" ok; fi
  # the other crates and files never name a kernel crate (the module seam)
  leak=$(grep -HnE '(drivers|vfs_server|mm|sched|ipc)::' "$R"/servers/xfs/src/*.rs | grep -v 'servers/xfs/src/kenv.rs' | grep -vE '^\S+:[0-9]+:\s*(//|///|//!)' || true)
  [[ -z $leak ]] && pf "servers/xfs reaches the kernel only through kenv" ok || pf "servers/xfs reaches the kernel only through kenv" bad
  # 2 (the kernel half of kenv.rs: from `mod imp` of the kernel feature to its end)
  k="$R/servers/xfs/src/kenv.rs"
  if awk '/#\[cfg\(feature = "kernel"\)\]/{k=1} /#\[cfg\(all\(feature = "module"/{k=0} k' "$k" | grep -E 'blkdev::' | grep -vE '^\s*//' \
       | grep -vE 'blkdev::(raw_read\(|has_xfs\(|read_only\(|fence_owned\(|fence_release\(|flush\(|FenceOwner;)' \
       | grep -vE 'blkdev::raw_write_flags\(dev, byte, buf, flags, Some\(o\)\)' | grep -q .; then
    pf "kenv names only the owned-fence block calls (raw_write_flags always with Some(owner))" bad
  else pf "kenv names only the owned-fence block calls (raw_write_flags always with Some(owner))" ok; fi
  # 3
  for f in lib/xfs-core/src/read.rs lib/xfs-log/src/lib.rs; do
    # methods of the trait: `read`, and (xfs-core only) `read_data` (a read of file content) and the cache-memo accessor `vmemo`; anything else is a way to write
    n=$(awk '/pub trait BlockDev/{t=1} t&&/^[[:space:]]*fn /{sub(/^[[:space:]]*fn /,""); sub(/[(<].*/,""); print} t&&/^}/{exit}' "$R/$f" | grep -vxE 'read|read_data|vmemo' | wc -l)
    r=$(awk '/pub trait BlockDev/{t=1} t&&/^[[:space:]]*fn read\(/{c++} t&&/^}/{print c+0; exit}' "$R/$f")
    [[ $n == 0 && $r == 1 ]] && pf "$f BlockDev can only read" ok || pf "$f BlockDev can only read" bad
  done
  [[ $(grep -rlE 'impl[^{]*LogDev for' "$R"/servers/xfs/src | wc -l) == 1 ]] && grep -q 'impl LogDev for KDev' "$R/servers/xfs/src/rw.rs" \
    && pf "KDev (rw.rs) is the only LogDev of the server" ok || pf "KDev (rw.rs) is the only LogDev of the server" bad
  # 4
  grep -q 'drivers::blkdev::fence_ro(dev.unwrap())' "$R/kernel/src/fstype.rs" && grep -q 'drivers::blkdev::unfence(d)' "$R/kernel/src/fstype.rs" \
    && pf "generic serve-mount raises the fence, unmount drops it" ok || pf "generic serve-mount raises the fence, unmount drops it" bad
  grep -q 'xfs_server::get_tree_ex' "$R/kernel/src/syscall.rs" && grep -q 'fence: Some(!m.owns_fence)' "$R/kernel/src/syscall.rs" \
    && pf "xfs mounts through get_tree_ex; a mount that owns its fence is not fenced twice" ok || pf "xfs mounts through get_tree_ex" bad
  grep -q 'fence_hits(idx, byte_off, buf.len())' "$R/drivers/src/blkdev.rs" && grep -q '|| is_fenced(idx)' "$R/drivers/src/blkdev.rs" \
    && grep -q 'fence_hits_except(idx, byte_off, buf.len(), skip)' "$R/drivers/src/blkdev.rs" \
    && pf "block layer refuses fenced writes (raw_write, write_block(s)); only the owner passes (raw_write_flags)" ok || pf "block layer refuses fenced writes" bad
  return $bad
}

echo "== tree"
checks "$PWD" || fail=1

if [[ ${1:-} != --no-selftest ]]; then
  echo "== self-test: each injected violation must be caught"
  T="$(mktemp -d "${TMPDIR:-/tmp}/xfs-fence-selftest.XXXXXX")"; trap 'rm -rf "$T"' EXIT
  mkdir -p "$T/servers/xfs" "$T/lib/xfs-core/src" "$T/lib/xfs-log/src" "$T/kernel/src" "$T/drivers/src"
  prep() { rm -rf "$T"/servers "$T"/lib "$T"/kernel "$T"/drivers; mkdir -p "$T/servers/xfs" "$T/lib/xfs-core/src" "$T/lib/xfs-log/src" "$T/kernel/src" "$T/drivers/src"
           cp -r servers/xfs/src "$T/servers/xfs/"; cp lib/xfs-core/src/read.rs "$T/lib/xfs-core/src/"; cp lib/xfs-log/src/lib.rs "$T/lib/xfs-log/src/"
           cp kernel/src/fstype.rs kernel/src/syscall.rs "$T/kernel/src/"; cp drivers/src/blkdev.rs "$T/drivers/src/"; }
  prep; if checks "$T" >/dev/null 2>&1; then ck "control: the untouched copy passes (so a caught violation is the violation)" ok; else ck "control: the untouched copy passes" bad; fi
  inject() { # NAME FILE SNIPPET   (kenv.rs: inserted into the kernel half, after blk_has_xfs)
    prep
    if [[ $2 == */kenv.rs ]]; then
      python3 - "$T/$2" "$3" <<'PY'
import sys
p, snip = sys.argv[1], sys.argv[2]
s = open(p).read()
k = "pub fn blk_has_xfs(dev: usize) -> bool { drivers::blkdev::has_xfs(dev) }"
assert k in s
open(p, "w").write(s.replace(k, k + "\n    " + snip, 1))
PY
    else printf '\n%s\n' "$3" >> "$T/$2"; fi
    if checks "$T" >/dev/null 2>&1; then ck "control: $1 is caught" bad; else ck "control: $1 is caught" ok; fi; }
  inject "a raw write in the server's lib.rs" servers/xfs/src/lib.rs 'fn leak(d: usize, b: &[u8]) { let _ = drivers::blkdev::raw_write(d, 0, b, false); }'
  inject "a block write in fsimpl.rs" servers/xfs/src/fsimpl.rs 'fn leak2() { kenv::blk_write(0, 0, &[], 0, todo!()); }'
  inject "an ownerless raw_write_flags in kenv.rs" servers/xfs/src/kenv.rs 'pub fn blk_leak(dev: usize, b: &[u8]) -> bool { drivers::blkdev::raw_write_flags(dev, 0, b, 0, None).is_ok() }'
  inject "a second LogDev in the server" servers/xfs/src/lib.rs 'impl xfs_log::LogDev for RoBlk { fn write(&mut self, _: u64, _: &[u8], _: bool, _: bool) -> xfs_log::Result<()> { Ok(()) } fn flush(&mut self) -> xfs_log::Result<()> { Ok(()) } }'
fi
exit $fail
