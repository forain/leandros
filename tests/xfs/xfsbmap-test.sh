#!/usr/bin/env bash
# xfsbmap-test.sh [N] [JOBS] [BASE_SEED] | xfsbmap-test.sh broken -- lane xfsbmap: file data path
# (write / writeback / fsync, truncate, punch, fallocate over the block mapping: extents <-> btree,
# unwritten extents) in transactions (lib/xfs-log examples/xfsbmap), under the crash matrix of
# xfstrans-test.sh / xfsalloc-test.sh.
#
# 12 empty files of the xa image (1 KiB blocks) get a seeded workload with a data pattern per
# (inode, file block, generation). Scenarios (env XFSBMAP_SCEN): "" mixed, btree (sparse blocks of 3
# files: extent list <-> btree), deep (1400 isolated blocks: a two-level tree, then punched away),
# unwr (fallocate and writes into preallocated ranges: unwritten -> written splits), stale (files
# filled and fsync'd, freed, then refilled: reused blocks hold other files' data).
# Per case the disk is rebuilt as after a crash at a journal event (volatile-cache model of
# tests/common/sim.rs, mode 0/1/2), then
#   ours  : our in-memory replay of the log: extents + sizes equal the state after j commits, and
#           the content of every written extent is data that block ever had (never stale/foreign)
#   linux : mount -o loop (replays, finishes our intents), umount, `xfs_repair -n` clean, the same
#           state and content checks, the content a Linux mount reads equals ours (cmp per file),
#           free space equals xfs_db (xfsalloc freesp), acked <= j <= total
#   and ours == linux on the extents.
# Crash points: evenly spaced, and right after the data writes of a new extent (before the
# conversion): there the cached data may or may not have landed.
# `broken`: every deliberate bug (XFSBMAP_BREAK) on its scenario must be caught.
# Only image FILES made here are ever mounted (guarded). Passing cases delete their images.
. "$(dirname "$0")/lib.sh"
MODE=run; [ "${1:-}" = broken ] && { MODE=broken; shift; }
N="${1:-12}"; JOBS="${2:-4}"; BASE="${3:-1}"
# XFS_KIND=xs runs on the 4 KiB-block image (/data's block size; XFSBMAP_DEEP_N=6000 for a tree of
# 24 leaves), XFS_KIND=xa (default) on the 1 KiB one; SCENS selects scenarios (multiag, full: wr-fix lane)
KIND="${XFS_KIND:-xa}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsbmap-work${XFS_KIND:+-$XFS_KIND}}"; mkdir -p "$W"
OUT="${OUT:-$W/results.txt}"; : > "$OUT"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsbmap --example xfsalloc --example xlog --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
export T W OUT XFS_HERE XFS_IMG_DIR
export XFSBMAP_DEEP_N="${XFSBMAP_DEEP_N:-1400}" XFSWR_BREAK="${XFSWR_BREAK:-0}"
xa="$XFS_IMG_DIR/$KIND.img"; [ -f "$xa" ] || "$XFS_HERE/allocimg.sh" "$xa" "$KIND" >/dev/null
linux_replay() { # IMG [MANIFEST DIR]: mount (replays), compare file contents with DIR/<ino>, umount; plain files under $W only
  local img="$1" man="${2:-}" dd="${3:-}" m rc=0 ino p
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"; case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime,nodiratime "$img" "$m" 2>"$W/mnterr.$(basename "$img").txt" || { rmdir "$m"; return 1; }
  if [ -n "$man" ]; then
    for ino in $(head -1 "$man" | cut -d' ' -f2-); do
      p="$(sudo find "$m" -inum "$ino" -print -quit)"
      if [ -z "$p" ] || ! sudo cmp -s "$p" "$dd/$ino"; then echo "linux read of inode $ino differs from the image content" >> "$W/cmp.$(basename "$img").txt"; rc=2; fi
    done
  fi
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"
  rmdir "$m"; rm -f "$W/mnterr.$(basename "$img").txt"; return $rc
}
freesp_eq() { # IMG: our per-AG free-space view equals xfs_db (AGFL blocks count as free extents there)
  local img="$1" ours a fb lg bt fl ex bl dfb dlg dbt dfl dex dbl
  ours="$("$T/xfsalloc" freesp "$img" 2>&1)" || { echo "view: $ours" | head -3; return 1; }
  while read -r _ a _ fb _ lg _ bt _ fl _ ex _ bl _; do
    dfb=$(xfs_db -r -c "agf $a" -c 'p freeblks' "$img" | awk '{print $3}'); dlg=$(xfs_db -r -c "agf $a" -c 'p longest' "$img" | awk '{print $3}')
    dbt=$(xfs_db -r -c "agf $a" -c 'p btreeblks' "$img" | awk '{print $3}'); dfl=$(xfs_db -r -c "agf $a" -c 'p flcount' "$img" | awk '{print $3}')
    read -r dex dbl < <(xfs_db -r -c "freesp -a $a -s" "$img" | awk '/total free extents/{e=$4}/total free blocks/{b=$4}END{print e, b}')
    [ "$fb $lg $bt $fl" = "$dfb $dlg $dbt $dfl" ] || { echo "AG $a counters ours $fb $lg $bt $fl xfs_db $dfb $dlg $dbt $dfl"; return 1; }
    [ "$((ex + fl)) $((bl + fl))" = "$dex $dbl" ] || { echo "AG $a freesp ours $((ex + fl)) $((bl + fl)) xfs_db $dex $dbl"; return 1; }
  done < <(echo "$ours")
}
export -f linux_replay xfs_guard_image xfs_die freesp_eq
runcase() { # SCEN seed k mode
  local sc="$1" s="$2" k="$3" mode="$4" tag img lx man dd ours rep rrc lin st fe
  tag="$sc-$s-$k-$mode"; [ "$sc" = mix ] && sc=""
  export XFSBMAP_SCEN="$sc"
  img="$W/$tag.img"; lx="$W/L$tag.img"; man="$img.manifest"; dd="$W/D$tag"
  "$T/xfsbmap" crash "$xa" "$img" "$s" "$k" "$mode" $((s * 31 + 7 + k)) >/dev/null 2>"$W/$tag.err" || {
    # the library's own refusal to fsync an extent that is not converted is a verdict, not a crash
    if grep -q 'fsync: Corrupt("INTENT' "$W/$tag.err"; then echo "FAIL-intent $tag fsync refused by the library's intent check" >> "$OUT"
    else echo "ERR $tag crash-gen: $(grep -m1 -E 'panicked|error' "$W/$tag.err" | cut -c1-160)" >> "$OUT"; fi; return; }
  ours="$("$T/xfsbmap" state "$img" "$man" replay 2>&1 | tail -1)"
  rm -f "$lx"; cp --sparse=always "$img" "$lx"
  st=PASS
  # the content a reader of the recovered image sees, from our reader of the image after Linux's replay
  if ! linux_replay "$lx"; then echo "FAIL $tag linux-refused ours: $ours" >> "$OUT"; return; fi
  rep="$(xfs_repair -n "$lx" 2>&1)"; rrc=$?
  lin="$("$T/xfsbmap" state "$lx" "$man" 2>&1 | tail -1)"
  [ $rrc = 0 ] || st=FAIL-repair
  case "$lin" in STATE*OK) ;; *) st=FAIL-linux;; esac
  # (bui: our replay collects intents but does not finish them, only Linux shows their effect)
  case "$tag" in bui-*) ;; *)
    case "$ours" in STATE*OK) ;; *) st=FAIL-ours;; esac
    [ "${ours%% j=*}" = "${lin%% j=*}" ] || st=FAIL-differ;; esac
  fe="$(freesp_eq "$lx")" || st=FAIL-freesp
  # Linux's own read of the same image (a second replay of the crash image) equals ours
  mkdir -p "$dd"
  if "$T/xfsbmap" dump "$lx" "$man" "$dd" >/dev/null 2>&1; then
    cp --sparse=always "$img" "$lx.r"; rm -f "$W/cmp.L$tag.img.r.txt"
    linux_replay "$lx.r" "$man" "$dd" || st=FAIL-linuxread
    rm -f "$lx.r"
  else st=FAIL-dump; fi
  echo "$st $tag | ours: $ours | linux: $lin ${fe:+| $fe}" >> "$OUT"
  if [ "$st" = PASS ]; then rm -rf "${img:?}" "${lx:?}" "${man:?}" "${dd:?}" "${W:?}/$tag.err"; else echo "$rep" | tail -20 > "$W/fail-$tag.repair.txt"; fi
}
cleancase() { # SCEN seed: clean unmount: Linux mounts without replay, repair clean, content equal
  local sc="$1" s="$2" tag f dd st lin fe b a
  tag="clean-$sc-$s"; [ "$sc" = mix ] && sc=""; export XFSBMAP_SCEN="$sc"
  f="$W/$tag.img"; dd="$W/D$tag"; st=PASS
  "$T/xfsbmap" final "$xa" "$f" "$s" >/dev/null 2>&1 || { echo "ERR $tag gen" >> "$OUT"; return; }
  "$T/xlog" dump "$f" | head -1 | grep -q 'state CLEAN unmounted true' || st=FAIL-notclean
  mkdir -p "$dd"; "$T/xfsbmap" dump "$f" "$f.manifest" "$dd" >/dev/null 2>&1 || st=FAIL-dump
  b="$(sudo dmesg | grep -c 'Ending clean mount')"
  linux_replay "$f" "$f.manifest" "$dd" || st=FAIL-mount
  a="$(sudo dmesg | grep -c 'Ending clean mount')"; [ "$a" -gt "$b" ] || st=FAIL-notclean-mount
  xfs_repair -n "$f" >/dev/null 2>&1 || st=FAIL-repair
  lin="$("$T/xfsbmap" state "$f" "$f.manifest" 2>&1 | tail -1)"; case "$lin" in STATE*OK) ;; *) st=FAIL-state;; esac
  fe="$(freesp_eq "$f")" || st=FAIL-freesp
  echo "$st $tag ${fe:+| $fe}" >> "$OUT"
  if [ "$st" = PASS ]; then rm -rf "${f:?}" "${f:?}.manifest" "${dd:?}"; fi
}
export -f runcase cleancase
export xa
if [ "$MODE" = broken ]; then
  # every variant must be caught by at least one case of its scenario, AS ITS EXPECTED FAILURE CLASS
  # (the first word of the result line), and by no other class: a generator crash (ERR), a build,
  # sudo or loop failure must not read as "caught".
  #   written, convfirst  FAIL-ours   our reader finds stale/foreign content in a written extent
  #   noconv              FAIL-intent the library refuses to fsync an extent that is not converted
  #   noroot              FAIL-dump   our reader refuses the unlogged btree root (or FAIL-repair: Linux)
  #   normap              FAIL-repair xfs_repair -n finds the missing rmap records of bmbt blocks
  #   nobud               FAIL        Linux refuses the log (it repeats a finished remap)
  for v in "written stale FAIL-ours" "convfirst stale FAIL-ours" "noconv mix FAIL-intent" "noroot deep FAIL-dump|FAIL-repair" "normap btree FAIL-repair" "nobud bui FAIL"; do
    set -- $v; var="$1"; sc="$2"; exp="$3"; : > "$OUT"
    export XFSBMAP_BREAK="$var"
    for sd in 5 8; do
      export XFSBMAP_SCEN="$([ "$sc" = mix ] && echo || echo "$sc")"
      read -r ev nm < <("$T/xfsbmap" events "$xa" $sd 2>/dev/null | awk '{print $2, $6}')
      { for i in $(seq 1 "${SWEEP_K:-12}"); do echo "$sc $sd $((ev * i / ${SWEEP_K:-12})) $((i % 3))"; done
        for i in $(seq 1 "${DATA_K:-12}"); do echo "$sc $sd $((1000000 + nm * i / ${DATA_K:-12})) $((i % 2))"; done; } | awk '!seen[$0]++' | xargs -P "$JOBS" -L1 bash -c 'runcase "$@"' _
    done
    tot=$(wc -l < "$OUT"); good=$(grep -c -E "^($exp) " "$OUT"); other=$(grep -E '^(FAIL|ERR)' "$OUT" | grep -v -E "^($exp) " | cut -c1-200)
    echo "variant $var on $sc: caught as $exp by $good of $tot cases; classes: $(awk '{print $1}' "$OUT" | sort | uniq -c | tr '\n' ' ')"
    grep -E "^($exp) " "$OUT" | head -2 | cut -c1-240
    [ "$good" -gt 0 ] || { echo "NOT CAUGHT as $exp: $var"; exit 1; }
    [ -z "$other" ] || { echo "UNEXPECTED failure class for $var (expected $exp):"; echo "$other" | head -3; exit 1; }
  done
  exit 0
fi
export XFSBMAP_BREAK=""
one() { local ev; ev="$("$T/xfsbmap" events "$xa" "$1" 2>/dev/null | awk '{print $2}')"; runcase mix "$1" $(( ($1 * 7919 + 13) % (ev + 1) )) $(($1 % 3)); }
export -f one
seq "$BASE" $((BASE + N - 1)) | xargs -P "$JOBS" -I{} bash -c 'one {}'
SC="$W/scen.txt"; : > "$SC"
for sc in ${SCENS:-btree deep unwr stale bui mix}; do
  for sd in 5 8; do
    export XFSBMAP_SCEN="$([ "$sc" = mix ] && echo || echo "$sc")"
    read -r ev nm < <("$T/xfsbmap" events "$xa" $sd 2>/dev/null | awk '{print $2, $6}')
    for i in $(seq 1 "${SWEEP_K:-16}"); do echo "$sc $sd $((ev * i / ${SWEEP_K:-16})) $((i % 3))" >> "$SC"; done
    [ "${nm:-0}" -gt 0 ] && for i in $(seq 1 "${DATA_K:-16}"); do echo "$sc $sd $((1000000 + nm * i / ${DATA_K:-16})) $((i % 2))" >> "$SC"; done
  done
done
awk '!seen[$0]++' "$SC" > "$SC.u" && mv "$SC.u" "$SC"
NS=$(wc -l < "$SC")
xargs -P "$JOBS" -L1 bash -c 'runcase "$@"' _ < "$SC"
ncl=0; for sc in ${SCENS:-mix btree deep unwr stale bui}; do for sd in 1 2; do cleancase $sc $sd; ncl=$((ncl + 1)); done; done
np=$(grep -c '^PASS [a-z]*-[0-9]' "$OUT"); nc=$(grep -c '^PASS clean' "$OUT")
for sc in mix btree deep unwr stale bui multiag full; do t=$(grep -c "^[A-Z-]* $sc-" "$OUT"); p=$(grep -c "^PASS $sc-" "$OUT"); [ "$t" = 0 ] || echo "  scenario $sc: $p/$t"; done
echo "bmap crash matrix: Linux replays ours, repair -n clean, content = what the blocks ever held, linux read = ours: $np/$((N + NS)) ($N random + $NS scenario cases), clean unmount $nc/$ncl ($KIND, ${XFSWR_BREAK:+break $XFSWR_BREAK})"
! grep -q -E '^(FAIL|ERR)' "$OUT"
