#!/usr/bin/env bash
# wait-marker.sh --marker REGEX [--fail REGEX] [--timeout SEC] [--log FILE] -- command...
# Runs the command (a QEMU boot) in its own session, waits until its output shows the marker and stops it.
# Exit 0: the marker came. Exit 1: the fail pattern came first, the command ended, or the time ran out.
set -euo pipefail
marker=""; failre='KERNEL PANIC'; timeout=300; log=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --marker) marker="$2"; shift 2 ;;
        --fail) failre="$2"; shift 2 ;;
        --timeout) timeout="$2"; shift 2 ;;
        --log) log="$2"; shift 2 ;;
        --) shift; break ;;
        *) echo "wait-marker: unknown argument $1" >&2; exit 2 ;;
    esac
done
[[ -n "$marker" && $# -gt 0 ]] || { echo "usage: wait-marker.sh --marker REGEX [--fail REGEX] [--timeout SEC] [--log FILE] -- command..." >&2; exit 2; }
[[ -n "$log" ]] || log="$(mktemp)"
: > "$log"

setsid "$@" < /dev/null > "$log" 2>&1 &
pid=$!
# shellcheck disable=SC2317
stop() {   # the session started above, nothing else
    kill -TERM -- "-$pid" 2>/dev/null || true
    for _ in $(seq 50); do kill -0 -- "-$pid" 2>/dev/null || break; sleep 0.1; done
    kill -KILL -- "-$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
}
trap stop EXIT

rc=1
while :; do
    if grep -aqE -- "$failre" "$log"; then echo "wait-marker: FAIL, the output shows /$failre/ after $SECONDS s"; break; fi
    if grep -aqE -- "$marker" "$log"; then echo "wait-marker: ok, /$marker/ after $SECONDS s"; rc=0; break; fi
    if ! kill -0 "$pid" 2>/dev/null; then echo "wait-marker: FAIL, the command ended after $SECONDS s without /$marker/"; break; fi
    if (( SECONDS >= timeout )); then echo "wait-marker: FAIL, no /$marker/ within $timeout s"; break; fi
    sleep 1
done
echo "--- last lines of the output ($(wc -l < "$log") lines in all)"
tail -n 30 "$log" | cut -c1-240
exit "$rc"
