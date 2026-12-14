//! kapi exports for the virtio-gpu module (modsplit-vg VG2). Real bodies only with CONFIG_VIRTIO_GPU=m
//! (`mod-virtio-gpu`); every other config answers -19 / 0 / null like a kernel that never heard of it.
//! The module `virtio_gpu` registers its `KVirtioGpuOps` once (`RegKind::VIRTIO_GPU`, permanent: DRM objects
//! hold resource ids and blob mappings, the console FB is device memory, IRQs are not unwound).
//! The IRQ/atomic-pool/lockwatch calls are read-only or per-call and carry no owner; under any other config
//! they are stubs (no new code in a kernel that has the driver built in).
use super::*;
use crate::kmod::{gate, registry};

#[cfg(feature = "mod-virtio-gpu")]
const VG_MODULE: &str = "virtio_gpu";

#[cfg(feature = "mod-virtio-gpu")]
fn is_vg(owner: KmodId) -> bool {
    let name = registry::name_of(gate::owner(owner));
    crate::kmod::name_str(&name) == VG_MODULE
}

/// Hand over the ops table. Returns the kernel-owned `VgShared` (the four hot atomics) or null:
/// not the module `virtio_gpu`, short/bad table, already registered, or CONFIG_VIRTIO_GPU is not =m.
/// Re-runs KMS detection and signals a DRM hotplug once the table is live. Task context.
#[cfg(feature = "mod-virtio-gpu")]
#[no_mangle]
pub extern "C" fn kapi_vgpu_register(owner: KmodId, ops: *const u8, size: usize) -> *const drivers::vgpu_abi::VgShared {
    use drivers::vgpu_abi::*;
    if ops.is_null() || !is_vg(owner) || size < core::mem::size_of::<KVirtioGpuOps>() { return core::ptr::null(); }
    let t: &'static KVirtioGpuOps = unsafe { &*(ops as *const KVirtioGpuOps) };
    if t.version != KVIRTIO_GPU_ABI_VERSION || (t.guard_size as usize) > GUARD_BUF_SIZE { return core::ptr::null(); }
    if !drivers::vgpu::register_ops(t) { return core::ptr::null(); }
    registry::note_registration(gate::owner(owner), RegKind::VIRTIO_GPU, 0);
    if drivers::kms::init_kms().is_ok() {
        drivers::drm::device::get_drm_device().lock().kms_integration = true;
    }
    evdev_server::hp_drm_change(0);
    &drivers::vgpu_shared::SHARED
}

#[cfg(not(feature = "mod-virtio-gpu"))]
#[no_mangle]
pub extern "C" fn kapi_vgpu_register(_owner: KmodId, _ops: *const u8, _size: usize) -> *const u8 { core::ptr::null() }

/// The fence-event hook the DRM layer installed (retries a parked fence wait); true if none.
#[cfg(feature = "mod-virtio-gpu")]
#[no_mangle]
pub extern "C" fn kapi_vgpu_fence_event() -> bool { drivers::vgpu::fence_event_fire() }

#[cfg(not(feature = "mod-virtio-gpu"))]
#[no_mangle]
pub extern "C" fn kapi_vgpu_fence_event() -> bool { true }

/// Attach a console framebuffer the module programmed (aarch64 has no bootloader FB). 0, -1 not the
/// module `virtio_gpu`, -19 unless CONFIG_VIRTIO_GPU=m.
#[cfg(feature = "mod-virtio-gpu")]
#[no_mangle]
pub extern "C" fn kapi_console_fb_attach(owner: KmodId, phys: u64, virt: usize, width: u32, height: u32, pitch: u32) -> i32 {
    if !is_vg(owner) { return -1; }
    crate::console_attach_fb(phys, virt, width, height, pitch);
    0
}

#[cfg(not(feature = "mod-virtio-gpu"))]
#[no_mangle]
pub extern "C" fn kapi_console_fb_attach(_owner: KmodId, _phys: u64, _virt: usize, _width: u32, _height: u32, _pitch: u32) -> i32 { -19 }

// ── interrupt vectors / MSI message / shared-line dispatch ───────────────────

/// Allocate an IDT vector (x86_64); -1 when none is free.
#[no_mangle]
pub extern "C" fn kapi_irq_alloc_vector() -> i32 { if !cfg!(feature = "mod-virtio-gpu") { return -1; } drivers::irq::alloc_vector().map_or(-1, |v| v as i32) }

#[no_mangle]
pub extern "C" fn kapi_irq_free_vector(v: u32) { if !cfg!(feature = "mod-virtio-gpu") { return ; } if v < 256 { drivers::irq::free_vector(v as u8) } }

/// MSI address/data for `vector` (x86) into `*addr`/`*data`; false when there is none.
#[no_mangle]
pub extern "C" fn kapi_irq_msi_message(vector: u32, addr: *mut u64, data: *mut u32) -> bool { if !cfg!(feature = "mod-virtio-gpu") { return false; }
    if vector > 255 || addr.is_null() || data.is_null() { return false; }
    match drivers::irq::msi_message(vector as u8) {
        Some((a, d)) => { unsafe { *addr = a; *data = d; } true }
        None => false,
    }
}

#[no_mangle]
pub extern "C" fn kapi_irq_line_masked(id: u32) -> bool { if !cfg!(feature = "mod-virtio-gpu") { return false; } drivers::irq::line_masked(id) }

/// Run every handler on GIC line `id` (a shared INTx line); true when one claimed it.
#[no_mangle]
pub extern "C" fn kapi_irq_dispatch_line(id: u32) -> bool { if !cfg!(feature = "mod-virtio-gpu") { return false; } drivers::irq::dispatch_line(id) }

/// Attach `handler` to a vector from `kapi_irq_alloc_vector` (x86_64). Returns the key (the vector) or -errno.
#[no_mangle]
pub extern "C" fn kapi_irq_request_vector(owner: KmodId, vector: u32, handler: KIrqHandler, ctx: usize) -> i64 { if !cfg!(feature = "mod-virtio-gpu") { return -19; }
    if vector > 255 { return -22; }
    let (hf, hc) = match crate::kmod::lower::wrap_irq(owner, handler, ctx) { Some(x) => x, None => return -19 };
    match drivers::irq::request_irq(drivers::irq::IrqSource::Vector(vector as u8), hf, hc) {
        Ok(h) => {
            crate::kmod::lower::hold_irq(owner, vector as u64, h);
            crate::kmod::registry::note_registration(owner, RegKind::IRQ, vector as u64);
            vector as i64
        }
        Err(e) => irq_errno(e),
    }
}

/// `atomic_pool::owns` (alloc and free are `kapi_atomic_alloc` / `kapi_atomic_free`).
#[no_mangle]
pub extern "C" fn kapi_atomic_owns(p: *const u8) -> bool { if !cfg!(feature = "mod-virtio-gpu") { return false; } !p.is_null() && mm::atomic_pool::owns(p as *mut u8) }

// ── lockwatch accounting for the module's L_VIRTIO_GPU mutex ─────────────────

/// Lock `id` was just taken on this CPU (sets the holder line, counts the acquisition).
#[no_mangle]
pub extern "C" fn kapi_lockwatch_note_hold(id: u32) { if !cfg!(feature = "mod-virtio-gpu") { return ; } if (id as usize) < sched::lockwatch::N_LOCKS { sched::lockwatch::ext_acquired(id as u8) } }
/// Lock `id` was contended for `wait_ns`.
#[no_mangle]
pub extern "C" fn kapi_lockwatch_note_wait(id: u32, wait_ns: u64) { if !cfg!(feature = "mod-virtio-gpu") { return ; } if (id as usize) < sched::lockwatch::N_LOCKS { sched::lockwatch::ext_contended(id as u8, wait_ns) } }
/// Lock `id` is being released (clears the holder line).
#[no_mangle]
pub extern "C" fn kapi_lockwatch_note_release(id: u32) { if !cfg!(feature = "mod-virtio-gpu") { return ; } if (id as usize) < sched::lockwatch::N_LOCKS { sched::lockwatch::ext_released(id as u8) } }
/// `L_VIRTIO_GPU`'s id.
#[no_mangle]
pub extern "C" fn kapi_lockwatch_vgpu_id() -> u32 { if !cfg!(feature = "mod-virtio-gpu") { return 0; } sched::lockwatch::L_VIRTIO_GPU as u32 }

/// Does this CPU hold the lock `id`? (`framebuffer::gpu_held_here` stays kernel-side; offered for symmetry.)
#[no_mangle]
pub extern "C" fn kapi_lockwatch_held_here(id: u32) -> bool { if !cfg!(feature = "mod-virtio-gpu") { return false; }
    (id as usize) < sched::lockwatch::N_LOCKS && sched::lockwatch::holder(id as u8) == Some(unsafe { sched::cpu_id() })
}
