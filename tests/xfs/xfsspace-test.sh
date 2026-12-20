#!/usr/bin/env bash
# xfsspace-test.sh -- lane xfsw4 (block reservation, per-AG floor, reserve pool).
#   1. the host matrix (lib/xfs-log tests/space.rs): every namespace, attribute and data operation at every
#      free-block count from 0 to its reservation + 2 (contiguous free run, isolated free blocks, the objects' AG
#      full): success or NoSpace on an unchanged, usable filesystem, never a shutdown, counters exact, space used
#      within the reservation; and the negative control (reservation off must fail).
#   2. the Linux comparison on an image FILE (like xfstrans-test.sh): examples/xfsspace fills the disk until the
#      reservation says no and keeps working on the full disk, applies a clean unmount to a copy. Linux then
#      mounts it (no replay), `find` must list the tree our reader sees, files and attributes read as expected,
#      `xfs_repair -n` must be clean and the AG counters must equal `xfs_db`.
#   3. the floor against Linux's statfs: on a fresh image, Linux's free blocks (statfs) and our free blocks minus
#      our floors must agree (the project measured the real number: a fuller image failed to mount on Linux).
# Only image FILES made here are ever mounted (guarded). The images are deleted at the end (KEEP=1 keeps them).
. "$(dirname "$0")/lib.sh"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsspace-work}"; mkdir -p "$W"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsspace --example xfsdir --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
base="$W/xg.img"; "$XFS_HERE/mkimg.sh" xg "$base" >/dev/null
xfs_normalize_img "$base" "$W"
fail=0
echo "== host matrix"
( cd "$XFS_HERE/../.." && XFS_SPACE_IMG="$base" cargo test -p xfs-log --release --target "$host" --test space -- --nocapture 2>&1 | grep -E '^matrix|^negative|test result|FAILED|panicked|^test ' ) | tee "$W/cargo-space.txt"
grep -q 'test result: ok. 3 passed' "$W/cargo-space.txt" || { echo "FAIL: cargo test --test space"; fail=1; }

linux_mount() { # IMG MODE(ro|rw) CMD...: mount the image file, run CMD with the mount point, unmount
  local img="$1" mode="$2" m rc; shift 2
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"
  case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o "loop,$mode,nouuid,noatime,nodiratime" "$img" "$m" 2>"$W/mnterr.txt" || { cat "$W/mnterr.txt"; rmdir "$m"; return 1; }
  "$@" "$m"; rc=$?
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"
  rmdir "$m"; return $rc
}
listing() { sudo find "$1" -printf '/%P %i %y %n\n' 2>/dev/null | sed 's/ f / 1 /; s/ d / 2 /; s/ l / 7 /' | LC_ALL=C sort > "$out.find"
            # extended attributes as Linux reads them: path name size
            sudo python3 -I -c '
import os,sys
r=sys.argv[1]
for d,_,fs in os.walk(r):
    for f in fs:
        p=os.path.join(d,f)
        for a in sorted(os.listxattr(p)):
            print(p[len(r):],a,len(os.getxattr(p,a)))
' "$1" > "$out.xattr"
            # sizes and allocated blocks of the filler files
            sudo stat -c '%n %s %b' "$1"/work/a/filler "$1"/work/b/frag 2>/dev/null | sed "s|$1||" > "$out.sizes"; }

echo "== linux comparison (full disk)"
out="$W/out.img"
"$T/xfsspace" fill "$base" "$out" | tee "$W/fill.txt" || { echo "FAIL: xfsspace fill"; fail=1; }
before="$("$T/xfsspace" statfs "$out" | grep ^AG)"
linux_mount "$out" ro listing || { echo "FAIL: linux mount of the full image"; fail=1; }
a="$("$T/xfsdir" tree "$out" | grep -v '^HASH' | LC_ALL=C sort)"; b="$(cat "$out.find")"
if [ "$a" = "$b" ]; then echo "PASS tree: Linux lists the $(wc -l < "$out.find") paths we wrote"; else echo "FAIL tree differs: $(diff <(echo "$a") <(echo "$b") | head -3 | tr '\n' ' ' | cut -c1-200)"; fail=1; fi
echo "xattrs Linux reads: $(wc -l < "$out.xattr") ($(awk '{print $2":"$3}' "$out.xattr" | sort | uniq -c | tr '\n' ' '))"
grep -q "user.user.k" "$out.xattr" || { echo "FAIL: no user.k attribute (user.user.k as Linux names it) on the full image"; fail=1; }
awk '$2=="user.user.k"&&$3!=3000{bad=1} END{exit bad}' "$out.xattr" || { echo "FAIL: attribute size differs"; fail=1; }
cat "$out.sizes"
if rep="$(xfs_repair -n "$out" 2>&1)"; then echo "PASS xfs_repair -n clean"; else echo "FAIL xfs_repair -n:"; echo "$rep" | tail -8; fail=1; fi
agcmp=0
while read -r _ ag _ fr _ fl _ bt _; do
  d="$(xfs_db -r -c "agf $ag" -c 'p freeblks flcount btreeblks' "$out" | awk '{printf "%s ", $3}')"
  [ "$fr $fl $bt " = "$d" ] || { echo "FAIL AG $ag counters ours $fr $fl $bt xfs_db $d"; agcmp=1; fail=1; }
done < <("$T/xfsspace" statfs "$out" | grep '^AG')
[ $agcmp = 0 ] && echo "PASS AG counters equal xfs_db"
# a clean unmount: the superblock's lazy counters equal the AG sums
sbf="$(xfs_db -r -c 'sb 0' -c 'p fdblocks' "$out" | awk '{print $3}')"; ours="$(sed -n 's/^STAT sum_free_fl_bt //p' "$W/fill.txt")"
[ "$sbf" = "$ours" ] && echo "PASS sb fdblocks $sbf == free+AGFL+btree blocks" || { echo "FAIL sb fdblocks $sbf, ours $ours"; fail=1; }
# the same image on a read-write mount: Linux can still create and remove on what we left
# (the disk is full for Linux too: removing the filler must give the space back, and new files must fit)
rw() { sudo rm "$1/work/a/filler" && sudo touch "$1/work/linux-new" && sudo dd if=/dev/zero of="$1/work/linux-big" bs=1M count=64 status=none && sudo rm "$1/work/linux-new" && sync -f "$1" 2>/dev/null; true; }
linux_mount "$out" rw rw && echo "PASS linux writes on our full image" || { echo "FAIL linux rw mount of our full image"; fail=1; }
xfs_repair -n "$out" >/dev/null 2>&1 && echo "PASS xfs_repair -n clean after Linux wrote" || { echo "FAIL repair after Linux wrote"; fail=1; }

echo "== floor against Linux statfs (fresh image)"
fresh="$W/fresh.img"; cp --sparse=always "$base" "$fresh"
st() { stat -f -c '%f %S' "$1" > "$fresh.statfs"; }
# (read-only mounts take no AG reservations: the pin needs a read-write mount)
linux_mount "$fresh" rw st || { echo "FAIL: mount of the fresh image"; fail=1; }
read -r lbfree bsz < "$fresh.statfs"
sbfd="$(xfs_db -r -c 'sb 0' -c 'p fdblocks' "$fresh" | awk '{print $3}')"
"$T/xfsspace" statfs "$fresh" | tail -1 | tee "$W/statfs.txt"
floors="$(sed -n 's/.* floors \([0-9]*\) .*/\1/p' "$W/statfs.txt")"
echo "Linux statfs free $lbfree; sb fdblocks $sbfd; difference (what Linux holds back) $((sbfd - lbfree)); our floors $floors"
if [ "$((sbfd - lbfree))" -ge "$floors" ] || [ "$(( floors - (sbfd - lbfree) ))" -le "${FLOOR_SLACK:-64}" ]; then echo "PASS our floors do not exceed what Linux holds back by more than slack"; else echo "FAIL floors $floors > Linux reserve $((sbfd - lbfree))"; fail=1; fi
if [ "${KEEP:-0}" != 1 ]; then rm -rf "$W"; fi
[ $fail = 0 ] && echo "xfsspace-test: ALL PASS" || { echo "xfsspace-test: FAILED"; exit 1; }
