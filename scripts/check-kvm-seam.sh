#!/bin/bash
# Seam check for the KVM body (modsplit2 K2): shared core and x86 backend files under kernel/src/kvm reach the
# kernel (sched, mm, ipc, arch_x86_64 services) only through kvm::kenv. aarch64 backend included (K3).
set -u
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
D=kernel/src/kvm
FILES=$(ls $D/*.rs $D/x86/*.rs $D/aarch64/*.rs | grep -v "$D/kenv.rs")
bad=$(grep -nE '(^|[^[:alnum:]_:])(sched|mm|ipc)::|arch_x86_64::[a-z_]+::[a-z_]+\(|arch_x86_64::(svm|timer)::|arch_aarch64::|crate::boot_cmdline|\bsvm::[a-z_]+\(' $FILES | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//' || true)
if [ -n "$bad" ]; then echo "kvm seam: body reaches the kernel outside kvm::kenv"; echo "$bad"; exit 1; fi
echo "kvm seam: OK"
