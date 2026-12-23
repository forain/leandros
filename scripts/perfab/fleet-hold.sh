#!/usr/bin/env bash
# fleet-hold.sh <who> <command...>: run a timing command while FleetCI leaves this machine alone.
#
# Drains the machine (`fleet drain`: no new task is placed here), waits until the running tasks are done, runs the command
# and puts the machine back to work. A machine that was drained already stays drained. One hold at a time per user.
# Exit: the command's status, or 75 when the machine did not become free in time (nothing was run).
#
#   PERFAB_MACHINE     FleetCI's name of this machine (default: `name` in ~/.config/leandros-fleet/worker.toml)
#   PERFAB_DRAIN_MAX   seconds to wait for the running tasks (3600)
#   PERFAB_POLL        seconds between two looks (10)
# A machine that is no worker of a FleetCI has nothing to hold: the command runs at once, with a note.
set -uo pipefail
[[ $# -ge 2 ]] || { sed -n 2,12p "$0"; exit 2; }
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

# "<state> <time of the snapshot> <running tasks>" of the machine
look() {
    fleet --json machine "$M" | python3 -I -c '
import json, sys
m = json.load(sys.stdin); m = m.get("machine", m); s = m.get("snapshot") or {}
print(m["state"], s.get("ts", 0), len(s["running_tasks"]) if "running_tasks" in s else 1)'
}

exec 9>"${XDG_RUNTIME_DIR:-/tmp}/leandros-fleet-hold.$(id -u).lock"
flock -n 9 || { say "waiting for another timing run"; flock -w "${PERFAB_DRAIN_MAX:-3600}" 9 || exit 75; }

L=$(look) || { say "cannot ask FleetCI about $M"; exit 2; }
if [[ ${L%% *} == online ]]; then
    MARK=$(mktemp "${XDG_RUNTIME_DIR:-/tmp}/leandros-fleet-hold.XXXXXX") || exit 2
    release() { [[ -e $MARK ]] || return 0; if fleet undrain "$M" >/dev/null; then rm -f "$MARK"; else say "UNDRAIN FAILED: run  fleet undrain $M"; fi; }
    trap release EXIT
    trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
    # A hold that dies without its trap (SIGKILL, a closed session) must not keep the machine out of the farm.
    ( trap '' HUP INT TERM; exec 9>&-; while kill -0 $$ 2>/dev/null; do sleep 5; done; release ) </dev/null >/dev/null 2>&1 &
    fleet drain "$M" --reason "timing run: $WHO" >/dev/null || { say "cannot drain $M"; rm -f "$MARK"; exit 2; }
else
    say "$M is '${L%% *}' already; it stays so afterwards"
fi

T0=$(date +%s); told=
while :; do
    L=$(look) && read -r _ ts n <<<"$L" || { ts=0; n=1; }
    # only a snapshot from after the drain counts, one task may have been placed in the last moment before it
    (( ts > T0 && n == 0 )) && break
    (( $(date +%s) - T0 > ${PERFAB_DRAIN_MAX:-3600} )) && { say "$M is still busy ($n tasks): nothing was run"; exit 75; }
    [[ -n $told ]] || { say "waiting until $M is free"; told=1; }
    sleep "${PERFAB_POLL:-10}"
done
"$@" 9>&- &
C=$!
trap 'kill -HUP $C 2>/dev/null; wait $C; exit 129' HUP
trap 'kill -INT $C 2>/dev/null; wait $C; exit 130' INT
trap 'kill -TERM $C 2>/dev/null; wait $C; exit 143' TERM
wait $C
