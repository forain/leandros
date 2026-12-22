#!/usr/bin/env bash
# xfsnofail-test.sh [STRIDE] -- lane xfsnofail, host half (design orch/designs/xfslog-mem.md section 6):
#  1. cargo test --test oom scope_off_crashes: the negative control. The allocator model without the scope (OOM_SCOPE=0)
#     must crash the workload at some N, otherwise the sweep proves nothing.
#  2. cargo test --test oom --ignored: the N-th allocation fails once, for every STRIDE-th N (default 1 = all), each in its own
#     process. The model serves what a task in a nofail scope is served (up to 32 KiB, from the pool); everything else gets
#     null. Fails on any abort or panic, any shutdown after an injected failure, a hold that takes more than half the pool, and
#     any `xfs_repair -n` failure after log replay.
#  3. rule R1 (grep): only Rw::locked takes the transaction mutex of a read-write mount (servers/xfs/src/rw.rs).
. "$(dirname "$0")/lib.sh"
STRIDE="${1:-1}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfslogsafe-work}"; mkdir -p "$W"
host="$(rustc -vV | sed -n 's/^host: //p')"
a="$W/safe.img"
[ -f "$a" ] || { "$XFS_HERE/attrimg.sh" "$a" xg >/dev/null; xfs_normalize_img "$a" "$W"; }
cd "$XFS_HERE/../.." || exit 1
rc=0
n=$(grep -rn 'tx\.lock()' servers/xfs/src | grep -v '^servers/xfs/src/rw.rs' | wc -l)
echo "R1: tx.lock() outside rw.rs: $n"; [ "$n" = 0 ] || rc=1
n=$(grep -c 'tx\.lock()' servers/xfs/src/rw.rs)
echo "R1: tx.lock() in rw.rs: $n (Rw::locked two, Rw::new one)"; [ "$n" = 3 ] || rc=1
mkdir -p "$W/oom"
XFS_SAFE_IMG="$a" cargo test -p xfs-log --release --target "$host" --test oom scope_off_crashes -- --nocapture 2>&1 | grep -E 'scope off:|test result|panicked' || rc=1
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only OOM_STRIDE="$STRIDE" OOM_OUT="$W/oom" XFS_SAFE_IMG="$a" cargo test -p xfs-log --release --target "$host" --test oom -- --ignored --nocapture 2>&1 | tee "$W/nofail.log" | grep -E 'workload alloc|N tried|test result|^ +[0-9]+  ' | head -20
grep -q 'test result: ok' "$W/nofail.log" || rc=1
exit $rc
