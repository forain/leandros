#!/bin/bash
# Guard for the pure `kvm` crate (modsplit2 K1): it is linked into the kernel and, from K5 on,
# into the kvm module too, so it must stay stateless. Fails on any `static` item (the two
# const-built tables in sysreg.rs carry a `// kvm-static-ok` marker), `static mut`, spin::,
# thread_local!, lazy_static and Once* cells in kvm/src. Atomics are fine as fields of
# caller-owned structs; a static holding one is caught by the static rule.
set -u
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bad=$(grep -rnE '^\s*(pub(\([a-z]+\))?\s+)?static\s|\bstatic\s+mut\b|\bspin::|thread_local!|lazy_static|\bOnce(Cell|Lock)\b' kvm/src \
    | grep -v 'kvm-static-ok' | grep -vE '^[^:]+:[0-9]+:\s*//')
if [ -n "$bad" ]; then
    echo "check-kvm-nostatics: the pure kvm crate must hold no statics (copied into the kernel and the kvm module):"
    echo "$bad"
    exit 1
fi
echo "check-kvm-nostatics: ok"
