#!/bin/sh
# perfab guest-side runner: the SAME file runs inside the Linux guest (A) and inside LeandrOS (L).
# POSIX sh only (busybox ash and brush). Prints one JSON line per ec2bench result, tagged
# {"rep":N,"os":"<os>","case":"<case>",...}, the format scripts/ec2bench/aggregate.py reads.
#
#   sh perfab-guest.sh <os> <rep> <ec2bench-binary> <nvme-device|-> [group...]
#   groups: micro (syscall..stream), net (loopback tcp/udp), blk (raw NVMe scratch); default: all three
# Env: IDLE_SOCKS (idle lo UDP sockets held during the net group, default 0) CASES (space separated case names to run, default all) NETSECS (5) DISKSECS (5) MICROSECS (1) PORTBASE (derived from rep) PERFAB_DISK_MIB (size guard, 0 = none)
OS="$1"; REP="$2"; B="$3"; DEV="$4"; shift 4
GROUPS_="${*:-micro net blk}"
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

for g in $GROUPS_; do
    case "$g" in
    micro)
        for c in syscall ctxsw futex fork mmap clock; do run1 "$c" "$B" "$c" "$m"; done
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
    *) echo "perfab-guest: unknown group $g" >&2 ;;
    esac
done
echo "perfab-guest: done os=$OS rep=$REP" >&2
