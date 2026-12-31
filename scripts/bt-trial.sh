#!/bin/sh
# bt-trial.sh ADDR
# The pairing rules with one real keyboard or gamepad, run as root on LeandrOS
# itself, with a person at the device. Use a wired keyboard or a remote shell:
# the device under test comes and goes. It removes the device's pairing first.
# Prints only counts and yes/no, no key is read. POSIX sh (brush).
[ $# -eq 1 ] || { echo "usage: bt-trial.sh ADDR" >&2; exit 2; }
addr=$1
store=${BT_STORE:-/var/lib/bluetooth}
fails=0
ok() { echo "bt-trial: ok: $*"; }
fail() { echo "bt-trial: FAIL: $*"; fails=$((fails + 1)); }
ask() { printf 'bt-trial: %s Then press Enter. ' "$*"; read -r _; echo; }
# Does the device's line in `btctl devices` carry the flag $1?
flag() {
    btctl devices | {
        r=1
        while IFS= read -r l; do
            case $l in "Device $addr "*"[$1]"*) r=0 ;; esac
        done
        return $r
    }
}
# Wait up to $2 seconds for flag $1.
await() {
    n=0
    until flag "$1"; do
        [ $n -ge "$2" ] && return 1
        sleep 1; n=$((n + 1))
    done
}
# Input reports bthid took from the device since it started.
reports() {
    bthid stats | {
        n=0
        while IFS= read -r l; do
            case $l in "$addr "*" reports "*) l=${l##* reports }; n=${l%% *} ;; esac
        done
        echo "$n"
    }
}
# Keys pressed now must arrive; bthid writes its counts every 2 s.
typed() {
    a=$(reports)
    ask "Press several keys or buttons on the device."
    sleep 3
    b=$(reports)
    if [ "$b" -gt "$a" ]; then ok "$1: $((b - a)) input reports"; else fail "$1: no input report"; fi
}

btctl show >/dev/null || { fail "btd does not answer"; exit 1; }
btctl remove "$addr" >/dev/null 2>&1
ask "Switch the device on. Do NOT put it in pairing mode; try to connect from it (press a key)."
sleep 10
if flag connected || flag paired; then fail "a device without pairing got in by itself"; else ok "an unpaired device stays out"; fi

ask "Put the device in pairing mode."
btctl scan 15 >/dev/null
if btctl pair "$addr"; then ok "paired when asked"; else fail "pairing"; exit 1; fi
bthid connect "$addr" || fail "bthid connect"
await connected 30 || fail "not connected after pairing"
typed "after pairing"
for f in "$store:700" "$store/linkkeys:600"; do
    mode=$(stat -c %a "${f%:*}")
    if [ "$mode" = "${f##*:}" ]; then ok "mode $mode as expected"; else fail "mode $mode, expected ${f##*:}"; fi
done

ask "Switch the device off, wait 10 s, switch it on and press a key."
if await connected 40; then ok "reconnected by itself"; else fail "no reconnect by the device"; fi
typed "after the device was off"

btctl power off >/dev/null && btctl power on >/dev/null || fail "power off/on"
ask "Press a key on the device."
if await connected 40; then ok "reconnected after the radio was off"; else fail "no reconnect after the radio was off"; fi
typed "after the radio was off"

btctl block "$addr" >/dev/null || fail "block"
ask "Switch the device off and on and press keys."
sleep 10
if flag connected; then fail "a blocked device connected"; else ok "a blocked device stays out"; fi
btctl unblock "$addr" >/dev/null || fail "unblock"
ask "Press a key on the device again (switch it off and on if needed)."
if await connected 40; then ok "back after unblock"; else fail "no connection after unblock"; fi

ask "RESET the device: clear its pairing (see its manual), then put it in pairing mode."
if btctl pair "$addr"; then ok "the reset device pairs again when asked"; else
    btctl remove "$addr" >/dev/null
    ask "Put the device in pairing mode once more."
    btctl scan 15 >/dev/null
    if btctl pair "$addr"; then ok "paired again after remove"; else fail "no new pairing after a reset"; fi
fi
bthid connect "$addr" || fail "bthid connect after the reset"
await connected 30 || fail "not connected after the reset"
typed "after the reset"

if [ $fails -eq 0 ]; then echo "bt-trial: PASS"; else echo "bt-trial: FAIL ($fails)"; exit 1; fi
