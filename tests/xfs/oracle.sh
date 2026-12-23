#!/usr/bin/env bash
# oracle.sh CMD IMG [OUTDIR] -- Linux oracles for an XFS image (never a device).
#   version  image's version string and feature words equal /data's
#   repair   xfs_repair -n must exit 0 (clean log, no findings)
#   logstate prints "clean" or "dirty" (via xfs_repair -n / xfs_logprint -t)
#   dump     xfs_db dumps: sb 0, per-AG agf/agi/agfl, freesp, to OUTDIR
#   log      xfs_logprint -t transaction listing to OUTDIR/logprint.txt
#   tree     manifest of a ro mount: path, type, mode, uid/gid, size, nlink, mtime,
#            sha256 of content, xattrs (incl. parent pointers via xfs_io) -> OUTDIR/tree.txt
#   replay   COPY the image, let Linux mount+replay it, then repair -n; writes the
#            replayed copy's tree manifest and dumps to OUTDIR (reference for recovery tests)
#   debug    a copy in the XFS_DEBUG guest: mount, xfs_scrub -n, unmount, repair -n; any assertion fails (dbgguest.sh)
#   all      version + (logstate-appropriate) checks
. "$(dirname "$0")/lib.sh"
cmd="${1:?usage: oracle.sh CMD IMG [OUTDIR]}"; img="${2:?}"; out="${3:-$XFS_IMG_DIR/oracle-$(basename "$img" .img)}"
xfs_guard_image "$img"; mkdir -p "$out"

logstate() { # clean / dirty from the log header state; anything else is corrupt
  case "$(xfs_logprint -t "$1" 2>&1 | grep -o 'state: <[A-Z]*>' | head -1)" in
    *CLEAN*) echo clean;; *DIRTY*) echo dirty;; *) echo corrupt;; esac; }

tree() { # tree IMG OUT  (ro mount; works for clean logs, or use -o norecovery for dirty)
  local m; m="$(mktemp -d "${TMPDIR:-/tmp}/xfsmnt.XXXXXX")"
  sudo mount -o loop,ro,norecovery,noatime "$1" "$m" || xfs_die "ro mount failed"
  # the whole walk runs as root in one shell: a crash/recovery image may legitimately leave the root
  # directory mode unreadable for the unprivileged user (xfstrans chmods random inodes, root included),
  # and a failed cd must never let the walk run in the caller's directory
  sudo MNT="$m" OUT="$2" bash -s <<'WALK'
  cd "$MNT" || exit 1
  find . -mindepth 1 -printf '%p\t%y\t%m\t%U:%G\t%s\t%n\t%T@\n' | LC_ALL=C sort > "$OUT/tree.txt"
    find . -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum > "$OUT/hashes.txt"
    getfattr -h -R -d -m - -e hex --absolute-names . 2>/dev/null | LC_ALL=C sort > "$OUT/xattrs.txt" || true
    find . -type l -printf '%p -> %l\n' | LC_ALL=C sort > "$OUT/symlinks.txt"
    # parent pointers as Linux reports them (xfs_io parent): every multi-link file, every
    # 25th path of the rest. path <TAB> parent-ino:parent-gen:name
    { find . -type f -links +1 -print; find . -mindepth 1 ! -type l -print | awk 'NR%25==0'; } | LC_ALL=C sort -u |
      while IFS= read -r p; do
        xfs_io -r -c parent "$p" 2>/dev/null | awk -v p="$p" '/^p_ino/{i=$3} /^p_gen/{g=$3} /^p_name /{sub(/^p_name *= *"/,""); sub(/"$/,""); print p "\t" i ":" g ":" $0}'
      done | LC_ALL=C sort > "$OUT/pptrs.txt"
  chown "$SUDO_UID:$SUDO_GID" "$OUT"/tree.txt "$OUT"/hashes.txt "$OUT"/xattrs.txt "$OUT"/symlinks.txt "$OUT"/pptrs.txt
WALK
  sudo umount "$m"; rmdir "$m"
}

case "$cmd" in
  version) xfs_check_version "$img" && echo "version OK: $img";;
  repair)  xfs_repair -n "$img" > "$out/repair.txt" 2>&1; rc=$?; echo "xfs_repair -n rc=$rc"; exit $rc;;
  logstate) logstate "$img";;
  dump)
    xfs_db -r -c 'sb 0' -c p "$img" > "$out/sb0.txt"
    ag=$(xfs_db -r -c 'sb 0' -c 'p agcount' "$img" | sed 's/.*= //')
    for ((a=0;a<ag;a++)); do
      xfs_db -r -c "agf $a" -c p -c "agi $a" -c p -c "agfl $a" -c p "$img"
    done > "$out/ags.txt"
    xfs_db -r -c freesp "$img" > "$out/freesp.txt"
    xfs_db -r -c 'sb 0' -c 'p icount ifree fdblocks' "$img" > "$out/counters.txt";;
  log) xfs_logprint -t "$img" > "$out/logprint.txt" 2>&1; echo "logprint rc=$?";;
  tree) tree "$img" "$out"; wc -l "$out/tree.txt";;
  replay)
    cp --reflink=auto --sparse=always "$img" "$out/replayed.img"
    m="$(mktemp -d "${TMPDIR:-/tmp}/xfsmnt.XXXXXX")"
    sudo mount -o loop "$out/replayed.img" "$m" || xfs_die "replay mount failed"
    sudo umount "$m"; rmdir "$m"
    [ "$(logstate "$out/replayed.img")" = clean ] || xfs_die "replayed image not clean"
    "$0" dump "$out/replayed.img" "$out"; tree "$out/replayed.img" "$out"
    echo "replay reference in $out";;
  debug) "$XFS_HERE/dbgguest.sh" check "$img" "$out/debug.log";;
  all) "$0" version "$img" "$out" && st="$(logstate "$img")" && echo "log: $st" &&
       { [ "$st" = clean ] && "$0" repair "$img" "$out" || true; } ;;
  *) xfs_die "unknown command $cmd";;
esac
