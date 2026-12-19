#!/usr/bin/env bash
# thermtest.sh [arch]: thermal core + thermal_sim as modules (lane thermcore). Build first:
#   ./scripts/build-all.sh --arch <arch> --kconfig thermmod
# thermal_sim load/unload loop (THERM_N, default 100) while another process reads temp / hwmon input and lists the
# sysfs directories in a loop, then stale-fd proof: an fd opened on thermal_zone0 before an rmmod/load cycle must not
# read or write the zone that re-took id 0 (root emul_temp writes included).
set -uo pipefail
cd "$(cd "$(dirname "$0")/../.." && pwd)"
arch="${1:-x86_64}"; N="${THERM_N:-100}"
RT=.claude/skills/run-leandros/runtests.py
export FFSESSION_OUT="${FFSESSION_OUT:-/tmp/ffsession-$(basename "$PWD")}"
if ps aux | grep "[b]uild-all.sh" | grep -q "$PWD" >/dev/null; then echo "build-all running in this worktree; wait" >&2; exit 2; fi
img=leandros-limine-$arch.img
for e in target/kmod/$arch/*.elf; do [ -e "$e" ] && [ "$e" -nt "$img" ] && { echo "image $img older than $e; rebuild" >&2; exit 2; }; done
export LEANDROS_RUN_ID="${LEANDROS_RUN_ID:-thermtest-$arch-$(basename "$PWD")}"
S=/sys/class/thermal/thermal_zone0
python3 "$RT" "$arch" th1 --cmdline "kmod.stage=1" \
  "kmodctl load thermal; kmodctl load thermal_sim; echo BASE_TYPE=\$(cat $S/type) BASE_TEMP=\$(cat $S/temp); ls /sys/class/hwmon; cat /proc/modules | grep thermal" \
  "kmodctl rmmod thermal_sim; echo RM1_RC=\$?; ls /sys/class/thermal; echo AFTERRM_DONE" \
  "rm -f /tmp/thstop; (while [ ! -f /tmp/thstop ]; do cat /sys/class/thermal/thermal_zone*/temp /sys/class/hwmon/hwmon*/temp1_input >/dev/null 2>&1; ls /sys/class/thermal /sys/class/hwmon /sys/devices/virtual/thermal/* /sys/devices/virtual/hwmon/* >/dev/null 2>&1; done; echo READER_DONE) & for i in \$(seq 1 $N); do kmodctl load thermal_sim >/dev/null 2>&1 || echo LOADFAIL \$i; cat $S/temp >/dev/null 2>&1; kmodctl rmmod thermal_sim >/dev/null 2>&1 || echo UNLOADFAIL \$i; done; touch /tmp/thstop; sleep 2; echo THLOOP_DONE" \
  "kmodctl load thermal_sim; exec 3<$S/temp 4>$S/emul_temp; cat <&3; echo FDLIVE_RC=\$?; kmodctl rmmod thermal_sim; kmodctl load thermal_sim; echo STALEREAD_OUT=[\$(cat <&3 2>/dev/null)]; echo 99000 >&4 2>/dev/null; echo STALEWRITE_RC=\$?; echo STALE_EMUL=\$(cat $S/emul_temp); exec 3<&- 4>&-; echo STALE_DONE" \
  "kmodctl rmmod thermal_sim; echo RM2_RC=\$?; kmodctl rmmod thermal; echo RMCORE_RC=\$?; echo END_DONE" > /dev/null 2>&1
L="${FFSESSION_OUT}/tests-th1/serial-full.log"
fail=0
check() { if grep -aq -- "$1" "$L"; then echo "ok   $2"; else echo "FAIL $2"; fail=1; fi; }
nocheck() { if grep -aq -- "$1" "$L"; then echo "FAIL $2"; fail=1; else echo "ok   $2"; fi; }
check 'BASE_TYPE=thermal-sim BASE_TEMP=[0-9]' "sim zone reads"
check 'RM1_RC=0' "rmmod thermal_sim"
check 'THLOOP_DONE' "load/unload x$N finished"
check 'READER_DONE' "reader loop ended"
nocheck '^\(LOAD\|UNLOAD\)FAIL' "thermal_sim x$N load/unload clean"
check 'FDLIVE_RC=0' "fd works before the re-registration"
check 'STALEREAD_OUT=\[\]' "stale fd read after re-registration returns nothing"
nocheck 'STALEWRITE_RC=0' "stale fd emul_temp write after re-registration fails"
check 'STALE_EMUL=0' "new zone0 emul_temp untouched by the stale fd"
check 'STALE_DONE' "stale-fd section finished"
check 'RMCORE_RC=[0-9]' "core rmmod answered"
nocheck 'panic\|PANIC\|Data abort\|Oops\|page fault' "no crash"
exit $fail
