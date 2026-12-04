#!/bin/sh
# canvasperf-post.sh: runs in the guest (ffsession --post) while canvasperf.html is up. Writes the
# CANVASPERF samples from /tmp/ff.log to /tmp/canvasperf.txt and prints them (post.txt), so the
# result is a file, not console output. The guest has a ripgrep-style grep and no sed/awk: average the
# last 8 samples on the host. The first seconds are warm-up.
grep CANVASPERF /tmp/ff.log > /tmp/canvasperf.txt
cat /tmp/canvasperf.txt
