#!/bin/bash
# Seam check for the virtio-gpu facade (modsplit-vg): files migrated to
# `drivers::vgpu` must not name `virtio_gpu::`, and the number of GPU lock
# calls must stay one per original site.
# Migrated so far: drivers/src/drm_device_interface.rs, servers/drm.
set -u
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FILES="drivers/src/drm_device_interface.rs servers/drm/src"
# lock sites in drm_device_interface.rs at VG1a: 22 lock_sync + 10 lock_held
EXPECT_SYNC=22
EXPECT_HELD=10
rc=0
bad=$(grep -rnE "virtio_gpu(::| as )" $FILES | grep -v '^[^:]*:[0-9]*:[[:space:]]*//' || true)
if [ -n "$bad" ]; then echo "seam: code outside the driver names virtio_gpu::"; echo "$bad"; rc=1; fi
sync=$(grep -c 'vgpu::lock_sync()' drivers/src/drm_device_interface.rs)
held=$(grep -c 'vgpu::lock_held()' drivers/src/drm_device_interface.rs)
echo "lock_sync sites: $sync (expect $EXPECT_SYNC)  lock_held sites: $held (expect $EXPECT_HELD)"
[ "$sync" = "$EXPECT_SYNC" ] && [ "$held" = "$EXPECT_HELD" ] || { echo "seam: lock-site count changed"; rc=1; }
[ $rc = 0 ] && echo "seam: OK"
exit $rc
