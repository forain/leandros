#!/bin/bash
# 1 Hz SSH heartbeat of the machine $LEANDROS_REMOTE for $1 seconds: persistent session + ping; output in $2.*
H="${LEANDROS_REMOTE:?set LEANDROS_REMOTE to the address of the machine}"
D=$2; dur=$1; K=~/.ssh/leandros_remote
ping -i 1 -t $dur "$H" > $D.ping 2>&1 &
timeout $((dur+5)) ssh -i $K -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=10 root@$H "i=0; while [ \$i -lt $dur ]; do cut -d' ' -f1 /proc/uptime; sleep 1; i=\$((i+1)); done" 2>&1 \
 | perl -MTime::HiRes=time -ne 'BEGIN{$|=1} printf "%.3f %s", time, $_' > $D.ssh
wait
