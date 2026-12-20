#!/usr/bin/env bash
# xfstrans-test.sh [N] [JOBS] [BASE_SEED] -- lane xfstrans crash matrix. For each seed: run the
# seeded workload of lib/xfs-log (examples/xfstrans) on an image (clean xs, or xs with the log
# formatted clean close to the wrap point), rebuild the disk as it is after a crash at a random
# journal event with a volatile-cache model (cached writes dropped or torn, see tests/common/sim.rs),
# then
#   ours  : our in-memory replay of the log (xfs-log recover) gives state S_o
#   linux : mount -o loop (replays), umount, xfs_repair -n must be clean, state S_l
# and require S_o == S_l, S_l == the model after j commits with acked <= j <= total (nothing the
# log acknowledged is lost, nothing out of order), and our touched sectors equal Linux's.
# Also: seeds with CLEAN=1 end in a clean unmount: Linux must mount without replay, repair -n clean.
# Only image FILES made here are ever mounted (guarded). Images are deleted when a case passes.
# Ends by running xfsalloc-test.sh (alloc/free workloads, lane xfsalloc) unless XFSALLOC=0.
. "$(dirname "$0")/lib.sh"
N="${1:-30}"; JOBS="${2:-4}"; BASE="${3:-1}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfstrans-work}"; mkdir -p "$W"
OUT="${OUT:-$W/results.txt}"; : > "$OUT"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfstrans --example xlog --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
# the host tests need the populated image of factory.sh; on a bare mkfs image they are skipped (the crash matrix runs on either)
hostrc=0
if [ -f "$XFS_IMG_DIR/xs.img" ] && [ "$(xfs_db -r -c 'sb 0' -c 'p icount' "$XFS_IMG_DIR/xs.img" | awk '{print $3}')" -gt 64 ]; then
  ( cd "$XFS_HERE/../.." && XFS_TEST_IMG="$XFS_IMG_DIR/xs.img" cargo test -p xfs-log --release --target "$host" --no-fail-fast -q > "$W/cargo-all.txt" 2>&1 ) || hostrc=1
  grep -E 'test result|FAILED|panicked' "$W/cargo-all.txt" | sort | uniq -c
  [ $hostrc = 0 ] || echo "FAIL: cargo test -p xfs-log"
else echo "SKIP: host tests (no populated $XFS_IMG_DIR/xs.img, run factory.sh)"; fi
export T W OUT XFS_HERE XFS_IMG_DIR
xs0="$XFS_IMG_DIR/xs.img"; [ -f "$xs0" ] || "$XFS_HERE/mkimg.sh" xs "$xs0" >/dev/null
# the crash base is a private copy in the Linux-normalised state (see xfs_normalize_img in lib.sh)
xs="$W/xs.base.img"; cp --sparse=always "$xs0" "$xs"; xfs_normalize_img "$xs" "$W"

# the wrap base: log formatted clean at cycle 7, 12 blocks before the end (a record straddles the wrap)
wb="$W/wrapbase.img"; rm -f "$wb"   # always derived from the normalised base
if [ ! -f "$wb" ]; then
  cp --sparse=always "$xs" "$wb"
  nlog=$(xfs_db -r -c 'sb 0' -c 'p logblocks' -c 'p blocksize' "$wb" | awk '/logblocks/{l=$3}/blocksize/{b=$3}END{print l*b/512}')
  "$T/xfstrans" prep "$wb" 7 $((nlog - 12)) >/dev/null
fi
linux_replay() { # IMG: mount (replays), umount; refuses anything that is not a plain file of ours
  local img="$1" m
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"; case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime,nodiratime "$img" "$m" 2>"$W/mnterr.$(basename "$img").txt" || { rmdir "$m"; return 1; }
  xfs_note_mount "$m" "$(basename "$img")"
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"
  rmdir "$m"; rm -f "$W/mnterr.$(basename "$img").txt"
}
export -f linux_replay xfs_guard_image xfs_die
one() {
  s="$1"; base="$xs"; vt=clean; [ $((s % 2)) = 1 ] && { base="$wb"; vt=wrap; }
  ev="$("$T/xfstrans" events "$base" "$s" | awk '{print $2}')"
  k=$(( (s * 7919 + 13) % (ev + 1) )); [ $((s % 5)) = 0 ] && k=$ev
  mode=$((s % 3))
  runcase "$s" "$base" "$vt" "$k" "$ev" "$mode" "c$s"
}
# scenario case: SCEN SEED K MODE (K and MODE chosen by the generator below)
scencase() {
  sc="$1"; s="$2"; k="$3"; mode="$4"; base="$xs"
  case "$sc" in b*w) base="$wb";; esac   # the first checkpoint runs over the end of the log
  export XFSTRANS_SCEN="$sc"
  runcase "$s" "$base" "$sc" "$k" "-" "$mode" "$sc-$s-$k"
}
runcase() { # seed base vt k ev mode tag
  s="$1"; base="$2"; vt="$3"; k="$4"; ev="$5"; mode="$6"; tag="$7"
  img="$W/$tag.img"; lx="$W/L$tag.img"; man="$img.manifest"
  "$T/xfstrans" crash "$base" "$img" "$s" "$k" "$mode" $((s * 31 + 7 + k)) >/dev/null || { echo "ERR $tag crash-gen" >> "$OUT"; return; }
  ours="$("$T/xfstrans" state "$img" "$man" replay 2>&1 | tail -1)"
  rm -f "$lx"; cp --sparse=always "$img" "$lx"
  if ! linux_replay "$lx"; then echo "FAIL seed=$s $tag $vt k=$k/$ev mode=$mode linux-refused ours: $ours" >> "$OUT"; return; fi
  rep="$(xfs_repair -n "$lx" 2>&1)"; rrc=$?
  lin="$("$T/xfstrans" state "$lx" "$man" 2>&1 | tail -1)"
  cmp="$("$T/xlog" cmp "$img" "$lx" 2>&1 | tail -1)"
  st=PASS
  [ $rrc = 0 ] || st=FAIL-repair
  case "$ours" in STATE*OK) ;; *) st=FAIL-ours;; esac
  case "$lin" in STATE*OK) ;; *) st=FAIL-linux;; esac
  [ "${ours%% j=*}" = "${lin%% j=*}" ] || st=FAIL-differ
  case "$cmp" in
    RESULT*" diff 0 "*) ;;
    *) # Linux logs the superblock again at unmount (new sb_lsn, new CRC): only those bytes of
       # sector 0 may differ, everything else (inode sectors, the replayed label) must be equal.
       if "$T/xlog" cmp "$img" "$lx" -v 2>&1 | awk '/^DIFF/{n++; if ($3!="0x0") bad=1; s=$0; sub(/.*first \[/,"",s); sub(/\].*/,"",s); m=split(s,a,", "); for(i=1;i<=m;i++) if (!((a[i]>=224&&a[i]<=227)||(a[i]>=240&&a[i]<=247))) bad=1} END{exit (bad||n!=1)}'; then cmp="$cmp (sb lsn/crc only)"; else st="FAIL-cmp"; fi;;
  esac
  echo "$st seed=$s $tag $vt k=$k/$ev mode=$mode | ours: $ours | linux: $lin | $cmp" >> "$OUT"
  if [ "$st" = PASS ]; then rm -f "$img" "$lx" "$man"; else echo "$rep" | tail -20 > "$W/fail-$tag.repair.txt"; fi
}
cleanone() {
  s="$1"; f="$W/f$s.img"; base="$xs"; [ $((s % 2)) = 1 ] && base="$wb"
  "$T/xfstrans" final "$base" "$f" "$s" >/dev/null || { echo "ERR clean seed=$s gen" >> "$OUT"; return; }
  st=PASS
  "$T/xlog" dump "$f" | head -1 | grep -q 'state CLEAN unmounted true' || st=FAIL-notclean
  # Linux must mount it without replaying: see xfs_was_clean_mount
  linux_replay "$f" || st=FAIL-mount
  xfs_was_clean_mount "$(basename "$f")" || st=FAIL-notclean-mount
  xfs_repair -n "$f" >/dev/null 2>&1 || st=FAIL-repair
  echo "$st clean seed=$s" >> "$OUT"
  [ $st = PASS ] && rm -f "$f"
}
export -f one cleanone scencase runcase
export xs wb
seq "$BASE" $((BASE + N - 1)) | xargs -P "$JOBS" -I{} bash -c 'one {}'
seq "$BASE" $((BASE + 3)) | xargs -P 2 -I{} bash -c 'cleanone {}'
# scenario matrix (one review finding each, see examples/xfstrans.rs): every journal event of the
# short scripts m1/m2, evenly spaced events of m3 (mode 1: random subset of the unflushed records
# survives) and lap (xs's log is already the 64 MiB minimum mkfs allows; the head laps it, mode 1)
SC="$W/scen.txt"; : > "$SC"
for sc in m1 m2; do
  ev="$(XFSTRANS_SCEN=$sc "$T/xfstrans" events "$xs" 4 | awk '{print $2}')"
  for k in $(seq 0 "$ev"); do echo "$sc 4 $k $((k % 3))" >> "$SC"; done
done
for sd in 2 4; do
  ev="$(XFSTRANS_SCEN=m3 "$T/xfstrans" events "$xs" $sd | awk '{print $2}')"
  for i in $(seq 1 "${M3_K:-40}"); do echo "m3 $sd $((ev * i / ${M3_K:-40})) 1" >> "$SC"; done
done
for sd in 1 2; do
  ev="$(XFSTRANS_SCEN=lap "$T/xfstrans" events "$xs" $sd | awk '{print $2}')"
  for i in $(seq 1 "${LAP_K:-12}"); do echo "lap $sd $((ev * 11 / 20 + ev * 9 * i / (20 * ${LAP_K:-12}))) 1" >> "$SC"; done
done
# k=6354 of lap seed 1 was a BadCrc refusal before the head search compared LSNs
echo "lap 1 6354 1" >> "$SC"
# AIL batches of 512 and checkpoints of several 32 KiB records: every journal event (BATCH_K="" skips)
for sc in ${BATCH_K-b511w b512 b513w b1030w}; do
  b="$xs"; case "$sc" in *w) b="$wb";; esac
  ev="$(XFSTRANS_SCEN=$sc "$T/xfstrans" events "$b" 4 | awk '{print $2}')"
  for k in $(seq 0 "$ev"); do echo "$sc 4 $k $((k % 3))" >> "$SC"; done
done
# the first records of a checkpoint that crosses the end of the log, torn in different ways (seeds 3, 7 and 11: 1 KiB records)
if [ -n "${BATCH_K-x}" ]; then
  for sc in b513w b1030w; do for sd in 2 3 6 7 8 9 10 11; do for k in 1 2 3 4 5 6 7 8; do echo "$sc $sd $k 1" >> "$SC"; done; done; done
fi
# equal lines (evenly spaced points of a short run) would race on the same image files
awk '!seen[$0]++' "$SC" > "$SC.u" && mv "$SC.u" "$SC"
NS=$(wc -l < "$SC")
xargs -P "$JOBS" -L1 bash -c 'scencase "$@"' _ < "$SC"
np=$(grep -c '^PASS seed' "$OUT"); nc=$(grep -c '^PASS clean' "$OUT")
echo "crash matrix: Linux replays ours $np/$((N + NS)) ($N random + $NS scenario cases), clean unmount mounts clean + repair -n clean $nc/4"
rc=$hostrc; grep -q -E '^(FAIL|ERR)' "$OUT" && rc=1
# a case that died without a line (an image that could not be unmounted) is not a pass
[ "$np" = "$((N + NS))" ] && [ "$nc" = 4 ] || rc=1
# lane xfsalloc: the same matrix over allocate/free workloads (own script, own work dir); XFSALLOC=0 skips
if [ "${XFSALLOC:-1}" = 1 ]; then OUT= "$XFS_HERE/xfsalloc-test.sh" "${XFSALLOC_N:-24}" "$JOBS" "$BASE" || rc=1; fi
exit $rc
