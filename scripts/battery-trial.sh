#!/bin/sh
# battery-trial.sh - the real test of the power-off at an empty battery, on a laptop. Plain sh, for LeandrOS and Linux.
#   battery-trial.sh show                  the battery and charger values (to compare the two systems)
#   battery-trial.sh watch FILE            one line into FILE every 2 s (10 s above 12 %), written out at once, until stopped
#   battery-trial.sh check FILE KLOG NEXT  after the next start: the watch FILE, the console log of the boot that switched
#                                          off (espctl klog --boot N) and the console log of the boot after it
# BATTERY_TRIAL_SYS replaces /sys/class/power_supply (tests).
PS=${BATTERY_TRIAL_SYS:-/sys/class/power_supply}

attr() { [ -r "$1" ] && cat "$1"; }

first_of() { for d in "$@"; do if [ -e "$d" ]; then echo "$d"; return; fi; done; }

show() {
    echo "kernel: $(uname -sr)"
    for d in "$PS"/*; do
        [ -e "$d/type" ] || continue
        echo "== ${d##*/}"
        # not serial_number: the output is meant to be passed on
        for f in type online present status capacity capacity_level energy_now energy_full energy_full_design charge_now \
                 charge_full charge_full_design power_now current_now voltage_now voltage_min_design cycle_count model_name manufacturer technology; do
            [ -r "$d/$f" ] && echo "$f=$(attr "$d/$f")"
        done
    done
}

line() {
    bat=$(first_of "$PS"/BAT*)
    ac=$(first_of "$PS"/AC* "$PS"/ADP*)
    up=$(cat "${BATTERY_TRIAL_UPTIME:-/proc/uptime}"); up=${up%% *}
    now=$(attr "$bat/energy_now"); [ -n "$now" ] || now=$(attr "$bat/charge_now")
    rate=$(attr "$bat/power_now"); [ -n "$rate" ] || rate=$(attr "$bat/current_now")
    echo "up=${up%.*} ac=$(attr "$ac/online") status=$(attr "$bat/status" | tr ' ' '_') cap=$(attr "$bat/capacity") now=$now rate=$rate"
}

watch() {
    [ -n "$(first_of "$PS"/BAT*)" ] || { echo "battery-trial: no battery under $PS" >&2; exit 2; }
    : > "$1" || exit 2
    while :; do
        l=$(line)
        echo "$l" >> "$1"
        sync
        echo "$l"
        c=${l#*cap=}; c=${c%% *}
        if [ "${c:-100}" -le 12 ]; then sleep 2; else sleep 10; fi
    done
}

BAD=0
res() { # res <0 = pass> <what>
    if [ "$1" -eq 0 ]; then echo "PASS $2"; else echo "FAIL $2"; BAD=1; fi
}
has() { grep -a -q -F -e "$1" "$2"; }

check() {
    for f in "$1" "$2" "$3"; do [ -r "$f" ] || { echo "battery-trial: cannot read $f" >&2; exit 2; }; done
    above=0 t5= tl= cl= charger=0
    while read -r l; do
        case $l in up=*cap=*) ;; *) continue ;; esac
        u=${l#up=}; u=${u%% *}
        c=${l#*cap=}; c=${c%% *}
        [ -n "$c" ] || continue
        case $l in *"ac=0 status=Discharging "*) on_bat=1 ;; *) on_bat=0 ;; esac
        if [ $on_bat = 1 ] && [ "$c" -gt 5 ]; then above=1; fi
        if [ $on_bat = 1 ] && [ "$c" -le 5 ] && [ -z "$t5" ]; then t5=$u; fi
        if [ -n "$t5" ] && [ $on_bat = 0 ]; then charger=1; fi
        tl=$u cl=$c
    done < "$1"
    [ $above = 1 ]; res $? "the watch saw the battery above 5 % before"
    [ -n "$t5" ]; res $? "the watch saw 5 % or less while discharging"
    [ $charger = 0 ]; res $? "no charger after 5 %"
    if [ -n "$t5" ]; then
        span=$((tl - t5))
        [ "$span" -ge 18 ] && [ "$span" -le 60 ]; res $? "the machine stopped $span s after the first 5 % reading (18 to 60)"
        [ "$cl" -ge 3 ]; res $? "last reading $cl % (3 or more)"
    fi
    has "[init] battery at " "$2"; res $? "init announced the power-off"
    has "[init] battery critical (" "$2"; res $? "init began the power-off"
    ! has "EMERGENCY: battery critical" "$2"; res $? "the kernel's backstop did not have to act"
    has "is a clean unmount" "$3"; res $? "the next boot mounted a cleanly unmounted volume"
    ! has "is NOT a clean unmount" "$3"; res $? "no volume of the next boot was left unclean"
    if [ $BAD = 0 ]; then echo "battery-trial: PASS"; else echo "battery-trial: FAIL"; fi
    exit $BAD
}

case $1:$# in
    show:1) show ;;
    watch:2) watch "$2" ;;
    check:4) check "$2" "$3" "$4" ;;
    *) sed -n 2,7p "$0" >&2; exit 2 ;;
esac
