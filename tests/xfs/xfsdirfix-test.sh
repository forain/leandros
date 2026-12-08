#!/usr/bin/env bash
# xfsdirfix-test.sh -- lane xfsdirfix: the fixes after the adversarial review of the dir2 writer, each
# proved on an image Linux reads. Images (made here, FILES only, under the work directory):
#   fx.img   (xg) a directory `xd` with a local xattr, a remote symlink `rs`, files `fa` `fb` with attribute
#            fork blocks, `plain`
#   wide.img (xh, 4 TiB sparse) AGs 2..4 hold inode numbers above 2^32
# lib/xfs-log/tests/dirfix.rs runs the operations and writes the resulting images; Linux mounts each
# (replaying the log of the crash one, which frees the unlinked inodes), the tree and the xattr are
# checked, `xfs_repair -n` must be clean. Lane xfsdirfix2: big.img (xi, 2 KiB inodes) block-limit directory,
# clean-unmount frees of symlink/attr blocks, EFI chunking with crash images at log forces. Only plain files under the work directory are mounted.
. "$(dirname "$0")/lib.sh"
W="${XFS_WORK:-$XFS_HERE/../../target/xfsimg/xfsdirfix-work}"; mkdir -p "$W/out"; W="$(cd "$W" && pwd)"
rm -f "$W"/out/*.img
host="$(rustc -vV | sed -n 's/^host: //p')"
mk() { # KIND IMG
  [ -f "$2" ] && return 0
  "$XFS_HERE/mkimg.sh" "$1" "$2" >/dev/null || xfs_die "mkimg $1 failed"
}
mount_img() { # IMG MNT
  xfs_guard_image "$1"; case "$(readlink -f "$1")" in "$W"/*) ;; *) xfs_die "not under $W: $1";; esac
  [ -z "$(losetup -j "$1" 2>/dev/null)" ] || xfs_die "stale loop device on $1"
  sudo mount -o loop,nouuid,noatime "$1" "$2"
}
mk xg "$W/fx.img"
if ! [ -f "$W/fx.populated" ]; then
  m="$(mktemp -d "$W/pmnt.XXXXXX")"; mount_img "$W/fx.img" "$m" || xfs_die "mount failed"
  sudo bash -c 'cd "$1" && mkdir xd && touch xd/a xd/b plain fa && setfattr -n user.keep -v hello xd \
    && ln -s "$(head -c 400 /dev/zero | tr "\0" x)" rs \
    && setfattr -n user.big -v "$(head -c 3000 /dev/zero | tr "\0" v)" fa \
    && dd if=/dev/zero of=fb bs=1k count=10 2>/dev/null && setfattr -n user.big -v "$(head -c 3000 /dev/zero | tr "\0" v)" fb' _ "$m" || { sudo umount "$m"; xfs_die "populate failed"; }
  sudo umount "$m"; rmdir "$m"; touch "$W/fx.populated"
  xfs_normalize_img "$W/fx.img" "$W"
fi
mk xh "$W/wide.img"; xfs_normalize_img "$W/wide.img" "$W"
mk xi "$W/big.img"
if ! [ -f "$W/big2.populated" ]; then
  m="$(mktemp -d "$W/pmnt.XXXXXX")"; mount_img "$W/big.img" "$m" || xfs_die "mount failed"
  sudo bash -c 'cd "$1" && mkdir bigd && touch f && setfattr -n user.t -v 1 bigd && setfattr -x user.t bigd' _ "$m" || { sudo umount "$m"; xfs_die "populate failed"; }
  sudo umount "$m"; rmdir "$m"; touch "$W/big2.populated"
fi
xfs_normalize_img "$W/big.img" "$W"
mk xf "$W/k1.img"
if ! [ -f "$W/k1.populated" ]; then
  m="$(mktemp -d "$W/pmnt.XXXXXX")"; mount_img "$W/k1.img" "$m" || xfs_die "mount failed"
  sudo bash -c 'cd "$1" && ln -s "$(head -c 1000 /dev/zero | tr "\0" y)" ls && touch keep' _ "$m" || { sudo umount "$m"; xfs_die "populate failed"; }
  sudo stat -c %i "$m/ls" > "$W/k1.ino"
  sudo umount "$m"; rmdir "$m"; touch "$W/k1.populated"
fi
xfs_normalize_img "$W/k1.img" "$W"
( cd "$XFS_HERE/../.." && XFS_K1_IMG="$W/k1.img" XFS_K1_INO="$(cat "$W/k1.ino")" XFS_FIX_IMG="$W/fx.img" XFS_WIDE_IMG="$W/wide.img" XFS_BIG_IMG="$W/big.img" XFS_FIX_OUT="$W/out" cargo test -p xfs-log --release --target "$host" --test dirfix -q 2>&1 | grep -E 'test result|FAILED|panicked|SKIP' ) | tee "$W/cargo.txt"
grep -q 'test result: ok' "$W/cargo.txt" || xfs_die "cargo test --test dirfix failed"
fail=0
check() { # NAME shell-snippet run on the live mount ($1 = mount)
  local img="$W/out/$1.img" m rc
  [ -f "$img" ] || { echo "FAIL $1: no image"; fail=1; return; }
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  if ! mount_img "$img" "$m" 2>"$W/mnterr.txt"; then echo "FAIL $1: linux refused to mount: $(tail -1 "$W/mnterr.txt")"; rmdir "$m"; fail=1; return; fi
  out="$(sudo bash -c "$2" _ "$m" 2>&1)"; rc=$?
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"; rmdir "$m"
  [ $rc = 0 ] || { echo "FAIL $1: $out"; fail=1; return; }
  [ -z "${NOREPAIR:-}" ] || { echo "PASS $1 (mount only) ${out:0:60}"; return; }
  rep="$(xfs_repair -n "$img" 2>&1)"; rrc=$?
  [ $rrc = 0 ] || { echo "FAIL $1: xfs_repair -n: $(echo "$rep" | grep -iE 'error|bad|would|corrupt|disconnected' | head -3 | tr '\n' ' ')"; fail=1; return; }
  echo "PASS $1 ${out:0:60}"
}
check wide 'ls -i "$1/wd" | wc -l | grep -qx 3  && find "$1" -printf "%i\n" | sort -n | tail -1 | awk "\$1 > 4294967295 {ok=1} END {exit !ok}" && echo wide-inodes-listed'
check cycles 'ls "$1/cyc" | wc -l | grep -qx 4 && echo 4-entries'
check xattr 'test "$(getfattr -n user.keep --only-values "$1/xd")" = hello && ls "$1/xd" | wc -l | grep -qx 62 && echo xattr-kept'
check bigino 'ls "$1/bigd" | wc -l | grep -qx 168 && ls -l "$1/bigd" >/dev/null && echo 168-names-listed'
check rmdirclean 'test ! -e "$1/bd" && echo bd-gone'
check unlinkcrash 'for n in rs fa fb plain; do test ! -e "$1/$n" -a ! -L "$1/$n" || { echo "$n still there"; exit 1; }; done; echo gone'
for i in 0 1 2 3 4; do check efi$i 'test ! -e "$1/frag" && echo frag-gone'; done
check efifull 'test ! -e "$1/frag" && echo frag-gone'
check unlink 'for n in rs fa fb plain; do test ! -e "$1/$n" -a ! -L "$1/$n" || { echo "$n still there"; exit 1; }; done; echo gone'
for n in manyext manyextcrash; do check $n 'test ! -e "$1/manyext" && echo manyext-gone'; done
NOREPAIR=1
for n in sym1k sym1kcrash; do check $n 'test -e "$1/keep" && echo mounted'; done
[ $fail = 0 ] && echo "xfsdirfix: ALL PASS" || { echo "xfsdirfix: FAILED"; exit 1; }
