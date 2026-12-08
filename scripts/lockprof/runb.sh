#!/bin/sh
J=$1; T=$2
touch /tmp/runb.on
( i=0; while [ -e /tmp/runb.on ]; do i=$((i+1)); cat /proc/lockstat > /tmp/$T.ls.$i; cat /proc/loadavg >> /tmp/$T.load; sleep 60; done ) &
cat /proc/lockstat > /tmp/$T.ls.0
chroot /big/sk /build/kb.sh $J $T 2>&1 | tail -5
cat /proc/lockstat > /tmp/$T.ls.end
rm -f /tmp/runb.on
