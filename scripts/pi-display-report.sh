#!/bin/sh
# pi-display-report.sh -- collect, on the Raspberry Pi 5 itself, what a trial of the display and
# the GPU needs. Run it as root on the Pi, soon after the start (early kernel lines leave the log
# after a while).
#
#   pi-display-report.sh                 one report: kernel options, display, GPU interrupts,
#                                        the Mesa options file
#   pi-display-report.sh --rate [SECS]   the report, then the GPU jobs per second over SECS (60)
#   pi-display-report.sh --soak HOURS [MINUTES]
#                                        one line every MINUTES (10) for HOURS
#
# It prints only the pi.* and v3d.* words of the kernel command line and only the display and GPU
# lines of the kernel log, so the output can go on a card as it is.
#
# For the test (pi-display-report-test.sh) the sources can be replaced: PIR_CMDLINE, PIR_DMESG
# (a file), PIR_HVS, PIR_DRIRC, PIR_APK, PIR_STATS, PIR_PROC, PIR_UPTIME, PIR_SLEEP.
CMDLINE=${PIR_CMDLINE:-/proc/cmdline}
HVS=${PIR_HVS:-/proc/leandros_hvs}
DRIRC=${PIR_DRIRC:-/usr/share/drirc.d/00-mesa-defaults.conf}
APK=${PIR_APK:-apk}
STATS=${PIR_STATS:-"v3dmmutest --stats"}
PROC=${PIR_PROC:-/proc}
UPTIME=${PIR_UPTIME:-/proc/uptime}
SLEEP=${PIR_SLEEP:-sleep}

klog() { if [ -n "${PIR_DMESG:-}" ]; then cat "$PIR_DMESG"; else dmesg; fi; }

options() {
    for w in $(cat "$CMDLINE" 2>/dev/null); do
        case $w in pi.*|v3d.*) printf '%s ' "$w" ;; esac
    done
}

# Kernel lines of the display and the GPU. Nothing else of the log is printed.
lines() {
    klog | grep -E '\[pikms\]|\[kms\] pi-scanout|\[MBOX\] (fb|pitch|ok|FAILED|probe|firmware)|\[v3d\] (ident|sms|mmu|fail|armed|not armed|skipped)'
}

# What the start found on HDMI0, in one line.
display_verdict() {
    if klog | grep -q '\[pikms\] adopt ch0'; then
        echo "display: the firmware lit HDMI0 and pi_kms took it over"
    elif klog | grep -q '\[pikms\] adopt failed'; then
        echo "display: pi_kms did not take over: $(klog | grep '\[pikms\] adopt failed' | tail -n 1 | sed 's/.*adopt failed: //')"
    elif klog | grep -q '\[pikms\] adopt refused'; then
        echo "display: pi_kms refused the chip (not a D0 stepping)"
    else
        echo "display: no pi_kms lines (pi.kms is 0, or the start of the log is gone)"
    fi
}

irq_verdict() {
    l=$(klog | grep 'irq hub=' | tail -n 1)
    case $l in
        *mode=irq*) echo "gpu interrupts: both lines work" ;;
        *'core=281 stuck'*|*'hub=282 stuck'*) echo "gpu interrupts: A LINE IS STUCK, the driver polls" ;;
        *'core=281 off'*) echo "gpu interrupts: polled because of v3d.irq=poll" ;;
        *mode=poll*) echo "gpu interrupts: polled: ${l##*irq }" ;;
        *) echo "gpu interrupts: no line in the log" ;;
    esac
}

drirc_verdict() {
    if [ ! -f "$DRIRC" ]; then echo "drirc: MISSING $DRIRC"; return; fi
    owner=$($APK info -W "$DRIRC" 2>&1)
    case $owner in
        *mesa-leandros*) echo "drirc: owned by ${owner##* }" ;;
        *) echo "drirc: NOT from mesa-leandros: $owner" ;;
    esac
    if grep -q 'v3d_nonmsaa_texture_size_limit' "$DRIRC"; then echo "drirc: has the cosmic-comp texture limit"
    else echo "drirc: the cosmic-comp texture limit is MISSING"; fi
}

report() {
    echo "== uptime $(cut -d. -f1 "$UPTIME") s"
    echo "== options: $(options)"
    echo "== verdicts"
    display_verdict
    irq_verdict
    drirc_verdict
    echo "== kernel lines"
    lines
    echo "== $HVS"
    cat "$HVS" 2>/dev/null || echo "(not there)"
}

counter() { $STATS 2>/dev/null | sed -n "s/^$1=//p"; }

rate() {
    secs=$1
    s0=$(counter submitted); r0=$(counter render_done)
    $SLEEP "$secs"
    s1=$(counter submitted); r1=$(counter render_done)
    if [ -z "$s0" ] || [ -z "$s1" ] || [ -z "$r0" ] || [ -z "$r1" ]; then echo "rate: no counters from: $STATS"; return 1; fi
    # one decimal, without awk
    jobs=$(( (s1 - s0) * 10 / secs )); renders=$(( (r1 - r0) * 10 / secs ))
    echo "rate over $secs s: jobs/s $((jobs / 10)).$((jobs % 10)) render jobs/s $((renders / 10)).$((renders % 10))"
}

running() {
    n=0
    for p in "$PROC"/[0-9]*; do
        c=$(cat "$p/comm" 2>/dev/null)
        [ "$c" = "$1" ] && n=$((n + 1))
    done
    echo "$n"
}

soak() {
    hours=$1; every=$2
    left=$(( hours * 60 / every ))
    while :; do
        bad=$(klog | grep -v -i 'command line\|cmdline' | grep -c -i -E 'segv|abort|get_meta|mmu fault|panic|job failed')
        wdog=$(klog | grep -c '\[WDOG\]')
        echo "soak up=$(cut -d. -f1 "$UPTIME") comp=$(running cosmic-comp) greeter=$(running cosmic-greeter) bad=$bad wdog=$wdog jobs=$(counter submitted)"
        [ "$left" -le 0 ] && break
        left=$((left - 1))
        $SLEEP $((every * 60))
    done
}

case ${1:-} in
    "") report ;;
    --rate) report; rate "${2:-60}" ;;
    --soak) [ -n "${2:-}" ] || { echo "usage: $0 --soak HOURS [MINUTES]" >&2; exit 2; }; soak "$2" "${3:-10}" ;;
    *) sed -n '2,13p' "$0" >&2; exit 2 ;;
esac
