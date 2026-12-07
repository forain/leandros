#!/usr/bin/env bash
# xfsinode-test.sh [N] [JOBS] [BASE_SEED] -- lane xfsinode: create and remove inodes in transactions
# (lib/xfs-log examples/xfsinode), the crash matrix of xfstrans-test.sh applied to it.
#
# The workload creates inodes the way O_TMPFILE does (allocated with link count 0 and put on the AGI
# unlinked list in the same transaction), removes them again (off the list, freed) in a random
# order, growing to a peak, mixing, then draining. Chunks are created (ICREATE item, cluster
# buffers that only go home) and released as the peak rises and falls; on the image xp, whose free
# space Linux fragmented, the chunks are sparse (holemask records, granules merged into a region).
# For each seed the disk is rebuilt as it is after a crash at a journal event, under the
# volatile-cache model of tests/common/sim.rs, then
#   ours  : our in-memory replay of the log: the live set must be one of the states since the last
#           durable commit, exactly the inodes of the unlinked lists (bucket, link count 0, regular
#           file, bigtime + nrext64 flags); inobt, finobt, AGI counters and btree block counts agree
#   linux : mount -o loop (replays the log and frees every listed inode), umount, `xfs_repair -n`
#           must be clean, the inode records must be the base's again (nothing leaked), and our own
#           counters (AGI count/freecount/ino_blocks/fino_blocks, sb icount/ifree) equal `xfs_db`.
# Seeds with a clean unmount: Linux mounts without replaying, `xfs_repair -n` is clean, our counters
# are equal to xfs_db's BEFORE Linux touches the image.
# XFSINODE_BREAK_CHECK=1 runs a small matrix against each deliberately broken allocator variant
# (XFSINODE_BREAK=1..5, see lib/xfs-log/src/ialloc.rs) and requires every one to be caught.
# Only image FILES made here are ever mounted (guarded). Passing cases delete their images.
. "$(dirname "$0")/lib.sh"
N="${1:-24}"; JOBS="${2:-4}"; BASE="${3:-1}"
# XFS_KIND=xs runs on the 4 KiB-block image (/data's block size; no sparse image there), xa (default) on the
# 1 KiB one. Scenarios big (inobt + finobt splits, collapse, regrow into freed space) and full (the AG fills
# up at the edge of a split): lane xfswrfix.
KIND="${XFS_KIND:-xa}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsinode-work${XFS_KIND:+-$XFS_KIND}}"; mkdir -p "$W"
OUT="${OUT:-$W/results.txt}"; : > "$OUT"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsinode --example xlog --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
export T W OUT XFS_HERE XFS_IMG_DIR
xa="$XFS_IMG_DIR/$KIND.img"; [ -f "$xa" ] || "$XFS_HERE/allocimg.sh" "$xa" "$KIND" >/dev/null
xp="$XFS_IMG_DIR/xp.img"; [ "$KIND" != xa ] && xp="$xa"; [ -f "$xp" ] || "$XFS_HERE/sparseimg.sh" "$xp" >/dev/null
xfs_normalize_img "$xa" "$XFS_IMG_DIR"; xfs_normalize_img "$xp" "$XFS_IMG_DIR"
export XFSWR_BREAK="${XFSWR_BREAK:-0}"
linux_replay() { # IMG: mount (replays), umount; refuses anything that is not a plain file of ours
  local img="$1" m
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"; case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime,nodiratime "$img" "$m" 2>"$W/mnterr.$(basename "$img").txt" || { rmdir "$m"; return 1; }
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"
  rmdir "$m"; rm -f "$W/mnterr.$(basename "$img").txt"
}
# counts_eq IMG: our per-AG inode counters (also structurally checked) equal xfs_db's, and the
# superblock's icount/ifree equal their sums.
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
export -f linux_replay xfs_guard_image xfs_die counts_eq
runcase() { # seed base vt k mode tag
  s="$1"; base="$2"; vt="$3"; k="$4"; mode="$5"; tag="$6"
  img="$W/$tag.img"; lx="$W/L$tag.img"; man="$img.manifest"
  case "$vt" in sparse|tiny|big|full) export XFSINODE_SCEN="$vt";; esac
  "$T/xfsinode" crash "$base" "$img" "$s" "$k" "$mode" $((s * 31 + 7 + k)) >/dev/null 2>"$W/$tag.err" || {
    # the allocator's own post-commit structure check refusing a broken variant is a verdict
    if grep -q -E 'ialloc: Corrupt\(|Check\(' "$W/$tag.err"; then echo "FAIL-selfcheck $tag allocator self-check: $(grep -m1 -A1 panicked "$W/$tag.err" | tail -1 | cut -c1-120)" >> "$OUT"
    else echo "ERR $tag crash-gen: $(grep -m1 -E 'panicked|error' "$W/$tag.err" | cut -c1-160)" >> "$OUT"; fi; return; }
  ours="$("$T/xfsinode" state "$img" "$man" replay 2>&1 | tail -1)"
  rm -f "$lx"; cp --sparse=always "$img" "$lx"
  if ! linux_replay "$lx"; then echo "FAIL seed=$s $tag $vt k=$k mode=$mode linux-refused ours: $ours" >> "$OUT"; return; fi
  rep="$(xfs_repair -n "$lx" 2>&1)"; rrc=$?
  lin="$("$T/xfsinode" state "$lx" "$man" 2>&1 | tail -1)"
  st=PASS
  [ $rrc = 0 ] || st=FAIL-repair
  case "$ours" in STATE*OK) ;; *) st=FAIL-ours;; esac
  case "$lin" in STATE*OK) ;; *) st=FAIL-linux;; esac
  ce="$(counts_eq "$lx")" || st=FAIL-counts
  echo "$st seed=$s $tag $vt k=$k mode=$mode | ours: $ours | linux: $lin ${ce:+| $ce}" >> "$OUT"
  if [ "$st" = PASS ]; then rm -f "$img" "$lx" "$man"; else echo "$rep" | tail -20 > "$W/fail-$tag.repair.txt"; fi
}
one() {
  s="$1"; base="$xa"; vt=clean; [ $((s % 3)) = 0 ] && [ "$xp" != "$xa" ] && { base="$xp"; vt=sparse; }
  XFSINODE_SCEN=; [ $vt = sparse ] && export XFSINODE_SCEN=sparse
  ev="$("$T/xfsinode" events "$base" "$s" 2>/dev/null | awk '{print $2}')"
  k=$(( (s * 7919 + 13) % (ev + 1) )); [ $((s % 5)) = 0 ] && k=$ev
  runcase "$s" "$base" "$vt" "$k" $((s % 3)) "i$s"
}
scencase() { # SCEN BASEKIND SEED K MODE
  local b="$xa"; [ "$2" = xp ] && b="$xp"
  runcase "$3" "$b" "$1" "$4" "$5" "$1-$3-$4-$5"
}
cleanone() {
  s="$1"; f="$W/f$s.img"; base="$xa"; export XFSINODE_SCEN=; [ $((s % 2)) = 0 ] && [ "$xp" != "$xa" ] && { base="$xp"; export XFSINODE_SCEN=sparse; }
  "$T/xfsinode" final "$base" "$f" "$s" >/dev/null 2>"$W/f$s.err" || {
    if grep -q -E 'ialloc: Corrupt\(|Check\(' "$W/f$s.err"; then echo "FAIL-selfcheck clean seed=$s allocator self-check" >> "$OUT"; else echo "ERR clean seed=$s gen" >> "$OUT"; fi; return; }
  rm -f "$W/f$s.err"
  st=PASS
  "$T/xlog" dump "$f" | head -1 | grep -q 'state CLEAN unmounted true' || st=FAIL-notclean
  ce="$(counts_eq "$f")" || st=FAIL-counts-before
  b="$(sudo dmesg | grep -c 'Ending clean mount')"
  linux_replay "$f" || st=FAIL-mount
  a="$(sudo dmesg | grep -c 'Ending clean mount')"
  [ "$a" -gt "$b" ] || st=FAIL-notclean-mount
  xfs_repair -n "$f" >/dev/null 2>&1 || st=FAIL-repair
  lin="$("$T/xfsinode" state "$f" "$f.manifest" 2>&1 | tail -1)"
  case "$lin" in STATE*OK) ;; *) st=FAIL-state;; esac
  ce2="$(counts_eq "$f")" || st=FAIL-counts-after
  echo "$st clean seed=$s ${XFSINODE_SCEN:-mixed} ${ce:+| $ce }${ce2:+| $ce2}" >> "$OUT"
  [ $st = PASS ] && rm -f "$f" "$f.manifest"
}
export -f one cleanone scencase runcase
export xa xp
seq "$BASE" $((BASE + N - 1)) | xargs -P "$JOBS" -I{} bash -c 'one {}'
seq "$BASE" $((BASE + 3)) | xargs -P 2 -I{} bash -c 'cleanone {}'
# scenarios: evenly spaced crash points of two seeds (every mode) on both images, and a small log
# space (the AIL is pushed constantly, the tail moves)
SC="$W/scen.txt"; : > "$SC"
SPECS=("mix xa 2 clean" "mix xp 6 sparse" "tiny xa 5 tiny" "big xa 2 big" "big xa 3 big" "full xa 2 full" "full xa 4 full")
[ "$xp" = "$xa" ] && SPECS=("mix xa 2 clean" "tiny xa 5 tiny" "big xa 2 big" "big xa 3 big" "full xa 2 full" "full xa 4 full")
for spec in "${SPECS[@]}"; do
  read -r sc bk sd vt <<< "$spec"
  b="$xa"; [ $bk = xp ] && b="$xp"
  XFSINODE_SCEN=; case "$vt" in sparse|tiny|big|full) export XFSINODE_SCEN="$vt";; esac
  ev="$("$T/xfsinode" events "$b" $sd 2>/dev/null | awk '{print $2}')"
  for i in $(seq 1 "${SWEEP_K:-24}"); do echo "$vt $bk $sd $((ev * i / ${SWEEP_K:-24})) $((i % 3))" >> "$SC"; done
done
unset XFSINODE_SCEN
awk '!seen[$0]++' "$SC" > "$SC.u" && mv "$SC.u" "$SC"
NS=$(wc -l < "$SC")
xargs -P "$JOBS" -L1 bash -c 'scencase "$@"' _ < "$SC"
np=$(grep -c '^PASS seed' "$OUT"); nc=$(grep -c '^PASS clean' "$OUT")
for sc in clean sparse tiny big full; do
  t=$(grep -c " $sc-" "$OUT"); p=$(grep -c "^PASS .* $sc-" "$OUT"); [ "$t" = 0 ] || echo "  scenario $sc: $p/$t"
done
echo "inode crash matrix: Linux replays ours, repair -n clean, counters == xfs_db $np/$((N + NS)) ($N random + $NS scenario cases), clean unmount $nc/4"
if [ "${XFSINODE_BREAK_CHECK:-0}" = 1 ] && [ -z "${XFSINODE_BREAK:-}" ]; then
  # Each deliberately broken allocator must fail with ITS expected class (first word of the result
  # line) and with no other class: a generator crash (ERR), a build, sudo or loop failure is not
  # "caught". 1 stale finobt and 4 agi freecount: the allocator's own structure check refuses (FAIL-selfcheck);
  # 2 no icreate: Linux refuses the log; 3 unlinked pointer not logged: Linux refuses, the allocated set
  # differs, or the clean image does not mount clean; 5 no bigtime/nrext64: our reader or the Linux mount of the clean image. The nested run's own results file is what is judged, never its exit status.
  declare -A BREAKEXP=( [1]='FAIL-selfcheck' [2]='FAIL|FAIL-notclean-mount' [3]='FAIL|FAIL-linux|FAIL-notclean-mount' [4]='FAIL-selfcheck' [5]='FAIL-ours|FAIL-notclean-mount' )
  rm -f "$W/not-caught"
  for b in 1 2 3 4 5; do
    bw="$W/break$b"; XFSINODE_BREAK=$b XFS_WORK="$bw" OUT="$bw/results.txt" SWEEP_K=6 XFSINODE_BREAK_CHECK=0 "$0" 8 "$JOBS" 1 >"$W/break$b.log" 2>&1
    exp="${BREAKEXP[$b]}"; r="$bw/results.txt"
    good=$(grep -c -E "^($exp)[ ]" "$r" 2>/dev/null || echo 0)
    other=$(grep -E '^(FAIL|ERR)' "$r" 2>/dev/null | grep -v -E "^($exp)[ ]" | head -2 | cut -c1-200)
    echo "break $b: expected $exp: $good cases; classes: $(awk '{print $1}' "$r" 2>/dev/null | sort | uniq -c | tr '\n' ' ')"
    if [ "$good" -eq 0 ] || [ -n "$other" ]; then echo "break $b: NOT CAUGHT AS EXPECTED ${other:+(other class: $other)}"; touch "$W/not-caught"; fi
  done
  [ ! -e "$W/not-caught" ] || exit 1
fi
! grep -q -E '^(FAIL|ERR)' "$OUT"
