#!/usr/bin/env bash
# xfsparent-test.sh [--linux] -- names on a volume with parent pointers (`xfs.rw_parent=1`): each change of a name changes the pointer
# in the same transaction. The pointers are compared with the directories by our reader and by `xfs_repair -n`, also after a crash
# at any write. No root, no mount.
# --linux: the base image also holds files that Linux made, and Linux recovers some of the crashed volumes (loop mounts: root,
# through sudo); `xfs_repair -n` afterwards.
. "$(dirname "$0")/lib.sh"
LINUX=; [[ ${1:-} == --linux ]] && LINUX=1
W="${XFS_WORK:-$XFS_IMG_DIR/xfsparent-work}"; mkdir -p "$W"
export XFS_PARENT_IMG="$W/xs.base.img" TMPDIR="$W"
"$XFS_HERE/mkimg.sh" xs "$XFS_PARENT_IMG" >/dev/null || xfs_die "mkimg xs"
if [[ $LINUX ]]; then
  export XFS_PARENT_KEEP="$W/keep"; rm -rf "$XFS_PARENT_KEEP"; mkdir -p "$XFS_PARENT_KEEP" "$W/mnt"
  sudo mount -t xfs -o loop,nouuid "$XFS_PARENT_IMG" "$W/mnt" || xfs_die "Linux does not mount the image"
  sudo python3 - "$W/mnt" <<'P'
import os, sys
os.chdir(sys.argv[1])
for d in range(3):
    os.mkdir(f"lx{d}")
    for i in range(120):
        open(f"lx{d}/{'f' * (i % 200)}{i}", "w").close()
for i in range(300): os.link("lx0/0", f"lx{i % 3}/{'link' * (i % 9)}{i}-l")
for i in range(150): os.setxattr("lx1/1f" if os.path.exists("lx1/1f") else "lx1/0", f"user.n{i}", b"v" * i)
for n in (1, 300, 330, 336, 1000): os.symlink("t" * n, f"lx2/s{n}")
P
  r=$?; sudo umount "$W/mnt" || xfs_die "umount"
  [[ $r == 0 ]] || xfs_die "populate"
  # Volumes on which Linux was stopped (shutdown without a log flush) while a change of a parent pointer was under way: links,
  # renames and removals next to many fsyncs, again until six logs hold such an intent.
  export XFS_PARENT_DIRTY="$W/dirty"; rm -rf "$XFS_PARENT_DIRTY"; mkdir -p "$XFS_PARENT_DIRTY"
  cat > "$W/load.py" <<'P'
import os, sys, time
os.chdir(sys.argv[1]); stop = time.time() + 5
def links(k):
    os.mkdir(f"l{k}"); open(f"l{k}/base", "w").close(); i = 0
    while time.time() < stop: i += 1; os.link(f"l{k}/base", f"l{k}/{'n' * (i % 50)}{i}"); i > 1500 and os.unlink(f"l{k}/{'n' * ((i - 1500) % 50)}{i - 1500}")
def moves(k):
    os.mkdir(f"m{k}"); i = 0
    while time.time() < stop:
        i += 1; n = f"m{k}/{'n' * (i % 200)}{i}"; open(n, "w").close(); os.rename(n, n + "r")
        if i % 2: os.unlink(n + "r")
def syncs(k):
    while time.time() < stop:
        fd = os.open(f"s{k}", os.O_CREAT | os.O_WRONLY); os.fchmod(fd, 0o600 + int(time.time() * 1e6) % 2); os.fsync(fd); os.close(fd)
for f, k in [(links, 1), (links, 2), (moves, 1), (moves, 2), (moves, 3), (syncs, 1), (syncs, 2)]:
    if os.fork() == 0:
        try: f(k)
        except OSError: pass # the shutdown
        os._exit(0)
while True:
    try: os.wait()
    except ChildProcessError: break
P
  n=0; clean="$W/xs.clean.img"; "$XFS_HERE/mkimg.sh" xs "$clean" >/dev/null || xfs_die "mkimg xs"
  for ((i = 0; i < 60 && n < 6; i++)); do
    d="$XFS_PARENT_DIRTY/$i.img"; cp --sparse=always "$clean" "$d"
    sudo mount -t xfs -o loop,nouuid "$d" "$W/mnt" || xfs_die "mount $d"
    sudo python3 "$W/load.py" "$W/mnt" & sleep 0.7
    sudo xfs_io -x -c shutdown "$W/mnt"; wait $!; sudo umount "$W/mnt" || xfs_die "umount"
    # an intent (ATTRI) without its done item (ATTRD); the log does not keep the two in order
    if xfs_logprint "$d" 2>/dev/null | awk '/^ATTRI:.*id:/{o[$NF]++} /^ATTRD:/{o[$NF]--} END{for(k in o) if (o[k] > 0) n++; exit !n}'; then n=$((n+1)); else rm "$d"; fi
  done
  [[ $n -gt 0 ]] || xfs_die "Linux left no unfinished change"
fi
host="$(rustc -vV | sed -n 's/^host: //p')"
cd "$XFS_HERE/../.." || exit 1
cargo test -p xfs-log --release --target "$host" --test parents -- --nocapture || xfs_die "parent pointer test failed"
if [[ $LINUX ]]; then
  n=0
  for i in "$XFS_PARENT_KEEP"/cut-*.img; do
    [[ -f $i ]] || xfs_die "no volumes were kept"
    sudo mount -t xfs -o loop,nouuid "$i" "$W/mnt" || xfs_die "Linux does not mount $i"
    sudo find "$W/mnt" -ls >/dev/null; r=$?
    sudo umount "$W/mnt" || xfs_die "umount"
    [[ $r == 0 ]] || xfs_die "Linux cannot list $i"
    xfs_repair -n "$i" >/dev/null 2>&1 || xfs_die "xfs_repair -n: $i"
    n=$((n+1)); rm "$i"
  done
  echo "Linux recovered $n volumes"
fi
echo "PASS xfsparent-test"
