#!/usr/bin/env bash
# dirty2.sh OUT_IMG SEED -- make a fresh image (own file, /data's feature set) and leave a DIRTY
# log on it with a seed-chosen profile: log size (small logs wrap), logbsize (256k gives
# extended record headers), worker count, op count, mid-run syncfs (tail moves, LSN-skip paths),
# an inode-gc settle, intent-heavy ops (reflink, dedupe, exchangerange, punch/collapse/insert,
# xattrs incl. parent pointers), and the shutdown flavour (flushed / unflushed log). Linux's
# mount replay of a copy is the oracle (logcmp.sh). Own image only; sudo only for the loop mount.
. "$(dirname "$0")/lib.sh"
img="${1:?usage: dirty2.sh OUT_IMG SEED}"; seed="${2:?}"
case "$img" in /dev/*) xfs_die "refusing device path";; esac
RANDOM=$seed
lbs=(32k 32k 64k 128k 256k)
LBS=${lbs[$((RANDOM % ${#lbs[@]}))]}
WRAP=0; [ $((RANDOM % 3)) = 0 ] && WRAP=$((70 + RANDOM % 230))   # MiB of log traffic first (log is >= 64 MiB)
AGS=$((2 + RANDOM % 3)); WORKERS=$((2 + RANDOM % 4)); OPS=$((40 + RANDOM % 260))
PPTR=0; [ $((seed % 5)) = 0 ] && PPTR=1   # namespace-op storm (parent pointer ATTRI intents)
SYNCS=$((RANDOM % 3)); SETTLE=$((RANDOM % 2)); SHUT=$((RANDOM % 4))   # 0..2 flushed, 3 unflushed
rm -f "$img"; truncate -s 1G "$img"
mkfs.xfs -q -f -m crc=1,finobt=1,rmapbt=1,reflink=1,bigtime=1,inobtcount=1,metadir=0 \
  -i sparse=1,nrext64=1,exchange=1 -n parent=1,ftype=1 -d agcount=$AGS "$img" || xfs_die mkfs
xfs_check_version "$img" || xfs_die "version mismatch"
mnt="$(mktemp -d "${TMPDIR:-/tmp}/xfsmnt.XXXXXX")"
sudo mount -o loop,noatime,logbsize=$LBS "$img" "$mnt" || xfs_die "mount failed"
trap 'sudo umount "$mnt" 2>/dev/null; rmdir "$mnt" 2>/dev/null' EXIT
sudo chmod 777 "$mnt"
worker() { # worker ID OPS
  local id="$1" nops="$2" r=$((seed*1000+id+RANDOM)) i n m
  RANDOM=$r
  mkdir -p "$mnt/w$id"; cd "$mnt/w$id" || return
  for i in $(seq 1 "$nops"); do
    n=$((RANDOM % 40)); m=$((RANDOM % 40))
    op=$((RANDOM % 25))
    [ "$PPTR" = 1 ] && { pp=(0 4 9 19 5 3 4 9 0 13); op=${pp[$((RANDOM % 10))]}; }
    # after the settle sleep only ops that never unlink or replace an inode (strict comparisons)
    [ "${NOUNLINK:-0}" = 1 ] && case $op in 3|4|6|9|19) op=1;; esac
    case $op in
      0) : > "f$n";;
      1|2) xfs_io -f -c "pwrite -S $((RANDOM%250+1)) $((RANDOM%64*4096)) $((RANDOM%16*4096+1))" "f$n" >/dev/null 2>&1;;
      3) [ "${NOUNLINK:-0}" = 1 ] || rm -f "f$n";;
      4) mv -f "f$n" "f$m" 2>/dev/null;;
      5) mkdir -p "d$n"; : > "d$n/x$i";;
      6) [ "${NOUNLINK:-0}" = 1 ] || rm -rf "d$n";;
      7) xfs_io -c "reflink f$m" "f$n" >/dev/null 2>&1;;
      8) setfattr -n "user.k$((RANDOM%20))" -v "$(head -c $((RANDOM%3 == 0 ? 3000 : 20)) /dev/zero | tr '\0' x)" "f$n" 2>/dev/null;;
      9) ln -sf "f$n" "s$n"; ln -f "f$n" "h$n" 2>/dev/null;;
      10) xfs_io -c "truncate $((RANDOM%32*4096))" "f$n" >/dev/null 2>&1;;
      11) xfs_io -f -c "falloc 0 $((RANDOM%64*4096+4096))" "f$n" >/dev/null 2>&1;;
      12) xfs_io -c "fpunch $((RANDOM%8*4096)) $((RANDOM%8*4096+4096))" "f$n" >/dev/null 2>&1;;
      13) for k in $(seq 1 $((RANDOM % 80))); do : > "d$n/e$k" ; done 2>/dev/null;;
      14) xfs_io -c "dedupe f$m 0 0 65536" "f$n" >/dev/null 2>&1;;
      15) xfs_io -c "exchangerange f$m" "f$n" >/dev/null 2>&1;;
      16) xfs_io -c "fcollapse 0 4096" "f$n" >/dev/null 2>&1;;
      17) xfs_io -c "finsert 0 4096" "f$n" >/dev/null 2>&1;;
      18) xfs_io -c fsync "f$n" >/dev/null 2>&1;;
      19) mv -f "d$n" "d$m" 2>/dev/null;;
      20) xfs_io -c "pwrite -S 7 0 200000" "f$n" >/dev/null 2>&1; xfs_io -c "reflink f$n 0 4096 65536" "g$n" >/dev/null 2>&1;;
      22) # many-extent file then truncate: multi-transaction extent frees (EFI/EFD, RUI/RUD)
          xfs_io -f -c "pwrite -S 3 0 1m" "f$n" >/dev/null 2>&1
          for k in 1 3 5 7 9 11 13 15 17 19 21; do xfs_io -c "fpunch $((k*4096*4)) 8192" "f$n" >/dev/null 2>&1; done
          xfs_io -c "truncate 0" "f$n" >/dev/null 2>&1;;
      23) # reflink then overwrite (CoW): CUI/CUD, BUI/BUD, RUI/RUD
          xfs_io -f -c "pwrite -S 5 0 256k" "f$n" >/dev/null 2>&1; xfs_io -c "reflink f$n" "g$n" >/dev/null 2>&1
          xfs_io -c "pwrite -S 6 $((RANDOM%32*4096)) 8192" -c fsync "g$n" >/dev/null 2>&1;;
      24) xfs_io -f -c "pwrite -S 8 0 65536" "e$n" >/dev/null 2>&1; xfs_io -f -c "pwrite -S 9 0 65536" "e$m" >/dev/null 2>&1
          xfs_io -c "exchangerange e$m" "e$n" >/dev/null 2>&1;;
      21) setfattr -x "user.k$((RANDOM%20))" "f$n" 2>/dev/null;;
    esac
    if [ "$id" = 1 ] && [ "$SYNCS" -gt 0 ] && [ $((i % (nops / (SYNCS+1) + 1))) = 0 ]; then sudo xfs_io -c syncfs "$mnt" >/dev/null 2>&1; fi
  done
}
PUSH=0; [ $((RANDOM % 2)) = 0 ] && PUSH=1
if [ "$PUSH" = 1 ]; then # forces log checkpoints at arbitrary points so intents and dones split
  pidf="$(mktemp "${TMPDIR:-/tmp}/xfspush.XXXXXX")"
  bash -c 'echo $$ > "$2"; while :; do xfs_io -f -c "pwrite 0 4096" -c fsync "$1/push" >/dev/null 2>&1; sleep 0.00$((RANDOM%5)); done' _ "$mnt" "$pidf" &
  pusher=$!
fi
[ "$WRAP" -gt 0 ] && python3 -I "$XFS_HERE/wrapload.py" "$mnt" "$seed" "$WRAP"
for id in $(seq 1 "$WORKERS"); do worker "$id" "$OPS" & done
if [ -n "${pusher:-}" ]; then # stop the pusher and its children, then reap it
  pkill -9 -P "$pusher" 2>/dev/null; kill -9 "$pusher" 2>/dev/null; wait "$pusher" 2>/dev/null; rm -f "$pidf"
fi
wait
if [ "$SETTLE" = 1 ]; then sleep 4; NOUNLINK=1; for id in 1 2; do worker "$id" 25 & done; wait; fi
if [ "$SHUT" = 3 ]; then sudo xfs_io -x -c "shutdown" "$mnt" >/dev/null 2>&1
else sudo xfs_io -x -c "shutdown -f" "$mnt" >/dev/null 2>&1; fi
cd /; for i in 1 2 3 4 5 6; do sudo umount "$mnt" 2>/dev/null && break; sleep 1; done
mountpoint -q "$mnt" && xfs_die "could not unmount $mnt"
trap - EXIT; rmdir "$mnt"
echo "dirty2 $img seed=$seed wrap=$WRAP logbsize=$LBS ags=$AGS workers=$WORKERS ops=$OPS syncs=$SYNCS settle=$SETTLE push=$PUSH pptr=$PPTR shut=$SHUT"
