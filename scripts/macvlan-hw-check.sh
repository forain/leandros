#!/bin/sh
# macvlan-hw-check.sh NIC FREE-ADDRESS/PREFIX PEER [SECONDS] -- a MACVLAN link on a real network card (e1000e, r8169, macb).
# Run it as root on LeandrOS started with the boot option net.rxall=1. FREE-ADDRESS: an IPv4 address of the local network that
# no machine has, with the length of its prefix, such as 192.0.2.77/24. PEER: the address of another machine there.
#   made      the link is made, with a MAC address of its own
#   out       PEER answers through the link
#   in        meanwhile someone pings FREE-ADDRESS from PEER: the link receives frames that it did not ask for
#   below     PEER answers through the card itself, beside the link
#   load      processor use and lost frames for SECONDS (default 30) without and with the link: to read, not judged
#   removed   the link goes and the card works on
# Exit 0 iff no step failed. Before a run without the option, `refused` is what is right (Operation not supported).
[ $# -ge 3 ] || { sed -n '2,12s/^# \{0,1\}//p' "$0"; exit 2; }
command -v ip >/dev/null 2>&1 || ip() { /bin/busybox.static ip "$@"; }
case $2 in */*) ;; *) echo "FREE-ADDRESS needs its prefix length: $2/24 for example"; exit 2 ;; esac
nic=$1 addr=$2 peer=$3 secs=${4:-30} link=mvcheck bad=0
say() { echo "macvlan_$1: $2 $3"; [ "$2" = PASS ] || bad=1; }
received() { cat /sys/class/net/$link/statistics/rx_packets 2>/dev/null || echo 0; }
bb() { if [ -x /bin/busybox.static ]; then /bin/busybox.static "$@"; else "$@"; fi; }
# Answers of PEER to five pings; with an argument they are bound to that interface, as NIC has the same network.
answers() { bb ping ${1:+-I "$1"} -c 5 -W 2 "$peer" 2>/dev/null | sed -n 's/.* \([0-9]*\) \(packets \)\{0,1\}received.*/\1/p'; }
lost() { sed -n 's/^ *\([a-z_]*\(overrun\|missed\|no_buf\|resource_err\|used_bit\)[a-z_]*\): \([0-9]*\) *$/\1=\3/p' /proc/net/nic 2>/dev/null | tr '\n' ' '; }
load() { # $1: a name for the line
    a=$(sed -n 's/^cpu  *//p' /proc/stat) b0=$(lost); sleep "$secs"; b=$(sed -n 's/^cpu  *//p' /proc/stat)
    echo "$a $b" | awk -v n="$1" '{ h = NF / 2; for (i = 1; i <= h; i++) { d = $(i + h) - $i; t += d; if (i == 4 || i == 5) idle += d } printf "macvlan_load: %s: %.1f %% of all processors busy\n", n, t ? 100 * (t - idle) / t : 0 }'
    echo "macvlan_load: $1: lost frames before: ${b0:-no counter} after: $(lost)"
}
[ -d "/sys/class/net/$nic" ] || { echo "no interface $nic"; exit 2; }
[ ! -e "/sys/class/net/$link" ] || { echo "$link exists already: ip link del $link"; exit 2; }
trap 'ip link del $link 2>/dev/null' EXIT
trap 'exit 130' INT TERM
grep -q 'net.rxall=1' /proc/cmdline || echo "note: net.rxall=1 is not among the boot options"
load "without the link"
if out=$(ip link add link "$nic" name $link type macvlan mode bridge 2>&1); then
    say made PASS "$(cat /sys/class/net/$link/address)"
else
    say made FAIL "$out"; exit 1
fi
out=$(ip link set $link up 2>&1 && ip addr add "$addr" dev $link 2>&1) || say address FAIL "$out"
n=$(answers $link); [ "${n:-0}" -ge 4 ] && say out PASS "$n/5 answers" || say out FAIL "${n:-0}/5 answers"
echo "Now, on the other machine ($peer), within 60 s: ping -c 20 ${addr%/*}"
r0=$(received) i=0
while [ $i -lt 60 ] && [ $(($(received) - r0)) -lt 15 ]; do sleep 1; i=$((i + 1)); done
n=$(($(received) - r0)); [ $n -ge 15 ] && say in PASS "$n frames received" || say in FAIL "$n frames received, 15 wanted: did the ping get answers?"
load "with the link"
n=$(answers); [ "${n:-0}" -ge 4 ] && say below PASS "$n/5 answers" || say below FAIL "${n:-0}/5 answers"
out=$(ip link del $link 2>&1); n=$(answers)
[ ! -e /sys/class/net/$link ] && [ "${n:-0}" -ge 4 ] && say removed PASS "$n/5 answers" || say removed FAIL "$out ${n:-0}/5 answers"
exit $bad
