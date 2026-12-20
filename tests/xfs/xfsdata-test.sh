#!/usr/bin/env bash
# xfsdata-test.sh [SEEDS] [CUTS] -- lane xfsw5 (file data operations: lib/xfs-log src/ops_data.rs).
#   1. the host tests (lib/xfs-log tests/data.rs): random operations against a byte model; a crash cut at EVERY
#      journal event of SEEDS runs, three cache modes each, recovery by our own replay: size and every sector of
#      every file equal those of a version of the window (last fsynced .. last started), so never a stale or
#      foreign block and never lost fsynced data; negative controls (convert before data, no tail zeroing, fsync
#      without flush: each must be caught); full-disk cases; refusals.
#   2. the Linux comparison on image FILES (like xfstrans-test.sh): for CUTS random cuts of each of SEEDS runs
#      (examples/xfsdata crash) our replay and Linux's mount-time replay (mount -o loop on the copy, umount) must
#      both show files that pass the same verdict, and `xfs_repair -n` must be clean afterwards.
# Only image FILES made here are ever mounted (guarded). Images are deleted when a case passes (KEEP=1 keeps them).
. "$(dirname "$0")/lib.sh"
SEEDS="${1:-8}"; CUTS="${2:-12}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsdata-work}"; mkdir -p "$W"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsdata --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
base="$W/xg.base.img"; "$XFS_HERE/mkimg.sh" xg "$base" >/dev/null
xfs_normalize_img "$base" "$W"
fail=0
echo "== host tests"
( cd "$XFS_HERE/../.." && XFS_DATA_IMG="$base" XFS_DATA_SEEDS="$((SEEDS * 4))" cargo test -p xfs-log --release --target "$host" --test data -- --nocapture --test-threads=4 2>&1 | grep -E '^crash matrix|^model|^negative|^full disk|test result|FAILED|panicked|^test ' ) | tee "$W/cargo-data.txt"
grep -q 'test result: ok' "$W/cargo-data.txt" || { echo "FAIL: cargo test --test data"; fail=1; }

echo "== Linux comparison"
linux_replay() { # IMG DIRCHECK...: mount (replays), run the check with the mount point, unmount
  local img="$1" m rc; shift
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"
  case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime,nodiratime "$img" "$m" 2>"$W/mnterr.txt" || { cat "$W/mnterr.txt"; rmdir "$m"; return 1; }
  "$@" "$m"; rc=$?
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"
  rmdir "$m"; return $rc
}
cases=0; bad=0
for seed in $(seq 1 "$SEEDS"); do
  ev="$("$T/xfsdata" events "$base" "$seed")" || { echo "FAIL seed $seed: $ev"; fail=1; continue; }
  s0="$(echo "$ev" | awk '{print $2}')"; e1="$(echo "$ev" | awk '{print $4}')"
  for c in $(seq 0 $((CUTS - 1))); do
    k=$(( s0 + (c * 7919 + seed * 131) % (e1 - s0 + 1) )); [ "$c" = 0 ] && k="$e1"
    mode=$((c % 3))
    img="$W/c$seed-$k-$mode.img"; cp --sparse=always "$base" "$img"
    "$T/xfsdata" crash "$base" "$img" "$seed" "$k" "$mode" >/dev/null || { echo "FAIL crash gen $seed $k"; fail=1; continue; }
    cases=$((cases + 1)); ok=1
    r="$("$T/xfsdata" check-ours "$img" "$base" "$seed" "$k")" || { echo "FAIL ours seed $seed cut $k mode $mode: $r"; ok=0; }
    r="$(linux_replay "$img" "$T/xfsdata" check-dir "$base" "$seed" "$k" 2>&1)" && ok_l=1 || ok_l=0
    [ "$ok_l" = 1 ] || { echo "FAIL linux seed $seed cut $k mode $mode: $r"; ok=0; }
    xfs_repair -n "$img" >"$W/repair.txt" 2>&1 || { echo "FAIL xfs_repair -n seed $seed cut $k mode $mode: $(tail -3 "$W/repair.txt")"; ok=0; }
    if [ "$ok" = 1 ]; then [ "${KEEP:-0}" = 1 ] || rm -f "$img"; else bad=$((bad + 1)); fail=1; fi
  done
done
echo "linux comparison: $cases crash images, $bad failed"
rm -f "$W/repair.txt" "$W/mnterr.txt"
[ "${KEEP:-0}" = 1 ] || rm -f "$W/xg.base.img"
[ "$fail" = 0 ] && echo "xfsdata: PASS" || { echo "xfsdata: FAIL"; exit 1; }
