#!/usr/bin/env bash
# ec2-watchdog.sh: ends EC2 instances when the time cap EC2_MAX_MINUTES is over, however the script that started them ended.
#
#   ec2-watchdog.sh start <minutes> <region> <profile|-> <instance-id>...   detached; prints the pid; returns at once
#   ec2-watchdog.sh run   <minutes> <region> <profile|-> <instance-id>...   in the foreground (what `start` runs)
#   ec2-watchdog.sh stop  <instance-id>...                                  ends the watchdogs of these instances
#
# `start` puts a process of its own in a new session (where there is no setsid, as on macOS, in a process group of its own), so a killed or interrupted ec2-ami.sh / ec2-bench.sh does not take it
# along. After the cap it calls `aws ec2 terminate-instances` (up to 6 times, 30 s apart, until one call succeeds). It does not
# end an instance that was ended before: terminating twice is harmless. A watchdog dies with its machine or its login session
# being shut down; that is why the instance of ec2-bench.sh also has `shutdown` in its user data where the OS reads it.
# EC2_WATCHDOG_SECS_PER_MIN (60), EC2_WATCHDOG_RETRY_SECS (30) and EC2_WATCHDOG_NO_SETSID are for the host test. State: EC2_WATCHDOG_DIR
# (default ${XDG_RUNTIME_DIR:-/tmp}/leandros-ec2-watchdog), one pid file per instance.
set -uo pipefail
DIR="${EC2_WATCHDOG_DIR:-${XDG_RUNTIME_DIR:-/tmp}/leandros-ec2-watchdog}"
die() { echo "ec2-watchdog: $*" >&2; exit 1; }
self="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"
cmd="${1:-}"; shift || true
case "$cmd" in
start|run)
    mins="${1:-}"; region="${2:-}"; profile="${3:-}"; shift 3 2>/dev/null || die "usage: $0 $cmd <minutes> <region> <profile|-> <instance-id>..."
    [[ "$mins" =~ ^[1-9][0-9]*$ ]] || die "minutes must be a positive whole number, not '$mins'"
    [[ -n "$region" && -n "$profile" && $# -ge 1 ]] || die "region, profile (or -) and an instance id are needed"
    for i in "$@"; do [[ "$i" =~ ^i-[0-9a-zA-Z]+$ ]] || die "not an instance id: $i"; done
    if [[ "$cmd" == start ]]; then
        mkdir -p "$DIR" || die "cannot make $DIR"
        for i in "$@"; do rm -f "$DIR/$i.pid"; done
        own=(setsid)
        if [[ -n "${EC2_WATCHDOG_NO_SETSID:-}" ]] || ! command -v setsid >/dev/null; then own=(env); set -m; fi
        "${own[@]}" nohup "$self" run "$mins" "$region" "$profile" "$@" >>"$DIR/watchdog.log" 2>&1 </dev/null &
        pid=$!
        # Back only when the watchdog itself runs: it writes the pid files. While setsid, nohup and bash replace each other,
        # ps shows no command line for a moment, and `stop` would take the process for a stranger and leave it.
        for (( t = 0; t < 600; t++ )); do
            [[ "$(cat "$DIR/${!#}.pid" 2>/dev/null)" == "$pid" ]] && { echo "$pid"; exit 0; }
            kill -0 "$pid" 2>/dev/null || { wait "$pid" && { echo "$pid"; exit 0; }; die "the watchdog ended at once, see $DIR/watchdog.log"; }
            sleep 0.05
        done
        kill -- "-$pid" 2>/dev/null || kill "$pid" 2>/dev/null
        die "the watchdog did not start within 30 s"
    fi
    mkdir -p "$DIR" || die "cannot make $DIR"
    for i in "$@"; do echo "$$" > "$DIR/$i.pid"; done
    args=(--region "$region"); [[ "$profile" != - ]] && args+=(--profile "$profile")
    echo "$(date -u +%FT%TZ) ec2-watchdog $$: $* end in $mins min"
    sleep $(( mins * ${EC2_WATCHDOG_SECS_PER_MIN:-60} ))
    for try in 1 2 3 4 5 6; do
        if aws "${args[@]}" ec2 terminate-instances --instance-ids "$@" >/dev/null; then
            echo "$(date -u +%FT%TZ) ec2-watchdog $$: cap of $mins min reached, terminated $*"
            for i in "$@"; do rm -f "$DIR/$i.pid"; done
            exit 0
        fi
        echo "$(date -u +%FT%TZ) ec2-watchdog $$: terminate failed (try $try)" >&2
        sleep "${EC2_WATCHDOG_RETRY_SECS:-30}"
    done
    echo "ec2-watchdog $$: could not end $*: DO IT BY HAND" >&2
    exit 1 ;;
stop)
    for i in "$@"; do
        f="$DIR/$i.pid"; [[ -f "$f" ]] || continue
        pid="$(<"$f")"
        # only a process that is this script, for this instance
        now=""; [[ "$pid" =~ ^[0-9]+$ ]] && now="$(ps -ww -o command= -p "$pid" 2>/dev/null)"
        if [[ "$now" == *"ec2-watchdog.sh run "* && "$now " == *" $i "* ]]; then
            kill -- "-$pid" 2>/dev/null || kill "$pid" 2>/dev/null   # its own group: the sleep goes too
        fi
        rm -f "$f"
    done ;;
*) die "usage: $0 start|run|stop ..." ;;
esac
