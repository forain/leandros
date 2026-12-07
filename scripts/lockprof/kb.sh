#!/bin/sh
# kb.sh JOBS TAG : guest-side (inside chroot) clean kernel build
J=$1; TAG=$2
export CARGO_HOME=/root/.cargo PATH=/opt/rust/bin:$PATH CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=gcc
rm -rf /build/target-$TAG
cd /build/leandros
KF=$(cat /build/dl/kernel-features)
export KERNEL_CARGO_FLAGS="--offline --features $KF"
T0=$(date +%s)
time ./scripts/selfhost/kernel-cargo.sh /build/leandros /build/target-$TAG x86_64 $J > /build/kb-$TAG.log 2>&1
echo "rc=$? wall=$(( $(date +%s) - T0 ))" >> /build/kb-$TAG.log
tail -2 /build/kb-$TAG.log
