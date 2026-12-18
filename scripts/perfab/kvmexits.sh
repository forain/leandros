#!/usr/bin/env bash
# kvmexits.sh <qemu-pid> <secs> [vector...]: host-side view of one guest while a workload runs.
#   1. `perf kvm stat` VM exits by reason (the msr row is MSR writes: TSC-deadline re-arms) and MMIO exits by guest address.
#   2. Accept-to-inject delay (kvm:kvm_apic_accept_irq -> next kvm:kvm_inj_virq of the same vector on the same
#      vCPU thread), log2 histogram in us. Give the vector numbers (decimal) of the NVMe MSI-X vectors to keep only
#      those; with none, every vector is summed. The delay is the time an interrupt waits while the guest
#      has interrupts masked (a syscall body, a spin lock) or the vCPU is not running.
# Needs root for tracepoints (uses `sudo -n`). Output goes to stdout; the raw data stays in $KVMEXITS_DIR.
# Divide the exit counts by the I/O count from /proc/nvme (or the bench) for exits per I/O.
set -uo pipefail
PID="${1:?usage: kvmexits.sh <qemu-pid> <secs> [vector...]}"; SECS="${2:?secs}"; shift 2
VECS="$*"
D="${KVMEXITS_DIR:-$(mktemp -d "${TMPDIR:-/tmp}/kvmexits.XXXXXX")}"; mkdir -p "$D"
cmd=$(tr '\0' ' ' < "/proc/$PID/cmdline" 2>/dev/null | cut -c1-80) || { echo "kvmexits: no pid $PID" >&2; exit 1; }
P=(sudo -n perf)
echo "== kvmexits pid $PID ($cmd) ${SECS}s, load $(cut -d' ' -f1-3 /proc/loadavg)"
"${P[@]}" kvm stat record -p "$PID" -o "$D/stat.data" -- sleep "$SECS" >/dev/null 2>&1 &
sp=$!
"${P[@]}" record -q -e kvm:kvm_apic_accept_irq -e kvm:kvm_inj_virq -p "$PID" -o "$D/irq.data" -- sleep "$SECS" >/dev/null 2>&1 &
ip=$!
wait $sp $ip
echo "== vmexit by reason (msr = MSR writes such as the TSC deadline timer)"
"${P[@]}" kvm -i "$D/stat.data" stat report --event=vmexit 2>&1 | grep -v '^$' | sed -n '2,12p' | cut -c1-110
echo "== mmio exits by guest physical address"
"${P[@]}" kvm -i "$D/stat.data" stat report --event=mmio 2>&1 | grep -v '^$' | sed -n '2,10p' | cut -c1-110
echo "== accept-to-inject delay, us (first pending accept to the inject, log2 buckets; vectors: ${VECS:-all})"
"${P[@]}" script -i "$D/irq.data" 2>/dev/null | VECS="$VECS" python3 -I -c '
import os, re, sys
want = set(int(v) for v in os.environ.get("VECS", "").split())
acc, hist, n = {}, {}, 0
for ln in sys.stdin:
    m = re.match(r"^\s*(.*?)\s+(\d+)\s+\[\d+\]\s+([\d.]+):\s+(\S+):\s*(.*)", ln)
    if not m: continue
    comm, t, ev, rest = m.group(1), float(m.group(3)), m.group(4), m.group(5)
    if ev.endswith("accept_irq"):
        v = re.search(r"apicid (\d+) vec (\d+)", rest)
        if v: acc.setdefault((int(v.group(1)), int(v.group(2))), []).append(t)
    elif ev.endswith("inj_virq"):
        v = re.search(r"IRQ (0x[0-9a-fA-F]+)", rest); c = re.search(r"CPU (\d+)/KVM", comm)
        if not (v and c): continue
        key = (int(c.group(1)), int(v.group(1), 16)); q = acc.get(key)
        if q:
            us = max(0, (t - q[0]) * 1e6); del q[:]; b = int(us).bit_length()
            if not want or key[1] in want: hist[b] = hist.get(b, 0) + 1; n += 1
tot = 0
for b in sorted(hist):
    tot += hist[b]
    print("  %9s us %7d  cum %5.1f%%" % (("<1" if b == 0 else "%d-%d" % (1 << (b - 1), (1 << b) - 1)), hist[b], 100.0 * tot / n))
print("  total", n)
'
echo "raw data: $D"
