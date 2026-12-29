//! kapi exports for the virtio-gpu module (modsplit-vg VG2). Real bodies only with CONFIG_VIRTIO_GPU=m
//! (`mod-virtio-gpu`); every other config answers -19 / 0 / null like a kernel that never heard of it.
//! The module `virtio_gpu` registers its `KVirtioGpuOps` once (`RegKind::VIRTIO_GPU`, permanent: DRM objects
//! hold resource ids and blob mappings, the console FB is device memory, IRQs are not unwound).
//! The IRQ/atomic-pool calls are read-only or per-call and carry no owner (irq/lockwatch ones check it); under any other config
//! they are stubs (no new code in a kernel that has the driver built in).
use super::*;
#[cfg(feature = "mod-virtio-gpu")]
use crate::kmod::{gate, registry};

#[cfg(feature = "mod-virtio-gpu")]
const VG_MODULE: &str = "virtio_gpu";

/// Owner cache: `name_of` takes the registry lock, which IRQ/tick context (fence IRQ, lockwatch notes) must not.
#[cfg(feature = "mod-virtio-gpu")]
static VG_CACHE: registry::OwnerCache = registry::OwnerCache::new(VG_MODULE);

/// Lock-free; true only after `vg_bind` succeeded (the module's first kapi, `kapi_vgpu_shared`).
#[cfg(feature = "mod-virtio-gpu")]
fn is_vg(owner: KmodId) -> bool { VG_CACHE.is(owner) }
#[cfg(not(feature = "mod-virtio-gpu"))]
fn is_vg(_owner: KmodId) -> bool { false }

/// Process-context check that also binds the cache (shared / register).
#[cfg(feature = "mod-virtio-gpu")]
fn vg_bind(owner: KmodId) -> bool { VG_CACHE.bind(owner) }

pub(super) fn unbind_owner(_id: KmodId) {
    #[cfg(feature = "mod-virtio-gpu")]
    VG_CACHE.unbind(_id);
}

/// IDT vectors the module obtained through `kapi_irq_alloc_vector` (256 bits). It may only attach a handler
/// to, read the MSI message of, and free vectors it allocated itself: never the timer / IPI / device vectors.
static VG_VECS: [core::sync::atomic::AtomicU64; 4] = [const { core::sync::atomic::AtomicU64::new(0) }; 4];
fn vec_owned(v: u32) -> bool { v < 256 && VG_VECS[(v >> 6) as usize].load(core::sync::atomic::Ordering::Acquire) & (1u64 << (v & 63)) != 0 }
fn vec_set(v: u32) { if v >= 256 { return; } VG_VECS[(v >> 6) as usize].fetch_or(1u64 << (v & 63), core::sync::atomic::Ordering::AcqRel); }
fn vec_clear(v: u32) -> bool { if v >= 256 { return false; } VG_VECS[(v >> 6) as usize].fetch_and(!(1u64 << (v & 63)), core::sync::atomic::Ordering::AcqRel) & (1u64 << (v & 63)) != 0 }

/// The kernel-owned `VgShared` (the four hot atomics), or null (not the module `virtio_gpu`, or CONFIG_VIRTIO_GPU is
/// not =m). The module calls this BEFORE `kapi_vgpu_register`, so its pointer is stored before the table goes live
/// (the 100 Hz tick may enter the module the moment the table is published).
#[cfg(feature = "mod-virtio-gpu")]
#[no_mangle]
pub extern "C" fn kapi_vgpu_shared(owner: KmodId) -> *const drivers::vgpu_abi::VgShared {
    if !vg_bind(owner) { return core::ptr::null(); }
    &drivers::vgpu_shared::SHARED
}

#[cfg(not(feature = "mod-virtio-gpu"))]
#[no_mangle]
pub extern "C" fn kapi_vgpu_shared(_owner: KmodId) -> *const u8 { core::ptr::null() }

/// Hand over the ops table. Returns the kernel-owned `VgShared` (same as `kapi_vgpu_shared`) or null:
/// not the module `virtio_gpu`, short/bad table (any null entry, `size` fields that disagree), already
/// registered, or CONFIG_VIRTIO_GPU is not =m (a built-in driver owns the device; the module must not
/// probe it). The module registers BEFORE it probes or resets the device; once the device is up it calls
/// `kapi_vgpu_ready`. Task context.
/// The table is never withdrawn, so the module's `init` must not fail after this call. If it does, the loader keeps the
/// module's pages (`release_one` refuses VIRTIO_GPU): the module is Failed, its table still answers, and no retry is possible.
#[cfg(feature = "mod-virtio-gpu")]
#[no_mangle]
pub extern "C" fn kapi_vgpu_register(owner: KmodId, ops: *const u8, size: usize) -> *const drivers::vgpu_abi::VgShared {
    use drivers::vgpu_abi::*;
    let want = core::mem::size_of::<KVirtioGpuOps>();
    if ops.is_null() || !vg_bind(owner) || size < want || (ops as usize) % core::mem::align_of::<KVirtioGpuOps>() != 0 { return core::ptr::null(); }
    // Header first, as raw words: a fn-pointer field must not be formed from null.
    let hdr = ops as *const u32;
    let (t_size, t_ver, t_guard) = unsafe { (*hdr, *hdr.add(1), *hdr.add(2)) };
    if t_size as usize != want || t_ver != KVIRTIO_GPU_ABI_VERSION || (t_guard as usize) > GUARD_BUF_SIZE { return core::ptr::null(); }
    const _: () = assert!(core::mem::offset_of!(KVirtioGpuOps, lock) == 2 * core::mem::size_of::<usize>() && core::mem::size_of::<usize>() == 8);
    // Every entry after the 16-byte header is a function pointer: none may be null.
    let words = ops as *const usize;
    for i in 2..want / core::mem::size_of::<usize>() {
        if unsafe { *words.add(i) } == 0 { return core::ptr::null(); }
    }
    let t: &'static KVirtioGpuOps = unsafe { &*(ops as *const KVirtioGpuOps) };
    let id = gate::owner(owner);
    if !drivers::vgpu::register_ops(id.0, t) { return core::ptr::null(); }
    registry::note_registration(id, RegKind::VIRTIO_GPU, 0);
    &drivers::vgpu_shared::SHARED
}

/// The module probed the device and (on x86) bound the console: re-run KMS detection (console_bind through the
/// table) and signal a DRM hotplug. 0, -1 not the module, -19 unless CONFIG_VIRTIO_GPU=m, -16 no table.
#[cfg(feature = "mod-virtio-gpu")]
#[no_mangle]
pub extern "C" fn kapi_vgpu_ready(owner: KmodId) -> i32 {
    if !is_vg(owner) { return -1; }
    if !drivers::vgpu::registered() { return -16; }
    if drivers::kms::init_kms().is_ok() {
        drivers::drm::device::get_drm_device().lock().kms_integration = true;
    }
    evdev_server::hp_drm_change(0);
    0
}

#[cfg(not(feature = "mod-virtio-gpu"))]
#[no_mangle]
pub extern "C" fn kapi_vgpu_ready(_owner: KmodId) -> i32 { -19 }

/// The framebuffer the kernel console currently draws on (`framebuffer::get_hardware_fb_info`): after an
/// attach this is the module's RAM surface, unlike `kapi_boot_fb` (the bootloader's). False when none.
#[no_mangle]
pub extern "C" fn kapi_console_fb_info(out: *mut kmod_abi::KBootFb) -> bool {
    if !cfg!(feature = "mod-virtio-gpu") || out.is_null() { return false; }
    match drivers::framebuffer::get_hardware_fb_info() {
        Some((phys, width, height, pitch)) => { unsafe { *out = kmod_abi::KBootFb { phys, width, height, pitch, _pad: 0 }; } true }
        None => false,
    }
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

/// Allocate an IDT vector (x86_64) for the module; -1 when none is free or the caller is not the module.
#[no_mangle]
pub extern "C" fn kapi_irq_alloc_vector(owner: KmodId) -> i32 {
    if !is_vg(owner) { return -1; }
    match drivers::irq::alloc_vector() { Some(v) => { vec_set(v as u32); v as i32 } None => -1 }
}

/// Give back a vector this module allocated; anything else is ignored.
#[no_mangle]
pub extern "C" fn kapi_irq_free_vector(owner: KmodId, v: u32) {
    if !is_vg(owner) || !vec_clear(v) { return; }
    drivers::irq::free_vector(v as u8)
}

/// MSI address/data for a vector the module allocated into `*addr`/`*data`; false otherwise.
#[no_mangle]
pub extern "C" fn kapi_irq_msi_message(owner: KmodId, vector: u32, addr: *mut u64, data: *mut u32) -> bool {
    if !is_vg(owner) || !vec_owned(vector) || addr.is_null() || data.is_null() { return false; }
    match drivers::irq::msi_message(vector as u8) {
        Some((a, d)) => { unsafe { *addr = a; *data = d; } true }
        None => false,
    }
}

#[no_mangle]
pub extern "C" fn kapi_irq_line_masked(id: u32) -> bool { if !cfg!(feature = "mod-virtio-gpu") { return false; } drivers::irq::line_masked(id) }

/// Run every handler on GIC line `id` (a shared INTx line); true when one claimed it. Module only.
#[no_mangle]
pub extern "C" fn kapi_irq_dispatch_line(owner: KmodId, id: u32) -> bool { if !is_vg(owner) { return false; } drivers::irq::dispatch_line(id) }

/// Attach `handler` to a vector from `kapi_irq_alloc_vector`. Returns the key (the vector) or -errno.
#[no_mangle]
pub extern "C" fn kapi_irq_request_vector(owner: KmodId, vector: u32, handler: KIrqHandler, ctx: usize) -> i64 {
    if !is_vg(owner) { return -19; }
    if !vec_owned(vector) { return -22; }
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

/// Lock `id` (only `L_VIRTIO_GPU` is accepted) was just taken on this CPU (sets the holder line, counts the acquisition).
#[no_mangle]
pub extern "C" fn kapi_lockwatch_note_hold(owner: KmodId, id: u32) { if !is_vg(owner) { return; } if id == sched::lockwatch::L_VIRTIO_GPU as u32 { sched::lockwatch::ext_acquired(id as u8) } }
/// Lock `id` was contended for `wait_ns`.
#[no_mangle]
pub extern "C" fn kapi_lockwatch_note_wait(owner: KmodId, id: u32, wait_ns: u64) { if !is_vg(owner) { return; } if id == sched::lockwatch::L_VIRTIO_GPU as u32 { sched::lockwatch::ext_contended(id as u8, wait_ns) } }
/// Lock `id` is being released (clears the holder line).
#[no_mangle]
pub extern "C" fn kapi_lockwatch_note_release(owner: KmodId, id: u32) { if !is_vg(owner) { return; } if id == sched::lockwatch::L_VIRTIO_GPU as u32 { sched::lockwatch::ext_released(id as u8) } }
/// `L_VIRTIO_GPU`'s id.
#[no_mangle]
pub extern "C" fn kapi_lockwatch_vgpu_id() -> u32 { if !cfg!(feature = "mod-virtio-gpu") { return 0; } sched::lockwatch::L_VIRTIO_GPU as u32 }

/// Does this CPU hold the lock `id`? (`framebuffer::gpu_held_here` stays kernel-side; offered for symmetry.)
#[no_mangle]
pub extern "C" fn kapi_lockwatch_held_here(id: u32) -> bool { if !cfg!(feature = "mod-virtio-gpu") { return false; }
    id == sched::lockwatch::L_VIRTIO_GPU as u32 && sched::lockwatch::holder(id as u8) == Some(unsafe { sched::cpu_id() })
}

// ── scheduler facts the module's control-queue wait needs ────────────────────

/// Timer ticks since boot (the park deadline of a control-queue wait).
#[no_mangle]
pub extern "C" fn kapi_sched_ticks() -> u64 { sched::ticks() }
/// True in interrupt context (the atomic-pool class decision in the module's page allocator).
#[no_mangle]
pub extern "C" fn kapi_in_interrupt() -> bool { sched::irqctx::in_interrupt() }
/// Answer a pending TLB-shootdown request. A module spin lock that can be contended with interrupts masked
/// calls this in its wait loop (the kernel's `TrackedMutex` does the same), so a holder waiting on this CPU's
/// acknowledgement is not deadlocked against it.
#[no_mangle]
pub extern "C" fn kapi_tlb_service_pending() { mm::paging::tlb_service_pending() }
