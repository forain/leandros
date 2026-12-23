#!/usr/bin/env bash
# fleet-hold.sh <who> <command...>: run a timing command while FleetCI leaves this machine alone.
#
# Drains the machine (`fleet drain`: no new task is placed here), waits until the running tasks are done, runs the command
# and puts the machine back to work. Every hold has an id in the drain's reason: only a drain with this id is taken back, one
# that a person made before or meanwhile stays. One hold at a time per user; the next waits until the machine is released.
# Exit: the command's status, or 75 when the machine did not become free in time (nothing was run).
#
#   PERFAB_MACHINE     FleetCI's name of this machine (default: `name` in ~/.config/leandros-fleet/worker.toml)
#   PERFAB_DRAIN_MAX   seconds to wait for the running tasks (3600)
#   PERFAB_POLL        seconds between two looks (10)
# A machine that is no worker of a FleetCI has nothing to hold: the command runs at once, with a note.
set -uo pipefail
[[ $# -ge 2 ]] || { sed -n 2,13p "$0"; exit 2; }
WHO=$1; shift
say() { echo "fleet-hold: $*" >&2; }
conf="${XDG_CONFIG_HOME:-$HOME/.config}/leandros-fleet/worker.toml"
M="${PERFAB_MACHINE:-$(sed -n 's/^name *= *"\([^"]*\)".*/\1/p' "$conf" 2>/dev/null | head -n 1)}"
export QUIET_HELD=1
if [[ -z "$M" ]]; then
    say "no FleetCI worker on this machine (PERFAB_MACHINE is empty, no $conf): nothing to hold"
    exec "$@"
fi
command -v fleet >/dev/null || { say "$M is a FleetCI worker, but there is no \`fleet\` command to ask it with"; exit 2; }
RUN="${XDG_RUNTIME_DIR:-/tmp}"; MAX="${PERFAB_DRAIN_MAX:-3600}"; POLL="${PERFAB_POLL:-10}"

# "<state> <time of the snapshot> <running tasks> <reason of the state>" of the machine
look() {
    timeout 60 fleet --json machine "$M" | python3 -I -c '
import json, sys
m = json.load(sys.stdin); m = m.get("machine", m); s = m.get("snapshot") or {}
print(m["state"], s.get("ts", 0), len(s["running_tasks"]) if "running_tasks" in s else 1, " ".join((m.get("state_reason") or "").split()))'
}

# One path for all sessions of a user, whatever their environment says ($XDG_RUNTIME_DIR is not set in every one): who has the
# lock takes a drain of ours for a left-over one.
exec 9>>"/tmp/leandros-fleet-hold.$(id -u).$M.lock" || exit 2
flock -n 9 || { say "waiting for another timing run"; flock -w "$MAX" 9 || exit 75; }

MARK=$(mktemp "$RUN/leandros-fleet-hold.XXXXXX") || exit 2     # holds the benchmark's process group while it runs
# `hold-<this user on this machine>-<this hold>`
OWN=hold-$(printf %s "$(uname -n) $(id -u)" | cksum | cut -d' ' -f1)-
ID=$OWN${MARK##*.}

# Take our drain back: 0 = the machine does not have it (any more), 1 = the server did not answer.
release_once() {
    local l
    l=$(look 2>/dev/null) || return 1
    [[ $l == online* || $l != *"$ID"* ]] && return 0             # at work, or somebody else's drain
    timeout 60 fleet undrain "$M" >/dev/null 2>&1
    l=$(look 2>/dev/null) && [[ $l != *"$ID"* || $l == online* ]]
}
# stop_group <process group> <signal>: end the benchmark and everything it started in its group
stop_group() {
    kill -"$2" -- "-$1" 2>/dev/null
    for ((i = 0; i < 600; i++)); do
        kill -0 -- "-$1" 2>/dev/null || return 0
        (( i == 100 )) && kill -TERM -- "-$1" 2>/dev/null
        sleep 0.1
    done
    kill -KILL -- "-$1" 2>/dev/null
}
# Lives as long as the hold and keeps its lock. When the holder is gone, however it ended, a benchmark that still runs is
# stopped and the drain taken back, for as long as it takes the server to answer.
watcher() {
    trap '' HUP INT TERM
    while kill -0 $$ 2>/dev/null; do sleep 1; done
    pg=$(cat "$MARK" 2>/dev/null); [[ -z "$pg" ]] || stop_group "$pg" TERM
    # Three looks: a drain whose request failed on our side may be applied a moment later.
    for ((ok = 0; ok < 3; )); do
        if release_once; then ok=$((ok + 1)); [[ -e "$MARK.sure" ]] && break; else ok=0; fi
        sleep "$POLL"
    done
    rm -f "$MARK" "$MARK.sure"
}
finish() {
    [[ -n "${OURS:-}" ]] || return 0
    for _ in 1 2 3; do
        release_once && { [[ $OURS != sure ]] || : > "$MARK.sure"; return 0; }
        sleep 1
    done
    say "FleetCI does not answer; a background process goes on trying to undrain $M"
}

T0=$(date +%s)
while :; do
    L=$(look) || { say "cannot ask FleetCI about $M"; rm -f "$MARK"; exit 2; }
    read -r state _ _ reason <<<"$L"
    [[ $state != online && $reason == *"timing run: "*hold-* ]] || break
    (( $(date +%s) - T0 > MAX )) && { say "$M is held by '$reason'"; rm -f "$MARK"; exit 75; }
    # (FleetCI puts "drained: " before the reason that was given.)
    if [[ $reason == *"timing run: $OWN"* ]]; then
        # A hold of ours, and we have the lock that its processes keep until the drain is taken back: they are gone without
        # having done it (the machine was restarted, or somebody killed them).
        say "taking back the drain of an earlier run that ended without it: $reason"
        timeout 60 fleet undrain "$M" >/dev/null || { say "cannot undrain $M"; rm -f "$MARK"; exit 2; }
        sleep 1; continue
    fi
    # another user's hold: it ends by itself, and would end under us
    sleep "$POLL"
done
OURS=
trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
if [[ $state == online ]]; then
    OURS=maybe
    trap finish EXIT
    set -m; watcher </dev/null >/dev/null 2>&1 & set +m
    timeout 60 fleet drain "$M" --reason "timing run: $ID $WHO" >/dev/null || { say "cannot drain $M"; exit 2; }
    OURS=sure
    if L=$(look) && [[ $L != online* && $L != *"$ID"* ]]; then
        # Either somebody drained it in this moment (theirs stays), or this server does not show reasons: then nobody could
        # tell our drain from theirs later.
        read -r _ _ _ reason <<<"$L"
        [[ -n $reason ]] || { say "FleetCI shows no reason for the drain of $M; giving it back"; fleet undrain "$M" >/dev/null; }
        exit 2
    fi
else
    trap 'rm -f "$MARK"' EXIT
    say "$M is '$state' already (${reason:-no reason given}); it stays so afterwards"
fi

T0=$(date +%s); told=
while :; do
    L=$(look) && read -r _ ts n _ <<<"$L" || { ts=0; n=1; }
    # only a snapshot from after the drain counts, one task may have been placed in the last moment before it
    (( ts > T0 && n == 0 )) && break
    (( $(date +%s) - T0 > MAX )) && { say "$M is still busy ($n tasks): nothing was run"; exit 75; }
    [[ -n $told ]] || { say "waiting until $M is free"; told=1; }
    sleep "$POLL"
done

C=
stop() { trap '' HUP INT TERM; [[ -z $C ]] || { stop_group "$C" "$1"; : > "$MARK"; }; exit "$2"; }
trap 'stop HUP 129' HUP; trap 'stop INT 130' INT; trap 'stop TERM 143' TERM
# A process group of its own: a Ctrl-C comes to us alone, and `stop` ends the benchmark with all it started.
# The shell around it keeps the lock: should this script and the watcher both be killed, the next hold waits for the benchmark.
# What the benchmark leaves running does not have the lock.
set -m; ( "$@" 9>&-; exit $? ) </dev/null & C=$!; set +m
echo "$C" > "$MARK"
wait "$C"; rc=$?
: > "$MARK"     # it ended by itself: what it left running (perfab.sh up) stays
L=$(look 2>/dev/null) && [[ $L == online* ]] && say "WARNING: $M was put back to work during the run; its numbers cannot be trusted"
exit $rc
