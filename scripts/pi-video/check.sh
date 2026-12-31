#!/bin/sh
# Video checks on a Raspberry Pi 5. Needs only sh, grep, cut, tr, wc, sha256sum, readlink and ffmpeg.
#
#   on the build computer (ffmpeg with libx265):
#     sh check.sh clips DIR          HEVC test clips, 8 and 10 bit, 720p to 2160p
#   on the Pi, as root:
#     sh check.sh stripes            decoded frames read by the CPU and by the GPU (hevcstatelesstest)
#     sh check.sh files DIR          every clip in DIR: hardware pictures equal to software pictures
#     sh check.sh firefox SECONDS    processor time while Firefox plays, and whether it uses the decoder
#
# The last line is "RESULT: PASS", "RESULT: FAIL" or "RESULT: INCONCLUSIVE" (nothing was proven); the exit status is 0, 1, 2.
# "firefox" only measures and ends with "RESULT: MEASURED".
# play.html (beside this file) plays one clip in a loop and shows Firefox's count of dropped frames.

done_() { echo "RESULT: $1"; case $1 in PASS) exit 0 ;; FAIL) exit 1 ;; *) exit 2 ;; esac; }

clips() {
  mkdir -p "$1" || exit 1
  for s in 1280x720 1920x1080 3840x2160; do
    n=600; [ $s = 3840x2160 ] && n=300
    for d in 8 10; do
      p=yuv420p; [ $d = 10 ] && p=yuv420p10le
      ffmpeg -nostdin -v error -y -f lavfi -i testsrc2=size=$s:rate=30 -frames:v $n -pix_fmt $p -c:v libx265 \
        -x265-params log-level=error:bframes=3 -tag:v hvc1 "$1/${s#*x}-$d.mp4" || exit 1
    done
  done
  ls -l "$1"
}

stripes() {
  log=/tmp/pi-video-stripes.log
  command -v hevcstatelesstest >/dev/null || { echo "hevcstatelesstest is not here: run this on LeandrOS on the Pi."; done_ INCONCLUSIVE; }
  hevcstatelesstest all >$log 2>&1; rc=$?
  cat $log
  grep -q 'stale lines' $log && { echo "The GPU read old data: decoded frames are not written back to memory."; done_ FAIL; }
  [ $rc = 0 ] || done_ FAIL
  grep -q 'the GPU sees the same' $log || { echo "No clip was read by the GPU (no V3D, or not a Pi 5): the stripe check did not run."; done_ INCONCLUSIVE; }
  done_ PASS
}

# The checksum of every picture, one per line.
crc() { grep -v '^#' | cut -d, -f6 | tr -d ' '; }
soft() { ffmpeg -nostdin -v error -i "$1" -fps_mode passthrough -pix_fmt "$2" -f framecrc - 2>/dev/null | crc; }

# verdict NAME REFERENCE GOT
verdict() {
  if [ -s "$2" ] && [ "$(sha256sum <"$2")" = "$(sha256sum <"$3")" ]; then
    echo "PASS $1 ($(wc -l <"$2") pictures)"; passed=$((passed + 1))
  else
    echo "FAIL $1 ($(wc -l <"$3") of $(wc -l <"$2") pictures, or other content)"; failed=$((failed + 1))
  fi
}
skip() { echo "SKIP $*"; skipped=$((skipped + 1)); }

files() {
  passed=0 failed=0 skipped=0
  w=/tmp/pi-video-files; mkdir -p $w
  main10=$(grep -o 'hevc\.main10=[0-9]' /proc/cmdline | cut -d= -f2)
  echo "hevc.main10=${main10:-0}  $(grep -A1 '^P:rpi-ffmpeg9-libs$' /lib/apk/db/installed | tr '\n' ' ')"
  for c in "$1"/*.mp4; do
    [ -f "$c" ] || break
    n=${c##*/}
    case $(ffprobe -v error -select_streams v:0 -show_entries stream=pix_fmt -of csv=p=0 "$c") in
      yuv420p) ten=0; p=yuv420p; m=nv12 ;;
      yuv420p10le) ten=1; p=yuv420p10le; m=p010le ;;
      *) skip "$n: not 4:2:0 in 8 or 10 bit"; continue ;;
    esac
    # Stateless node, through -hwaccel drm.
    if [ $ten = 1 ] && [ "${main10:-0}" = 0 ]; then
      skip "$n stateless: 10 bit needs hevc.main10=1 or 2"
    else
      soft "$c" $p >$w/ref
      ffmpeg -nostdin -v info -hwaccel drm -i "$c" -fps_mode passthrough -pix_fmt $p -f framecrc - 2>$w/$n.stateless.log | crc >$w/got
      if grep -q 'Hwaccel V4L2 HEVC stateless' $w/$n.stateless.log; then verdict "$n stateless" $w/ref $w/got
      else echo "FAIL $n stateless: decoded in software ($w/$n.stateless.log)"; failed=$((failed + 1)); fi
    fi
    # Stateful node, as Firefox uses it.
    if [ $ten = 1 ] && [ "${main10:-0}" != 2 ]; then
      skip "$n stateful: 10 bit needs hevc.main10=2"
    else
      soft "$c" $m >$w/ref
      ffmpeg -nostdin -v error -c:v hevc_v4l2m2m -i "$c" -fps_mode passthrough -pix_fmt $m -f framecrc - 2>$w/$n.stateful.log | crc >$w/got
      verdict "$n stateful" $w/ref $w/got
    fi
  done
  echo "pass=$passed fail=$failed skip=$skipped"
  [ $failed = 0 ] || done_ FAIL
  [ $passed != 0 ] || done_ INCONCLUSIVE
  done_ PASS
}

# Processor time in ticks (100 a second) of the process or of the whole system.
ticks() {
  s=$(cat /proc/$1/stat 2>/dev/null) || { echo 0; return; }
  set -- ${s##*") "}
  echo $((${12} + ${13}))
}
busy() {
  set -- $(grep '^cpu ' /proc/stat)
  echo $(($2 + $3 + $4 + $7 + $8))
}
# "pid:ticks" of every Firefox process.
ffox() {
  for d in /proc/[0-9]*; do
    case $(readlink $d/exe 2>/dev/null) in */firefox*) echo "${d#/proc/}:$(ticks ${d#/proc/})" ;; esac
  done
}

firefox() {
  t=${1:-30}
  before=$(ffox); b0=$(busy)
  [ -n "$before" ] || { echo "No Firefox process (run as root, while a video plays)."; done_ INCONCLUSIVE; }
  sleep $t
  b1=$(busy); all=0 rdd=0 dec=
  for e in $before; do
    pid=${e%:*}
    [ -d /proc/$pid ] || continue
    d=$(($(ticks $pid) - ${e#*:}))
    all=$((all + d))
    grep -q '^RDD' /proc/$pid/comm 2>/dev/null && rdd=$((rdd + d))
    for f in /proc/$pid/fd/*; do
      case $(readlink $f 2>/dev/null) in /dev/video19 | /dev/video20) dec=$(readlink $f) ;; esac
    done
  done
  echo "over $t s, in percent of one CPU: Firefox $((all / t)), of which the RDD (decoder) process $((rdd / t)); whole system $(((b1 - b0) / t))"
  if [ -n "$dec" ]; then echo "hardware decoder in use: yes ($dec)"; else echo "hardware decoder in use: no"; fi
  echo "RESULT: MEASURED"
}

case $1 in
  clips) [ -n "$2" ] || { echo "clips DIR"; exit 2; }; clips "$2" ;;
  stripes) stripes ;;
  files) [ -d "$2" ] || { echo "files DIR"; exit 2; }; files "$2" ;;
  firefox) firefox "$2" ;;
  *) grep '^#  ' "$0"; exit 2 ;;
esac
