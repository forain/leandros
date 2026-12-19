#!/usr/bin/env bash
# acpitztest.sh: acpi_thermal as a module on the test SSDT (lane thermdrv2, x86_64 only). Build first:
#   ./scripts/build-all.sh --arch x86_64 --kconfig thermmod --kconfig acpitzmod
# Needs `iasl`. Boots q35 with tests/acpi/thermal-tz.asl (TZ00 45 C, crit 100 C): the module autoloads (softdep: thermal core),
# thermal_zone0 reads 45000, an unload removes the zone, a load brings it back, then an unload/load loop (ACPITZ_N, default 30).
set -uo pipefail
cd "$(cd "$(dirname "$0")/../.." && pwd)"
N="${ACPITZ_N:-30}"
RT=.claude/skills/run-leandros/runtests.py
export FFSESSION_OUT="${FFSESSION_OUT:-/tmp/ffsession-$(basename "$PWD")}"
if ps aux | grep "[b]uild-all.sh" | grep -q "$PWD" >/dev/null; then echo "build-all running in this worktree; wait" >&2; exit 2; fi
img=leandros-limine-x86_64.img
for e in target/kmod/x86_64/*.elf; do [ -e "$e" ] && [ "$e" -nt "$img" ] && { echo "image $img older than $e; rebuild" >&2; exit 2; }; done
T=$(mktemp -d); cp tests/acpi/thermal-tz.asl "$T/"; (cd "$T" && iasl thermal-tz.asl >/dev/null 2>&1) || { echo "iasl failed" >&2; exit 2; }
export LEANDROS_RUN_ID="${LEANDROS_RUN_ID:-acpitztest-$(basename "$PWD")}"
export LEANDROS_QEMU_EXTRA="-acpitable file=$T/thermal-tz.aml"
Z=/sys/class/thermal/thermal_zone0
python3 "$RT" x86_64 az1 --cmdline "kmod.stage=1" \
  "cat /proc/modules | grep -E 'acpi_thermal|^thermal'; echo T0=\$(cat $Z/type)=\$(cat $Z/temp)" \
  "kmodctl unload acpi_thermal; echo UL_RC=\$?; echo AFTER=[\$(ls /sys/class/thermal)]; kmodctl load acpi_thermal; echo RL_RC=\$?; echo T1=\$(cat $Z/type)=\$(cat $Z/temp)" \
  "for i in \$(seq 1 $N); do kmodctl unload acpi_thermal >/dev/null 2>&1 || echo ULFAIL \$i; kmodctl load acpi_thermal >/dev/null 2>&1 || echo LFAIL \$i; cat $Z/temp >/dev/null 2>&1; done; echo LOOP_DONE; echo T2=\$(cat $Z/type)=\$(cat $Z/temp); echo END_DONE" > /dev/null 2>&1
rm -rf "$T"
L="${FFSESSION_OUT}/tests-az1/serial-full.log"
fail=0
check() { if grep -aq -- "$1" "$L"; then echo "ok   $2"; else echo "FAIL $2"; fail=1; fi; }
nocheck() { if grep -aq -- "$1" "$L"; then echo "FAIL $2"; fail=1; else echo "ok   $2"; fi; }
check 'T0=acpitz=45000' "autoloaded with the core (softdep), zone reads 45 C"
check 'UL_RC=0' "unload"
check 'AFTER=\[\]' "zone gone after unload"
check 'RL_RC=0' "reload"
check 'T1=acpitz=45000' "zone back after reload"
check 'LOOP_DONE' "unload/load x$N finished"
nocheck '^\(UL\|L\)FAIL' "unload/load x$N clean"
check 'T2=acpitz=45000' "zone present after the loop"
nocheck 'panic\|PANIC\|Data abort\|Oops\|page fault' "no crash"
exit $fail
