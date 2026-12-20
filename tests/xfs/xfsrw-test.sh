#!/usr/bin/env bash
# xfsrw-test.sh -- lane xfsw7a, the host half of the XFS read-write mount (first half of W7):
#  1. rwgateimg.sh makes one image per rule of the gate (image FILES, xfs_db and rwgatepatch.py edits of copies)
#  2. cargo test --test rwgate: every rule refuses its own image, the image hash is unchanged, a dirty log is refused, a clean one
#     after end_mount passes, and the negative control (the rmapbt rule switched off lets the no-rmapbt image through)
#  3. cargo test --test rwmount: an I/O error at EVERY device write and cache flush of a setattr/fsync/unmount run: shutdown, EIO for every
#     mutation, reads work, the unmount writes nothing and reports a dirty log, our recovery replays the device state
#  4. cargo test --test data truncate_stamps...: the old-format inode on a bigtime volume (step 0), read back by xfs_db and xfs_repair
#  5. fence-test.sh: the static half of the owned write fence, with injected violations that must be caught
# The guest half is the `xfsrwmnt` suite of runtests.py.
. "$(dirname "$0")/lib.sh"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsrw-work}"; mkdir -p "$W"
host="$(rustc -vV | sed -n 's/^host: //p')"
fail=0
"$XFS_HERE/rwgateimg.sh" "$W/gate" || xfs_die "rwgateimg"
rm -rf "$W/faults"; mkdir -p "$W/faults" "$W/mnt"
( cd "$XFS_HERE/../.." && XFS_RWGATE_DIR="$W/gate" XFS_RWMOUNT_OUT="$W/faults" cargo test -p xfs-log --release --target "$host" --test rwgate --test rwmount -- --test-threads=1 --nocapture 2>&1 | grep -E '^test |test result|panicked|rwmount:' ) | tee "$W/cargo.txt"
[ "$(grep -c 'test result: ok' "$W/cargo.txt")" = 2 ] || { echo "FAIL: cargo test rwgate/rwmount"; fail=1; }
# Linux's verdict on every image a failed write or flush left: it mounts (the log replays) and xfs_repair finds nothing
n=0; bad=0
for i in "$W"/faults/*.img; do
  [ -f "$i" ] || continue
  xfs_guard_image "$i" 2>/dev/null || { echo "FAIL: not an image file: $i"; bad=1; break; }
  if sudo -n mount -t xfs -o loop,nouuid "$i" "$W/mnt"; then
    ls -la "$W/mnt" >/dev/null || bad=$((bad + 1)); sudo -n umount "$W/mnt" || { echo "FAIL: umount $i"; bad=$((bad + 1)); break; }
    xfs_repair -n "$i" >/dev/null 2>&1 || { echo "FAIL: xfs_repair -n $i"; bad=$((bad + 1)); }
  else echo "FAIL: Linux does not mount $i"; bad=$((bad + 1)); fi
  n=$((n + 1)); rm -f "$i"
done
echo "linux: $n fault images replayed, $bad bad"
[ "$bad" = 0 ] && [ "$n" -gt 10 ] || fail=1
"$XFS_HERE/mkimg.sh" xg "$W/xg.img" >/dev/null
( cd "$XFS_HERE/../.." && XFS_DATA_IMG="$W/xg.img" cargo test -p xfs-log --release --target "$host" --test data truncate_stamps 2>&1 | grep -E '^test |test result|panicked' ) | tee -a "$W/cargo.txt"
grep -q 'truncate_stamps.* ok' "$W/cargo.txt" || { echo "FAIL: step 0 test"; fail=1; }
"$XFS_HERE/fence-test.sh" || fail=1
rm -rf "$W/gate" "$W/faults" "$W/xg.img"; rmdir "$W/mnt" 2>/dev/null
[ "$fail" = 0 ] && echo "xfsrw: PASS" || { echo "xfsrw: FAIL"; exit 1; }
