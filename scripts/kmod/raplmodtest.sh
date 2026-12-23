#!/usr/bin/env bash
# raplmodtest.sh [arch]: intel_rapl powercap provider as a module on the fake MSR backend (lane thermdrv2). Build first:
#   ./scripts/build-all.sh --arch x86_64 --kconfig raplmod
# Boots with rapl.sim=1 (QEMU has no RAPL MSRs): the module autoloads, energy_uj advances, the power limit reads and
# writes as root (a non-root writer is refused), an unload empties /sys/class/powercap and a load brings it back,
# and an unload/load loop (RAPL_N, default 100) runs against a reader of the tree without a failure.
set -uo pipefail
cd "$(cd "$(dirname "$0")/../.." && pwd)"
arch="${1:-x86_64}"; N="${RAPL_N:-100}"
RT=.claude/skills/run-leandros/runtests.py
export FFSESSION_OUT="${FFSESSION_OUT:-/tmp/ffsession-$(basename "$PWD")}"
if ps aux | grep "[b]uild-all.sh" | grep -q "$PWD" >/dev/null; then echo "build-all running in this worktree; wait" >&2; exit 2; fi
img=leandros-limine-$arch.img
for e in target/kmod/$arch/*.elf; do [ -e "$e" ] && [ "$e" -nt "$img" ] && { echo "image $img older than $e; rebuild" >&2; exit 2; }; done
export LEANDROS_RUN_ID="${LEANDROS_RUN_ID:-raplmodtest-$arch-$(basename "$PWD")}"
P=/sys/class/powercap/intel-rapl:0
python3 "$RT" "$arch" rp1 --cmdline "kmod.stage=1 rapl.sim=1" \
  "cat /proc/modules | grep intel_rapl; ls /sys/class/powercap; echo NAME=\$(cat $P/name) E1=\$(cat $P/energy_uj) E2=\$(cat $P/energy_uj) RANGE=\$(cat $P/max_energy_range_uj); echo CORE=\$(cat $P/intel-rapl:0:0/name) LIM=\$(cat $P/constraint_0_power_limit_uw) CN=\$(cat $P/constraint_0_name)" \
  "echo 50000000 > $P/constraint_0_power_limit_uw; echo WRITE_RC=\$?; echo LIM2=\$(cat $P/constraint_0_power_limit_uw); echo 0 > $P/constraint_0_power_limit_uw; echo ZERO_RC=\$?; echo junk > $P/constraint_0_power_limit_uw; echo JUNK_RC=\$?; echo 7 > $P/energy_uj; echo ROWRITE_RC=\$?" \
  "su leandro -c 'echo 40000000 > $P/constraint_0_power_limit_uw'; echo USERWRITE_RC=\$?; su leandro -c 'cat $P/energy_uj'; echo USERENERGY_RC=\$?; su leandro -c 'cat $P/max_energy_range_uj'; echo USERRANGE_RC=\$?; echo LIM3=\$(cat $P/constraint_0_power_limit_uw)" \
  "kmodctl unload intel_rapl; echo UNLOAD_RC=\$?; echo AFTER=[\$(ls /sys/class/powercap)]; kmodctl load intel_rapl; echo RELOAD_RC=\$?; ls /sys/class/powercap; echo E3=\$(cat $P/energy_uj)" \
  "rm -f /tmp/rpstop; (while [ ! -f /tmp/rpstop ]; do cat $P/energy_uj $P/intel-rapl:0:0/energy_uj /sys/class/powercap/*/name >/dev/null 2>&1; ls /sys/class/powercap /sys/class/powercap/intel-rapl:0 >/dev/null 2>&1; done; echo READER_DONE) & for i in \$(seq 1 $N); do kmodctl unload intel_rapl >/dev/null 2>&1 || echo UNLOADFAIL \$i; kmodctl load intel_rapl >/dev/null 2>&1 || echo LOADFAIL \$i; done; touch /tmp/rpstop; sleep 2; echo RPLOOP_DONE; echo FINAL=\$(cat $P/name); echo END_DONE" > /dev/null 2>&1
L="${FFSESSION_OUT}/tests-rp1/serial-full.log"
fail=0
check() { if grep -aq -- "$1" "$L"; then echo "ok   $2"; else echo "FAIL $2"; fail=1; fi; }
nocheck() { if grep -aq -- "$1" "$L"; then echo "FAIL $2"; fail=1; else echo "ok   $2"; fi; }
check 'intel_rapl' "module autoloaded"
check 'NAME=package-0 E1=[0-9]* E2=[0-9]* RANGE=[0-9]' "package domain reads"
check 'CORE=core LIM=[0-9]* CN=long_term' "core sub-domain and constraint"
check 'WRITE_RC=0' "root limit write"
check 'LIM2=50000000' "limit reads back (50 W)"
nocheck 'ZERO_RC=0' "zero limit refused"
nocheck 'JUNK_RC=0' "garbage limit refused"
nocheck 'ROWRITE_RC=0' "energy_uj is read only"
nocheck 'USERWRITE_RC=0' "non-root limit write refused"
check 'USERENERGY_RC=[1-9]' "energy_uj is for root only"
check 'USERRANGE_RC=0' "the other files are for everybody"
check 'LIM3=50000000' "limit unchanged by the refused writer"
check 'UNLOAD_RC=0' "unload"
check 'AFTER=\[\]' "powercap tree empty after unload"
check 'RELOAD_RC=0' "reload"
check 'E3=[0-9]' "energy reads after reload"
check 'RPLOOP_DONE' "unload/load x$N finished"
check 'READER_DONE' "reader loop ended"
nocheck '^\(LOAD\|UNLOAD\)FAIL' "load/unload x$N clean"
check 'FINAL=package-0' "tree present after the loop"
nocheck 'panic\|PANIC\|Data abort\|Oops\|page fault' "no crash"
exit $fail
