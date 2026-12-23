//! virtio-gpu as a loadable module (modsplit-vg VG3): the SAME driver source as the built-in
//! (`drivers/src/virtio_gpu.rs`), with `kenv` pointing at the kmod-kapi shim. The kernel keeps the DRM core,
//! KMS and the console; it reaches the device through the `KVirtioGpuOps` table this module registers
//! (`kapi_vgpu_register`) BEFORE it probes or resets the device. Autoloads by PCI alias 1af4:1050.
//! No `exit`: DRM objects hold resource ids and blob mappings, the console surface is device memory and the
//! interrupts are not unwound, so `rmmod` is refused (EBUSY).
#![no_std]

extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;
use core::mem::{align_of, size_of};
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

mod kenv;

#[path = "../../../drivers/src/vgpu_abi.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod vgpu_abi;
#[path = "../../../drivers/src/edid_len.rs"]
#[allow(dead_code)]
mod edid_len;
#[path = "../../../drivers/src/vgpu_replay.rs"]
mod vgpu_replay;
#[path = "../../../drivers/src/virtio_gpu.rs"]
#[allow(dead_code)]
mod virtio_gpu;

use virtio_gpu::{GpuGuard, GpuLocked, GpuSync, VirtioGpuDevice, VIRTIO_GPU};
use vgpu_abi::*;

kmod_rt::module! {
    name: "virtio_gpu",
    init: init,
    ids: [kmod_rt::pci(0x1af4, 0x1050)]
}

// ── the guard buffer: a mode word and the lock guard, moved by value with the kernel's wrapper ──

enum Slot { Sync(GpuLocked), Held(GpuGuard) }
const _: () = assert!(size_of::<Slot>() <= GUARD_BUF_SIZE && align_of::<Slot>() <= align_of::<GuardBuf>());

#[inline(always)]
unsafe fn slot<'a>(buf: *mut GuardBuf) -> &'a mut Slot { &mut *(buf as *mut Slot) }

/// Run `$e` with `$d: &mut VirtioGpuDevice` (inherent device methods: no unlocked wait involved).
macro_rules! dev {
    ($buf:expr, |$d:ident| $e:expr) => {
        match unsafe { slot($buf) } {
            Slot::Sync(g) => { let $d: &mut VirtioGpuDevice = &mut **g; $e }
            Slot::Held(g) => { let $d: &mut VirtioGpuDevice = g.as_mut().expect("vgpu: held guard without device"); $e }
        }
    };
}
/// Run `$e` with `$s` a `GpuSync` implementor: `GpuLocked` (lock dropped across the host wait) for a sync
/// guard, the bare device (lock held across it) for a held one. Same split as the built-in facade.
macro_rules! sync {
    ($buf:expr, |$s:ident| $e:expr) => {
        match unsafe { slot($buf) } {
            Slot::Sync($s) => $e,
            Slot::Held(g) => { let $s: &mut VirtioGpuDevice = g.as_mut().expect("vgpu: held guard without device"); $e }
        }
    };
}

extern "C" fn lock(mode: u32, buf: *mut GuardBuf) -> bool {
    match mode {
        LOCK_SYNC => match virtio_gpu::lock_gpu() {
            Some(g) => { unsafe { core::ptr::write(buf as *mut Slot, Slot::Sync(g)) }; true }
            None => false,
        },
        LOCK_HELD => {
            let g = VIRTIO_GPU.lock();
            if g.is_none() { return false; }
            unsafe { core::ptr::write(buf as *mut Slot, Slot::Held(g)) };
            true
        }
        LOCK_HELD_TRY => {
            let Some(g) = VIRTIO_GPU.try_lock() else { return false };
            if g.is_none() { return false; }
            unsafe { core::ptr::write(buf as *mut Slot, Slot::Held(g)) };
            true
        }
        _ => false,
    }
}
extern "C" fn unlock(buf: *mut GuardBuf) { unsafe { core::ptr::drop_in_place(buf as *mut Slot) } }

// ── guard ops ──

extern "C" fn has_feature(b: *mut GuardBuf, bit: u32) -> bool { dev!(b, |d| d.has_feature(bit)) }
extern "C" fn shared_mem_region(b: *mut GuardBuf, out: *mut SharedMemRegion) -> bool {
    match dev!(b, |d| d.shared_mem_region()) { Some(r) => { unsafe { *out = r }; true } None => false }
}
extern "C" fn current_scanout(b: *mut GuardBuf) -> u32 { dev!(b, |d| d.current_scanout()) }
extern "C" fn scanout_configured(b: *mut GuardBuf) -> bool { dev!(b, |d| d.scanout_configured()) }
extern "C" fn num_capsets(b: *mut GuardBuf) -> u32 { dev!(b, |d| d.num_capsets()) }
extern "C" fn inflight_census(b: *mut GuardBuf, out: *mut [u32; 2]) { let (a, c) = dev!(b, |d| d.inflight_census()); unsafe { *out = [a, c] } }
extern "C" fn alloc_resource_id(b: *mut GuardBuf) -> u32 { dev!(b, |d| d.alloc_resource_id()) }
extern "C" fn flush(b: *mut GuardBuf, r: u32, x: u32, y: u32, w: u32, h: u32) -> bool { dev!(b, |d| d.flush(r, x, y, w, h)) }
extern "C" fn resource_flush(b: *mut GuardBuf, r: u32, x: u32, y: u32, w: u32, h: u32) -> bool { dev!(b, |d| d.resource_flush(r, x, y, w, h)) }
extern "C" fn ctx_attach_resource(b: *mut GuardBuf, c: u32, r: u32) -> bool { dev!(b, |d| d.ctx_attach_resource(c, r)) }
extern "C" fn ctx_detach_resource(b: *mut GuardBuf, c: u32, r: u32) -> bool { dev!(b, |d| d.ctx_detach_resource(c, r)) }
extern "C" fn set_scanout(b: *mut GuardBuf, r: u32, w: u32, h: u32) -> bool { dev!(b, |d| d.set_scanout(r, w, h)) }
extern "C" fn set_scanout_resource(b: *mut GuardBuf, r: u32, w: u32, h: u32) -> bool { dev!(b, |d| d.set_scanout_resource(r, w, h)) }
extern "C" fn set_scanout_blob(b: *mut GuardBuf, r: u32, w: u32, h: u32, f: u32, s: u32, o: u32) -> bool { dev!(b, |d| d.set_scanout_blob(r, w, h, f, s, o)) }
extern "C" fn disable_scanout(b: *mut GuardBuf) -> bool { dev!(b, |d| d.disable_scanout()) }
extern "C" fn submit_3d(b: *mut GuardBuf, ctx: u32, cmds: *const u8, len: usize, ring: i32, out: *mut u64) -> i32 {
    let cmds = unsafe { core::slice::from_raw_parts(cmds, len) };
    let ring = if ring < 0 { None } else { Some(ring as u8) };
    match dev!(b, |d| d.submit_3d(ctx, cmds, ring)) {
        Ok(f) => { unsafe { *out = f }; 0 }
        Err(Submit3dErr::Busy) => SUBMIT_BUSY,
        Err(Submit3dErr::Other) => SUBMIT_OTHER,
        Err(Submit3dErr::BadRing) => SUBMIT_BADRING,
        Err(Submit3dErr::Canceled) => SUBMIT_CANCELED,
    }
}
extern "C" fn transfer_3d(b: *mut GuardBuf, to_host: bool, ctx: u32, res: u32, bx: *const [u32; 6], off: u64, level: u32, stride: u32, lstride: u32, out: *mut u64) -> i32 {
    let bx = unsafe { *bx };
    match dev!(b, |d| d.transfer_3d(to_host, ctx, res, bx, off, level, stride, lstride)) {
        Ok(f) => { unsafe { *out = f }; 0 }
        Err(()) => -5,
    }
}
extern "C" fn fence_retired_now(b: *mut GuardBuf, id: u64) -> bool { dev!(b, |d| d.fence_retired_now(id)) }
extern "C" fn ctx_fences_outstanding_now(b: *mut GuardBuf, ctx: u32) -> usize { dev!(b, |d| d.ctx_fences_outstanding_now(ctx)) }
extern "C" fn create_resource_2d(b: *mut GuardBuf, r: u32, w: u32, h: u32) -> bool { sync!(b, |s| GpuSync::create_resource_2d(s, r, w, h)) }
extern "C" fn create_resource_3d_full(b: *mut GuardBuf, r: u32, t: u32, f: u32, bind: u32, w: u32, h: u32, dp: u32, arr: u32, ll: u32, ns: u32, fl: u32) -> bool {
    sync!(b, |s| GpuSync::create_resource_3d_full(s, r, t, f, bind, w, h, dp, arr, ll, ns, fl))
}
extern "C" fn attach_backing_sg(b: *mut GuardBuf, r: u32, ents: *const SgEnt, n: usize) -> bool {
    let v: Vec<(u64, u32)> = unsafe { core::slice::from_raw_parts(ents, n) }.iter().map(|e| (e.addr, e.len)).collect();
    sync!(b, |s| GpuSync::attach_backing_sg(s, r, &v))
}
extern "C" fn get_capset_info(b: *mut GuardBuf, idx: u32, out: *mut [u32; 3]) -> i32 {
    match sync!(b, |s| GpuSync::get_capset_info(s, idx)) { Ok((a, c, d)) => { unsafe { *out = [a, c, d] }; 0 } Err(()) => -22 }
}
extern "C" fn get_capset(b: *mut GuardBuf, id: u32, ver: u32, out: *mut u8, cap: usize) -> i32 {
    match sync!(b, |s| GpuSync::get_capset(s, id, ver, cap)) {
        Ok(v) => { let n = v.len().min(cap); unsafe { core::ptr::copy_nonoverlapping(v.as_ptr(), out, n) }; n as i32 }
        Err(()) => -5,
    }
}
extern "C" fn ctx_create(b: *mut GuardBuf, capset: u32, name: *const u8, nlen: usize, out: *mut u32) -> i32 {
    let name = core::str::from_utf8(unsafe { core::slice::from_raw_parts(name, nlen) }).unwrap_or("");
    match sync!(b, |s| GpuSync::ctx_create(s, capset, name)) { Ok(c) => { unsafe { *out = c }; 0 } Err(()) => -5 }
}
extern "C" fn ctx_destroy(b: *mut GuardBuf, c: u32) -> bool { sync!(b, |s| GpuSync::ctx_destroy(s, c)) }
extern "C" fn resource_create_blob(b: *mut GuardBuf, ctx: u32, res: u32, mem: u32, flags: u32, blob_id: u64, size: u64, has: bool, addr: u64, len: u32) -> i32 {
    let back = if has { Some((addr, len)) } else { None };
    match sync!(b, |s| GpuSync::resource_create_blob(s, ctx, res, mem, flags, blob_id, size, back)) { Ok(()) => 0, Err(()) => -5 }
}
extern "C" fn resource_map_blob(b: *mut GuardBuf, res: u32, off: u64, out: *mut u32) -> i32 {
    match sync!(b, |s| GpuSync::resource_map_blob(s, res, off)) { Ok(m) => { unsafe { *out = m }; 0 } Err(()) => -5 }
}
extern "C" fn resource_unref(b: *mut GuardBuf, r: u32) -> bool { sync!(b, |s| GpuSync::resource_unref(s, r)) }
extern "C" fn resource_unmap_blob(b: *mut GuardBuf, r: u32) -> bool { sync!(b, |s| GpuSync::resource_unmap_blob(s, r)) }

// ── global ops ──

extern "C" fn present() -> bool { virtio_gpu::present() }
extern "C" fn virgl_negotiated() -> bool { virtio_gpu::virgl_negotiated() }
extern "C" fn fence_done(id: u64) -> bool { virtio_gpu::fence_done_lockfree(id) }
extern "C" fn fences_retired_ahead() -> u64 { virtio_gpu::fences_retired_ahead() }
extern "C" fn irq_armed() -> bool { virtio_gpu::irq_armed() }
extern "C" fn ctrlq_tick() -> bool { virtio_gpu::ctrlq_tick() }
extern "C" fn set_park_spin_us(us: u64) -> u64 { virtio_gpu::set_park_spin_us(us) }
extern "C" fn primary_edid(out: *mut u8, cap: usize) -> isize {
    match virtio_gpu::primary_edid() {
        Some(e) if e.len() <= cap => { unsafe { core::ptr::copy_nonoverlapping(e.as_ptr(), out, e.len()) }; e.len() as isize }
        _ => -1,
    }
}
extern "C" fn mark_host_rendered(r: u32) { virtio_gpu::mark_host_rendered(r) }
extern "C" fn unmark_host_rendered(r: u32) { virtio_gpu::unmark_host_rendered(r) }
extern "C" fn is_host_rendered(r: u32) -> bool { virtio_gpu::is_host_rendered(r) }
extern "C" fn cursor_update(px: *const u8, len: usize, hx: u32, hy: u32, x: u32, y: u32) -> bool {
    virtio_gpu::cursor_update(unsafe { core::slice::from_raw_parts(px, len) }, hx, hy, x, y)
}
extern "C" fn cursor_move(x: u32, y: u32) -> bool { virtio_gpu::cursor_move(x, y) }
extern "C" fn cursor_hide() -> bool { virtio_gpu::cursor_hide() }

/// `VgStat` order (`vgpu_abi`).
static STATS: [&core::sync::atomic::AtomicU64; 23] = [
    &virtio_gpu::CTX_CHAINS_PARKED, &virtio_gpu::CTX_ORPHANS_NOW, &virtio_gpu::CTX_CHAINS_RECLAIMED,
    &virtio_gpu::CTX_FENCES_ABANDONED, &virtio_gpu::FENCES_WRITTEN_OFF, &virtio_gpu::CTXS_LOST_TOTAL,
    &virtio_gpu::CTRLQ_CMDS, &virtio_gpu::CTRLQ_SPIN_US, &virtio_gpu::CTRLQ_SPIN_MAX_US, &virtio_gpu::CTRLQ_TIMEOUTS,
    &virtio_gpu::CTRLQ_ASYNC, &virtio_gpu::CTRLQ_SYNC, &virtio_gpu::CTRLQ_ASYNC_LAT_US, &virtio_gpu::CTRLQ_ASYNC_LAT_MAX_US,
    &virtio_gpu::CTRLQ_ROOM_WAITS, &virtio_gpu::CTRLQ_ASYNC_REFUSED, &virtio_gpu::CTRLQ_IRQS, &virtio_gpu::CTRLQ_PARKED,
    &virtio_gpu::INTX_SPURIOUS, &virtio_gpu::CTRLQ_PARK_KICKS, &virtio_gpu::CTRLQ_UNLOCKED_WAITS,
    &virtio_gpu::CTRLQ_PARK_STRANDED, &virtio_gpu::CTRLQ_LOST_WAKES,
];
const _: () = assert!(VgStat::CtrlqLostWakes as usize == 22);
extern "C" fn stat(id: u32) -> u64 { STATS.get(id as usize).map_or(0, |a| a.load(Ordering::Relaxed)) }
extern "C" fn wait_hist(i: u32) -> u64 { virtio_gpu::CTRLQ_WAIT_HIST.get(i as usize).map_or(0, |a| a.load(Ordering::Relaxed)) }
extern "C" fn console_bind(w: *mut u32, h: *mut u32) -> bool { virtio_gpu::console_bind(unsafe { &mut *w }, unsafe { &mut *h }) }
extern "C" fn fence_stats_text(out: *mut u8, cap: usize) -> usize {
    let mut s = String::new();
    virtio_gpu::fence_stats_text(&mut s);
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), out, n) };
    n
}
extern "C" fn fence_hold_active() -> bool { virtio_gpu::fence_hold_active() }
extern "C" fn fence_hold_set(mode: u32) { virtio_gpu::fence_hold_set(mode) }

static OPS: KVirtioGpuOps = KVirtioGpuOps {
    size: size_of::<KVirtioGpuOps>() as u32,
    version: KVIRTIO_GPU_ABI_VERSION,
    guard_size: size_of::<Slot>() as u32,
    _pad: 0,
    lock, unlock, has_feature, shared_mem_region, current_scanout, scanout_configured, num_capsets, inflight_census,
    alloc_resource_id, flush, resource_flush, ctx_attach_resource, ctx_detach_resource, set_scanout,
    set_scanout_resource, set_scanout_blob, disable_scanout, submit_3d, transfer_3d, fence_retired_now,
    ctx_fences_outstanding_now, create_resource_2d, create_resource_3d_full, attach_backing_sg, get_capset_info,
    get_capset, ctx_create, ctx_destroy, resource_create_blob, resource_map_blob, resource_unref, resource_unmap_blob,
    present, virgl_negotiated, fence_done, fences_retired_ahead, irq_armed, ctrlq_tick, set_park_spin_us,
    primary_edid, mark_host_rendered, unmark_host_rendered, is_host_rendered, cursor_update, cursor_move,
    cursor_hide, stat, wait_hist, console_bind, fence_stats_text, fence_hold_active, fence_hold_set,
};

/// The kernel's `VgShared` (set once at the top of `init`, read by the driver through `kenv::vgpu_shared`).
static SHARED: AtomicPtr<VgShared> = AtomicPtr::new(core::ptr::null_mut());
pub(crate) fn shared() -> &'static VgShared { unsafe { &*SHARED.load(Ordering::Acquire) } }

fn fence_hook() -> bool { kmod_kapi::vgpu::fence_event() }

static DONE: AtomicBool = AtomicBool::new(false);

fn init() -> i32 {
    if DONE.swap(true, Ordering::SeqCst) { return -16; }
    // 1. Hand the table over BEFORE touching the device: a refusal (built-in driver owns it, bad table) must
    //    leave the device exactly as found.
    //    The VgShared pointer is stored FIRST: once the table is published the 100 Hz tick may enter us.
    let sh = kmod_kapi::vgpu::shared();
    if sh.is_null() {
        kmod_rt::kerr!("virtio_gpu: kernel refused the shared block (CONFIG_VIRTIO_GPU is not =m)");
        return -16;
    }
    SHARED.store(sh as *mut VgShared, Ordering::Release);
    if kmod_kapi::vgpu::register(&OPS as *const KVirtioGpuOps as *const u8, size_of::<KVirtioGpuOps>()).is_null() {
        kmod_rt::kerr!("virtio_gpu: kernel refused the ops table (CONFIG_VIRTIO_GPU is not =m, or a driver is registered)");
        return -16;
    }
    virtio_gpu::set_fence_event_hook(fence_hook);
    // 2. Probe and reset. A failed probe leaves the table answering "no device" (the kernel holds the
    //    pointer, the module stays resident).
    virtio_gpu::init();
    if !virtio_gpu::present() {
        kmod_rt::kerr!("virtio_gpu: device probe failed; no GPU");
        return 0;
    }
    // 3. No bootloader framebuffer (aarch64): program a scanout and give the console the surface. With one
    //    (x86 GOP) the kernel's KMS bind (`console_bind` through the table) redirects it to a RAM surface.
    if kmod_kapi::vgpu::console_fb().is_none() {
        match virtio_gpu::setup_console_framebuffer(1024, 768) {
            Some((phys, virt, w, h, pitch)) => {
                let rc = kmod_kapi::vgpu::console_fb_attach(phys, virt, w, h, pitch);
                if rc == 0 { kenv::note_console_attached(w, h); } else { kmod_rt::kerr!("virtio_gpu: console attach refused ({})", rc); }
            }
            None => kmod_rt::kerr!("virtio_gpu: no console framebuffer"),
        }
    }
    // 4. Device up: KMS re-detect and DRM hotplug.
    let rc = kmod_kapi::vgpu::ready();
    if rc != 0 { kmod_rt::kerr!("virtio_gpu: kernel bring-up returned {}", rc); }
    0
}
