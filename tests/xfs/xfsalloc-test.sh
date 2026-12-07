#!/usr/bin/env bash
# xfsalloc-test.sh [N] [JOBS] [BASE_SEED] -- lane xfsalloc: allocate and free extents in
# transactions (lib/xfs-log examples/xfsalloc), the crash matrix of xfstrans-test.sh applied to it.
#
# The workload fills ~240 empty files of the xa image (1 KiB blocks) with extents, frees them
# again (whole, tail, or a hole in the middle), so both free-space btrees and the rmapbt split and
# merge, the AGFL is refilled and trimmed, intents (EFI/RUI) and their done items go through
# rolled transactions, and AGs are picked with trylock. For each seed the disk is rebuilt as it is
# after a crash at a journal event, under the volatile-cache model of tests/common/sim.rs, then
#   ours  : our in-memory replay of the log gives the files' extent lists
#   linux : mount -o loop (replays the log and finishes our intents), umount, `xfs_repair -n` must
#           be clean, the files' extent lists must be the state after j commits, acked <= j <= total
#   and ours == linux on the extent lists, our free-space view of the Linux-recovered image passes
#   our own structural checks and equals `xfs_db freesp` and `xfs_db agf` per AG.
# Seeds with a clean unmount: Linux mounts without replaying, `xfs_repair -n` is clean, our view of
# the free space equals xfs_db's.
# Only image FILES made here are ever mounted (guarded). Passing cases delete their images.
. "$(dirname "$0")/lib.sh"
N="${1:-24}"; JOBS="${2:-4}"; BASE="${3:-1}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsalloc-work}"; mkdir -p "$W"
OUT="${OUT:-$W/results.txt}"; : > "$OUT"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsalloc --example xlog --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
export T W OUT XFS_HERE XFS_IMG_DIR
xa="$XFS_IMG_DIR/xa.img"; [ -f "$xa" ] || "$XFS_HERE/allocimg.sh" "$xa" >/dev/null
xf="$XFS_IMG_DIR/xf.img"; [ -f "$xf" ] || "$XFS_HERE/allocimg.sh" "$xf" xf >/dev/null
# the unit-level proof first: every AG verified after every operation, three seeds
for s in 1 2 3; do "$T/xfsalloc" selftest "$xa" "$s" 2>&1 | grep -E 'max levels|selftest' | tr '\n' ' '; echo; done
wb="$W/wrapbase.img"
if [ ! -f "$wb" ]; then
  cp --sparse=always "$xa" "$wb"
  nlog=$(xfs_db -r -c 'sb 0' -c 'p logblocks' -c 'p blocksize' "$wb" | awk '/logblocks/{l=$3}/blocksize/{b=$3}END{print l*b/512}')
  "$T/xfsalloc" prep "$wb" 7 $((nlog - 12)) >/dev/null
fi
linux_replay() { # IMG: mount (replays), umount; refuses anything that is not a plain file of ours
  local img="$1" m
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"; case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime,nodiratime "$img" "$m" 2>"$W/mnterr.$(basename "$img").txt" || { rmdir "$m"; return 1; }
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"
  rmdir "$m"; rm -f "$W/mnterr.$(basename "$img").txt"
}
# freesp_eq IMG: our per-AG free-space view (also structurally checked) equals xfs_db. xfs_db's
# freesp counts every AGFL block as a free extent of one block, so those are added to ours.
freesp_eq() {
  local img="$1" ours a l f fb lg bt fl ex bl dfb dlg dbt dfl dex dbl
  ours="$("$T/xfsalloc" freesp "$img" 2>&1)" || { echo "view: $ours" | head -3; return 1; }
  while read -r _ a _ fb _ lg _ bt _ fl _ ex _ bl _; do
    dfb=$(xfs_db -r -c "agf $a" -c 'p freeblks' "$img" | awk '{print $3}')
    dlg=$(xfs_db -r -c "agf $a" -c 'p longest' "$img" | awk '{print $3}')
    dbt=$(xfs_db -r -c "agf $a" -c 'p btreeblks' "$img" | awk '{print $3}')
    dfl=$(xfs_db -r -c "agf $a" -c 'p flcount' "$img" | awk '{print $3}')
    read -r dex dbl < <(xfs_db -r -c "freesp -a $a -s" "$img" | awk '/total free extents/{e=$4}/total free blocks/{b=$4}END{print e, b}')
    [ "$fb $lg $bt $fl" = "$dfb $dlg $dbt $dfl" ] || { echo "AG $a counters ours $fb $lg $bt $fl xfs_db $dfb $dlg $dbt $dfl"; return 1; }
    [ "$((ex + fl)) $((bl + fl))" = "$dex $dbl" ] || { echo "AG $a freesp ours $((ex + fl)) $((bl + fl)) xfs_db $dex $dbl"; return 1; }
  done < <(echo "$ours")
}
export -f linux_replay xfs_guard_image xfs_die freesp_eq
runcase() { # seed base vt k mode tag
  s="$1"; base="$2"; vt="$3"; k="$4"; mode="$5"; tag="$6"
  img="$W/$tag.img"; lx="$W/L$tag.img"; man="$img.manifest"
  "$T/xfsalloc" crash "$base" "$img" "$s" "$k" "$mode" $((s * 31 + 7 + k)) >/dev/null 2>&1 || { echo "ERR $tag crash-gen" >> "$OUT"; return; }
  ours="$("$T/xfsalloc" state "$img" "$man" replay 2>&1 | tail -1)"
  rm -f "$lx"; cp --sparse=always "$img" "$lx"
  if ! linux_replay "$lx"; then echo "FAIL seed=$s $tag $vt k=$k mode=$mode linux-refused ours: $ours" >> "$OUT"; return; fi
  rep="$(xfs_repair -n "$lx" 2>&1)"; rrc=$?
  lin="$("$T/xfsalloc" state "$lx" "$man" 2>&1 | tail -1)"
  st=PASS
  # scenario flags leaves mappings without an inode behind them (attr fork, bmbt block) until the
  # run frees them: repair can only be clean at the end state
  chk=1; case "$tag" in flags-*) case "$lin" in *"j=none"*) ;; *) j="${lin#* j=}"; j="${j%% *}"; t="${lin##*total=}"; t="${t%% *}"; [ "$j" = "$t" ] || chk=0;; esac;; esac
  [ $rrc = 0 ] || [ $chk = 0 ] || st=FAIL-repair
  case "$ours" in STATE*OK) ;; *) st=FAIL-ours;; esac
  case "$lin" in STATE*OK) ;; *) st=FAIL-linux;; esac
  # (flags: our recovery does not finish intents, so only Linux shows the attr-fork / bmbt-block mappings)
  [ "${ours%% j=*}" = "${lin%% j=*}" ] || [ "$vt" = flags ] || st=FAIL-differ
  fe="$(freesp_eq "$lx")" || st=FAIL-freesp
  echo "$st seed=$s $tag $vt k=$k mode=$mode | ours: $ours | linux: $lin ${fe:+| $fe}" >> "$OUT"
  if [ "$st" = PASS ]; then rm -f "$img" "$lx" "$man"; else echo "$rep" | tail -20 > "$W/fail-$tag.repair.txt"; fi
}
one() {
  s="$1"; base="$xa"; vt=clean; [ $((s % 2)) = 1 ] && { base="$wb"; vt=wrap; }
  ev="$("$T/xfsalloc" events "$base" "$s" 2>/dev/null | awk '{print $2}')"
  k=$(( (s * 7919 + 13) % (ev + 1) )); [ $((s % 5)) = 0 ] && k=$ev
  runcase "$s" "$base" "$vt" "$k" $((s % 3)) "a$s"
}
scencase() { # SCEN SEED K MODE
  export XFSALLOC_SCEN="$1"
  local b="$xa"; [ "$1" = flags ] && b="$xf"
  runcase "$2" "$b" "$1" "$3" "$4" "$1-$2-$3"
}
cleanone() {
  s="$1"; f="$W/f$s.img"; base="$xa"; [ $((s % 2)) = 1 ] && base="$wb"
  "$T/xfsalloc" final "$base" "$f" "$s" >/dev/null 2>&1 || { echo "ERR clean seed=$s gen" >> "$OUT"; return; }
  st=PASS
  "$T/xlog" dump "$f" | head -1 | grep -q 'state CLEAN unmounted true' || st=FAIL-notclean
  b="$(sudo dmesg | grep -c 'Ending clean mount')"
  linux_replay "$f" || st=FAIL-mount
  a="$(sudo dmesg | grep -c 'Ending clean mount')"
  [ "$a" -gt "$b" ] || st=FAIL-notclean-mount
  xfs_repair -n "$f" >/dev/null 2>&1 || st=FAIL-repair
  lin="$("$T/xfsalloc" state "$f" "$f.manifest" 2>&1 | tail -1)"
  case "$lin" in STATE*OK) ;; *) st=FAIL-state;; esac
  fe="$(freesp_eq "$f")" || st=FAIL-freesp
  echo "$st clean seed=$s ${fe:+| $fe}" >> "$OUT"
  [ $st = PASS ] && rm -f "$f" "$f.manifest"
}
export -f one cleanone scencase runcase
export xa wb xf
seq "$BASE" $((BASE + N - 1)) | xargs -P "$JOBS" -I{} bash -c 'one {}'
seq "$BASE" $((BASE + 3)) | xargs -P 2 -I{} bash -c 'cleanone {}'
# scenarios: evenly spaced crash points of two seeds (every mode), the fill-only workload (deep
# trees at the crash), and a small log space (the AIL is pushed constantly, the tail moves)
SC="$W/scen.txt"; : > "$SC"
for sd in 2 4; do
  ev="$("$T/xfsalloc" events "$xa" $sd 2>/dev/null | awk '{print $2}')"
  for i in $(seq 1 "${SWEEP_K:-30}"); do echo "mix $sd $((ev * i / ${SWEEP_K:-30})) $((i % 3))" >> "$SC"; done
done
for sc in frag tiny; do
  for sd in 5 8; do
    ev="$(XFSALLOC_SCEN=$sc "$T/xfsalloc" events "$xa" $sd 2>/dev/null | awk '{print $2}')"
    for i in $(seq 1 "${SCEN_K:-8}"); do echo "$sc $sd $((ev * i / ${SCEN_K:-8})) 1" >> "$SC"; done
  done
done
# lane xfsalloc2: data content, busy extents, full AG, a fault after the intents, rmap flags
for sc in ${NEWSCEN-data busy datameta enospc fault flags}; do
  base="$xa"; [ "$sc" = flags ] && base="$xf"
  for sd in 5 8; do
    read -r ev nm < <(XFSALLOC_SCEN=$sc "$T/xfsalloc" events "$base" $sd 2>/dev/null | awk '{print $2, $6}')
    for i in $(seq 1 "${NEW_K:-12}"); do echo "$sc $sd $((ev * i / ${NEW_K:-12})) $((i % 3))" >> "$SC"; done
    # the scenarios with data: crash points right after the data of a new extent was written
    # (mode 0/1: the cached data survives, the log of the free before it need not)
    [ "${nm:-0}" -gt 0 ] && for i in $(seq 1 "${DATA_K:-24}"); do echo "$sc $sd $((1000000 + nm * i / ${DATA_K:-24})) $((i % 2))" >> "$SC"; done
  done
done
# equal lines (evenly spaced points of a short run) would race on the same image files
awk '!seen[$0]++' "$SC" > "$SC.u" && mv "$SC.u" "$SC"
NS=$(wc -l < "$SC")
xargs -P "$JOBS" -L1 bash -c 'scencase "$@"' _ < "$SC"
np=$(grep -c '^PASS seed' "$OUT"); nc=$(grep -c '^PASS clean' "$OUT")
for sc in data busy datameta enospc fault flags; do
  t=$(grep -c " $sc-" "$OUT"); p=$(grep -c "^PASS .* $sc-" "$OUT"); [ "$t" = 0 ] || echo "  scenario $sc: $p/$t"
done
echo "alloc crash matrix: Linux replays ours, repair -n clean, freesp == xfs_db $np/$((N + NS)) ($N random + $NS scenario cases), clean unmount $nc/4"
! grep -q -E '^(FAIL|ERR)' "$OUT"
