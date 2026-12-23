#!/usr/bin/env bash
# xfsdir-test.sh [N] [JOBS] [BASE_SEED] -- lane xfsdir: create, mkdir, link, unlink, rmdir, rename and the
# inactivation of unlinked inodes in transactions (lib/xfs-log examples/xfsdir), the crash matrix of
# xfstrans-test.sh applied to it.
#
# Scenario "node": one directory of more than 5000 entries (node form), mixed and drained.
# The base image (dirimg.sh) holds Linux-made directories in the short, block and leaf forms. The
# workload grows the tree, mixes operations (rename across directories and over existing names, hard
# links, blocks for files), then drains everything. Every operation is checked against a model by the
# driver itself (readdir of every touched directory). For each seed the disk is rebuilt as it is after a
# crash at a journal event under the volatile-cache model of tests/common/sim.rs, then
#   ours  : our in-memory replay of the log: the whole tree (paths, inodes, types, link counts, read by
#           xfs-core from the replayed image) is the tree after some operation j >= the last durable
#           one, no allocated inode is neither reachable nor unlinked
#   linux : mount -o loop (replays, frees the unlinked inodes), a `find` on the live mount must list
#           the same paths/inodes/types/link counts as our reader (Linux's own directory code reads
#           our directories), umount, `xfs_repair -n` must be clean, the tree is again a state j >= acked,
#           allocated inodes == base + reachable (nothing leaked), AGI/sb counters == xfs_db
# Clean-unmount seeds: Linux mounts without replaying ("Ending clean mount"), repair is clean, counters
# equal xfs_db BEFORE Linux touches the image, the tree is the final state.
# XFSDIR_BREAK_CHECK=1 runs a small matrix against each deliberately broken variant (XFSDIR_BREAK=1,2,4,5,6,7,8,9; see `XLog::dir_break`:
# 1 no best-free table, 2 unsorted leaf table, 4 mkdir keeps the parent's link count, 5 a moved directory keeps its old
# "..", 6 ftype 0 in new entries, 7..9 the node form: parent hashes, free index, sibling pointers not kept; the loss of the cancel item of a freed directory block (3) is NOT caught: nothing in the
# workload reuses a freed directory block as unlogged data or as a new inode cluster, see tests/xfs/README.md) and requires every one to be caught.
# Only image FILES made here are ever mounted (guarded). Passing cases delete their images.
. "$(dirname "$0")/lib.sh"
N="${1:-24}"; JOBS="${2:-4}"; BASE="${3:-1}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsdir-work}"; mkdir -p "$W"
OUT="${OUT:-$W/results.txt}"; : > "$OUT"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsdir --example xfsinode --example xlog --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
export T W OUT XFS_HERE XFS_IMG_DIR
base="$XFS_IMG_DIR/dg.img"; [ -f "$base" ] || "$XFS_HERE/dirimg.sh" "$base" xg >/dev/null
xfs_normalize_img "$base" "$XFS_IMG_DIR"
nodeimg="$XFS_IMG_DIR/dgnode.img"; [ -f "$nodeimg" ] || "$XFS_HERE/dirnodeimg.sh" "$nodeimg" >/dev/null || xfs_die "dirnodeimg failed"
( cd "$XFS_HERE/../.." && XFS_DIR_IMG="$base" XFS_DIRNODE_IMG="$nodeimg" cargo test -p xfs-log --release --target "$host" --test dir -q 2>&1 | grep -E 'test result|FAILED|panicked' ) | tee "$W/cargo-dir.txt"
grep -q 'test result: ok' "$W/cargo-dir.txt" || xfs_die "cargo test --test dir failed"
export XFSWR_BREAK="${XFSWR_BREAK:-0}"
# linux_replay IMG: mount (replays), list the live tree into IMG.find, umount; refuses anything that is not a plain file of ours
linux_replay() {
  local img="$1" m
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"; case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime,nodiratime "$img" "$m" 2>"$W/mnterr.$(basename "$img").txt" || { rmdir "$m"; return 1; }
  xfs_note_mount "$m" "$(basename "$img")"
  sudo find "$m" -printf '/%P %i %y %n\n' 2>/dev/null | sed 's/ f / 1 /; s/ d / 2 /; s/ l / 7 /; s/ p / 5 /; s/ c / 3 /; s/ b / 4 /; s/ s / 6 /' | LC_ALL=C sort > "$img.find"
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"
  rmdir "$m"; rm -f "$W/mnterr.$(basename "$img").txt"
}
# find_eq IMG: what Linux listed on the live mount equals our reader's tree of the same image afterwards
find_eq() {
  local img="$1" a b
  a="$(grep -v '^HASH' <("$T/xfsdir" tree "$img") | LC_ALL=C sort)"; b="$(cat "$img.find")"
  [ "$a" = "$b" ] || { echo "find differs: $(diff <(echo "$a") <(echo "$b") | head -3 | tr '\n' ' ' | cut -c1-200)"; return 1; }
}
counts_eq() {
  local img="$1" ours a ic fr ib fb lv rt fl fr2 d sic sfr tic tfr
  ours="$("$T/xfsinode" counts "$img" 2>&1)" || { echo "view: $(echo "$ours" | grep -m1 -E 'FAILED')"; return 1; }
  while read -r tag a x1 ic x2 fr x3 ib x4 fb x5 lv x6 rt x7 fl x8 fr2 _; do
    [ "$tag" = AG ] || continue
    d="$(xfs_db -r -c "agi $a" -c 'p count freecount ino_blocks fino_blocks level root free_level free_root' "$img" | awk '{print $3}' | tr '\n' ' ')"
    [ "$ic $fr $ib $fb $lv $rt $fl $fr2 " = "$d" ] || { echo "AG $a counters ours $ic $fr $ib $fb $lv $rt $fl $fr2 xfs_db $d"; return 1; }
  done < <(echo "$ours")
  read -r _ _ tic _ tfr < <(echo "$ours" | grep ^TOTAL)
  read -r sic sfr < <(xfs_db -r -c 'sb 0' -c 'p icount ifree' "$img" | awk '{print $3}' | tr '\n' ' ')
  [ "$tic $tfr" = "$sic $sfr" ] || { echo "sb counters icount $sic ifree $sfr, AGIs $tic $tfr"; return 1; }
}
export -f linux_replay find_eq counts_eq xfs_guard_image xfs_die
runcase() { # seed vt k mode tag
  s="$1"; vt="$2"; k="$3"; mode="$4"; tag="$5"
  img="$W/$tag.img"; lx="$W/L$tag.img"; man="$img.manifest"
  export XFSDIR_SCEN="$vt"
  "$T/xfsdir" crash "$base" "$img" "$s" "$k" "$mode" $((s * 31 + 7 + k)) >/dev/null 2>"$W/$tag.err" || {
    echo "ERR $tag crash-gen: $(grep -m1 -E 'panicked|error' -A1 "$W/$tag.err" | tr '\n' ' ' | cut -c1-260)" >> "$OUT"; return; }
  ours="$("$T/xfsdir" state "$img" "$man" replay 2>&1 | tail -1)"
  rm -f "$lx"; cp --sparse=always "$img" "$lx"
  if ! linux_replay "$lx"; then echo "FAIL seed=$s $tag $vt k=$k mode=$mode linux-refused ours: $ours" >> "$OUT"; return; fi
  rep="$(xfs_repair -n "$lx" 2>&1)"; rrc=$?
  lin="$("$T/xfsdir" state "$lx" "$man" 2>&1 | tail -1)"
  st=PASS
  [ $rrc = 0 ] || st=FAIL-repair
  case "$ours" in STATE*OK) ;; *) st=FAIL-ours;; esac
  case "$lin" in STATE*OK) ;; *) st=FAIL-linux;; esac
  fe="$(find_eq "$lx")" || st=FAIL-find
  ce="$(counts_eq "$lx")" || st=FAIL-counts
  echo "$st seed=$s $tag $vt k=$k mode=$mode | ours: $ours | linux: $lin ${fe:+| $fe }${ce:+| $ce}" >> "$OUT"
  if [ "$st" = PASS ]; then rm -f "$img" "$lx" "$man" "$lx.find" "$W/$tag.err"; else echo "$rep" | tail -20 > "$W/fail-$tag.repair.txt"; fi
}
one() {
  s="$1"; export XFSDIR_SCEN=; ev="$("$T/xfsdir" events "$base" "$s" 2>/dev/null | awk '{print $2}')"
  k=$(( (s * 7919 + 13) % (ev + 1) )); [ $((s % 5)) = 0 ] && k=$ev
  runcase "$s" "" "$k" $((s % 3)) "d$s"
}
scencase() { # SCEN SEED K MODE
  runcase "$2" "$1" "$3" "$4" "$1-$2-$3-$4"
}
cleanone() {
  s="$1"; f="$W/f$s.img"; export XFSDIR_SCEN=; [ $((s % 2)) = 0 ] && export XFSDIR_SCEN=keep; [ $((s % 4)) = 3 ] && export XFSDIR_SCEN=nodekeep
  "$T/xfsdir" final "$base" "$f" "$s" >/dev/null 2>"$W/f$s.err" || { echo "ERR clean seed=$s gen: $(grep -m1 -E 'panicked' -A1 "$W/f$s.err" | tr '\n' ' ' | cut -c1-240)" >> "$OUT"; return; }
  rm -f "$W/f$s.err"
  st=PASS
  "$T/xlog" dump "$f" | head -1 | grep -q 'state CLEAN unmounted true' || st=FAIL-notclean
  ours="$("$T/xfsdir" state "$f" "$f.manifest" 2>&1 | tail -1)"; case "$ours" in STATE*OK) ;; *) st=FAIL-ours-before;; esac
  ce="$(counts_eq "$f")" || st=FAIL-counts-before
  linux_replay "$f" || st=FAIL-mount
  xfs_was_clean_mount "$(basename "$f")" || st=FAIL-notclean-mount
  xfs_repair -n "$f" >/dev/null 2>&1 || st=FAIL-repair
  lin="$("$T/xfsdir" state "$f" "$f.manifest" 2>&1 | tail -1)"
  case "$lin" in STATE*OK) ;; *) st=FAIL-state;; esac
  fe="$(find_eq "$f")" || st=FAIL-find
  ce2="$(counts_eq "$f")" || st=FAIL-counts-after
  echo "$st clean seed=$s ${XFSDIR_SCEN:-drain} ${fe:+| $fe }${ce:+| $ce }${ce2:+| $ce2}" >> "$OUT"
  [ $st = PASS ] && rm -f "$f" "$f.manifest" "$f.find"
}
export -f one cleanone scencase runcase
export base
seq "$BASE" $((BASE + N - 1)) | xargs -P "$JOBS" -I{} bash -c 'one {}'
seq "$BASE" $((BASE + 3)) | xargs -P 2 -I{} bash -c 'cleanone {}'
# scenarios: evenly spaced crash points of two seeds per scenario (every mode)
SC="$W/scen.txt"; : > "$SC"
# (the node scenario replays a workload of some 15000 operations per case: fewer points)
for spec in "big 2" "big 3" "tiny 5" "keep 6" "node 7"; do
  read -r vt sd <<< "$spec"
  pts="${SWEEP_K:-24}"; [ "$vt" = node ] && pts=$(( (pts + 2) / 3 ))
  export XFSDIR_SCEN="$vt"
  ev="$("$T/xfsdir" events "$base" $sd 2>/dev/null | awk '{print $2}')"
  for i in $(seq 1 "$pts"); do echo "$vt $sd $((ev * i / pts)) $((i % 3))" >> "$SC"; done
done
unset XFSDIR_SCEN
awk '!seen[$0]++' "$SC" > "$SC.u" && mv "$SC.u" "$SC"
NS=$(wc -l < "$SC")
xargs -P "$JOBS" -L1 bash -c 'scencase "$@"' _ < "$SC"
np=$(grep -c '^PASS seed' "$OUT"); nc=$(grep -c '^PASS clean' "$OUT")
for sc in big tiny keep node; do
  t=$(grep -c " $sc-" "$OUT"); p=$(grep -c "^PASS .* $sc-" "$OUT"); [ "$t" = 0 ] || echo "  scenario $sc: $p/$t"
done
echo "dir crash matrix: Linux replays ours, find == our tree, repair -n clean, counters == xfs_db $np/$((N + NS)) ($N random + $NS scenario cases), clean unmount $nc/4"
if [ "${XFSDIR_BREAK_CHECK:-0}" = 1 ] && [ -z "${XFSDIR_BREAK:-}" ]; then
  # Each deliberately broken variant must produce ITS expected classes (first word of the result line) and no other
  # failure class. The nested run's own results file is what is judged, never its exit status.
  declare -A BREAKEXP=( [1]='FAIL|FAIL-find' [2]='FAIL|FAIL-find|FAIL-notclean-mount' [4]='ERR|FAIL-find' [5]='FAIL-repair' [6]='ERR'
    [7]='ERR|FAIL|FAIL-repair|FAIL-find' [8]='ERR|FAIL|FAIL-repair|FAIL-find' [9]='ERR|FAIL|FAIL-repair|FAIL-find' )
  rm -f "$W/not-caught"
  for b in 1 2 4 5 6 7 8 9; do
    bw="$W/break$b"; XFSDIR_BREAK=$b XFS_WORK="$bw" OUT="$bw/results.txt" SWEEP_K=6 XFSDIR_BREAK_CHECK=0 "$0" 8 "$JOBS" 1 >"$W/break$b.log" 2>&1
    exp="${BREAKEXP[$b]}"; r="$bw/results.txt"
    good=$(grep -c -E "^($exp)[ ]" "$r" 2>/dev/null || echo 0)
    other=$(grep -E '^(FAIL|ERR)' "$r" 2>/dev/null | grep -v -E "^($exp)[ ]" | head -2 | cut -c1-200)
    echo "break $b: expected $exp: $good cases; classes: $(awk '{print $1}' "$r" 2>/dev/null | sort | uniq -c | tr '\n' ' ')"
    if [ "$good" -eq 0 ] || [ -n "$other" ]; then echo "break $b: NOT CAUGHT AS EXPECTED ${other:+(other class: $other)}"; touch "$W/not-caught"; fi
  done
  [ ! -e "$W/not-caught" ] || exit 1
fi
! grep -q -E '^(FAIL|ERR)' "$OUT"
