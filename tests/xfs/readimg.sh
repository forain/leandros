#!/usr/bin/env bash
# readimg.sh xsp|xr [OUT] -- extra images for the read-path walk (lane xfsread), with the
# same feature set as /data (version string checked), plus their Linux oracle manifests.
#   xsp  512 MiB: free space shredded into 16 KiB holes before the inode chunks are made, so the
#        inode btree holds SPARSE chunks (holemask != 0); many names, xattrs, symlinks on top
#   xr   xm geometry (32 AGs, /data log), populate.sh tree + stress: 12000-extent file (bmbt
#        of height 2), xattr fork in btree format (interleaved remote values), 255 byte and
#        unicode names, deep path, many hard links, all special types
# Sudo loop mounts of OWN images only; never a device.
. "$(dirname "$0")/lib.sh"
kind="${1:?usage: readimg.sh xsp|xr [OUT]}"; out="${2:-$XFS_IMG_DIR/$kind.img}"
case "$out" in /dev/*) xfs_die "refusing device path";; esac
feat=(-m crc=1,finobt=1,rmapbt=1,reflink=1,bigtime=1,inobtcount=1,metadir=0 -i sparse=1,nrext64=1,exchange=1 -n parent=1,ftype=1)
mkdir -p "$(dirname "$out")"; rm -f "$out"
case "$kind" in
  xsp) truncate -s 512M "$out"; mkfs.xfs -q -f "${feat[@]}" -d agcount=2 "$out" || xfs_die mkfs;;
  xr)  cp --sparse=always "$XFS_IMG_DIR/xm.img" "$out"
       [ "$(xfs_db -r -c 'sb 0' -c 'p icount' "$out" | sed 's/.*= //')" -lt 100 ] || xfs_die "xm.img is not pristine"
       "$XFS_HERE/populate.sh" "$out" 7;;
  *) xfs_die "unknown kind $kind";;
esac
xfs_check_version "$out" || { rm -f "$out"; xfs_die "image rejected: version string differs from /data"; }
mnt="$(mktemp -d "${TMPDIR:-/tmp}/xfsmnt.XXXXXX")"
sudo mount -o loop,noatime "$out" "$mnt" || xfs_die "mount failed"
trap 'sudo umount "$mnt" 2>/dev/null; rmdir "$mnt" 2>/dev/null' EXIT
sudo python3 - "$mnt" "$kind" <<'PY'
import os, sys
root, kind = sys.argv[1], sys.argv[2]
os.chdir(root)
def names(prefix, n): return [f"{prefix}{i}" for i in range(n)]
if kind == "xsp":
    os.mkdir("fill")
    n = 0
    try:
        while True:                       # fill the filesystem with 16 KiB files
            fd = os.open(f"fill/f{n}", os.O_CREAT | os.O_WRONLY)
            os.posix_fallocate(fd, 0, 16384); os.close(fd); n += 1
    except OSError as e:
        print("fill stopped after", n, "files:", e)
    # free every 4th 16 KiB file: 16 KiB holes, nothing larger
    for i in range(0, n, 4):
        if os.path.getsize(f"fill/f{i}") == 16384: os.unlink(f"fill/f{i}")
    os.sync()
    os.mkdir("sub")
    for d in range(40):
        os.mkdir(f"sub/d{d}")
        for i in range(25):
            p = f"sub/d{d}/x{i}"
            with open(p, "w") as f: f.write("data %d %d\n" % (d, i))
            os.setxattr(p, "user.k", b"v%d" % i)
        os.symlink(f"../d{d}/x0", f"sub/d{d}/lnk")
    os.mkdir("many")
    try:
        for i in range(140000):            # more than the free inodes left: new chunks must be sparse
            open(f"many/file{i:05}_with_a_name", "w").close()
    except OSError as e:
        print("many stopped at", i, e)       # the filesystem is meant to run out
    os.sync()
else:
    os.mkdir("stress"); os.chdir("stress")
    fd = os.open("manyext", os.O_CREAT | os.O_WRONLY)
    for i in range(12000):
        os.pwrite(fd, b"%07d\n" % i + b"x" * 4000, i * 8192)
    os.fsync(fd); os.close(fd)
    # xattr fork in btree format: remote values interleaved with data blocks of another file
    open("attrbt", "w").close(); a = os.open("attrbt", os.O_RDONLY)
    fd2 = os.open("spacer", os.O_CREAT | os.O_WRONLY)
    for i in range(80):
        os.setxattr("attrbt", f"user.big{i:03}", bytes([65 + i % 26]) * 6000)
        os.pwrite(fd2, b"s" * 4096, i * 4096); os.fsync(fd2)
    os.close(fd2)
    os.mkdir("names")
    for nm in ["n" * 255, "éè中文" * 20, "a b", "-dash", "dot.", ".hidden", "tab\there", "q'uote"]:
        open(os.path.join("names", nm), "w").close()
    d = "deep"
    for i in range(60):
        d = os.path.join(d, "level%02d" % i)
    os.makedirs(d); open(os.path.join(d, "bottom"), "w").write("deep\n")
    os.mkdir("links")
    open("links/target", "w").write("t")
    for i in range(300):
        os.link("links/target", f"links/hl{i:04}")
    for i in range(30):
        os.setxattr("links/target", f"trusted.t{i}", b"t" * i)
        os.setxattr("links/target", f"security.s{i}", b"s" * (i + 1))
    os.sync()
PY
for _ in 1 2 3 4 5 6 7 8 9 10; do sudo umount "$mnt" 2>/dev/null && break; sleep 1; done
mountpoint -q "$mnt" && xfs_die "cannot unmount $mnt"
trap - EXIT; rmdir "$mnt"
"$XFS_HERE/oracle.sh" tree "$out" >/dev/null
"$XFS_HERE/oracle.sh" repair "$out" || xfs_die "xfs_repair -n not clean on $out"
echo "$out"
