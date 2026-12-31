#!/bin/sh
# pi-display-report-test.sh -- pi-display-report.sh over made-up sources, on any machine.
# Exit 0 = all checks passed.
HERE=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d "${TMPDIR:-/tmp}/pir-test.XXXXXX") || exit 1
trap 'rm -rf "$T"' EXIT
fail=0
check() { # name, text, pattern, want (0 = present, 1 = absent)
    printf '%s\n' "$2" | grep -q -e "$3"; got=$?
    [ "$got" = "$4" ] || { echo "FAIL $1: pattern '$3'"; fail=1; }
}

echo 'root=LABEL=x secretword=hunter2 pi.kms=2 v3d.irq=poll quiet' > "$T/cmdline"
cat > "$T/dmesg" <<'EOF'
[v3d] mmu pt=0x1000 flush ok; irq hub=282 ok core=281 stuck mode=poll
[pikms] adopt failed: ch0 not adoptable: hdmi port inactive
[net] something private
EOF
echo 'v3d_nonmsaa_texture_size_limit' > "$T/drirc"
echo "100.5 1.0" > "$T/uptime"
cat > "$T/stats" <<EOF
#!/bin/sh
n=\$(cat $T/n 2>/dev/null || echo 0)
echo \$((n + 1)) > $T/n
echo submitted=\$((n * 115))
echo render_done=\$((n * 60))
EOF
cat > "$T/apk" <<'EOF'
#!/bin/sh
echo "$3 is owned by mesa-leandros-dri-gallium-1-r0"
EOF
chmod +x "$T/stats" "$T/apk"
run() {
    env PIR_CMDLINE="$T/cmdline" PIR_DMESG="$T/dmesg" PIR_HVS="$T/none" PIR_DRIRC="$T/drirc" PIR_UPTIME="$T/uptime" \
        PIR_APK="$T/apk" PIR_STATS="$T/stats" PIR_SLEEP=true PIR_PROC="$T" \
        sh "$HERE/pi-display-report.sh" "$@"
}

out=$(run)
check options "$out" 'options: pi.kms=2 v3d.irq=poll' 0
check secret "$out" 'hunter2' 1
check other-lines "$out" 'something private' 1
check display "$out" 'did not take over: ch0 not adoptable: hdmi port inactive' 0
check irq "$out" 'A LINE IS STUCK' 0
check drirc "$out" 'drirc: owned by mesa-leandros-dri-gallium-1-r0' 0
check limit "$out" 'has the cosmic-comp texture limit' 0

out=$(run --rate 10)
# read order: submitted (run 0), render_done (run 1), then submitted (run 2), render_done (run 3)
check rate "$out" 'rate over 10 s: jobs/s 23.0 render jobs/s 12.0' 0

out=$(run --soak 1 30)
[ "$(printf '%s\n' "$out" | grep -c '^soak up=100 comp=0 greeter=0 bad=0 wdog=0')" = 3 ] || { echo "FAIL soak lines"; fail=1; }

[ $fail = 0 ] && echo "pi-display-report-test: PASS"
exit $fail
