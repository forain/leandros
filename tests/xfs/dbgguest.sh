#!/usr/bin/env bash
# dbgguest.sh -- a Linux KVM guest whose kernel has CONFIG_XFS_DEBUG (every ASSERT of the file system active) and
# CONFIG_XFS_ONLINE_SCRUB, as an oracle for images: what our writer or our replay made must survive the assertions and the
# online checker of Linux, not only xfs_repair.
#   dbgguest.sh kernel SRC          build the guest kernel from the Linux source tree SRC (outside this repo)
#   dbgguest.sh initrd              build the guest's initramfs from this machine's own tools (done on demand by the others)
#   dbgguest.sh check IMG [LOG]     on a COPY of IMG: mount (replays a dirty log), xfs_scrub -n, unmount; then xfs_repair -n on
#                                   the copy. Fails on any XFS assertion, WARN, BUG, corruption report or a finding.
#   dbgguest.sh run IMG MODE [ARG...]  one guest over IMG itself with MODE (check|age|stress, see the init below); for ageimg.sh.
#                                   KILL_AFTER=SECONDS: SIGKILL the guest that long after its workload began (MODE stress).
#   dbgguest.sh selftest            the log judge against made-up guest logs (no guest)
# Everything it makes goes to $XFS_ORACLE_DIR (default $XFS_IMG_DIR/oracle), never into the repo. No sudo.
. "$(dirname "$0")/lib.sh"
D="${XFS_ORACLE_DIR:-$XFS_IMG_DIR/oracle}"
K="$D/dbgkernel"; KIMG="$K/arch/x86/boot/bzImage"; INITRD="$D/initrd.cpio"
cmd="${1:?usage: dbgguest.sh kernel SRC | initrd | check IMG [LOG] | run IMG MODE [ARG...] | selftest}"; shift

in_repo() { case "$(readlink -f "$1")/" in "$(readlink -f "$XFS_HERE/../..")"/*) return 0;; *) return 1;; esac; }

kernel() {
  local src="${1:?dbgguest.sh kernel SRC}" o
  [ -f "$src/scripts/config" ] || xfs_die "not a Linux source tree: $src"
  in_repo "$src" && xfs_die "the kernel source must lie outside this repository"
  mkdir -p "$K"
  make -C "$src" O="$K" x86_64_defconfig >/dev/null || xfs_die "defconfig failed"
  local on=(XFS_FS XFS_DEBUG XFS_DEBUG_EXPENSIVE XFS_ONLINE_SCRUB XFS_ONLINE_SCRUB_STATS XFS_POSIX_ACL XFS_QUOTA XFS_RT
    VIRTIO VIRTIO_PCI VIRTIO_BLK SERIAL_8250 SERIAL_8250_CONSOLE BLK_DEV_INITRD DEVTMPFS TMPFS KVM_GUEST DEBUG_ATOMIC_SLEEP)
  for o in "${on[@]}"; do "$src/scripts/config" --file "$K/.config" -e "$o"; done
  "$src/scripts/config" --file "$K/.config" -d MODULES -d XFS_ASSERT_FATAL
  make -C "$src" O="$K" olddefconfig >/dev/null || xfs_die "olddefconfig failed"
  for o in XFS_FS XFS_DEBUG XFS_ONLINE_SCRUB VIRTIO_BLK SERIAL_8250_CONSOLE; do
    grep -q "^CONFIG_$o=y" "$K/.config" || xfs_die "the configuration did not take CONFIG_$o"
  done
  make -C "$src" O="$K" -j"${JOBS:-$(nproc)}" bzImage || xfs_die "kernel build failed"
  echo "$KIMG"
}

initrd() {
  local r t p l
  r="$(mktemp -d "$D/initrd.XXXXXX")"
  mkdir -p "$r"/{bin,dev,proc,sys,tmp,mnt,etc}
  : > "$r/etc/mtab"
  local tools=(bash mount umount cat ls mkdir rm sync sleep find dmesg stat poweroff timeout grep head tail xfs_scrub xfs_io)
  for t in "${tools[@]}"; do
    p="$(PATH=/usr/bin:/bin:$PATH command -v "$t")" || xfs_die "missing on this machine: $t"
    cp -L "$p" "$r/bin/$t"
  done
  for t in fsstress fsx; do [ -x "$D/bin/$t" ] && cp -L "$D/bin/$t" "$r/bin/$t"; done
  # the libraries they need, at the paths the loader looks for
  for p in "$r"/bin/*; do ldd "$p" 2>/dev/null | grep -oE '/[^ ]+' ; done | sort -u | while read -r l; do
    mkdir -p "$r$(dirname "$l")"; cp -L "$l" "$r$l"
  done
  cat > "$r/init" <<'INIT'
#!/bin/bash
export PATH=/bin HOME=/tmp
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev; mount -t tmpfs tmp /tmp
cat /proc/self/mounts > /etc/mtab
read -r line < /proc/cmdline
arg() { local w; for w in $line; do case "$w" in "oracle.$1="*) echo "${w#*=}";; esac; done; }
done_() { echo "ORACLE-DONE rc=$1"; sync; poweroff -f; sleep 60; }
mode="$(arg mode)"; seed="$(arg seed)"; ops="$(arg ops)"; procs="$(arg procs)"
echo "ORACLE-BEGIN mode=$mode seed=$seed ops=$ops procs=$procs"
mount -t xfs -o noatime /dev/vda /mnt || { echo "ORACLE-FAIL mount"; done_ 1; }
rc=0
stress() { fsstress -d "$1" -s "$2" -n "$ops" -p "$procs" >/tmp/stress.log 2>&1; }
case "$mode" in
  check) ;;
  age)
    # rounds of random operations, each followed by removing the tree of the round before last: free space and
    # inode chunks in pieces, B+trees that grew and shrank
    for r in 1 2 3 4 5 6; do
      mkdir -p "/mnt/age$r"; stress "/mnt/age$r" "$((seed + r))" || { echo "ORACLE-FAIL fsstress round $r"; tail -n 6 /tmp/stress.log; rc=1; }
      fsx -q -N 3000 -S "$((seed + r))" "/mnt/fsx$r" >/tmp/fsx.log 2>&1 || { echo "ORACLE-FAIL fsx round $r"; tail -n 8 /tmp/fsx.log; rc=1; }
      # the tree of the round before last goes (two live trees at most: the small volumes would run out of space)
      [ "$r" -ge 3 ] && { rm -rf "/mnt/age$((r - 2))" "/mnt/fsx$((r - 2))" "/mnt/fsx$((r - 2)).fsxgood" || { echo "ORACLE-FAIL rm round $r"; rc=1; }; }
      sync
    done;;
  stress)
    mkdir -p /mnt/stress
    echo "ORACLE-STRESS"
    while :; do stress /mnt/stress "$seed"; seed=$((seed + 1)); done;;
  *) echo "ORACLE-FAIL mode"; rc=1;;
esac
if [ "$mode" != stress ]; then
  xfs_scrub -n -v /mnt 2>&1; s=$?
  [ "$s" = 0 ] || { echo "ORACLE-FAIL xfs_scrub rc=$s"; rc=1; }
fi
umount /mnt || { echo "ORACLE-FAIL umount"; rc=1; }
done_ "$rc"
INIT
  chmod +x "$r/init"
  ( cd "$r" && find . -print0 | cpio --null -o -H newc --quiet ) > "$INITRD.tmp" && mv "$INITRD.tmp" "$INITRD" || xfs_die "cpio failed"
  rm -rf "$r"
  echo "$INITRD"
}

# judge LOG: the guest finished, said rc=0, and its kernel complained about nothing
judge() {
  local bad
  bad="$(grep -m3 -E 'XFS.*(Assertion failed|Corruption|corruption|Internal error|Metadata CRC error|Shutting down)|WARNING: |BUG: |kernel BUG|Oops|general protection|Kernel panic|ORACLE-FAIL' "$1")"
  [ -z "$bad" ] || { echo "FAIL: $(echo "$bad" | tr '\n' '|' | cut -c1-300)"; return 1; }
  grep -q '^ORACLE-DONE rc=0' "$1" || { echo "FAIL: the guest did not finish (see $1)"; return 1; }
  echo "PASS"
}

guest() { # IMG LOG MODE [SEED OPS PROCS]
  local img="$1" log="$2" mode="$3" pid b t=0 lim="${GUEST_TIMEOUT:-1800}"
  xfs_guard_image "$img"
  [ -f "$KIMG" ] || xfs_die "no guest kernel: run dbgguest.sh kernel SRC first"
  [ -w /dev/kvm ] || xfs_die "no access to /dev/kvm"
  if [ "$mode" != check ]; then for b in fsstress fsx; do [ -x "$D/bin/$b" ] || xfs_die "no $b: run ageimg.sh tools first"; done; fi
  initrd >/dev/null
  : > "$log"
  qemu-system-x86_64 -enable-kvm -cpu host -m "${GUEST_MEM:-2G}" -smp "${GUEST_CPUS:-4}" -nographic -no-reboot -nodefaults \
    -serial "file:$log" -kernel "$KIMG" -initrd "$INITRD" -drive "file=$img,if=virtio,format=raw,cache=writeback" \
    -append "console=ttyS0 panic=-1 oracle.mode=$mode oracle.seed=${4:-1} oracle.ops=${5:-2000} oracle.procs=${6:-4}" </dev/null >/dev/null 2>"$log.qemu" &
  pid=$!
  trap 'kill -9 "$pid" 2>/dev/null' EXIT
  while kill -0 "$pid" 2>/dev/null; do
    if [ -n "${KILL_AFTER:-}" ] && grep -q '^ORACLE-STRESS' "$log"; then
      sleep "$KILL_AFTER"; kill -9 "$pid"; wait "$pid" 2>/dev/null; trap - EXIT
      echo "killed after $KILL_AFTER s of stress"; return 0
    fi
    sleep 1; t=$((t + 1))
    [ "$t" -lt "$lim" ] || { kill -9 "$pid"; wait "$pid" 2>/dev/null; trap - EXIT; echo "FAIL: guest timeout after $lim s"; return 1; }
  done
  wait "$pid"; trap - EXIT
}

selftest() {
  local f rc=0; f="$(mktemp "${TMPDIR:-/tmp}/judge.XXXXXX")"
  t() { printf '%b' "$2" > "$f"; judge "$f" >/dev/null; [ $? = "$1" ] || { echo "judge wrong for: $2"; rc=1; }; }
  t 0 'XFS (vda): Mounting V5 Filesystem\nXFS (vda): Ending clean mount\nORACLE-DONE rc=0\n'
  t 1 'XFS (vda): Mounting V5 Filesystem\n'
  t 1 'ORACLE-DONE rc=1\n'
  t 1 'XFS: Assertion failed: x == y, file: fs/xfs/a.c, line: 1\nORACLE-DONE rc=0\n'
  t 1 'WARNING: CPU: 0 PID: 1 at fs/xfs/a.c:1\nORACLE-DONE rc=0\n'
  t 1 'XFS (vda): Metadata CRC error detected at x\nORACLE-DONE rc=0\n'
  t 1 'ORACLE-FAIL xfs_scrub rc=1\nORACLE-DONE rc=0\n'
  rm -f "$f"; [ $rc = 0 ] && echo "selftest ok"; return $rc
}

mkdir -p "$D"
in_repo "$D" && xfs_die "XFS_ORACLE_DIR must lie outside this repository"
case "$cmd" in
  kernel) kernel "$@";;
  initrd) initrd;;
  selftest) selftest;;
  run) img="${1:?}"; mode="${2:?}"; shift 2; log="$D/$(basename "$img" .img)-$mode.log"
    guest "$img" "$log" "$mode" "$@" || exit 1
    [ -n "${KILL_AFTER:-}" ] || judge "$log";;
  check) img="${1:?}"; xfs_guard_image "$img"; log="${2:-$D/$(basename "$img" .img)-check.log}"
    c="$(mktemp "$D/check.XXXXXX.img")"; cp --reflink=auto --sparse=always "$img" "$c"
    guest "$c" "$log" check && judge "$log"; rc=$?
    if [ $rc = 0 ] && ! xfs_repair -n "$c" > "$log.repair" 2>&1; then echo "FAIL: xfs_repair -n after the guest (see $log.repair)"; rc=1; fi
    rm -f "$c"; exit $rc;;
  *) xfs_die "unknown command $cmd";;
esac
