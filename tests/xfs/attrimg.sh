#!/usr/bin/env bash
# attrimg.sh OUT [KIND] -- the base image of lane xfsattr1: a no-parent-pointer image (KIND xf: 1 KiB blocks, xg: 4 KiB,
# xi: 4 KiB blocks and 2 KiB inodes) with Linux-made attributes in every form the writer handles, made through a loop mount
# of the image file only: short form (user, trusted, security), a leaf (a value of 300 bytes, 30 small ones), remote values,
# files with data (extents, and a fragmented one with a btree format data fork), directories, a symlink, a fifo and an
# inode whose attribute fork Linux removed again.
. "$(dirname "$0")/lib.sh"
out="${1:?usage: attrimg.sh OUT [xf|xg|xi]}"; kind="${2:-xf}"
"$XFS_HERE/mkimg.sh" "$kind" "$out" >/dev/null || xfs_die "mkimg $kind failed"
xfs_guard_image "$out"
[ -z "$(losetup -j "$out" 2>/dev/null)" ] || xfs_die "stale loop device on $out"
mnt="$(mktemp -d "$(dirname "$out")/amnt.XXXXXX")"
sudo mount -o loop,noatime "$out" "$mnt" || xfs_die "mount failed"
trap 'sudo umount "$mnt" 2>/dev/null; rmdir "$mnt" 2>/dev/null' EXIT
sudo bash -c '
cd "$1" || exit 1
mkdir d0 d1 d2 d3
for i in $(seq -w 0 23); do touch f$i; done
echo data > f10
dd if=/dev/zero of=f11 bs=4096 count=25 status=none
for i in $(seq 0 3 130); do dd if=/dev/zero of=f12 bs=4096 count=1 seek=$i conv=notrunc status=none; done
ln -s some/target sl; mkfifo p
touch d0/in0 d0/in1
setfattr -n user.a -v v f00
setfattr -n user.a -v one f01; setfattr -n user.b -v "" f01; setfattr -n trusted.t -v two f01; setfattr -n security.s -v three f01
setfattr -n user.big -v "$(head -c 300 /dev/zero | tr "\0" x)" f02
setfattr -n user.small -v s f02
setfattr -n user.rem -v "$(head -c 9000 /dev/zero | tr "\0" r)" f03
setfattr -n user.rem2 -v "$(head -c 2000 /dev/zero | tr "\0" q)" f03
for i in $(seq -w 1 30); do setfattr -n user.n$i -v "value-number-$i-xxxxxxxx" f04; done
setfattr -n user.a -v v f10; setfattr -n user.b -v bb f10
setfattr -n user.a -v v f11; setfattr -n trusted.t -v tt f11
setfattr -n user.a -v v f12; setfattr -n user.z -v zz f12
setfattr -n user.d -v dir d0; setfattr -n user.e -v e d0
setfattr -n security.x -v sec d1
setfattr -n user.long -v "$(head -c 400 /dev/zero | tr "\0" l)" d2
setfattr -h -n trusted.l -v sym sl
setfattr -n trusted.p -v fifo p
setfattr -n user.tmp -v t f13; setfattr -x user.tmp f13
setfattr -n user.a -v v d0/in0
' _ "$mnt"
sudo umount "$mnt" && trap - EXIT && rmdir "$mnt"
echo "$out"
