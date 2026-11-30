#!/bin/sh
# Regenerates the pinned corpus and golden files (needs ffmpeg+libx265, ffprobe).
# Golden: <name>.golden = pict_type per output frame (ffprobe -show_frames order).
set -e
cd "$(dirname "$0")"
gen() { # name size frames x265-params [extra vf]
  name=$1; size=$2; n=$3; params=$4; vf=${5:-null}
  ffmpeg -v error -y -f lavfi -i "testsrc2=size=$size:rate=25" -vf "$vf,format=yuv420p" -frames:v "$n" \
    -c:v libx265 -preset fast -crf 30 -x265-params "log-level=none:$params" -f hevc "$name.hevc"
  ffprobe -v error -show_entries frame=pict_type -of csv=p=0 -f hevc "$name.hevc" | tr -d '\r,' > "$name.golden"
}
gen ip      64x64   12 "bframes=0:keyint=30:repeat-headers=1"
gen bpyr    128x96  30 "bframes=4:b-pyramid=1:b-adapt=2:keyint=60:rc-lookahead=10"
gen wpp     192x128 12 "wpp=1:bframes=2:keyint=30"
gen scal    128x64  10 "scaling-list=default:bframes=2:keyint=30"
gen aq      160x96  16 "aq-mode=3:cutree=1:bframes=3:keyint=30:crf=24"
gen slices  176x144 12 "slices=3:bframes=2:keyint=30"
gen opengop 128x96  30 "open-gop=1:keyint=10:min-keyint=10:bframes=3:scenecut=0:rc-lookahead=10"
gen wp      96x64   16 "weightp=2:weightb=1:bframes=3:keyint=30" "fade=in:0:16"
gen sao     416x240 10 "bframes=3:keyint=30:no-sao=0:ctu=64:amp=1:rect=1"
gen ctu16   64x64   10 "ctu=16:min-cu-size=8:bframes=2:keyint=30:tskip=1:strong-intra-smoothing=0:constrained-intra=1"
gen aud     64x64   10 "aud=1:hrd=1:info=1:bframes=2:keyint=30:repeat-headers=1"
