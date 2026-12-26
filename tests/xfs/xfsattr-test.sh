#!/usr/bin/env bash
# xfsattr-test.sh [N] [JOBS] [BASE_SEED] -- lane xfsattr1: attribute set/replace/remove (short form, leaf, remote values,
# every conversion, fork growth and removal; lib/xfs-log examples/xfsattr), the crash matrix of xfstrans-test.sh applied to it.
#
# The base image (attrimg.sh, kind $XFSATTR_KIND, default xf = 1 KiB blocks; xg 4 KiB, xi 2 KiB inodes) holds Linux-made attributes.
# For each seed the disk is rebuilt as it is after a crash at a journal event under the volatile-cache model, then
#   ours  : our in-memory replay: the attributes (and data extent lists) of every inode, read by xfs-core, are the state after some
#           operation j >= the last durable one
#   linux : mount -o loop (replays) and `getfattr -R -d -m - -e hex` on the live mount must equal our dump of the image BEFORE
#           Linux touched it (Linux's attribute code reads our leaves, short forms and remote blocks), umount, `xfs_repair -n`
#           must be clean, the image is again a state j >= acked
# (getfattr does not list the attributes of the fifo /p: left out on both sides; extent lists are compared on our replay only,
# Linux frees unwritten blocks past EOF when it mounts)
# Clean-unmount seeds: Linux mounts without replaying ("Ending clean mount"), repair is clean, the dump equals the final state.
# XFSATTR_BREAK_CHECK=1 runs a small matrix against each deliberately broken variant (XFSATTR_BREAK=1,2,4,8,16; see
# `XLog::attr_brk`: 1 attribute fork never logged, 2 leaf entries unsorted, 4 wrong usedbytes, 8 di_nblocks not following the
# fork's blocks, 16 remote block offset 0) and requires every one to be caught.
# Only image FILES made here are ever mounted (guarded). Passing cases delete their images.
. "$(dirname "$0")/lib.sh"
N="${1:-24}"; JOBS="${2:-4}"; BASE="${3:-1}"
KIND="${XFSATTR_KIND:-xf}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsattr-work-$KIND}"; mkdir -p "$W"
OUT="${OUT:-$W/results.txt}"; : > "$OUT"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsattr --example xlog --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
export T W OUT XFS_HERE XFS_IMG_DIR
base="$W/ab.img"; [ -f "$base" ] || "$XFS_HERE/attrimg.sh" "$base" "$KIND" >/dev/null
xfs_normalize_img "$base" "$W"
# scenario `full`: the base with its free space taken by one file but a few blocks (sets run into NoSpace); Linux must
# find it clean before the workload runs on it
full="$W/full.img"
if [ ! -f "$full" ]; then
  "$T/xfsattr" fill "$base" "$full" 6 > "$W/fill.txt" 2>&1 || xfs_die "fill failed: $(tail -2 "$W/fill.txt")"
  xfs_repair_n "$full" > "$W/fill-repair.txt" 2>&1 || xfs_die "repair -n not clean on the filled base (see $W/fill-repair.txt)"
fi
export XFS_KEEP_CUTS="$W/cuts"; rm -rf "$XFS_KEEP_CUTS"; mkdir -p "$XFS_KEEP_CUTS"
linux_cut() {
  local m r=0
  xfs_guard_image "$1"
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid "$1" "$m" || { rmdir "$m"; return 1; }
  xfs_umount "$m" || r=1
  rmdir "$m"
  [ $r = 0 ] && xfs_repair_n "$1" > "$1.repair.txt" 2>&1
}
( cd "$XFS_HERE/../.." && XFS_ATTR_IMG="$base" cargo test -p xfs-log --release --target "$host" --test attr -q 2>&1 | grep -E 'test result|FAILED|panicked' ) | tee "$W/cargo-attr.txt"
grep -q 'test result: ok' "$W/cargo-attr.txt" || xfs_die "cargo test --test attr failed"
# a file whose big attribute fork was partly freed at the crash: Linux frees the rest and finds the volume clean
for img in "$XFS_KEEP_CUTS"/*.img; do
  [ -f "$img" ] || continue
  linux_cut "$img" || xfs_die "Linux does not recover $img"
  rm -f "$img"
done
export XFSWR_BREAK="${XFSWR_BREAK:-0}"
# linux_replay IMG: mount (replays), dump every attribute into IMG.getfattr, umount; refuses anything that is not a plain file of ours
linux_replay() {
  local img="$1" m
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"; case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime,nodiratime "$img" "$m" 2>"$W/mnterr.$(basename "$img").txt" || { rmdir "$m"; return 1; }
  xfs_note_mount "$m" "$(basename "$img")"
  ( cd "$m" && sudo getfattr -R -h -d -m - -e hex --absolute-names . 2>/dev/null ) | awk '/^# file: /{p=substr($0,9); if (p==".") p="/"; else p="/" p; next} /^$/{next} {i=index($0,"="); n=substr($0,1,i-1); v=substr($0,i+1); if (v=="\"\"") v="0x"; print p "\t" n "\t" v}' | LC_ALL=C sort > "$img.getfattr"
  xfs_umount "$m"
  rmdir "$m"; rm -f "$W/mnterr.$(basename "$img").txt"
}
# dump_eq IMG DUMPFILE: what Linux listed equals our dump of the image as it was before Linux
dump_eq() {
  local a b
  a="$(LC_ALL=C sort "$2" | grep -v -P '^/p\t')"; b="$(grep -v -P '^/p\t' "$1.getfattr")"
  [ "$a" = "$b" ] || { echo "getfattr differs: $(diff <(echo "$a") <(echo "$b") | head -3 | tr '\n' ' ' | cut -c1-200)"; return 1; }
}
export -f linux_replay dump_eq xfs_guard_image xfs_die
runcase() { # seed vt k mode tag
  s="$1"; vt="$2"; k="$3"; mode="$4"; tag="$5"
  img="$W/$tag.img"; lx="$W/L$tag.img"; man="$img.manifest"
  export XFSATTR_SCEN="$vt"
  b="$base"; [ "$vt" = full ] && b="$full"
  "$T/xfsattr" crash "$b" "$img" "$s" "$k" "$mode" $((s * 31 + 7 + k)) >/dev/null 2>"$W/$tag.err" || {
    echo "ERR $tag crash-gen: $(grep -m1 -E 'panicked|error' -A1 "$W/$tag.err" | tr '\n' ' ' | cut -c1-260)" >> "$OUT"; return; }
  ours="$("$T/xfsattr" state "$img" "$man" replay 2>&1 | tail -1)"
  "$T/xfsattr" dump "$img" replay > "$img.ours" 2>&1
  rm -f "$lx"; cp --sparse=always "$img" "$lx"
  if ! linux_replay "$lx"; then echo "FAIL seed=$s $tag $vt k=$k mode=$mode linux-refused ours: $ours" >> "$OUT"; return; fi
  rep="$(xfs_repair_n "$lx" 2>&1)"; rrc=$?
  lin="$("$T/xfsattr" state "$lx" "$man" 2>&1 | tail -1)"
  st=PASS
  [ $rrc = 0 ] || st=FAIL-repair
  case "$ours" in STATE*OK) ;; *) st=FAIL-ours;; esac
  case "$lin" in STATE*OK) ;; *) st=FAIL-linux;; esac
  fe="$(dump_eq "$lx" "$img.ours")" || st=FAIL-getfattr
  echo "$st seed=$s $tag $vt k=$k mode=$mode | ours: $ours | linux: $lin ${fe:+| $fe}" >> "$OUT"
  if [ "$st" = PASS ]; then rm -f "$img" "$lx" "$man" "$lx.getfattr" "$img.ours" "$W/$tag.err"; else echo "$rep" | tail -20 > "$W/fail-$tag.repair.txt"; fi
}
one() {
  s="$1"; export XFSATTR_SCEN=; ev="$("$T/xfsattr" events "$base" "$s" 2>/dev/null | awk '{print $2}')"
  k=$(( (s * 7919 + 13) % (ev + 1) )); [ $((s % 5)) = 0 ] && k=$ev
  runcase "$s" "" "$k" $((s % 3)) "a$s"
}
scencase() { runcase "$2" "$1" "$3" "$4" "$1-$2-$3-$4"; }
cleanone() {
  s="$1"; f="$W/f$s.img"; export XFSATTR_SCEN=
  "$T/xfsattr" final "$base" "$f" "$s" >/dev/null 2>"$W/f$s.err" || { echo "ERR clean seed=$s gen: $(grep -m1 -E 'panicked' -A1 "$W/f$s.err" | tr '\n' ' ' | cut -c1-240)" >> "$OUT"; return; }
  rm -f "$W/f$s.err"
  st=PASS
  "$T/xlog" dump "$f" | head -1 | grep -q 'state CLEAN unmounted true' || st=FAIL-notclean
  ours="$("$T/xfsattr" state "$f" "$f.manifest" 2>&1 | tail -1)"; case "$ours" in STATE*OK) ;; *) st=FAIL-ours-before;; esac
  "$T/xfsattr" dump "$f" > "$f.ours" 2>&1
  linux_replay "$f" || st=FAIL-mount
  xfs_was_clean_mount "$(basename "$f")" || st=FAIL-notclean-mount
  xfs_repair_n "$f" >/dev/null 2>&1 || st=FAIL-repair
  lin="$("$T/xfsattr" state "$f" "$f.manifest" 2>&1 | tail -1)"
  case "$lin" in STATE*OK) ;; *) st=FAIL-state;; esac
  fe="$(dump_eq "$f" "$f.ours")" || st=FAIL-getfattr
  echo "$st clean seed=$s ${fe:+| $fe}" >> "$OUT"
  [ $st = PASS ] && rm -f "$f" "$f.manifest" "$f.getfattr" "$f.ours"
}
export -f one cleanone scencase runcase
export base full
seq "$BASE" $((BASE + N - 1)) | xargs -P "$JOBS" -I{} bash -c 'one {}'
seq "$BASE" $((BASE + 3)) | xargs -P 2 -I{} bash -c 'cleanone {}'
SC="$W/scen.txt"; : > "$SC"
# tiny: a small log; full: NoSpace refusals on a full filesystem (each must change nothing); repl: replace-heavy (old
# value freed and the new one written in one transaction: a crash shows the old or the new value, never a mix)
# node: several leaves under a node block; btree: more extents than the inode can list (images with 4 KiB blocks: XFSATTR_KIND=xg)
specs=("tiny 5" "tiny 6" "full 7" "full 8" "repl 9" "repl 10")
[ "$KIND" = xg ] && specs+=("node 11" "node 12" "node 13" "btree 14" "btree 15" "btree 16")
for spec in "${specs[@]}"; do
  read -r vt sd <<< "$spec"
  export XFSATTR_SCEN="$vt"
  b="$base"; [ "$vt" = full ] && b="$full"
  ev="$("$T/xfsattr" events "$b" $sd 2>/dev/null | awk '{print $2}')"
  for i in $(seq 1 "${SWEEP_K:-24}"); do echo "$vt $sd $((ev * i / ${SWEEP_K:-24})) $((i % 3))" >> "$SC"; done
done
unset XFSATTR_SCEN
awk '!seen[$0]++' "$SC" > "$SC.u" && mv "$SC.u" "$SC"
NS=$(wc -l < "$SC")
xargs -P "$JOBS" -L1 bash -c 'scencase "$@"' _ < "$SC"
np=$(grep -c '^PASS seed' "$OUT"); nc=$(grep -c '^PASS clean' "$OUT")
echo "attr crash matrix ($KIND): Linux replays ours, getfattr == our dump, repair -n clean $np/$((N + NS)) ($N random + $NS scenario cases), clean unmount $nc/4"
if [ "${XFSATTR_BREAK_CHECK:-0}" = 1 ] && [ -z "${XFSATTR_BREAK:-}" ]; then
  # Each deliberately broken variant must produce ITS expected classes (first word of the result line) and no other class.
  declare -A BREAKEXP=( [1]='FAIL|FAIL-getfattr|FAIL-ours|FAIL-linux' [2]='FAIL|FAIL-repair|FAIL-getfattr|FAIL-ours|FAIL-linux' [4]='FAIL-repair|FAIL|FAIL-getfattr' [8]='FAIL-repair|FAIL|FAIL-getfattr' [16]='FAIL|FAIL-getfattr|FAIL-ours|FAIL-linux|ERR' )
  rm -f "$W/not-caught"
  for b in 1 2 4 8 16; do
    bw="$W/break$b"; XFSATTR_BREAK=$b XFS_WORK="$bw" OUT="$bw/results.txt" SWEEP_K=6 XFSATTR_BREAK_CHECK=0 "$0" 8 "$JOBS" 1 >"$W/break$b.log" 2>&1
    exp="${BREAKEXP[$b]}"; r="$bw/results.txt"
    good=$(grep -c -E "^($exp)[ ]" "$r" 2>/dev/null || echo 0)
    other=$(grep -E '^(FAIL|ERR)' "$r" 2>/dev/null | grep -v -E "^($exp)[ ]" | head -2 | cut -c1-200)
    echo "break $b: expected $exp: $good cases; classes: $(awk '{print $1}' "$r" 2>/dev/null | sort | uniq -c | tr '\n' ' ')"
    if [ "$good" -eq 0 ] || [ -n "$other" ]; then echo "break $b: NOT CAUGHT AS EXPECTED ${other:+(other class: $other)}"; touch "$W/not-caught"; fi
  done
  [ ! -e "$W/not-caught" ] || exit 1
fi
! grep -q -E '^(FAIL|ERR)' "$OUT"
