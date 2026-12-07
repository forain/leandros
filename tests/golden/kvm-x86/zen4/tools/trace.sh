#!/bin/bash
# trace.sh <name> <accel> [machine] [cpu]  : run q.sh and capture kvm tracepoints of only our QEMU
DUR=${DUR:-40}; export DUR; S=${GOLD_WORK:-/tmp/svmgold}; n=$1; shift
$S/q.sh $n "$@" >/dev/null 2>&1 &
sleep 4
pids=$(pgrep -f "^qemu-system-x86_64.*vars-$n.fd" | head -1)
tids=$(ls /proc/$pids/task 2>/dev/null | tr '\n' ' ')
echo "qemu pid $pids tids $tids" >&2
sudo sh -c "cd /sys/kernel/tracing; echo 0 > tracing_on; echo > trace; for t in $tids; do echo \$t >> set_event_pid; done; echo event-fork > trace_options;
 for e in kvm_exit kvm_mmio kvm_pio kvm_msr kvm_emulate_insn kvm_cpuid; do echo 1 > events/kvm/\$e/enable; done; echo 1 > tracing_on"
sudo sh -c "timeout $((DUR-6)) cat /sys/kernel/tracing/trace_pipe > $S/trace-$n.txt" 
sudo sh -c "cd /sys/kernel/tracing; echo 0 > tracing_on; for e in kvm_exit kvm_mmio kvm_pio kvm_msr kvm_emulate_insn kvm_cpuid; do echo 0 > events/kvm/\$e/enable; done; echo > set_event_pid; echo noevent-fork > trace_options; echo > trace"
wait
