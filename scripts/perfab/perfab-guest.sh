#!/bin/sh
# perfab guest-side runner: the SAME file runs inside the Linux guest (A) and inside LeandrOS (L).
# POSIX sh only (busybox ash and brush). Prints one JSON line per ec2bench result, tagged
# {"rep":N,"os":"<os>","case":"<case>",...}, the format scripts/ec2bench/aggregate.py reads.
#
#   sh perfab-guest.sh <os> <rep> <ec2bench-binary> <nvme-device|-> [group...]
#   groups: micro (syscall..stream), net (loopback tcp/udp), vnet (to servers on the host, over virtio-net), blk (raw NVMe scratch), fs (file systems: f2fs rw, xfs ro, tmpfs), fuse (a passthrough FUSE file system over tmpfs), fsc (copies on a writable xfs), fsx (creating, writing and fsync on a writable xfs); default: micro net blk
# Env: VNETPORT (first of the three server ports on the host, set by perfab.sh) FSROWS (space separated fs rows, default all; `[ -z FSROWS ]` also skips the create/write rows when set) IDLE_SOCKS (idle lo UDP sockets held during the net group, default 0) CASES (space separated case names to run, default all) NETSECS (5) DISKSECS (5) MICROSECS (1) PORTBASE (derived from rep) PERFAB_DISK_MIB (size guard, 0 = none) FSSECS (2: seconds of each timed fs row)
OS="$1"; REP="$2"; B="$3"; DEV="$4"; shift 4
GROUPS_="${*:-micro net blk}"
fsecs="${FSSECS:-2}"
# untar_tar: the static busybox and the archive perfab.sh put beside this script
HERE_="${0%/*}"; EC2BENCH_BUSYBOX="$HERE_/pfb-busybox"; EC2BENCH_TAR="$HERE_/pfb-src.tar"; export EC2BENCH_BUSYBOX EC2BENCH_TAR
n="${NETSECS:-5}"; d="${DISKSECS:-5}"; m="${MICROSECS:-1}"
PB="${PORTBASE:-$((6000 + REP * 10))}"

tag() {  # tag <case>: prefix every JSON line of stdin with rep/os/case
    while IFS= read -r l; do
        case "$l" in '{'*) printf '{"rep":%s,"os":"%s","case":"%s",%s\n' "$REP" "$OS" "$1" "${l#\{}" ;; esac
    done
}
want() { [ -z "$CASES" ] && return 0; case " $CASES " in *" $1 "*) return 0 ;; esac; return 1; }
# STATS=1: per run, one "STAT <case> <before> | <after>" line on stderr: per-CPU /proc/stat rows and, on
# LeandrOS with sched.prof=1, the /proc/lockstat prof_net counters (lane lop4prof).
snap() { { grep '^cpu[0-9]' /proc/stat | tr '\n' ';'; grep '^prof_net' /proc/lockstat 2>/dev/null | tr '\n' ';'; } 2>/dev/null; }
run1() {
    name="$1"; shift; want "$name" || return 0
    if [ -n "$STATS" ]; then s0="$(snap)"; "$@" 2>&1 | tag "$name"; echo "STAT $name $* :: $s0 | $(snap)" >&2
    else "$@" 2>&1 | tag "$name"; fi
}

# fs group: mount the first 2 GiB NVMe namespace that accepts fs type $1 (options $2) at $3.
fsmount() {
    mkdir -p "$3"
    # NVMe namespaces can still be enumerating (L) when the first row group starts, and the size probe can fail once: retry the whole scan
    for try in 1 2 3 4 5; do
        for d in /dev/nvme*n1; do
            [ -b "$d" ] || continue
            o="$("$B" blk "$d" randread 4096 1 0.1 1 2>/dev/null)"; z="${o#*size_mib\":}"; z="${z%%[!0-9]*}"
            [ "$z" = 2048 ] || continue
            if [ -n "$2" ]; then mount -t "$1" -o "$2" "$d" "$3" 2>/dev/null && return 0; else mount -t "$1" "$d" "$3" 2>/dev/null && return 0; fi
        done
        echo "perfab-guest: fsmount $1 try $try failed (devs: $(ls /dev/nvme*n1 2>/dev/null | tr '\n' ' '))" >&2
        sleep 2
    done
    return 1
}
# fsrows <name> <dir> <rw|ro>: one timed row each; xfs is read-only on LeandrOS so it gets the read rows only.
fsrows() {
    for c in ${FSROWS:-stat_hot1 stat_hot4 stat_missing open_enoent1 access_missing open_close1 open_close4 stat_cold getdents seqread_cached seqread_cold randread_cached randread_cold mmap_cached mmap_cold exec}; do
        run1 "fs_$1" "$B" fs $c "$2" "$fsecs"
    done
    [ "$1" != tmpfs ] && run1 "fs_$1" "$B" fs dropcheck "$2"
    if [ "$3" = rw ] && [ -z "$FSROWS" ]; then run1 "fs_$1" "$B" fs rename1 "$2" "$fsecs"; fi
    [ "$3" = rw ] || return 0
    [ -n "$FSROWS" ] && return 0
    for c in create_unlink1 create_unlink4 write_fsync write_fsync4 bigappend dwrite128k dwrite128k4 dwrite1m untar untar_tar copy copy_cfr; do run1 "fs_$1" "$B" fs $c "$2" "$fsecs"; done
}

for g in $GROUPS_; do
    case "$g" in
    micro)
        for c in syscall ctxsw futex fork mmap clock; do run1 "$c" "$B" "$c" "$m"; done
        run1 forkx "$B" forkx "$m" "$B-dyn" "$B-big"
        run1 thread "$B" thread "$m"; run1 spawnk "$B" spawnk "$m" 1000
        run1 mmapmt "$B" mmapmt "$m"
        run1 fault "$B" fault; run1 sleepjitter "$B" sleepjitter
        run1 memcpy "$B" memcpy; run1 stream1 "$B" stream 1; run1 stream2 "$B" stream 2
        ;;
    net)
        # IDLE_SOCKS=N: N idle UDP sockets on lo (the stack walks every socket on every poll).
        pi=""
        if [ "${IDLE_SOCKS:-0}" -gt 0 ] 2>/dev/null; then "$B" idle "$IDLE_SOCKS" $((PB + 100)) >/dev/null 2>&1 & pi=$!; fi
        "$B" tcpsrv "$PB" >/dev/null 2>&1 &
        p1=$!
        "$B" udprr-server $((PB + 1)) >/dev/null 2>&1 &
        p2=$!
        "$B" tcprr-server $((PB + 2)) >/dev/null 2>&1 &
        p3=$!
        sleep 1
        h=127.0.0.1
        run1 lo_tcp "$B" tcp $h "$PB" "$n" 1 S; run1 lo_tcp "$B" tcp $h "$PB" "$n" 1 R
        run1 lo_tcp "$B" tcp $h "$PB" "$n" 4 S; run1 lo_tcp "$B" tcp $h "$PB" "$n" 4 R
        run1 lo_udprr "$B" udprr $h $((PB + 1)) 64 "$n"; run1 lo_udprr "$B" udprr $h $((PB + 1)) 1400 "$n"
        run1 lo_tcprr "$B" tcprr $h $((PB + 2)) 64 "$n"; run1 lo_tcprr "$B" tcprr $h $((PB + 2)) 1400 "$n"
        kill $p1 $p2 $p3 $pi 2>/dev/null
        "$B" udpsink $((PB + 3)) "$n" >/tmp/sink.out 2>&1 &
        p4=$!
        sleep 1
        run1 udp_lo_tx "$B" udpblast $h $((PB + 3)) 64 "$n"
        sleep 3
        kill $p4 2>/dev/null
        want udp_lo_rx && tag udp_lo_rx </tmp/sink.out
        ;;
    vnet)
        # guest to host over virtio-net: ec2bench's servers run on the host (perfab.sh), reached as 10.0.2.2
        if [ -z "$VNETPORT" ]; then echo "perfab-guest: no servers on the host (VNETPORT), vnet skipped" >&2; continue; fi
        h=10.0.2.2
        run1 vnet_tcp "$B" tcp $h "$VNETPORT" "$n" 1 S; run1 vnet_tcp "$B" tcp $h "$VNETPORT" "$n" 1 R
        run1 vnet_tcp "$B" tcp $h "$VNETPORT" "$n" 4 S; run1 vnet_tcp "$B" tcp $h "$VNETPORT" "$n" 4 R
        run1 vnet_udprr "$B" udprr $h $((VNETPORT + 1)) 64 "$n"; run1 vnet_udprr "$B" udprr $h $((VNETPORT + 1)) 1400 "$n"
        run1 vnet_tcprr "$B" tcprr $h $((VNETPORT + 2)) 64 "$n"; run1 vnet_tcprr "$B" tcprr $h $((VNETPORT + 2)) 1400 "$n"
        ;;
    blk)
        if [ "$DEV" = "-" ] || [ ! -b "$DEV" ]; then echo "perfab-guest: no block device '$DEV', blk skipped" >&2; continue; fi
        out="$("$B" blk "$DEV" randread 4096 1 0.2 1 2>/dev/null)"
        sz="${out#*size_mib\":}"; sz="${sz%%[!0-9]*}"
        if [ -n "$PERFAB_DISK_MIB" ] && [ "$sz" != "$PERFAB_DISK_MIB" ]; then
            echo "perfab-guest: $DEV is '$sz' MiB, not the $PERFAB_DISK_MIB MiB scratch disk: blk skipped" >&2; continue
        fi
        EC2BENCH_ALLOW_WRITE=1; export EC2BENCH_ALLOW_WRITE
        run1 blk_nvme "$B" blk "$DEV" randread 4096 1 "$d" 1
        run1 blk_nvme "$B" blk "$DEV" randread 4096 16 "$d" 1
        run1 blk_nvme "$B" blk "$DEV" randwrite 4096 1 "$d" 1
        run1 blk_nvme "$B" blk "$DEV" randwrite 4096 16 "$d" 1
        run1 blk_nvme "$B" blk "$DEV" seqread 131072 4 "$d" 1
        run1 blk_nvme "$B" blk "$DEV" seqwrite 131072 4 "$d" 1
        ;;
    fs)
        EC2BENCH_ALLOW_WRITE=1; export EC2BENCH_ALLOW_WRITE
        [ -n "$STATS" ] && { EC2BENCH_LOCKSTAT=1; export EC2BENCH_LOCKSTAT; }
        # the images were made by Linux's mkfs and populated on the host (ec2bench fsmkdata); tmpfs is populated here
        if fsmount f2fs "" /mnt/pfb-f2fs; then fsrows f2fs /mnt/pfb-f2fs rw; umount /mnt/pfb-f2fs
        else echo "perfab-guest: f2fs mount failed, f2fs rows skipped" >&2; fi
        if fsmount xfs ro /mnt/pfb-xfs; then fsrows xfs /mnt/pfb-xfs ro; umount /mnt/pfb-xfs
        else echo "perfab-guest: xfs mount failed, xfs rows skipped" >&2; fi
        # the root mount itself (vfs.fast root-mount negatives)
        mkdir -p /pfb-root
        if "$B" fsmkdata /pfb-root >/dev/null 2>&1; then fsrows root /pfb-root rw; rm -rf /pfb-root
        else echo "perfab-guest: root setup failed, root rows skipped" >&2; fi
        mkdir -p /mnt/pfb-tmp
        if mount -t tmpfs pfbtmp /mnt/pfb-tmp 2>/dev/null && "$B" fsmkdata /mnt/pfb-tmp >/dev/null 2>&1; then fsrows tmpfs /mnt/pfb-tmp rw; umount /mnt/pfb-tmp
        else echo "perfab-guest: tmpfs setup failed, tmpfs rows skipped" >&2; fi
        ;;
    fsw)
        # lane servefastw: the Serve-backed rows the writable FastFs path changes: overlay (rw) and xfs (ro): pwrite, fstat, open/close
        EC2BENCH_ALLOW_WRITE=1; export EC2BENCH_ALLOW_WRITE
        if fsmount xfs ro /mnt/pfb-xfs; then
            for c in open_close1 fstat_hot stat_hot1; do run1 fs_xfs "$B" fs $c /mnt/pfb-xfs "$fsecs"; done; umount /mnt/pfb-xfs
        else echo "perfab-guest: xfs mount failed, xfs rows skipped" >&2; fi
        mkdir -p /pfb-ovl/l /pfb-ovl/u /pfb-ovl/w /pfb-ovl/m
        if "$B" fsmkdata /pfb-ovl/l >/dev/null 2>&1 && mount -t overlay overlay -o lowerdir=/pfb-ovl/l,upperdir=/pfb-ovl/u,workdir=/pfb-ovl/w /pfb-ovl/m; then
            for c in pwrite4k fstat_hot open_close1 stat_hot1; do run1 fs_overlay "$B" fs $c /pfb-ovl/m "$fsecs"; done
            umount /pfb-ovl/m; rm -rf /pfb-ovl
        else echo "perfab-guest: overlay setup failed, overlay rows skipped" >&2; fi
        ;;
    fuse)
        # passfs hands every request on to a tmpfs, so the time is FUSE's. No cold rows: there is no disk below.
        mkdir -p /mnt/pfb-fback /mnt/pfb-fuse
        if mount -t tmpfs pfbfuse /mnt/pfb-fback 2>/dev/null && "$B" fsmkdata /mnt/pfb-fback >/dev/null 2>&1; then
            "$HERE_/pfb-passfs" /mnt/pfb-fback /mnt/pfb-fuse & pf=$!
            for try in 1 2 3 4 5 6 7 8 9 10; do [ -d /mnt/pfb-fuse/pfb ] && break; sleep 0.5; done
            if [ -d /mnt/pfb-fuse/pfb ]; then
                for c in stat_hot1 stat_hot4 stat_missing open_close1 open_close4 getdents seqread_cached randread_cached mmap_cached exec \
                    create_unlink1 create_unlink4 rename1 write_fsync untar untar_tar copy copy_cfr; do run1 fs_fuse "$B" fs $c /mnt/pfb-fuse "$fsecs"; done
                umount /mnt/pfb-fuse
            else echo "perfab-guest: passfs did not mount, fuse rows skipped" >&2; fi
            kill $pf 2>/dev/null; wait $pf 2>/dev/null
        else echo "perfab-guest: fuse setup failed, fuse rows skipped" >&2; fi
        umount /mnt/pfb-fback 2>/dev/null
        ;;
    fsc)
        # A row that a file system cannot do yet has its errno instead of a number (LeandrOS shares no blocks on xfs: reflink).
        if fsmount xfs "" /mnt/pfb-xfs; then
            for c in copy copy_cfr reflink; do run1 fs_xfs "$B" fs $c /mnt/pfb-xfs "$fsecs"; done; umount /mnt/pfb-xfs
        else echo "perfab-guest: xfs mount failed, copy rows skipped" >&2; fi
        ;;
    fsx)
        if fsmount xfs "" /mnt/pfb-xfs; then
            for c in ${FSROWS:-create_unlink1 create_unlink4 write_fsync write_fsync4 bigappend overwrite4k overwrite4k4 overwrite64k dwrite128k untar}; do run1 fs_xfs "$B" fs $c /mnt/pfb-xfs "$fsecs"; done; umount /mnt/pfb-xfs
        else echo "perfab-guest: xfs mount failed, xfs write rows skipped" >&2; fi
        ;;
    *) echo "perfab-guest: unknown group $g" >&2 ;;
    esac
done
echo "perfab-guest: done os=$OS rep=$REP" >&2
