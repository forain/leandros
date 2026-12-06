#!/usr/bin/env bash
# dirty.sh IMG [seed] [ops] -- leave a deliberately DIRTY log on IMG (own image only).
# Mount via loop, run a seeded random metadata/data workload (concurrent workers, reflinks,
# renames, unlinks, xattrs), then force a shutdown with log flush (no unmount record, no
# AIL push) and unmount. Linux's replay result is the reference: see oracle.sh replay.
. "$(dirname "$0")/lib.sh"
img="${1:?usage: dirty.sh IMG [seed] [ops]}"; seed="${2:-1}"; ops="${3:-400}"
xfs_guard_image "$img"
mnt="$(mktemp -d "${TMPDIR:-/tmp}/xfsmnt.XXXXXX")"
sudo mount -o loop,noatime "$img" "$mnt" || xfs_die "mount failed"
trap 'sudo umount "$mnt" 2>/dev/null; rmdir "$mnt" 2>/dev/null' EXIT
sudo chmod 777 "$mnt"
worker() { # worker ID
  local id="$1" r=$((seed*1000+id)) i n
  RANDOM=$r
  mkdir -p "$mnt/w$id"; cd "$mnt/w$id" || return
  for i in $(seq 1 "$ops"); do
    n=$((RANDOM % 60))
    case $((RANDOM % 9)) in
      0) : > "f$n";;
      1) xfs_io -f -c "pwrite -S $((RANDOM%250+1)) $((RANDOM%64*4096)) $((RANDOM%16*4096+1))" "f$n" >/dev/null 2>&1;;
      2) rm -f "f$n";;
      3) mv -f "f$n" "f$(((n+7)%60))" 2>/dev/null;;
      4) mkdir -p "d$n"; : > "d$n/x$i";;
      5) rm -rf "d$n";;
      6) cp --reflink=always "f$n" "c$n" 2>/dev/null;;
      7) setfattr -n "user.k$((RANDOM%20))" -v "$i" "f$n" 2>/dev/null;;
      8) ln -sf "f$n" "s$n"; ln -f "f$n" "h$n" 2>/dev/null;;
    esac
  done
}
for id in 1 2 3 4; do worker "$id" & done
wait
sudo xfs_io -x -c "shutdown -f" "$mnt" >/dev/null 2>&1   # GOINGDOWN, flush log first
sudo umount "$mnt" 2>/dev/null; trap - EXIT; rmdir "$mnt"
echo "dirty log left on $img (seed $seed)"
