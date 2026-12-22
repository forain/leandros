#!/usr/bin/env bash
# recovimg.sh OUTDIR -- the dirty-log image set of the xfsrecov suite (gate G2) with Linux's
# recovered result for each as the oracle (OUTDIR/oracle-NAME/{tree,hashes,symlinks,xattrs}.txt).
#   xdirty-1..3  copies of the factory's dirty images (factory.sh), when present
#   xcr-1..6     crash images of the lib/xfs-log writer (xfstrans-test.sh generator): clean xs base,
#                crash at a journal event with the volatile-cache model (dropped/torn writes)
#   xd2-1..4     dirty2.sh profiles (log wrap, big logbsize, intents, shutdown flavours)
# Own image files only (guarded); sudo only for loop mounts of COPIES (oracle.sh replay).
. "$(dirname "$0")/lib.sh"
out="$(readlink -m "${1:?usage: recovimg.sh OUTDIR}")"; mkdir -p "$out"
case "$out" in /dev/*|/data|/data/) xfs_die "bad OUTDIR";; esac
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfstrans --example xlog --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
oracle() { # NAME: Linux-replayed reference of $out/NAME.img
  local n="$1"
  [ "$("$XFS_HERE/oracle.sh" logstate "$out/$n.img" "$out/oracle-$n")" = dirty ] || { echo "$n: log is not dirty, dropped"; rm -rf "$out/$n.img" "$out/oracle-$n"; return 1; }
  TMPDIR="$out" "$XFS_HERE/oracle.sh" replay "$out/$n.img" "$out/oracle-$n" >/dev/null || { echo "$n: oracle failed, dropped"; rm -rf "$out/$n.img" "$out/oracle-$n"; return 1; }
  rm -f "$out/oracle-$n/replayed.img"
  # a crash image can leave the root directory unreadable for the unprivileged find of oracle.sh tree
  [ -s "$out/oracle-$n/tree.txt" ] || { echo "$n: no tree manifest (unreadable root), dropped"; rm -rf "$out/$n.img" "$out/oracle-$n"; return 1; }
  echo "$n ready"
}
for i in 1 2 3; do
  [ -f "$XFS_IMG_DIR/xdirty-$i.img" ] || { echo "xdirty-$i: no $XFS_IMG_DIR/xdirty-$i.img, left out"; continue; }
  cp --sparse=always "$XFS_IMG_DIR/xdirty-$i.img" "$out/xdirty-$i.img"; oracle "xdirty-$i"
done
# crash images
xs="$out/xs.base.img"; cp --sparse=always "$XFS_IMG_DIR/xs.img" "$xs"; xfs_normalize_img "$xs" "$out"
for s in 1 2 3 4 5 6; do
  ev="$("$T/xfstrans" events "$xs" "$s" | awk '{print $2}')"
  k=$(( (s * 7919 + 13) % (ev + 1) )); mode=$((s % 3))
  n="xcr-$s"
  "$T/xfstrans" crash "$xs" "$out/$n.img" "$s" "$k" "$mode" $((s * 31 + 7 + k)) >/dev/null || { echo "$n: generator failed"; continue; }
  oracle "$n"
done
rm -f "$xs"
for s in 1 2 3 4; do
  n="xd2-$s"; "$XFS_HERE/dirty2.sh" "$out/$n.img" "$s" >/dev/null 2>&1 || { echo "$n: dirty2 failed"; continue; }
  oracle "$n"
done
ls "$out"
