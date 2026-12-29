//! `drivers::vgpu` for CONFIG_VIRTIO_GPU=m / =n (modsplit-vg VG2): the same facade API as `vgpu.rs`, but every
//! call goes through the `KVirtioGpuOps` table the virtio-gpu module registers (`kapi_vgpu_register`). Until
//! registered (and under =n, where nothing ever registers) every entry answers as a kernel without the driver:
//! no device, no fence ever issued, zero statistics.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU64, AtomicUsize, Ordering};

pub use crate::vgpu_abi::*;

static OPS: AtomicPtr<KVirtioGpuOps> = AtomicPtr::new(core::ptr::null_mut());

/// The registered table, if any.
#[inline]
fn ops() -> Option<&'static KVirtioGpuOps> {
    let p = OPS.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// Generation of the module behind the table (0 = none yet).
static OWNER: AtomicU16 = AtomicU16::new(0);

/// Install the table of module generation `owner` (the kapi layer checked size/version). False if one is installed.
/// The owner is stored first: the 100 Hz tick may enter the module as soon as the table is visible.
pub fn register_ops(owner: u16, t: &'static KVirtioGpuOps) -> bool {
    if owner == 0 || OWNER.compare_exchange(0, owner, Ordering::AcqRel, Ordering::Acquire).is_err() { return false; }
    OPS.store(t as *const _ as *mut _, Ordering::Release);
    true
}
/// Generation of the registered module (0 = none). Its table is never withdrawn.
pub fn owner_gen() -> u16 { OWNER.load(Ordering::Acquire) }

/// The thread runs code of the virtio-gpu module while this lives, as `Gate::call` does it for callbacks. The table
/// is also called from inside other modules (a line printed by one ends in a console flush): without this the
/// kernel takes the driver's calls (lock notes, vectors, pages) for calls of that other module and refuses them.
/// No activation count: the table is permanent, so there is no unload to hold off.
struct InModule { gen: u16, depth: u32 }
impl InModule {
    #[inline]
    fn enter() -> Self {
        use ::sched::{irqctx, kmodgen};
        let prev = InModule { gen: kmodgen::get(), depth: kmodgen::entered_depth() };
        kmodgen::set_entered_depth(irqctx::irq_depth());
        kmodgen::set(OWNER.load(Ordering::Relaxed));
        prev
    }
}
impl Drop for InModule {
    #[inline]
    fn drop(&mut self) {
        ::sched::kmodgen::set(self.gen);
        ::sched::kmodgen::set_entered_depth(self.depth);
    }
}
pub fn registered() -> bool { !OPS.load(Ordering::Acquire).is_null() }

// ---- fence-event hook: kept kernel-side; the module's ISR reaches it through `kapi_vgpu_fence_event` ----

static FENCE_HOOK: AtomicUsize = AtomicUsize::new(0);
pub fn set_fence_event_hook(f: fn() -> bool) { FENCE_HOOK.store(f as usize, Ordering::Release); }
/// Run the hook the DRM layer installed; true if none (nothing to retry).
pub fn fence_event_fire() -> bool {
    let p = FENCE_HOOK.load(Ordering::Acquire);
    if p == 0 { return true; }
    let f: fn() -> bool = unsafe { core::mem::transmute(p) };
    f()
}

// ---- guards ----

trait GBuf {
    fn gops(&self) -> &'static KVirtioGpuOps;
    fn gbuf(&self) -> *mut GuardBuf;
}

/// `lock_gpu()` equivalent: the lock is dropped across host round trips.
pub struct SyncGuard { ops: &'static KVirtioGpuOps, buf: UnsafeCell<GuardBuf> }

/// `VIRTIO_GPU.lock()` equivalent: held across waits. May hold no device.
pub struct HeldGuard { ops: Option<&'static KVirtioGpuOps>, buf: UnsafeCell<GuardBuf> }

/// The device behind a `HeldGuard`.
pub struct HeldDev<'a> { ops: &'static KVirtioGpuOps, buf: *mut GuardBuf, _p: PhantomData<&'a mut HeldGuard> }

impl GBuf for SyncGuard {
    fn gops(&self) -> &'static KVirtioGpuOps { self.ops }
    fn gbuf(&self) -> *mut GuardBuf { self.buf.get() }
}
impl GBuf for HeldDev<'_> {
    fn gops(&self) -> &'static KVirtioGpuOps { self.ops }
    fn gbuf(&self) -> *mut GuardBuf { self.buf }
}
impl Drop for SyncGuard { fn drop(&mut self) { let _in = InModule::enter(); (self.ops.unlock)(self.buf.get()) } }
impl Drop for HeldGuard {
    fn drop(&mut self) { if let Some(o) = self.ops { let _in = InModule::enter(); (o.unlock)(self.buf.get()) } }
}

#[inline]
#[track_caller]
pub fn lock_sync() -> Option<SyncGuard> {
    let ops = ops()?;
    let g = SyncGuard { ops, buf: UnsafeCell::new([0; 4]) };
    let _in = InModule::enter();
    if (ops.lock)(LOCK_SYNC, g.buf.get()) { Some(g) } else { core::mem::forget(g); None }
}

#[inline]
#[track_caller]
pub fn lock_held() -> HeldGuard {
    let Some(ops) = ops() else { return HeldGuard { ops: None, buf: UnsafeCell::new([0; 4]) } };
    let mut g = HeldGuard { ops: Some(ops), buf: UnsafeCell::new([0; 4]) };
    let _in = InModule::enter();
    if !(ops.lock)(LOCK_HELD, g.buf.get()) { g.ops = None; }
    g
}

/// `lock_held()` that never blocks (panic path): `None` when the lock is busy or there is no device.
#[inline]
pub fn try_lock_held() -> Option<HeldGuard> {
    let ops = ops()?;
    let g = HeldGuard { ops: Some(ops), buf: UnsafeCell::new([0; 4]) };
    let _in = InModule::enter();
    if (ops.lock)(LOCK_HELD_TRY, g.buf.get()) { Some(g) } else { core::mem::forget(g); None }
}

impl HeldGuard {
    #[inline]
    pub fn dev(&mut self) -> Option<HeldDev<'_>> {
        Some(HeldDev { ops: self.ops?, buf: self.buf.get(), _p: PhantomData })
    }
}

macro_rules! both {
    (ref: $( fn $name:ident(&self $(, $a:ident : $t:ty)*) -> $r:ty |$o:ident, $b:ident| $body:block )*) => {
        impl SyncGuard { $(
            #[inline]
            pub fn $name(&self $(, $a: $t)*) -> $r { let ($o, $b) = (self.gops(), self.gbuf()); let _in = InModule::enter(); $body }
        )* }
        impl HeldDev<'_> { $(
            #[inline]
            pub fn $name(&self $(, $a: $t)*) -> $r { let ($o, $b) = (self.gops(), self.gbuf()); let _in = InModule::enter(); $body }
        )* }
    };
    (mut: $( fn $name:ident(&mut self $(, $a:ident : $t:ty)*) -> $r:ty |$o:ident, $b:ident| $body:block )*) => {
        impl SyncGuard { $(
            #[inline]
            pub fn $name(&mut self $(, $a: $t)*) -> $r { let ($o, $b) = (self.gops(), self.gbuf()); let _in = InModule::enter(); $body }
        )* }
        impl HeldDev<'_> { $(
            #[inline]
            pub fn $name(&mut self $(, $a: $t)*) -> $r { let ($o, $b) = (self.gops(), self.gbuf()); let _in = InModule::enter(); $body }
        )* }
    };
}

fn submit_result(rc: i32, fence: u64) -> Result<u64, Submit3dErr> {
    match rc {
        0 => Ok(fence),
        SUBMIT_BUSY => Err(Submit3dErr::Busy),
        SUBMIT_BADRING => Err(Submit3dErr::BadRing),
        SUBMIT_CANCELED => Err(Submit3dErr::Canceled),
        _ => Err(Submit3dErr::Other),
    }
}

both! {
    ref:
    fn has_feature(&self, bit: u32) -> bool |o, b| { (o.has_feature)(b, bit) }
    fn shared_mem_region(&self) -> Option<SharedMemRegion> |o, b| {
        let mut r = SharedMemRegion::default();
        if (o.shared_mem_region)(b, &mut r) { Some(r) } else { None }
    }
    fn current_scanout(&self) -> u32 |o, b| { (o.current_scanout)(b) }
    fn scanout_configured(&self) -> bool |o, b| { (o.scanout_configured)(b) }
    fn num_capsets(&self) -> u32 |o, b| { (o.num_capsets)(b) }
    fn inflight_census(&self) -> (u32, u32) |o, b| { let mut r = [0u32; 2]; (o.inflight_census)(b, &mut r); (r[0], r[1]) }
}
both! {
    mut:
    fn alloc_resource_id(&mut self) -> u32 |o, b| { (o.alloc_resource_id)(b) }
    fn flush(&mut self, resource_id: u32, x: u32, y: u32, width: u32, height: u32) -> bool |o, b| { (o.flush)(b, resource_id, x, y, width, height) }
    fn resource_flush(&mut self, resource_id: u32, x: u32, y: u32, width: u32, height: u32) -> bool |o, b| { (o.resource_flush)(b, resource_id, x, y, width, height) }
    fn ctx_attach_resource(&mut self, ctx_id: u32, resource_id: u32) -> bool |o, b| { (o.ctx_attach_resource)(b, ctx_id, resource_id) }
    fn ctx_detach_resource(&mut self, ctx_id: u32, resource_id: u32) -> bool |o, b| { (o.ctx_detach_resource)(b, ctx_id, resource_id) }
    fn set_scanout(&mut self, resource_id: u32, width: u32, height: u32) -> bool |o, b| { (o.set_scanout)(b, resource_id, width, height) }
    fn set_scanout_resource(&mut self, resource_id: u32, width: u32, height: u32) -> bool |o, b| { (o.set_scanout_resource)(b, resource_id, width, height) }
    fn set_scanout_blob(&mut self, resource_id: u32, width: u32, height: u32, format: u32, stride: u32, offset: u32) -> bool |o, b| { (o.set_scanout_blob)(b, resource_id, width, height, format, stride, offset) }
    fn disable_scanout(&mut self) -> bool |o, b| { (o.disable_scanout)(b) }
    fn submit_3d(&mut self, ctx_id: u32, cmds: &[u8], ring_idx: Option<u8>) -> Result<u64, Submit3dErr> |o, b| {
        let mut f = 0u64;
        let rc = (o.submit_3d)(b, ctx_id, cmds.as_ptr(), cmds.len(), ring_idx.map_or(-1, |r| r as i32), &mut f);
        submit_result(rc, f)
    }
    fn transfer_3d(&mut self, to_host: bool, ctx_id: u32, resource_id: u32, bx: [u32; 6], offset: u64, level: u32, stride: u32, layer_stride: u32) -> Result<u64, ()> |o, b| {
        let mut f = 0u64;
        if (o.transfer_3d)(b, to_host, ctx_id, resource_id, &bx, offset, level, stride, layer_stride, &mut f) == 0 { Ok(f) } else { Err(()) }
    }
    fn fence_retired_now(&mut self, id: u64) -> bool |o, b| { (o.fence_retired_now)(b, id) }
    fn ctx_fences_outstanding_now(&mut self, ctx_id: u32) -> usize |o, b| { (o.ctx_fences_outstanding_now)(b, ctx_id) }
    fn create_resource_2d(&mut self, resource_id: u32, width: u32, height: u32) -> bool |o, b| { (o.create_resource_2d)(b, resource_id, width, height) }
    fn create_resource_3d_full(&mut self, resource_id: u32, target: u32, format: u32, bind: u32, width: u32, height: u32, depth: u32, array_size: u32, last_level: u32, nr_samples: u32, flags: u32) -> bool |o, b| {
        (o.create_resource_3d_full)(b, resource_id, target, format, bind, width, height, depth, array_size, last_level, nr_samples, flags)
    }
    fn attach_backing_sg(&mut self, resource_id: u32, ents: &[(u64, u32)]) -> bool |o, b| {
        let v: Vec<SgEnt> = ents.iter().map(|&(addr, len)| SgEnt { addr, len, _pad: 0 }).collect();
        (o.attach_backing_sg)(b, resource_id, v.as_ptr(), v.len())
    }
    fn attach_backing(&mut self, resource_id: u32, phys_addr: u64, size: u32) -> bool |o, b| {
        let e = SgEnt { addr: phys_addr, len: size, _pad: 0 };
        (o.attach_backing_sg)(b, resource_id, &e, 1)
    }
    fn get_capset_info(&mut self, capset_index: u32) -> Result<(u32, u32, u32), ()> |o, b| {
        let mut r = [0u32; 3];
        if (o.get_capset_info)(b, capset_index, &mut r) == 0 { Ok((r[0], r[1], r[2])) } else { Err(()) }
    }
    fn get_capset(&mut self, capset_id: u32, capset_version: u32, max_size: usize) -> Result<Vec<u8>, ()> |o, b| {
        let mut v = alloc::vec![0u8; max_size];
        let n = (o.get_capset)(b, capset_id, capset_version, v.as_mut_ptr(), v.len());
        if n < 0 { return Err(()); }
        v.truncate(n as usize);
        Ok(v)
    }
    fn ctx_create(&mut self, capset_id: u32, debug_name: &str) -> Result<u32, ()> |o, b| {
        let mut c = 0u32;
        if (o.ctx_create)(b, capset_id, debug_name.as_ptr(), debug_name.len(), &mut c) == 0 { Ok(c) } else { Err(()) }
    }
    fn ctx_destroy(&mut self, ctx_id: u32) -> bool |o, b| { (o.ctx_destroy)(b, ctx_id) }
    fn resource_create_blob(&mut self, ctx_id: u32, resource_id: u32, blob_mem: u32, blob_flags: u32, blob_id: u64, size: u64, guest_backing: Option<(u64, u32)>) -> Result<(), ()> |o, b| {
        let (has, a, l) = match guest_backing { Some((a, l)) => (true, a, l), None => (false, 0, 0) };
        if (o.resource_create_blob)(b, ctx_id, resource_id, blob_mem, blob_flags, blob_id, size, has, a, l) == 0 { Ok(()) } else { Err(()) }
    }
    fn resource_map_blob(&mut self, resource_id: u32, offset: u64) -> Result<u32, ()> |o, b| {
        let mut m = 0u32;
        if (o.resource_map_blob)(b, resource_id, offset, &mut m) == 0 { Ok(m) } else { Err(()) }
    }
    fn resource_unref(&mut self, resource_id: u32) -> bool |o, b| { (o.resource_unref)(b, resource_id) }
    fn resource_unmap_blob(&mut self, resource_id: u32) -> bool |o, b| { (o.resource_unmap_blob)(b, resource_id) }
    fn find_capset(&mut self, capset_id: u32) -> Option<(u32, u32)> |o, b| {
        let n = (o.num_capsets)(b);
        for i in 0..n.min(16) {
            let mut r = [0u32; 3];
            if (o.get_capset_info)(b, i, &mut r) == 0 && r[0] == capset_id { return Some((r[1], r[2])); }
        }
        None
    }
}

// ---- lock-free / global entry points ----

macro_rules! global {
    ($( fn $name:ident($($a:ident : $t:ty),*) -> $r:ty = $none:expr; )*) => { $(
        #[inline]
        pub fn $name($($a: $t),*) -> $r { match ops() { Some(o) => { let _in = InModule::enter(); (o.$name)($($a),*) } None => $none } }
    )* };
}
global! {
    fn present() -> bool = false;
    fn virgl_negotiated() -> bool = false;
    fn fences_retired_ahead() -> u64 = 0;
    fn irq_armed() -> bool = false;
    fn ctrlq_tick() -> bool = false;
    fn set_park_spin_us(us: u64) -> u64 = 0;
    fn cursor_move(x: u32, y: u32) -> bool = false;
    fn cursor_hide() -> bool = false;
    fn is_host_rendered(res_id: u32) -> bool = false;
    fn fence_hold_active() -> bool = false;
}
/// A fence from a device that never existed cannot be pending.
#[inline]
pub fn fence_done(id: u64) -> bool { match ops() { Some(o) => { let _in = InModule::enter(); (o.fence_done)(id) } None => true } }
pub fn mark_host_rendered(res_id: u32) { if let Some(o) = ops() { let _in = InModule::enter(); (o.mark_host_rendered)(res_id) } }
pub fn unmark_host_rendered(res_id: u32) { if let Some(o) = ops() { let _in = InModule::enter(); (o.unmark_host_rendered)(res_id) } }
pub fn fence_hold_set(mode: u32) { if let Some(o) = ops() { let _in = InModule::enter(); (o.fence_hold_set)(mode) } }
pub fn primary_edid() -> Option<Vec<u8>> {
    let o = ops()?;
    // 255 extension blocks + base block is the EDID ceiling (32 KiB - 128).
    let mut v = alloc::vec![0u8; 32 * 1024];
    let n = { let _in = InModule::enter(); (o.primary_edid)(v.as_mut_ptr(), v.len()) };
    if n < 0 { return None; }
    v.truncate((n as usize).min(v.len()));
    Some(v)
}
pub fn cursor_update(pixels: &[u8], hot_x: u32, hot_y: u32, x: u32, y: u32) -> bool {
    match ops() { Some(o) => { let _in = InModule::enter(); (o.cursor_update)(pixels.as_ptr(), pixels.len(), hot_x, hot_y, x, y) } None => false }
}

// ---- hot shared atomics (kernel-owned; the module gets the pointer from `kapi_vgpu_register`) ----

#[inline(always)] pub fn fence_event_pending() -> &'static AtomicBool { &crate::vgpu_shared::SHARED.fence_event_pending }
#[inline(always)] pub fn last_present_fence() -> &'static AtomicU64 { &crate::vgpu_shared::SHARED.last_present_fence }
#[inline(always)] pub fn gpu_fence_floor() -> &'static AtomicU64 { &crate::vgpu_shared::SHARED.gpu_fence_floor }
#[inline(always)] pub fn fence_floor_epoch() -> &'static AtomicU64 { &crate::vgpu_shared::SHARED.fence_floor_epoch }

// ---- statistics ----

#[inline]
pub fn stat(id: VgStat) -> u64 { match ops() { Some(o) => { let _in = InModule::enter(); (o.stat)(id as u32) } None => 0 } }
pub const WAIT_HIST_LEN: usize = 5;
#[inline]
pub fn wait_hist(i: usize) -> u64 { match ops() { Some(o) => { let _in = InModule::enter(); (o.wait_hist)(i as u32) } None => 0 } }
#[inline]
pub fn order_for_bytes(bytes: usize) -> usize {
    let pages = ((bytes + 4095) >> 12).max(1);
    if pages == 1 { 0 } else { (usize::BITS - (pages - 1).leading_zeros()) as usize }
}

// ---- console / KMS bind, stats text ----

pub const CURSOR_DEBUG: bool = false;
/// The module probes the device itself at load; nothing to do kernel-side.
#[inline] pub fn init() {}
#[inline] pub fn cursor_selftest() -> bool { false }
/// KMS console bind: reuse/create the RAM-backed scanout; false = no device.
#[inline]
pub fn console_bind(w: &mut u32, h: &mut u32) -> bool { match ops() { Some(o) => { let _in = InModule::enter(); (o.console_bind)(w, h) } None => false } }
/// Early console framebuffer: a module attaches its own through `kapi_console_fb_attach` once loaded.
#[inline] pub fn console_setup(_w: u32, _h: u32) -> Option<(u64, usize, u32, u32, u32)> { None }
pub fn fence_stats_text(s: &mut String) {
    let Some(o) = ops() else { return };
    let mut v = alloc::vec![0u8; 8192];
    let n = { let _in = InModule::enter(); (o.fence_stats_text)(v.as_mut_ptr(), v.len()) }.min(v.len());
    if let Ok(t) = core::str::from_utf8(&v[..n]) { s.push_str(t); }
    crate::drm_device_interface::v3d_va_stats_text(s);
}
#[inline] pub fn ctrlq_msix_vector() -> u8 { 0 }
