#!/usr/bin/env bash
# walkimg.sh [OUT]  -- the path-walk / ACL / handle fixture image `xw` (label xwalk) for
# userland/walktest (lane fswalk): a 1 GiB xfs image with /data's feature set, filled by
# `walktest create` through a Linux loop mount at /mnt/xw (sudo, own image only). Absolute symlink
# targets are written for the guest mount point /mnt/xw.
. "$(dirname "$0")/lib.sh"
out="${1:-$XFS_IMG_DIR/xw.img}"
here="$(cd "$(dirname "$0")" && pwd)"
"$here/mkimg.sh" xs "$out" >/dev/null || xfs_die "mkimg failed"
xfs_admin -L xwalk "$out" >/dev/null 2>&1 || xfs_die "xfs_admin -L failed"
tool="$(mktemp -d "${TMPDIR:-/tmp}/walkimg.XXXXXX")"
gcc -O2 -o "$tool/walktest" "$here/../../userland/walktest/walktest.c" || xfs_die "gcc failed"
sudo mkdir -p /mnt/xw
sudo mount -o loop "$out" /mnt/xw || xfs_die "mount failed"
sudo "$tool/walktest" create /mnt/xw /mnt/xw; rc=$?
sudo umount /mnt/xw
rm -rf "$tool"
[ $rc = 0 ] || xfs_die "fixture creation failed"
echo "$out"
