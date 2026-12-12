#!/bin/sh
# in-guest driver: sh run-guest.sh <dir-with-fb-static,fb-dyn,fb-big,ec2bench> [N_EXEC] [N_FORK]
# copies the variants to /tmp (tmpfs) and /root/fb (f2fs root) and prints one line per cell.
D="$1"; NE="${2:-3000}"; NF="${3:-20000}"
mkdir -p /root/fb
for f in fb-static fb-dyn fb-big ec2bench; do cp "$D/$f" /root/fb/$f; cp "$D/$f" /tmp/$f 2>/dev/null; chmod +x /root/fb/$f /tmp/$f; done
sync
B=/tmp/fb-static
echo "== no-exec"; $B fork $NF; $B vfork $NF; $B spawn $NE /tmp/fb-static
for fs in /tmp /root/fb; do
  echo "== exec from $fs"
  for v in fb-static fb-dyn fb-big ec2bench; do
    $B exec $NE $fs/$v
  done
done
