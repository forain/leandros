#!/usr/bin/env bash
# xfsrecover-test.sh [--linux] [SEEDS] -- recovery of a dirty log to the disk (lib/xfs-log src/recover.rs, `xfs.rw_recover=1`).
# Runs of file operations are cut anywhere and recovered; the recovery is cut anywhere and recovered again. Every file must read as
# a version the cut allows, and `xfs_repair -n` must find nothing. Two deliberate faults must be caught. No root, no mount.
# --linux: also every 40th volume on which our recovery was cut is recovered by the running Linux kernel instead (loop mounts: root,
# through sudo), which must read every file; `xfs_repair -n` afterwards.
. "$(dirname "$0")/lib.sh"
LINUX=; if [[ ${1:-} == --linux ]]; then LINUX=1; shift; fi
export XFS_DATA_SEEDS="${1:-4}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsrecover-work}"; mkdir -p "$W"
export XFS_DATA_IMG="$W/xg.base.img" TMPDIR="$W"
"$XFS_HERE/mkimg.sh" xg "$XFS_DATA_IMG" >/dev/null || xfs_die "mkimg xg"
if [[ $LINUX ]]; then export XFS_RECOVER_KEEP="$W/keep"; rm -rf "$XFS_RECOVER_KEEP"; mkdir -p "$XFS_RECOVER_KEEP" "$W/mnt"; fi
host="$(rustc -vV | sed -n 's/^host: //p')"
cd "$XFS_HERE/../.." || exit 1
cargo test -p xfs-log --release --target "$host" --test recover -- --nocapture || xfs_die "recovery test failed"
if [[ $LINUX ]]; then
  n=0
  for i in "$XFS_RECOVER_KEEP"/cut-*.img; do
    [[ -f $i ]] || xfs_die "no volumes were kept"
    sudo mount -t xfs -o loop,nouuid "$i" "$W/mnt" || xfs_die "Linux does not mount $i"
    sudo find "$W/mnt" -type f -exec cat {} + >/dev/null; r=$?
    sudo umount "$W/mnt" || xfs_die "umount"
    [[ $r == 0 ]] || xfs_die "Linux cannot read a file of $i"
    xfs_repair -n "$i" >/dev/null 2>&1 || xfs_die "xfs_repair -n: $i"
    n=$((n+1)); rm "$i"
  done
  echo "Linux recovered $n volumes"
fi
echo "PASS xfsrecover-test"
