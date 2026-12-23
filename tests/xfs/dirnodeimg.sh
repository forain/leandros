#!/usr/bin/env bash
# dirnodeimg.sh OUT [N] -- an image like dirimg.sh's (kind xg) whose directory /node holds N (default 6000) empty files: a
# node-form directory (a tree of leaf blocks and a free index) made by Linux's own directory code inside mkfs.xfs, without a
# mount.
. "$(dirname "$0")/lib.sh"
out="${1:?usage: dirnodeimg.sh OUT [N]}"; n="${2:-6000}"
p="$(mktemp "$(dirname "$out")/proto.XXXXXX")"
trap 'rm -f "$p"' EXIT
{ printf '/\n0 0\nd--755 0 0\nnode d--755 0 0\n'
  for i in $(seq 1 "$n"); do echo "file_with_a_long_name_$i ---644 0 0 /dev/null"; done
  printf '$\n$\n'; } > "$p"
XFS_PROTO="$p" "$XFS_HERE/mkimg.sh" xg "$out" >/dev/null || xfs_die "mkimg with a protofile failed"
xfs_guard_image "$out"
echo "$out"
