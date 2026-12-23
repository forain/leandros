#!/usr/bin/env bash
# device-lock.sh <laptop|pi|qemu> <command...>: run a command while no other one that uses this script has the device.
#
# A trial boot, its checks and the decision about it must see one and the same kernel, so the scripts that deploy to a test
# machine hold it from the first to the last step. Waits for the holder and says so. The lock ends with the command, also when
# it is killed; what the command leaves running in the background does not keep it. A command that runs under a hold and asks
# for the same device again gets it at once.
# Exit: the command's status; 75 when LEANDROS_LOCK_WAIT seconds (default: no limit) were not enough, and nothing was run.
#
# This is between the sessions of one user on one computer. A test machine that also works for FleetCI has to be taken out
# there first (`fleet drain <machine> --reason ...`, wait for its tasks, `fleet undrain <machine>` afterwards).
set -uo pipefail
[[ $# -ge 2 && $1 =~ ^[a-z0-9-]+$ ]] || { sed -n 2,13p "$0"; exit 2; }
DEV=$1; shift
[[ " ${LEANDROS_DEVICE_HELD:-} " != *" $DEV "* ]] || exec "$@"
# One path for all sessions, whatever their environment says ($TMPDIR and $XDG_RUNTIME_DIR differ).
exec 9>>"${LEANDROS_LOCK_DIR:-/tmp}/leandros-device.$(id -u).$DEV.lock" || exit 2
if ! flock -n 9; then
    echo "device-lock: waiting for the $DEV" >&2
    if [[ -n ${LEANDROS_LOCK_WAIT:-} ]]; then flock -w "$LEANDROS_LOCK_WAIT" 9; else flock 9; fi || { echo "device-lock: the $DEV is still in use, nothing was run" >&2; exit 75; }
fi
export LEANDROS_DEVICE_HELD="${LEANDROS_DEVICE_HELD:-} $DEV"
"$@" <&0 9>&- &
C=$!
for s in HUP INT TERM; do trap "kill -$s $C 2>/dev/null" $s; done
# `wait` also returns when a signal arrives; the lock stays until the command itself is gone.
while :; do wait "$C"; rc=$?; kill -0 "$C" 2>/dev/null || break; done
exit $rc
