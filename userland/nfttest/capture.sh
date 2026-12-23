#!/bin/sh
# Rulesets of the installed netavark, for gen-data.py: capture.sh <output directory>. Needs netavark, nft and ip, no root:
# everything happens in user, network, mount and pid namespaces of its own.
set -e
if [ "$2" != inside ]; then exec unshare -Urnm --pid --fork --mount-proc --kill-child "$0" "$1" inside; fi
out=$1; netavark=${NETAVARK:-/usr/lib/podman/netavark}
mount -t tmpfs none /run; mount -t sysfs none /sys; ip link set lo up
net() { # name, network options, subnets, port mappings
    printf '{"container_id":"1","container_name":"c1","networks":{"n":{"static_ips":[%s],"interface_name":"eth0"}},"network_info":{"n":{"name":"n","id":"%064d","driver":"bridge","network_interface":"podman1","subnets":[%s],"ipv6_enabled":%s,"internal":false,"dns_enabled":false,"options":{%s},"ipam_options":{"driver":"host-local"}}},"port_mappings":[%s]}' \
        "$3" 1 "$4" "$5" "$2" "$6" > "/run/$1.json"
    unshare -n sleep 60 & pid=$!; sleep 0.3
    for verb in setup teardown; do
        mkdir -p "$out/$1_$verb"
        "$netavark" --config /run/nv --firewall-driver nftables $verb "/proc/$pid/ns/net" < "/run/$1.json" > /dev/null
        nft -j list ruleset > "$out/$1_$verb/ruleset.json"
    done
    nft flush ruleset; kill $pid
}
v4='{"subnet":"10.89.0.0/24","gateway":"10.89.0.1"}'
v6='{"subnet":"fd00:89::/64","gateway":"fd00:89::1"}'
port='{"host_ip":"","container_port":80,"host_port":8080,"range":1,"protocol":"tcp"}'
range='{"host_ip":"127.0.0.1","container_port":9000,"host_port":9000,"range":4,"protocol":"udp"}'
net port "" '"10.89.0.2"' "$v4" false "$port"
net dual '"isolate":"strict"' '"10.89.0.2","fd00:89::2"' "$v4,$v6" true "$port,$range"
