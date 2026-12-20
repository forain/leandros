#!/usr/bin/env bash
# xfsns-test.sh [N] [JOBS] [BASE_SEED] -- lane xfsw6: the name operations of lib/xfs-log (src/ops_ns.rs) against Linux.
#  1. cargo test --test opsns (host: errno table, refusals before anything is dirty, model workloads, a crash at every
#     log write recovered by this crate, full-disk cases, negative controls)
#  2. the script lib/xfs-log/tests/ns-script.txt, run by us (examples/xfsns) and by Linux (nsexec.py on a loop mount of an
#     image FILE): same errno per line (differences are written in the script as "=> LINUX/OURS"), same tree
#     (modes, owners, link counts, symlink targets, device numbers, xattrs, ACLs; inode numbers renamed by first
#     appearance), and Linux reading the image WE wrote shows exactly what xfs-core reads (times, sizes, blocks
#     too), xfs_repair -n clean before and after Linux mounted it
#  3. N seeded workloads (create, mkdir, symlink inline and remote, mknod, O_TMPFILE, link, unlink, rmdir, rename,
#     setattr, xattrs, ACLs, release of unlinked inodes) with a crash at a random log write: this crate's replay and
#     reclaim give a state j >= acked with nothing leaked; Linux mounts (replays, frees the unlinked inodes), repair -n is
#     clean, its tree is again such a state, and what Linux lists equals what xfs-core reads from the image afterwards
#  4. clean-unmount seeds: Linux mounts without replay, repair -n clean, tree == the model's last state
#  5. XFSNS_BREAK=1 (no unlinked list) must be caught by the workload
# Only image FILES made here are mounted (guarded); passing cases delete their images.
. "$(dirname "$0")/lib.sh"
N="${1:-24}"; JOBS="${2:-4}"; BASE="${3:-1}"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsns-work}"; mkdir -p "$W"
OUT="${OUT:-$W/results.txt}"; : > "$OUT"
host="$(rustc -vV | sed -n 's/^host: //p')"
( cd "$XFS_HERE/../.." && cargo build -p xfs-log --example xfsns --release --target "$host" -q ) || xfs_die "build failed"
T="$XFS_HERE/../../target/$host/release/examples"
SCRIPT="$XFS_HERE/../../lib/xfs-log/tests/ns-script.txt"
export T W OUT XFS_HERE XFS_IMG_DIR SCRIPT
src="$XFS_IMG_DIR/dg.img"; [ -f "$src" ] || "$XFS_HERE/dirimg.sh" "$src" xg >/dev/null
base="$W/base.img"; cp --sparse=always "$src" "$base"; xfs_normalize_img "$base" "$W"
export base
( cd "$XFS_HERE/../.." && XFS_NS_IMG="$base" cargo test -p xfs-log --release --target "$host" --test opsns -q 2>&1 | grep -E 'test result|FAILED|panicked' ) | tee "$W/cargo.txt"
grep -q 'test result: ok' "$W/cargo.txt" || xfs_die "cargo test --test opsns failed"
rc=0
mnt_run() { # IMG CMD...: mount the image file (guarded), run CMD with the mount point as $1, unmount
  local img="$1" m; shift
  xfs_guard_image "$img"; [ -z "$(losetup -j "$img" 2>/dev/null)" ] || xfs_die "stale loop device on $img"
  case "$(readlink -f "$img")" in "$W"/*) ;; *) xfs_die "not under $W: $img";; esac
  m="$(mktemp -d "$W/mnt.XXXXXX")"
  sudo mount -o loop,nouuid,noatime,nodiratime "$img" "$m" 2>"$W/mnterr.$(basename "$img").txt" || { rmdir "$m"; return 1; }
  "$@" "$m"
  for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
  mountpoint -q "$m" && xfs_die "could not unmount $m"
  rmdir "$m"; rm -f "$W/mnterr.$(basename "$img").txt"
}
repair_ok() { xfs_repair -n "$1" >"$W/repair.$(basename "$1").txt" 2>&1; }
export -f mnt_run repair_ok xfs_guard_image xfs_die
# ---- 2. the script
a="$W/script-ours.img"; l="$W/script-linux.img"
grep -v '^R:' "$SCRIPT" > "$W/script-noR.txt"
"$T/xfsns" script "$base" "$a" "$SCRIPT" > "$W/script-ours.txt" 2>"$W/script-ours.err" || { echo "FAIL script ours" >> "$OUT"; rc=1; }
cp --sparse=always "$base" "$l"
lin() { sudo mkdir "$1/w" && sudo python3 "$XFS_HERE/nsexec.py" "$1" "$SCRIPT" > "$W/script-linux.txt"; }
mnt_run "$l" lin || { echo "FAIL script linux" >> "$OUT"; rc=1; }
python3 - "$SCRIPT" "$W/script-ours.txt" "$W/script-linux.txt" <<'PY' >> "$OUT" || rc=1
import sys
lines=[l.rstrip("\n") for l in open(sys.argv[1])]
ours=[l.split() for l in open(sys.argv[2]) if not l.startswith("T ")]
lin=[l.split() for l in open(sys.argv[3]) if not l.startswith("T ")]
n=0; bad=0; diffs=0
for l in lines:
    if not l.strip() or l.startswith("#") or l.startswith("R:") or l.startswith("dump"): continue
    c=l.split("=>",1)[1].strip().split("/") if "=>" in l else ["OK"]
    el, eo = c[0].strip(), c[-1].strip()
    if el != eo: diffs += 1
    if lin[n][1] != el: bad+=1; print("FAIL script line %d '%s': linux gave %s, expected %s" % (n+1, l, lin[n][1], el))
    if ours[n][1] != eo: bad+=1; print("FAIL script line %d '%s': ours gave %s, expected %s" % (n+1, l, ours[n][1], eo))
    n+=1
print("%s script errnos: %d lines, %d documented differences from Linux" % ("FAIL" if bad else "PASS", n, diffs))
sys.exit(1 if bad else 0)
PY
python3 "$XFS_HERE/nscmp.py" "$W/script-ours.txt" "$W/script-linux.txt" -n | tail -3 | sed 's/^/script tree: /'; [ "${PIPESTATUS[0]}" = 0 ] && echo "PASS script tree equals Linux's" >> "$OUT" || { echo "FAIL script tree differs" >> "$OUT"; rc=1; }
# the image we wrote (no R: lines): Linux reads it as xfs-core does, repair clean before and after
"$T/xfsns" script "$base" "$a" "$W/script-noR.txt" >/dev/null 2>&1 || { echo "FAIL script noR ours" >> "$OUT"; rc=1; }
repair_ok "$a" && echo "PASS script image: xfs_repair -n clean (ours)" >> "$OUT" || { echo "FAIL script image repair" >> "$OUT"; rc=1; }
"$T/xfsns" tree "$a" full > "$W/script-ours-full.txt"
cp --sparse=always "$a" "$l"
lin2() { sudo python3 "$XFS_HERE/nsexec.py" "$1" - full > "$W/script-linux-full.txt"; }
mnt_run "$l" lin2
python3 "$XFS_HERE/nscmp.py" "$W/script-ours-full.txt" "$W/script-linux-full.txt" > "$W/script-full.cmp" && echo "PASS script image: Linux lists what xfs-core reads, times, sizes, blocks too ($(wc -l < "$W/script-ours-full.txt") paths)" >> "$OUT" || { echo "FAIL script image: $(head -3 "$W/script-full.cmp" | tr '\n' ' ')" >> "$OUT"; rc=1; }
repair_ok "$l" && echo "PASS script image: xfs_repair -n clean after Linux mounted it" >> "$OUT" || { echo "FAIL script image repair after mount" >> "$OUT"; rc=1; }
rm -f "$a" "$l"
# ---- 3. crash matrix
linux_case() { # IMG: mount (replays), dump into IMG.lin, umount
  local d="$1.lin"; lx() { sudo python3 "$XFS_HERE/nsexec.py" "$1" - full > "$d"; xfs_note_mount "$1" "$(basename "$d" .lin)"; }; mnt_run "$1" lx
}
export -f linux_case
one() {
  s="$1"; ops=$((60 + (s * 37) % 140)); scen=$((s % 4 == 0 ? 1 : 0)); [ $scen = 1 ] && ops=330
  ev="$("$T/xfsns" events "$base" "$s" "$ops" "$scen" | awk '{print $2}')"
  k=$(( (s * 7919 + 13) % (ev + 1) )); [ $((s % 5)) = 0 ] && k=$ev; mode=$((s % 3))
  tag="c$s"; img="$W/$tag.img"; lx="$W/L$tag.img"
  "$T/xfsns" crash "$base" "$img" "$s" "$ops" "$scen" "$k" "$mode" $((s * 31 + 7 + k)) >/dev/null || { echo "ERR $tag crash-gen" >> "$OUT"; return; }
  oursr="$("$T/xfsns" state "$img" replay 2>&1 | tail -1)"
  oursc="$("$T/xfsns" state "$img" reclaim 2>&1 | tail -1)"
  cp --sparse=always "$img" "$lx"; cp "$img.manifest" "$lx.manifest"
  if ! linux_case "$lx"; then echo "FAIL seed=$s $tag linux-refused ours: $oursr" >> "$OUT"; return; fi
  repair_ok "$lx"; rrc=$?
  lin="$("$T/xfsns" state "$lx" 2>&1 | tail -1)"
  "$T/xfsns" tree "$lx" full > "$lx.ours" 2>&1
  st=PASS
  [ $rrc = 0 ] || st=FAIL-repair
  case "$oursr" in STATE*OK) ;; *) st=FAIL-ours-replay;; esac
  case "$oursc" in STATE*OK) ;; *) st=FAIL-ours-reclaim;; esac
  case "$lin" in STATE*OK) ;; *) st=FAIL-linux;; esac
  python3 "$XFS_HERE/nscmp.py" "$lx.ours" "$lx.lin" >/dev/null || st=FAIL-linux-vs-xfscore
  echo "$st seed=$s $tag ops=$ops scen=$scen k=$k/$ev mode=$mode | ours replay: ${oursr#STATE } | ours reclaim: ${oursc#STATE } | linux: ${lin#STATE }" >> "$OUT"
  if [ "$st" = PASS ]; then rm -f "$img" "$img.manifest" "$lx" "$lx.manifest" "$lx.lin" "$lx.ours"; else tail -20 "$W/repair.L$tag.img.txt" > "$W/fail-$tag.repair.txt" 2>/dev/null; fi
}
cleanone() {
  s="$1"; f="$W/f$s.img"; ops=$((80 + s * 13 % 90)); scen=$((s % 2))
  [ $scen = 1 ] && ops=330
  "$T/xfsns" final "$base" "$f" "$s" "$ops" "$scen" >/dev/null || { echo "ERR clean seed=$s gen" >> "$OUT"; return; }
  st=PASS
  linux_case "$f" || st=FAIL-mount
  xfs_was_clean_mount "$(basename "$f")" || st=FAIL-notclean-mount
  repair_ok "$f" || st=FAIL-repair
  "$T/xfsns" state "$f" 2>&1 | tail -1 | grep -q 'OK$' || st=FAIL-state
  "$T/xfsns" tree "$f" full > "$f.ours"; python3 "$XFS_HERE/nscmp.py" "$f.ours" "$f.lin" >/dev/null || st=FAIL-linux-vs-xfscore
  echo "$st clean seed=$s ops=$ops scen=$scen" >> "$OUT"
  [ $st = PASS ] && rm -f "$f" "$f.manifest" "$f.lin" "$f.ours"
}
export -f one cleanone
seq "$BASE" $((BASE + N - 1)) | xargs -P "$JOBS" -I{} bash -c 'one {}'
seq "$BASE" $((BASE + 5)) | xargs -P 2 -I{} bash -c 'cleanone {}'
# ---- 5. the control
if XFSNS_BREAK=1 "$T/xfsns" final "$base" "$W/neg.img" 5 120 0 >/dev/null 2>&1; then echo "FAIL negative control (no unlinked list) was not caught" >> "$OUT"; rc=1; else echo "PASS negative control: a missing unlinked list is caught" >> "$OUT"; fi
np=$(grep -c '^PASS seed' "$OUT"); nc=$(grep -c '^PASS clean' "$OUT")
echo "ns matrix: crash cases $np/$N, clean-unmount cases $nc/6"
if grep -qE '^(FAIL|ERR)' "$OUT"; then grep -E '^(FAIL|ERR)' "$OUT" | head -20; rc=1; fi
grep -E '^PASS' "$OUT" | grep -v '^PASS seed\|^PASS clean' | head
[ "$np" = "$N" ] && [ "$nc" = 6 ] || rc=1
exit $rc
