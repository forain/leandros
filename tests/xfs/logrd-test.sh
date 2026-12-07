#!/usr/bin/env bash
# logrd-test.sh [N] [JOBS] [BASE_SEED] -- lane xfslogrd regression/soak. For each seed: make a fresh
# dirty image (dirty2.sh), sometimes tear the newest record, let Linux mount-replay a COPY, and
# compare every sector our in-memory replay (lib/xfs-log) touches against Linux's result
# (logcmp.sh). Passing images are deleted, failing ones kept in $XFS_IMG_DIR/logrd-fail.
# Prints one RESULT line per image to $OUT (default $XFS_IMG_DIR/logrd-results.txt) and a summary.
# Both directions are compared (what we touched differs from Linux, or Linux changed a sector we left
# alone: OMIT). PASSX (AG headers, AG btrees, inode sectors not compared) is only allowed when the
# image has unlinked inodes or pending intents; xlog refuses -x otherwise. An image Linux refuses
# is PASSR only when we refuse it too with a log-damage error (BadCrc/BadRecord/Corrupt/Unsupported/
# UnknownItem/UnknownLogIncompat), never with Io/NoMemory/LimitExceeded; us accepting it is FAIL.
. "$(dirname "$0")/lib.sh"
N="${1:-20}"; JOBS="${2:-8}"; BASE="${3:-1000}"
OUT="${OUT:-$XFS_IMG_DIR/logrd-results.txt}"; W="${XFS_WORK:-$XFS_IMG_DIR/logrd-work}"; FAIL="$XFS_IMG_DIR/logrd-fail"
mkdir -p "$W" "$FAIL"; : > "$OUT"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xlog --release --target "$host" -q ) || xfs_die "build failed"
export XLOG="$XFS_HERE/../../target/$host/release/examples/xlog" W FAIL OUT XFS_HERE
one() {
  seed="$1"; img="$W/s$seed.img"; d="$W/s$seed.d"
  info="$("$XFS_HERE/dirty2.sh" "$img" "$seed" 2>&1 | tail -1)"
  tear=none
  case $((seed % 8)) in
    5) tear=zero1; "$XLOG" tear "$img" zero 1 >/dev/null;;
    6) tear=zero3; "$XLOG" tear "$img" zero 3 >/dev/null;;
    7) tear=flip; "$XLOG" tear "$img" flip >/dev/null;;
  esac
  res="$("$XFS_HERE/logcmp.sh" "$img" "$d" 2>&1 | tail -1)"
  # An image whose mount triggers more than log replay (unlinked inodes, CoW staging cleanup) is only
  # inconclusive where Linux rewrites AG metadata afterwards: PASSX/FAILX then ignore AGF/AGI/AGFL,
  # AG btrees and inode sectors; see xlog cmp "-x".
  case "$res" in
    RESULT*" diff 0 "*) st=PASS;;
    RESULT*)
      res2="$(LOGCMP_X=1 "$XFS_HERE/logcmp.sh" "$img" "$d" 2>&1 | tail -1)"
      case "$res2" in RESULT*" diff 0 "*) st=PASSX; res="$res2";; *) st=FAILX; res="$res2";; esac;;
    REFUSED-BOTH*"ours=REFUSED BadCrc"*|REFUSED-BOTH*"ours=REFUSED BadRecord"*|REFUSED-BOTH*"ours=REFUSED Corrupt"*|REFUSED-BOTH*"ours=REFUSED Unsupported"*|REFUSED-BOTH*"ours=REFUSED UnknownItem"*|REFUSED-BOTH*"ours=REFUSED UnknownLogIncompat"*) st=PASSR;;
    REFUSED-BOTH*) st=FAIL;;
    LINUX-REFUSED*) st=FAIL;;
    *) st=ERR;;
  esac
  # our transaction/item listing must equal xfs_logprint -t on the same image
  # (not on torn images: logprint does not stop at the torn record the way log recovery does)
  if [ "$tear" = none ]; then ld="$(python3 -I "$XFS_HERE/logdump-cmp.py" "$XLOG" "$img" 2>&1 | tail -1)"; else ld="LOGDUMP OK (torn: not compared)"; fi
  case "$ld" in "LOGDUMP OK"*) ;; *) case "$st" in PASS|PASSX|PASSR) st=FAIL;; esac;; esac
  echo "$st seed=$seed tear=$tear $ld $res | $info" >> "$OUT"
  if [ "$st" = PASS ] || [ "$st" = PASSX ] || [ "$st" = PASSR ]; then rm -f "$img"; else mv -f "$img" "$FAIL/" 2>/dev/null; fi
  rm -rf "$d"
}
export -f one
seq "$BASE" $((BASE + N - 1)) | xargs -P "$JOBS" -I{} bash -c 'one {}'
echo "summary: $(grep -c '^PASS ' "$OUT") pass, $(grep -c '^PASSX' "$OUT") passx (AG metadata not compared), $(grep -c '^PASSR' "$OUT") passr (both refuse), $(grep -c '^FAIL' "$OUT") fail(x), $(grep -c '^SKIP' "$OUT") skip, $(grep -c '^ERR' "$OUT") err (of $N)"
! grep -q -E '^(FAIL|ERR)' "$OUT"
