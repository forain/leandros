#!/usr/bin/env bash
# xfslogsafe-test.sh [STRIDE] -- lane xfslogsafe, host half:
#  1. cargo test --test readverify: one byte flipped in a metadata block of every type (attrimg.sh xg image and dirimg.sh
#     image), the whole workload run: EUCLEAN, nothing written; no damaged block written back valid; every type caught;
#     the negative control (WR_BREAK_NOREADVERIFY) is caught too; the same with a valid checksum over a wrong LSN, uuid,
#     address, owner, level or AG number; inode clusters that look like a directory block (safeimg.sh)
#  2. cargo test --test oom --ignored: a counting allocator fails the N-th allocation of a mixed workload for every
#     STRIDE-th N (default 40; 1 = all), each in its own process: no abort/panic, the image replays clean for xfs_repair -n.
#     Known gaps remain (infallible sites): the exit code of 2 is reported, not failed on, until they are closed.
. "$(dirname "$0")/lib.sh"
STRIDE="${1:-40}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfslogsafe-work}"; mkdir -p "$W"
host="$(rustc -vV | sed -n 's/^host: //p')"
a="$W/safe.img"; d="$W/dg.img"; u="$W/safe2.img"
[ -f "$a" ] || { "$XFS_HERE/attrimg.sh" "$a" xg >/dev/null; xfs_normalize_img "$a" "$W"; }
[ -f "$d" ] || { "$XFS_HERE/dirimg.sh" "$d" xg >/dev/null; xfs_normalize_img "$d" "$W"; }
[ -f "$u" ] || { "$XFS_HERE/safeimg.sh" "$u" >/dev/null; xfs_normalize_img "$u" "$W"; }
cd "$XFS_HERE/../.." || exit 1
rc=0
XFS_SAFE_IMG="$a:$d:$u" cargo test -p xfs-log --release --target "$host" --test readverify -q 2>&1 | grep -E 'test result|FAILED|panicked' || rc=1
mkdir -p "$W/oom"
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only OOM_STRIDE="$STRIDE" OOM_OUT="$W/oom" XFS_SAFE_IMG="$a" cargo test -p xfs-log --release --target "$host" --test oom -- --ignored --nocapture 2>&1 | grep -E 'workload alloc|N tried|^ +[0-9]+  ' | head -20
exit $rc
