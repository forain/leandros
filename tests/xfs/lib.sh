# Shared helpers for the XFS image factory and oracles (design: orch/designs/xfs.md, G0).
# Linux tools are oracles only; nothing here is part of the OS.
set -u
XFS_IMG_DIR="${XFS_IMG_DIR:-${XFSIMG:-$HOME/xfsimg}}"
XFS_HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# Version string of the real /data (read-only xfs_info/xfs_db, 2026-12-06).
XFS_VERSION_EXPECT='V5,NLINK,DIRV2,ATTR,ALIGN,LOGV2,EXTFLG,MOREBITS,LAZYSBCOUNT,PROJID32BIT,CRC,FTYPE,FINOBT,SPARSE_INODES,RMAPBT,REFLINK,INOBTCNT,BIGTIME,NREXT64,EXCHANGE,PARENT'
XFS_FEATURES_EXPECT='features_compat = 0 features_ro_compat = 0xf features_incompat = 0xeb features_log_incompat = 0'

xfs_die() { echo "xfs: $*" >&2; exit 1; }

# Refuse anything that is a block device or lives on the real /data.
xfs_guard_image() {
  local f="$1"
  [ -f "$f" ] || xfs_die "not a regular file: $f"
  case "$(readlink -f "$f")" in /dev/*) xfs_die "refusing device $f";; esac
}

# xfs_check_version IMG: version string and feature words must equal /data's.
xfs_check_version() {
  local img="$1" v f
  v="$(xfs_db -r -c version "$img" | sed 's/.*= //')"
  [ "$v" = "$XFS_VERSION_EXPECT" ] || { echo "version mismatch: $v" >&2; return 1; }
  f="$(xfs_db -r -c 'sb 0' -c 'p features_compat features_ro_compat features_incompat features_log_incompat' "$img" | tr '\n' ' ' | sed 's/ $//')"
  [ "$f" = "$XFS_FEATURES_EXPECT" ] || { echo "feature mismatch: $f" >&2; return 1; }
}

# xfs_normalize_img IMG WORKDIR: a pristine mkfs image has the three quota inode numbers 0; the first
# Linux mount rewrites them to NULLFSINO and logs the superblock again, so every crash case whose
# replay mounts a fresh image would differ from ours in those bytes of sector 0 (image state, not a
# writer difference). Mount and unmount once so the base image is in the state Linux leaves.
# Only a plain file under WORKDIR is ever mounted.
xfs_normalize_img() {
  local img="$1" w="$2" q m i
  xfs_guard_image "$img"
  case "$(readlink -f "$img")" in "$w"/*) ;; *) xfs_die "not under $w: $img";; esac
  q="$(xfs_db -r -c 'sb 0' -c 'p uquotino' "$img" | awk '{print $3}')"
  [ "$q" = 0 ] || return 0
  [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"
  m="$(mktemp -d "$w/nmnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime "$img" "$m" || { rmdir "$m"; xfs_die "normalize mount failed"; }
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"
  rmdir "$m"
}

# Did Linux mount an image without a log recovery? Counting "Ending clean mount" lines in dmesg before and after is
# wrong: once the kernel's ring buffer is full, each new line pushes an old one out, and the count can stay the same
# (or fall) across a clean mount; a mount by another test counts too. So: while the image is still mounted (its loop
# device is ours), keep what the kernel said about that device since its last "Mounting".
#   mount, xfs_note_mount MNT NAME, umount; xfs_was_clean_mount NAME
xfs_note_mount() {
  local dev; dev="$(basename "$(findmnt -n -o SOURCE "$1")")"
  sudo dmesg | grep -F "XFS ($dev): " | awk '/: Mounting /{b=""} {b=b $0 "\n"} END{printf "%s", b}' > "$W/kmsg.$2"
}
xfs_was_clean_mount() { # NAME
  local l; l="$(cat "$W/kmsg.$1" 2>/dev/null)"; rm -f "$W/kmsg.$1"
  case "$l" in *"Starting recovery"*) return 1;; *"Ending clean mount"*) return 0;; *) return 1;; esac
}
export -f xfs_note_mount xfs_was_clean_mount
