#!/bin/bash
# pi-reset-soak.sh -- the Pi 5 self-reset soak (lane pireset, 2026-11-29).
#
# Reproduces "the Pi reset by itself ~14 min after a kexec from a KVM (VHE) kernel
# that had run kvmtest guests into the non-KVM good kernel" and checks the fixes.
# One run =
#   1. pi-deploy the CONFIG_KVM=y rpi5 kernel (trial slot), expect "[el] running at EL2 (VHE)"
#   2. kvmtest all (guests, forkvm, dirtylog; expect 22/0/2)         [skipped with --control]
#   3. pi-boot good (KVM -> non-KVM kexec), check "[KEXEC] EL2 handover: vhe"
#   4. 60 min idle: no ssh, no traffic
#   5. 30 min with `ssh uptime` every 5 min
#   6. the board did not reset: /proc/uptime on the Pi >= the time since step 3
# Repeated --runs times (default 3). A control series (--control) skips step 2.
#
# Usage:  scripts/pi-reset-soak.sh --host <pi-ip> --serial-log <file> [--runs 3] [--control]
#                                  [--kernel <kvm kernel-direct ELF>] [--initrd <initrd>]
#         --serial-log: the file the permanent `cat /dev/ttyUSB0 >> file` logger writes
#         (must be running; this script only reads it, filtered).
# The whole soak holds `lock3.sh pi` (the lock is taken by re-executing this script
# under it). Never uses pi-card or pi-promote. The serial log is only ever read through
#   grep -viE 'cmdline|command line|psk|wifi.key|passphrase|password'
# Exit 0 = every run stayed up; 1 = a reset or a failed step (details on stdout).
# Build first:  CONFIG_KVM=y .config, ./scripts/build-all.sh --arch aarch64 --rpi5 (release).
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
LOCK=${LOCK3:-${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}/orch/box/lock3.sh}
RUNS=3; CONTROL=0; HOST=${LEANDROS_PI_HOST:-}; SLOG=; KERNEL=; INITRD=; INNER=0
IDLE_S=${SOAK_IDLE_S:-3600}; SSH_S=${SOAK_SSH_S:-1800}; SSH_EVERY=${SOAK_SSH_EVERY:-300}
while [ $# -gt 0 ]; do case $1 in
  --host) HOST=$2; shift;; --serial-log) SLOG=$2; shift;; --runs) RUNS=$2; shift;;
  --control) CONTROL=1;; --kernel) KERNEL=$2; shift;; --initrd) INITRD=$2; shift;;
  --inner) INNER=1;; *) echo "unknown arg $1" >&2; exit 2;; esac; shift; done
[ -n "$HOST" ] && [ -n "$SLOG" ] && [ -r "$SLOG" ] || { echo "need --host and a readable --serial-log" >&2; exit 2; }
if [ $INNER = 0 ]; then
  exec "$LOCK" pi "$0" --inner --host "$HOST" --serial-log "$SLOG" --runs "$RUNS" \
    $([ $CONTROL = 1 ] && echo --control) ${KERNEL:+--kernel "$KERNEL"} ${INITRD:+--initrd "$INITRD"}
fi
export LEANDROS_REMOTE=pi LEANDROS_PI_HOST=$HOST
cd "$ROOT" || exit 2
R() { python3 scripts/remote.py "$@"; }
FILTER='cmdline|command line|psk|wifi.key|passphrase|password'
# New serial output since byte offset $1, filtered.
slog_since() { tail -c +"$(($1 + 1))" "$SLOG" | grep -aviE "$FILTER"; }
EVIDENCE='\[WDT\]|panic|PM_RSTS|reset-reason|\[hb\]|\[el2dump\]|reset_info|PMIC|EL2 handover|\[el\] running|Raspberry Pi|Restarting|\[REBOOT\]'
bad=0
for run in $(seq 1 "$RUNS"); do
  tag="run $run/$RUNS$([ $CONTROL = 1 ] && echo ' (control: no guests)')"
  echo "=== $tag: deploy the KVM kernel"
  off=$(stat -c %s "$SLOG")
  R pi-deploy ${KERNEL:+--kernel "$KERNEL"} ${INITRD:+--initrd "$INITRD"} || { echo "FAIL $tag: pi-deploy"; bad=1; break; }
  R run 'dmesg | grep -a "\[el\] running"' | grep -q 'EL2 (VHE)' || { echo "FAIL $tag: the trial kernel is not at EL2 (VHE): a CONFIG_KVM=y build?"; bad=1; break; }
  if [ $CONTROL = 0 ]; then
    echo "=== $tag: kvmtest all"
    R run '/bin/kvmtest all' | tail -n 5
  fi
  echo "=== $tag: pi-boot good (KVM -> non-KVM)"
  R pi-boot good || { echo "FAIL $tag: pi-boot good"; bad=1; break; }
  t0=$(date +%s)
  slog_since "$off" | grep -aE 'EL2 handover|\[el\] running' | tail -n 4
  echo "=== $tag: ${IDLE_S}s idle (no ssh)"
  sleep "$IDLE_S"
  echo "=== $tag: ${SSH_S}s with ssh uptime every ${SSH_EVERY}s"
  end=$(( $(date +%s) + SSH_S ))
  while [ "$(date +%s)" -lt "$end" ]; do
    R run 'uptime' >/dev/null 2>&1 || echo "  ssh uptime failed at +$(( $(date +%s) - t0 ))s"
    sleep "$SSH_EVERY"
  done
  up=$(R run 'cut -d. -f1 /proc/uptime' 2>/dev/null | tail -n 1)
  elapsed=$(( $(date +%s) - t0 ))
  if [ -z "$up" ] || [ "$up" -lt $((elapsed - 120)) ] 2>/dev/null; then
    echo "RESET $tag: uptime ${up:-none}s after ${elapsed}s: the board reset (or is down)"
    bad=1
  else
    echo "ok $tag: uptime ${up}s after ${elapsed}s, no reset"
  fi
  echo "--- serial evidence for $tag:"
  slog_since "$off" | grep -aE "$EVIDENCE" | tail -n 25 | cut -c1-200
done
echo "pi-reset-soak: $([ $bad = 0 ] && echo PASS || echo FAIL)"
exit $bad
