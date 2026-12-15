#!/bin/bash
# farmvm.sh - boot a LeandrOS x86_64 KVM guest sized as a farm host (farmhost stage 1).
#
#   scripts/farmvm.sh start [--smp N] [--mem GB] [--data-size SIZE] [--dir DIR] [--port P] [--name NAME]
#   scripts/farmvm.sh ssh|run <cmd...>     run a command in the guest (root, by key)
#   scripts/farmvm.sh status               qemu pid, ssh port, guest nproc/MemTotal/mounts
#   scripts/farmvm.sh stop                 sync + poweroff in the guest, then wait for QEMU
#   scripts/farmvm.sh kill                 SIGKILL QEMU (dirty shutdown)
#   scripts/farmvm.sh check                the stage-1 milestone: CPUs, memory, f2fs rw round trip, dmesg
#
# Defaults: 8 CPUs, 24 GB (stage 1). Up to --smp 32 --mem 64. The boot/root/home images are the
# build-all.sh outputs of the checkout this script lives in (run build-all.sh --arch x86_64 first).
# The farm data disk is ONE sparse file DIR/farm-data.img (default /data/farmvm, size default 1T),
# formatted f2fs (label "farm", host mkfs.f2fs defaults = no optional features) and
# attached as a virtio-blk disk (vdd); the guest mounts it at /farm. No raw/real disk is ever used.
# Networking: QEMU user-mode (SLIRP) with the guest sshd forwarded to 127.0.0.1:PORT. A tap on a host
# bridge is NOT used: the desktop has no bridge and this script does not touch the host network.
# Guest control uses scripts/remote.py (LEANDROS_REMOTE=qemu:<name>, key ~/.ssh/leandros_remote).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
SMP=8; MEM=24; DSIZE=1T; DIR=/data/farmvm; NAME=farmvm; PORT=""
cmd="${1:-}"; [ $# -gt 0 ] && shift
if [ "$cmd" = start ]; then
    while [ $# -gt 0 ]; do case "$1" in
        --smp) SMP="$2"; shift 2 ;; --mem) MEM="${2%G}"; shift 2 ;; --data-size) DSIZE="$2"; shift 2 ;;
        --dir) DIR="$2"; shift 2 ;; --port) PORT="$2"; shift 2 ;; --name) NAME="$2"; shift 2 ;;
        *) echo "farmvm: unknown option $1" >&2; exit 2 ;; esac; done
fi
STATE="/tmp/leandros-$NAME-ssh"; PIDF="$DIR/$NAME.pid"; LOG="$DIR/$NAME.console.log"
export LEANDROS_REMOTE="qemu:$NAME"
export LEANDROS_KNOWN_HOSTS="$DIR/known_hosts"   # per-VM host keys (accept-new); reset at every boot
R() { python3 "$ROOT/scripts/remote.py" "$@"; }
gr() { R run "$@" 2>&1 | tr -d '\r'; }
case "$cmd" in
start)
    [ -f leandros-limine-x86_64.img ] || { echo "farmvm: no x86_64 images; run scripts/build-all.sh --arch x86_64" >&2; exit 1; }
    [ -r /dev/kvm ] && [ -w /dev/kvm ] || { echo "farmvm: /dev/kvm not accessible" >&2; exit 1; }
    [ "$SMP" -ge 2 ] && [ $((SMP % 2)) -eq 0 ] || { echo "farmvm: --smp must be even (2 threads per core)" >&2; exit 2; }
    case "$DIR" in /dev/*|/dev) echo "farmvm: --dir must be a directory, never a device" >&2; exit 2 ;; esac
    mkdir -p "$DIR"; IMG="$DIR/farm-data.img"
    if [ -f "$IMG" ] && [ ! -f "$IMG" -o -b "$IMG" ]; then echo "farmvm: $IMG is not a regular file" >&2; exit 1; fi
    if [ ! -e "$IMG" ]; then
        truncate -s "$DSIZE" "$IMG" && mkfs.f2fs -f -l farm "$IMG" >/dev/null \
            || { echo "farmvm: could not create $IMG" >&2; rm -f "$IMG"; exit 1; }
        echo "created $IMG ($DSIZE sparse, f2fs, $(du -h "$IMG" | cut -f1) allocated)"
    fi
    if [ -f "$PIDF" ] && kill -0 "$(cat "$PIDF")" 2>/dev/null; then echo "farmvm: already running (pid $(cat "$PIDF"))" >&2; exit 1; fi
    [ -n "$PORT" ] || PORT=$((2700 + $(printf '%s' "$NAME" | cksum | cut -d' ' -f1) % 100))
    rm -f "$LEANDROS_KNOWN_HOSTS"   # new boot = new host key
    echo "127.0.0.1 $PORT $LEANDROS_KNOWN_HOSTS" > "$STATE"
    t0=$(date +%s)
    LEANDROS_NET=user LEANDROS_SSH_PORT=$PORT LEANDROS_QEMU_MEM="${MEM}G" \
      setsid scripts/run-qemu.sh x86_64 --uefi --no-gpu -display none \
        -smp "$SMP,sockets=1,cores=$((SMP / 2)),threads=2" \
        -drive if=none,id=farm0,format=raw,file="$IMG",cache=none,aio=native -device virtio-blk-pci,drive=farm0,iothread=io0 \
        -object iothread,id=io0 > "$LOG" 2>&1 < /dev/null &
    echo $! > "$PIDF"
    for i in $(seq 1 300); do
        kill -0 "$(cat "$PIDF")" 2>/dev/null || { echo "farmvm: QEMU exited, see $LOG" >&2; exit 1; }
        R run true >/dev/null 2>&1 && break; sleep 2
    done
    R run true >/dev/null 2>&1 || { echo "farmvm: ssh not up after 600 s, see $LOG" >&2; exit 1; }
    gr 'mkdir -p /farm; grep -q " /farm " /proc/mounts || mount -t f2fs /dev/vdd /farm' >/dev/null
    gr 'grep -q " /farm " /proc/mounts && echo mounted' | grep -q mounted || { echo "farmvm: /farm (vdd) is not mounted in the guest" >&2; exit 1; }
    echo "ssh up after $(( $(date +%s) - t0 )) s on 127.0.0.1:$PORT (state $STATE, console log $LOG)"
    ;;
ssh|run) R run "$@" ;;
status)
    if [ -f "$PIDF" ] && kill -0 "$(cat "$PIDF")" 2>/dev/null; then echo "qemu pid $(cat "$PIDF"), $(cat "$STATE")"
        gr 'nproc; grep MemTotal /proc/meminfo; grep -E " /farm | / " /proc/mounts'
    else echo "not running"; fi ;;
check)
    gr 'echo cpus=$(nproc) online=$(cat /sys/devices/system/cpu/online 2>/dev/null); grep -E "MemTotal|MemFree" /proc/meminfo; ls /dev/vd* 2>&1 | tr "\n" " "; echo'
    gr 'mkdir -p /farm; grep -q " /farm " /proc/mounts || mount -t f2fs /dev/vdd /farm; grep " /farm " /proc/mounts; df -h /farm | tail -1'
    gr 'set -e; dd if=/dev/urandom of=/farm/t.bin bs=1M count=256 2>&1 | tail -1; sync; sha256sum /farm/t.bin > /farm/t.sum; echo hi > /farm/hello; for i in $(seq 1 200); do echo $i > /farm/f$i; done; sync; sha256sum -c /farm/t.sum; cat /farm/hello; ls /farm | wc -l; rm -f /farm/f[0-9]* /farm/t.bin /farm/t.sum /farm/hello; sync; echo rw-roundtrip-ok'
    echo "--- dmesg warnings/errors (cmdline lines dropped)"
    gr 'dmesg' | grep -v -i cmdline | grep -i -E 'warn|panic|bug|error|fail|oops|lockup|stall|timeout' | head -40 ;;
stop)
    gr 'sync; umount /farm 2>/dev/null; poweroff' >/dev/null
    pid=$(cat "$PIDF" 2>/dev/null)
    for i in $(seq 1 60); do kill -0 "$pid" 2>/dev/null || { echo "clean shutdown after ~$((i*2)) s"; rm -f "$PIDF" "$STATE"; exit 0; }; sleep 2; done
    echo "farmvm: guest did not power off within 120 s (pid $pid still running)" >&2; exit 1 ;;
kill) [ -f "$PIDF" ] && pkill -KILL -P "$(cat "$PIDF")" 2>/dev/null; kill -KILL "$(cat "$PIDF")" 2>/dev/null; rm -f "$PIDF" "$STATE" ;;
*) sed -n 2,11p "$0"; exit 2 ;;
esac
