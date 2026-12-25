#!/usr/bin/env bash
# xfsdata-test.sh [SEEDS] [CUTS] -- lane xfsw5 (file data operations: lib/xfs-log src/ops_data.rs).
#   1. the host tests (lib/xfs-log tests/data.rs): random operations against a byte model; a crash cut at EVERY
#      journal event of SEEDS runs, three cache modes each, recovery by our own replay: size and every sector of
#      every file equal those of a version of the window (last fsynced .. last started), so never a stale or
#      foreign block and never lost fsynced data; negative controls (convert before data, no tail zeroing, fsync
#      without flush: each must be caught); full-disk cases; refusals.
#      tests/reflink.rs: the same for files that share blocks (library only: the mount gate refuses such volumes).
#   2. the Linux comparison on image FILES (like xfstrans-test.sh): for CUTS random cuts of each of SEEDS runs
#      (examples/xfsdata crash) our replay and Linux's mount-time replay (mount -o loop on the copy, umount) must
#      both show files that pass the same verdict, and `xfs_repair -n` must be clean afterwards. Four kinds of
#      run (XFS_DATA_SHAPES): small files, the log forced between the steps of an operation, files in btree format,
#      a nearly full disk. Then the sizes are raised (see below).
# Only image FILES made here are ever mounted (guarded). Images are deleted when a case passes (KEEP=1 keeps them).
. "$(dirname "$0")/lib.sh"
SEEDS="${1:-8}"; CUTS="${2:-12}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsdata-work}"; mkdir -p "$W"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsdata --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
base="$W/xg.base.img"; "$XFS_HERE/mkimg.sh" xg "$base" >/dev/null
xfs_normalize_img "$base" "$W"
fail=0
echo "== host tests"
( cd "$XFS_HERE/../.." && XFS_DATA_IMG="$base" XFS_DATA_SEEDS="$((SEEDS * 4))" cargo test -p xfs-log --release --target "$host" --test data --test data_big --test reflink -- --nocapture --test-threads=2 2>&1 | grep -E '^crash matrix|^reflink|^model|^negative|^full disk|test result|FAILED|panicked|^test ' ) | tee "$W/cargo-data.txt"
[ "$(grep -c 'test result: ok' "$W/cargo-data.txt")" = 3 ] || { echo "FAIL: cargo test --test data"; fail=1; }

echo "== Linux comparison"
linux_replay() { # IMG DIRCHECK...: mount (replays), run the check with the mount point, unmount
  local img="$1" m rc; shift
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"
  case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime,nodiratime "$img" "$m" 2>"$W/mnterr.txt" || { cat "$W/mnterr.txt"; rmdir "$m"; return 1; }
  "$@" "$m"; rc=$?
  xfs_umount "$m"
  rmdir "$m"; return $rc
}
# After the check of a crash image the size of every file is raised (truncate, write past EOF, fallocate) past all
# that a truncate cut short left mapped: what is uncovered must read as zeros. In turn Linux raises it and our own
# layer does on the image Linux recovered; Linux reads the result after a fresh mount.
cases=0; bad=0; caught=0; grown=0; sv="$W/save"; mkdir -p "$sv"
one_case() { # SEED K MODE N
  local seed="$1" k="$2" mode="$3" n="$4" img="$W/c$1-$2-$3.img" r
  cp --sparse=always "$base" "$img"
  "$T/xfsdata" crash "$base" "$img" "$seed" "$k" "$mode" >/dev/null || { echo "FAIL crash gen $seed $k"; return 1; }
  r="$("$T/xfsdata" check-ours "$img" "$base" "$seed" "$k")" || { echo "FAIL ours: $r"; return 1; }
  r="$(linux_replay "$img" "$T/xfsdata" check-dir "$base" "$seed" "$k" 2>&1)" || { echo "FAIL linux: $r"; return 1; }
  xfs_repair_n "$img" >"$W/repair.txt" 2>&1 || { echo "FAIL xfs_repair -n: $(tail -3 "$W/repair.txt")"; return 1; }
  [ "$XFS_DATA_SHAPE" = full ] && { rm -f "$img"; return 0; } # no room to write past EOF
  if [ $((n % 2)) = 0 ]; then
    r="$(grow_linux "$img")" || { echo "FAIL raise by Linux: $r"; return 1; }
  else
    cp --sparse=always "$img" "$img.bad"
    if "$T/xfsdata" grow "$img.bad" "$base" "$seed" "$sv" bad >/dev/null 2>&1; then
      linux_replay "$img.bad" check_grown >/dev/null 2>&1 || caught=$((caught + 1))
    fi
    rm -f "$img.bad"
    r="$("$T/xfsdata" grow "$img" "$base" "$seed" "$sv" 2>&1)" || { echo "FAIL raise by us: $r"; return 1; }
  fi
  r="$(linux_replay "$img" check_grown 2>&1)" || { echo "FAIL after the raise ($([ $((n % 2)) = 0 ] && echo Linux || echo ours)): $r"; return 1; }
  xfs_repair_n "$img" >"$W/repair.txt" 2>&1 || { echo "FAIL xfs_repair -n after the raise: $(tail -3 "$W/repair.txt")"; return 1; }
  grown=$((grown + 1))
  [ "${KEEP:-0}" = 1 ] || rm -f "$img"
}
check_grown() { "$T/xfsdata" check-grown "$1" "$sv"; }
grow_dir() { sudo env XFS_DATA_SHAPE="$XFS_DATA_SHAPE" "$T/xfsdata" grow-dir "$1" "$sv" && sudo chown -R "$(id -u)" "$sv"; }
grow_linux() { linux_replay "$1" grow_dir 2>&1; }
for XFS_DATA_SHAPE in ${XFS_DATA_SHAPES:-small steps btree full}; do
  export XFS_DATA_SHAPE
  for seed in $(seq 1 "$SEEDS"); do
    ev="$("$T/xfsdata" events "$base" "$seed")" || { echo "FAIL $XFS_DATA_SHAPE seed $seed: $ev"; fail=1; continue; }
    read -r _ s0 _ e1 _ tr <<<"$ev"; read -ra tr <<<"$tr"
    for c in $(seq 0 $((CUTS - 1))); do
      k=$(( s0 + (c * 7919 + seed * 131) % (e1 - s0 + 1) )); [ "$c" = 0 ] && k="$e1"
      # two of three cuts fall inside a truncate when the run has such cuts
      [ $((c % 3)) != 0 ] && [ "${#tr[@]}" -gt 0 ] && k="${tr[$(( (c * 7919 + seed) % ${#tr[@]} ))]}"
      mode=$(((c / 2) % 3)); cases=$((cases + 1))
      one_case "$seed" "$k" "$mode" "$c" || { echo "  ($XFS_DATA_SHAPE seed $seed cut $k mode $mode)"; bad=$((bad + 1)); fail=1; }
    done
  done
done
echo "linux comparison: $cases crash images, $bad failed; $grown raised afterwards; control (our raise without clearing): $caught caught"
[ "$caught" -gt 0 ] || { echo "FAIL: the control was not caught, the raise proves nothing"; fail=1; }
rm -rf "$W/repair.txt" "$W/mnterr.txt" "$sv"
[ "${KEEP:-0}" = 1 ] || rm -f "$W/xg.base.img"
[ "$fail" = 0 ] && echo "xfsdata: PASS" || { echo "xfsdata: FAIL"; exit 1; }
