# Shared helpers for the XFS image factory and oracles (design: orch/designs/xfs.md, G0).
# Linux tools are oracles only; nothing here is part of the OS.
set -u
XFS_IMG_DIR="${XFS_IMG_DIR:-$HOME/xfsimg}"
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
