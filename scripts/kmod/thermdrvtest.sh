#!/usr/bin/env bash
# thermdrvtest.sh [arch]: hardware sensor drivers (coretemp, intel_pch_thermal, k10temp) and the critical-temperature
# policy (lane thermdrv1). QEMU has none of the sensors, so the drivers must answer "no device" without registering
# anything and survive load/unload loops; the policy runs against thermal_sim (crit 95 C). Build first:
#   ./scripts/build-all.sh --arch <arch> --kconfig thermdrvm
# Boots: th1 (module load/unload loops), th2 (crit_action=log: logged, no power-off), th3 (default: SIGUSR2 to init,
# orderly power-off), th4 (invalid crit values and a one-sample glitch: never power off), th5 (init ignores SIGUSR2:
# kernel fallback power-off).
set -uo pipefail
cd "$(cd "$(dirname "$0")/../.." && pwd)"
arch="${1:-x86_64}"; N="${THERM_N:-20}"
RT=.claude/skills/run-leandros/runtests.py
export FFSESSION_OUT="${FFSESSION_OUT:-/tmp/ffsession-$(basename "$PWD")}"
if ps aux | grep "[b]uild-all.sh" | grep -q "$PWD" >/dev/null; then echo "build-all running in this worktree; wait" >&2; exit 2; fi
img=leandros-limine-$arch.img
for e in target/kmod/$arch/*.elf; do [ -e "$e" ] && [ "$e" -nt "$img" ] && { echo "image $img older than $e; rebuild" >&2; exit 2; }; done
S=/sys/class/thermal/thermal_zone0
fail=0
L() { echo "${FFSESSION_OUT}/tests-$1/serial-full.log"; }
check() { if grep -aq -- "$2" "$(L $1)"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
nocheck() { if grep -aq -- "$2" "$(L $1)"; then echo "FAIL $3"; fail=1; else echo "ok   $3"; fi; }
run() { # tag cmdline cmd...
  local tag=$1 cl=$2; shift 2
  LEANDROS_RUN_ID="thermdrv-$tag-$arch" python3 "$RT" "$arch" "$tag" --cmdline "$cl" "$@" > /dev/null 2>&1
}
nocrash() { nocheck "$1" 'panic\|PANIC\|Data abort\|Oops\|page fault' "$1: no crash"; }

# th1: load/unload loops of every hardware driver on top of the loaded core (+ the sim zone as a witness).
loop='for d in coretemp intel_pch_thermal k10temp; do for i in $(seq 1 '"$N"'); do kmodctl load $d >/dev/null 2>&1; echo LOADRC_${d}_$?; kmodctl rmmod $d >/dev/null 2>&1; done; echo LOOPDONE_$d; done'
run th1 "kmod.stage=1 thermal.sim=1" \
  "kmodctl load thermal; kmodctl load thermal_sim; echo BASE_TYPE=\$(cat $S/type); ls /sys/class/hwmon; echo BASE_DONE" \
  "$loop" \
  "echo AFTER_TYPE=\$(cat $S/type) AFTER_TEMP=\$(cat $S/temp); ls /sys/class/thermal; cat /proc/modules | grep -c 'coretemp\|intel_pch_thermal\|k10temp'; echo END_DONE"
check th1 'BASE_TYPE=thermal-sim' "th1: core + sim up"
for d in coretemp intel_pch_thermal k10temp; do check th1 "LOOPDONE_$d" "th1: $d load/unload x$N finished"; done
check th1 'AFTER_TYPE=thermal-sim AFTER_TEMP=[0-9]' "th1: sim zone still reads after the loops"
nocheck th1 'EMERGENCY' "th1: no emergency"
nocrash th1

# th2: crit_action=log: reading above crit is logged, the machine stays up.
run th2 "kmod.stage=1 thermal.sim=1 thermal.crit_action=log" \
  "kmodctl load thermal; kmodctl load thermal_sim; echo 99000 > $S/emul_temp; sleep 6; echo STILL_UP_\$(cat $S/temp)" \
  "echo STILL_UP2"
check th2 'crit_action=log: no action' "th2: log action reported"
check th2 'STILL_UP2' "th2: machine stays up"
nocheck th2 'EMERGENCY' "th2: no emergency"
nocrash th2

# th3: default action: SIGUSR2 to init, orderly power-off.
run th3 "kmod.stage=1 thermal.sim=1" \
  "kmodctl load thermal; kmodctl load thermal_sim; echo 99000 > $S/emul_temp; sleep 15; echo NOT_O\"\"FF"
check th3 '\[THERMAL\] EMERGENCY' "th3: emergency logged"
check th3 'SIGUSR2 to init' "th3: SIGUSR2 sent to init"
check th3 '\[init\] SIGUSR2 from the kernel' "th3: init powers off orderly"
nocheck th3 'NOT_OFF' "th3: guest went down"
nocheck th3 'kernel power-off' "th3: orderly path, no fallback needed"
nocrash th3

# th4: bogus crit values (0, negative, > 200 C) and a one-sample glitch never power off.
run th4 "kmod.stage=1 thermal.sim=1 thermal_sim.crit=0" \
  "kmodctl load thermal; kmodctl load thermal_sim; echo 99000 > $S/emul_temp; sleep 5; echo CRIT0_UP"
check th4 'CRIT0_UP' "th4: crit=0 ignored"
nocheck th4 'EMERGENCY' "th4: crit=0 no emergency"
run th4b "kmod.stage=1 thermal.sim=1 thermal_sim.crit=250000" \
  "kmodctl load thermal; kmodctl load thermal_sim; echo 120000 > $S/emul_temp; sleep 5; echo CRIT250_UP"
check th4b 'CRIT250_UP' "th4: crit=250 C ignored"
nocheck th4b 'EMERGENCY' "th4: crit=250 C no emergency"
run th4c "kmod.stage=1 thermal.sim=1" \
  "kmodctl load thermal; kmodctl load thermal_sim; echo 96000 > $S/emul_temp; echo 40000 > $S/emul_temp; sleep 6; echo GLITCH_UP" \
  "echo -1 > $S/emul_temp; sleep 5; echo NEG_UP"
check th4c 'GLITCH_UP' "th4: one-sample glitch survives"
check th4c 'NEG_UP' "th4: invalid reading survives"
nocheck th4c 'EMERGENCY' "th4: glitch / invalid reading no emergency"

# th5: init ignores SIGUSR2: the kernel fallback powers off after thermal.emergency_ms.
run th5 "kmod.stage=1 thermal.sim=1 thermal.test_noinit=1 thermal.emergency_ms=3000" \
  "kmodctl load thermal; kmodctl load thermal_sim; echo 99000 > $S/emul_temp; sleep 15; echo NOT_O\"\"FF5"
check th5 'ignoring SIGUSR2' "th5: init ignores SIGUSR2"
check th5 'kernel power-off' "th5: kernel fallback fired"
nocheck th5 'NOT_OFF5' "th5: guest went down"
nocrash th5
exit $fail
