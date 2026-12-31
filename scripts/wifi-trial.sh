#!/bin/sh
# wifi-trial.sh [-m MINUTES] [-n RECONNECTS] [-u URL] SSID GATEWAY_IPV4
# One network's trial on real Wi-Fi hardware, run as root on LeandrOS itself:
# connect, move data for MINUTES (default 12), count group key changes, then
# disconnect and connect RECONNECTS times (default 3).
#
# Save the network first (`netctl save SSID PASSWORD`); no password is given
# here. Use the console or a wired session: the link under test goes down. To
# see a group key change, set the access point's rekey interval below MINUTES
# (600 s is enough for the default). An open network has no group key.
# Nothing printed names the network or an address. POSIX sh (brush).
mins=12; reconnects=3; url=
while getopts m:n:u: o; do
    case $o in
        m) mins=$OPTARG ;;
        n) reconnects=$OPTARG ;;
        u) url=$OPTARG ;;
        *) echo "usage: wifi-trial.sh [-m MINUTES] [-n RECONNECTS] [-u URL] SSID GATEWAY_IPV4" >&2; exit 2 ;;
    esac
done
shift $((OPTIND - 1))
[ $# -eq 2 ] || { echo "usage: wifi-trial.sh [-m MINUTES] [-n RECONNECTS] [-u URL] SSID GATEWAY_IPV4" >&2; exit 2; }
ssid=$1; gw=$2
fails=0
fail() { echo "wifi-trial: FAIL: $*"; fails=$((fails + 1)); }

# Lines of the kernel log that contain $1 and $2.
count() {
    dmesg "$1" | { n=0; while IFS= read -r l; do case $l in *"$2"*) n=$((n + 1)) ;; esac; done; echo $n; }
}
# Replies to $1 echo requests, one a second.
replies() {
    ping -c "$1" -i 1 "$gw" | {
        got=0
        while IFS= read -r l; do
            case $l in *"packets transmitted"*) set -- $l; got=$4 ;; esac
        done
        echo "$got"
    }
}
join() { netctl connect -- "$ssid" >/dev/null 2>&1; }

join || { fail "the first connection was not made (netctl status; dmesg)"; exit 1; }
echo "wifi-trial: connected"
keys0=$(count "group key" installed); bad0=$(count "rekey failed" "rekey failed")
sent=0; got=0; dead=0; downloads=0; broken=0; i=0
while [ $i -lt "$mins" ]; do
    i=$((i + 1))
    r=$(replies 55)
    sent=$((sent + 55)); got=$((got + r))
    [ "$r" -eq 0 ] && dead=$((dead + 1))
    if [ -n "$url" ]; then
        if curl -fsS -m 120 -o /dev/null "$url"; then downloads=$((downloads + 1)); else broken=$((broken + 1)); fi
    fi
    echo "wifi-trial: minute $i: $r of 55 replies"
done
keys=$(($(count "group key" installed) - keys0))
bad=$(($(count "rekey failed" "rekey failed") - bad0))
[ $((got * 100)) -ge $((sent * 95)) ] || fail "more than 5 % of the echo requests had no reply ($got of $sent)"
[ $dead -eq 0 ] || fail "$dead whole minutes without a reply"
[ $broken -eq 0 ] || fail "$broken downloads broke off"
[ $bad -eq 0 ] || fail "$bad group or pairwise key changes failed"

i=0; rejoined=0
while [ $i -lt "$reconnects" ]; do
    i=$((i + 1))
    netctl disconnect >/dev/null 2>&1 || fail "disconnect $i"
    if join && [ "$(replies 5)" -gt 0 ]; then rejoined=$((rejoined + 1)); else fail "reconnect $i"; fi
done

echo "wifi-trial: replies $got of $sent, downloads $downloads, reconnects $rejoined of $reconnects"
if [ $keys -gt 0 ]; then
    echo "wifi-trial: group key changes seen: $keys"
else
    echo "wifi-trial: group key change NOT SEEN (interval longer than the run, an open network, or the log rolled over)"
fi
if [ $fails -eq 0 ]; then echo "wifi-trial: PASS"; else echo "wifi-trial: FAIL ($fails)"; exit 1; fi
