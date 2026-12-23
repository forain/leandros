#!/bin/bash
# laptop-ffcheck.sh CREDENTIALS_FILE [WAIT_SECS]
# Real-laptop Firefox check (LEANDROS_REMOTE=<ip>): logs in through greetd when no session runs,
# installs a TEST-ONLY autoconfig that dumps Troubleshoot.snapshot() (graphics + media) with its
# duration, plays a looping 1080p H.264 file (page dumps frame counters each second), then collects
# the VA-API/FFmpeg MOZ_LOG lines and, for a snapshot that has not finished, the wait channel and
# syscall of every Firefox thread (/proc/<pid>/task/<tid>/{wchan,syscall}). Removes the autoconfig.
# Holds lock3.sh laptop for the whole session. No screenshots.
# The last line is the verdict, "laptop-ffcheck: PASS" or "laptop-ffcheck: FAIL <reasons>", and the
# exit status follows it (scripts/laptop-ffcheck/verdict.py: snapshot done, WebRender on the GPU,
# video playing without an error, VA-API decode seen). LAPFF_SW=1 drops the VA-API condition;
# with LAPFF_URL set the video conditions do not apply.
set -u
REPO=$(cd "$(dirname "$0")/.." && pwd)
LOCK=${LOCK3:-${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}/orch/box/lock3.sh}
CREDS=${1:?usage: laptop-ffcheck.sh CREDENTIALS_FILE [WAIT_SECS]}
WAIT=${2:-150}
if [ -z "${LAPFF_LOCKED:-}" ]; then LAPFF_LOCKED=1 exec bash "$LOCK" laptop bash "$0" "$@"; fi
RM="python3 $REPO/scripts/remote.py"
T=$REPO/scripts/laptop-ffcheck
OUT=${LAPFF_OUT:-$(mktemp -d "${TMPDIR:-/tmp}/laptop-ffcheck.XXXXXX")}; mkdir -p "$OUT"
cleanup() {
  $RM run 'for p in /proc/[0-9]*; do k=$(cat $p/comm 2>/dev/null); case "$k" in *irefox*|*Content*|RDD*|Socket*|Utility*|Privileged*|WebExt*|Isolated*|forkserver) kill -9 ${p#/proc/} 2>/dev/null;; esac; done; rm -f /usr/lib/firefox/defaults/pref/zz-lapff.js /usr/lib/firefox/lapff.cfg' >/dev/null 2>&1
}
trap cleanup EXIT
GREETD_SOCK=${GREETD_SOCK:-$($RM run "ls /run/user/*/greetd-*.sock 2>/dev/null" | tr -d "\r" | head -n 1)} bash "$REPO/scripts/desktop-login.sh" "$CREDS" --wait 90 >"$OUT/login.txt" 2>&1; tail -n 2 "$OUT/login.txt" | grep -vi pass
[ -f "$OUT/lapff-h264.mp4" ] || ffmpeg -loglevel error -y -f lavfi -i testsrc2=size=1920x1080:rate=30 -t 8 -c:v libx264 -profile:v high -pix_fmt yuv420p -g 30 "$OUT/lapff-h264.mp4"
$RM push "$OUT/lapff-h264.mp4" /tmp/lapff-h264.mp4 >/dev/null || { echo FAIL push video; exit 1; }
$RM push "$T/vid.html" /tmp/lapff-vid.html >/dev/null; $RM push "$T/lapff.cfg" /usr/lib/firefox/lapff.cfg >/dev/null
$RM push "$T/zz-lapff.js" /usr/lib/firefox/defaults/pref/zz-lapff.js >/dev/null
$RM run 'rm -rf /tmp/lapff; mkdir -p /tmp/lapff; chmod 777 /tmp/lapff; chmod 644 /tmp/lapff-vid.html /tmp/lapff-h264.mp4
 su leandro -c "env XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-1 MOZ_CRASHREPORTER_DISABLE=1 '"${LAPFF_ENV:-}"' MOZ_LOG=FFmpegVideo:5,PlatformDecoderModule:5,Dmabuf:3 MOZ_LOG_FILE=/tmp/lapff/moz.log nohup firefox '"${LAPFF_ARGS:-}"' '"${LAPFF_URL:-file:///tmp/lapff-vid.html}"' > /tmp/lapff/ff.log 2>&1 < /dev/null &"
 t=0; while [ $t -lt '"$WAIT"' ]; do grep -q "^LAPFF-END\|^LAPFF-SNAP-ERR" /tmp/lapff/ff.log 2>/dev/null && break; sleep 3; t=$((t+3)); done
 cpus() { for p in /proc/[0-9]*; do c=$(cat $p/comm 2>/dev/null); case "$c" in *irefox*|*Content*|RDD*|GPU*|Utility*) set -- $(cut -d")" -f2 $p/stat 2>/dev/null); echo "${p#/proc/} $c $(( ${12:-0} + ${13:-0} ))";; esac; done; }
 cpus > /tmp/lapff/cpu0; sleep 10; cpus > /tmp/lapff/cpu1; echo "cpu ticks over 10 s (100/s = one core)" > /tmp/lapff/cpu.txt; while read a rest; do [ -n "$a" ] && { n0=${rest##* }; n1=$(grep "^$a " /tmp/lapff/cpu1 | head -n 1); n1=${n1##* }; echo "$a ${rest% *} delta=$(( ${n1:-0} - n0 ))"; }; done < /tmp/lapff/cpu0 >> /tmp/lapff/cpu.txt
 for p in /proc/[0-9]*; do c=$(cat $p/comm 2>/dev/null); case "$c" in *irefox*|*Content*|RDD*|Socket*|Utility*|Privileged*|WebExt*|Isolated*|forkserver|GPU*) echo "== ${p#/proc/} $c"; for tk in $p/task/*; do echo "  ${tk##*/} $(cat $tk/comm 2>/dev/null) wchan=$(cat $tk/wchan 2>/dev/null) sc=$(cat $tk/syscall 2>/dev/null | cut -c1-60)"; done;; esac; done > /tmp/lapff/threads.txt 2>&1
 for p in /proc/[0-9]*; do case "$(cat $p/comm 2>/dev/null)" in RDD*|*Content*|firefox) echo "${p#/proc/} $(cat $p/comm) " "iHD maps: $(grep iHD_drv $p/maps | head -n 1 | cut -c1-120) | renderD fds: $(ls -l $p/fd 2>/dev/null | grep renderD | head -n 2)";; esac; done > /tmp/lapff/rdd-ihd.txt 2>&1
 cat /tmp/lapff/moz.log* > /tmp/lapff/moz.all 2>/dev/null; cp /tmp/lapff/ff.log /tmp/lapff/ff.copy' >/dev/null 2>&1
$RM pull /tmp/lapff/ff.copy "$OUT/ff.log" >/dev/null 2>&1; $RM pull /tmp/lapff/moz.all "$OUT/moz.log" >/dev/null 2>&1
$RM pull /tmp/lapff/threads.txt "$OUT/threads.txt" >/dev/null 2>&1; $RM pull /tmp/lapff/cpu.txt "$OUT/cpu.txt" >/dev/null 2>&1; $RM pull /tmp/lapff/rdd-ihd.txt "$OUT/rdd-ihd.txt" >/dev/null 2>&1
echo "out: $OUT"
grep -a "^LAPFF-SNAP\|^LAPFF-FEATURES\|^LAPFF-ADAPTER\|^LAPFF-ERR" "$OUT/ff.log" | cut -c1-600
grep -a "^LAPFF-HWV" "$OUT/ff.log" | sed -n '3p;$p'
cat "$OUT/cpu.txt" 2>/dev/null
echo "rdd iHD maps: $(cat $OUT/rdd-ihd.txt 2>/dev/null | tr '\n' ' ')"
grep -a -i -E "VA-API|vaapi|hwaccel|Using .* decoder|HW.*decod" "$OUT/moz.log" 2>/dev/null | cut -c1-200 | sort | uniq -c | head -8
python3 "$T/verdict.py" "$OUT" ${LAPFF_SW:+--no-vaapi} ${LAPFF_URL:+--no-video}
