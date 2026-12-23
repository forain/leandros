#!/bin/bash
# Seam check for the virtio-gpu facade (modsplit-vg): files migrated to
# `drivers::vgpu` must not name the `virtio_gpu` module in code (path use,
# `use crate::virtio_gpu;`, `use crate::{virtio_gpu, ..}`), and the number of
# GPU lock calls must stay one per original site.
# Migrated: drivers/src/drm_device_interface.rs, drivers/src/drm/device.rs,
# drivers/src/framebuffer.rs, drivers/src/kms.rs, kernel/src/{iostat,ktest,main}.rs,
# servers/drm. (Still direct on purpose: vgpu.rs itself, the driver, and
# drm_driver.rs which only carries the "virtio_gpu" identity string.)
set -u
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FILES="drivers/src/drm_device_interface.rs drivers/src/drm/device.rs drivers/src/framebuffer.rs drivers/src/kms.rs kernel/src/iostat.rs kernel/src/ktest.rs kernel/src/main.rs servers/drm/src"
# lock calls (not lines) per file at VG1b
# (case lookups, not associative arrays: build-all runs under bash 3.2 on macOS)
exp_sync() { case "$1" in drivers/src/drm_device_interface.rs) echo 22;; *) echo 0;; esac; }
exp_held() { case "$1" in
  drivers/src/drm_device_interface.rs) echo 10;; drivers/src/drm/device.rs) echo 2;;
  drivers/src/framebuffer.rs) echo 2;; kernel/src/ktest.rs) echo 1;; *) echo 0;; esac; }
rc=0
# VG1c: the driver reaches kernel services only through crate::kenv (driver-local crate::vgpu_abi / edid_len / virtio are fine)
DRV=drivers/src/virtio_gpu.rs
badk=$(grep -nE '(^|[^[:alnum:]_:])(mm|sched|evdev_server|kernel|boot|tty_server)::|(^|[^[:alnum:]_])crate::(pci|irq|snd|drm_device_interface|framebuffer|netdev|firmware|kdiag)\b|^use mm;' $DRV | grep -vE '^[0-9]+:[[:space:]]*//' || true)
if [ -n "$badk" ]; then echo "seam: $DRV reaches the kernel outside crate::kenv"; echo "$badk"; rc=1; fi
bad=$(grep -rnE 'virtio_gpu(::| as )|\bvirtio_gpu\b[;,}]' $FILES | grep -vE '^[^:]*:[0-9]+:[[:space:]]*//' || true)
if [ -n "$bad" ]; then echo "seam: code outside the driver names virtio_gpu"; echo "$bad"; rc=1; fi
# the lock function handed to another one (take_polling) is a site too
count() { { grep -oE "vgpu::$2\b" "$1" || true; } | wc -l; }
for f in $FILES; do
  [ -f "$f" ] || continue
  s=$(count "$f" lock_sync); h=$(count "$f" lock_held)
  es=$(exp_sync "$f"); eh=$(exp_held "$f")
  if [ "$s" != "$es" ] || [ "$h" != "$eh" ]; then
    echo "seam: $f lock calls sync=$s (expect $es) held=$h (expect $eh)"; rc=1
  elif [ "$s" != 0 ] || [ "$h" != 0 ]; then
    echo "$f: lock_sync=$s lock_held=$h"
  fi
done
[ $rc = 0 ] && echo "seam: OK"
exit $rc
