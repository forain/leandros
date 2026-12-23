#!/usr/bin/env bash
# mkimg.sh xs|xm|xl|xa|xf|xg|xi|xh|xq [OUT]  -- make a sparse XFS image with /data's exact feature set.
#   xa  512 MiB, 1 KiB blocks, agcount 4 (small btree blocks: splits with few extents; allocimg.sh)
#   xf  like xa but without parent pointers (files carry no attribute fork; the rmap flags scenario of
#       xfsalloc-test.sh; NOT /data's feature set, never used for read tests)
#   xg  like xs (4 KiB blocks, 1 GiB) without parent pointers (lane xfsdir: namespace writes; NOT /data's feature set)
#   xi  like xg with 2 KiB inodes (a 1872-byte fork: short form directories of ~169 names; lane xfsdirfix2)
#   xh  4 TiB sparse, 5 AGs of 0.8 TiB, no parent pointers (inode numbers above 2^32 in AG 2..4; lane xfsdirfix)
#   xq  like xg with 64 AGs of 16 MiB (a filesystem grown from a small image; lane xfsw4)
#   xs  1 GiB,   agcount 4,  default log      (fast unit tests)
#   xm  32 GiB,  agcount 32, log 177410 blks  (full-fidelity geometry)
#   xl  1.4 TiB, /data geometry (agsize 11354248, 363335936 blks), sparse
# XFS_PROTO=FILE: populate the image from a protofile (mkfs.xfs -p).
. "$(dirname "$0")/lib.sh"
kind="${1:?usage: mkimg.sh xs|xm|xl|xa|xf|xg|xi|xh|xq [OUT]}"
out="${2:-$XFS_IMG_DIR/$kind.img}"
mkdir -p "$(dirname "$out")"
case "$out" in /dev/*) xfs_die "refusing device path";; esac
feat=(-m crc=1,finobt=1,rmapbt=1,reflink=1,bigtime=1,inobtcount=1,metadir=0
      -i sparse=1,nrext64=1,exchange=1 -n parent=1,ftype=1)
rm -f "$out"
case "$kind" in
  xf) truncate -s 512M "$out"; geo=(-b size=1024 -d agcount=4); feat=("${feat[@]/parent=1/parent=0}");;
  xg) truncate -s 1G "$out"; geo=(-d agcount=4); feat=("${feat[@]/parent=1/parent=0}");;
  # (mkfs refuses AGs this small outside its own test suite, xfs_growfs makes them)
  xq) truncate -s 1G "$out"; geo=(-d agsize=16m -l size=13m); feat=("${feat[@]/parent=1/parent=0}"); export TEST_DIR=x TEST_DEV=x QA_CHECK_FS=x;;
  xi) truncate -s 1G "$out"; geo=(-d agcount=4 -i size=2048); feat=("${feat[@]/parent=1/parent=0}");;
  xh) truncate -s 4T "$out"; geo=(-d agcount=5 -l size=64m); feat=("${feat[@]/parent=1/parent=0}");;
  xa) truncate -s 512M "$out"; geo=(-b size=1024 -d agcount=4);;
  xs) truncate -s 1G "$out"; geo=(-d agcount=4);;
  xm) truncate -s 32G "$out"; geo=(-d agcount=32 -l size=177410b);;
  xl) truncate -s $((363335936*4096)) "$out"
      geo=(-d agsize=11354248b -l size=177410b);;
  *) xfs_die "unknown kind $kind";;
esac
mkfs.xfs -q -f ${XFS_PROTO:+-p "$XFS_PROTO"} "${feat[@]}" "${geo[@]}" "$out" || xfs_die "mkfs failed"
[ "$kind" = xf ] || [ "$kind" = xg ] || [ "$kind" = xh ] || [ "$kind" = xi ] || [ "$kind" = xq ] || xfs_check_version "$out" || { rm -f "$out"; xfs_die "image rejected: version string differs from /data"; }
echo "$out"
