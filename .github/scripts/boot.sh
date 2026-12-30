#!/usr/bin/env bash
# boot.sh <x86_64|aarch64>: boots what build-all.sh made with scripts/run-qemu.sh, without a GPU, until init runs.
# A public checkout has no root file system (docs/getting-started/prerequisites.md), so there is no shell to wait
# for: the marker is the line init prints first. A kernel panic before it fails the boot at once.
# x86_64 uses KVM where /dev/kvm can be opened; everything else is emulated (slow: the timeout is longer).
set -euo pipefail
arch="${1:?usage: boot.sh <x86_64|aarch64>}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here/../.."
timeout=180
[[ "$arch" == "$(uname -m)" && -w /dev/kvm ]] || timeout=900
exec "$here/wait-marker.sh" --marker '^Init PID: [0-9]+' --fail 'KERNEL PANIC' --timeout "${BOOT_TIMEOUT:-$timeout}" \
    --log "target/ci-boot-$arch.log" -- scripts/run-qemu.sh "$arch" --no-gpu
