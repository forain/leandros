//! The module's `kenv`: the names `drivers/src/virtio_gpu.rs` reaches for, over the kmod-kapi shim.
//! Everything not listed here comes from the shared storage-module environment.
pub use kmod_kapi::blk::env::*;

/// True in the loadable-module build.
pub const IN_KMOD: bool = true;

/// The four hot atomics are the kernel's: the table registration returned their address.
#[inline(always)]
pub fn vgpu_shared() -> &'static crate::vgpu_abi::VgShared { crate::shared() }

/// `[VGPU] console attached WxH` (the serial marker the =m tests look for).
pub fn note_console_attached(w: u32, h: u32) {
    kmod_kapi::pci::serial_debug(&alloc::format!("[VGPU] console attached {}x{}", w, h));
}

pub mod pci {
    pub use kmod_kapi::blk::env::pci::*;
    use core::sync::atomic::{AtomicU32, Ordering};
    /// bdf of the device `find_device` returned last (the INTx request is per function).
    pub(crate) static BDF: AtomicU32 = AtomicU32::new(0);
    pub fn find_device(vendor: u16, device: u16) -> Option<PciDevice> {
        let d = kmod_kapi::pci::find_device(vendor, device);
        if let Some(x) = &d { BDF.store((x.bus as u32) << 16 | (x.dev as u32) << 8 | x.func as u32, Ordering::Relaxed); }
        d
    }
    pub fn serial_debug_hex_64(v: u64) { serial_debug(&alloc::format!("{:#x}", v)); }
}

pub mod mm {
    pub use kmod_kapi::mm::{paging, phys_to_virt, virt_to_phys};
    pub mod buddy {
        pub use kmod_kapi::mm::buddy::{alloc, free};
        pub const MAX_ORDER: usize = 19;
    }
    /// The kernel's atomic page pool (IRQ-safe order-0 buffers), through the kapi.
    pub mod atomic_pool {
        pub fn alloc(size: usize, align: usize) -> Option<*mut u8> {
            let p = kmod_kapi::nv::atomic_alloc(size, align);
            if p.is_null() { None } else { Some(p) }
        }
        pub fn owns(p: *mut u8) -> bool { kmod_kapi::vgpu::atomic_owns(p) }
        pub fn free(p: *mut u8) { let _ = kmod_kapi::nv::atomic_free(p); }
    }
    /// The kernel's gap-2 tracing is compiled out (`gap2::ON` is false); the call sites stay.
    pub mod gap2 {
        pub fn s(_: &str) {}
        pub fn h(_: usize) {}
        pub fn nl() {}
        pub fn kv(_: &str, _: usize) {}
    }
}

pub mod sched {
    pub use kmod_kapi::blk::env::sched::*;
    pub fn ticks() -> u64 { kmod_kapi::vgpu::ticks() }
    /// # Safety
    /// As the kernel's: only meaningful with preemption disabled.
    pub unsafe fn cpu_id() -> usize { kmod_kapi::blk::env::ipi::cpu_id() }
    pub mod irqctx {
        pub fn in_interrupt() -> bool { kmod_kapi::vgpu::in_interrupt() }
        pub fn can_sleep() -> bool { kmod_kapi::sys_common::can_sleep() }
    }

    /// `L_VIRTIO_GPU`'s contention accounting over the kapi. Same shape as the kernel's `TrackedMutex`: a spin
    /// lock whose guard reports hold / wait / release (the holder line `gpu_held_here` reads).
    pub mod lockwatch {
        use core::ops::{Deref, DerefMut};
        use core::sync::atomic::{AtomicU32, Ordering};
        /// Placeholder id for `TrackedMutex::new` (a const context); the real id comes from the kernel.
        pub const L_VIRTIO_GPU: u8 = 0;
        static ID: AtomicU32 = AtomicU32::new(u32::MAX);
        fn id() -> u32 {
            let v = ID.load(Ordering::Relaxed);
            if v != u32::MAX { return v; }
            let v = kmod_kapi::vgpu::lock_vgpu_id();
            ID.store(v, Ordering::Relaxed);
            v
        }
        pub struct TrackedMutex<T> { inner: spin::Mutex<T> }
        pub struct TrackedGuard<'a, T> { guard: spin::MutexGuard<'a, T> }
        impl<T> TrackedMutex<T> {
            pub const fn new(_id: u8, value: T) -> Self { Self { inner: spin::Mutex::new(value) } }
            #[inline]
            pub fn lock(&self) -> TrackedGuard<'_, T> {
                if let Some(guard) = self.inner.try_lock() {
                    kmod_kapi::vgpu::lock_note_hold(id());
                    return TrackedGuard { guard };
                }
                let t0 = kmod_kapi::sched::monotonic_ns();
                // Spin with try_lock and answer TLB shootdowns, as the kernel's lock does: the holder (or a
                // third CPU) may be waiting for this CPU's acknowledgement while its interrupts are masked.
                let guard = loop {
                    if !self.inner.is_locked() {
                        if let Some(g) = self.inner.try_lock() { break g; }
                    }
                    kmod_kapi::vgpu::tlb_service_pending();
                    core::hint::spin_loop();
                };
                kmod_kapi::vgpu::lock_note_wait(id(), kmod_kapi::sched::monotonic_ns().saturating_sub(t0));
                kmod_kapi::vgpu::lock_note_hold(id());
                TrackedGuard { guard }
            }
            #[inline]
            pub fn try_lock(&self) -> Option<TrackedGuard<'_, T>> {
                let guard = self.inner.try_lock()?;
                kmod_kapi::vgpu::lock_note_hold(id());
                Some(TrackedGuard { guard })
            }
        }
        impl<T> Deref for TrackedGuard<'_, T> { type Target = T; #[inline] fn deref(&self) -> &T { &*self.guard } }
        impl<T> DerefMut for TrackedGuard<'_, T> { #[inline] fn deref_mut(&mut self) -> &mut T { &mut *self.guard } }
        impl<T> Drop for TrackedGuard<'_, T> {
            #[inline]
            fn drop(&mut self) { kmod_kapi::vgpu::lock_note_release(id()); }
        }
    }
}

pub mod irq {
    pub use kmod_kapi::irq::{IrqHandler, IrqReturn};

    #[derive(Clone, Copy, Debug)]
    pub enum IrqSource { Vector(u8), Line(u32) }
    #[derive(Debug)]
    pub struct IrqHandle;
    #[derive(Debug)]
    pub struct IrqError;

    pub fn request_irq(src: IrqSource, h: IrqHandler, ctx: usize) -> Result<IrqHandle, IrqError> {
        match src {
            IrqSource::Vector(v) => {
                let raw: kmod_abi::KIrqHandler = unsafe { core::mem::transmute(h) };
                if kmod_kapi::vgpu::request_vector(v, raw, ctx) >= 0 { Ok(IrqHandle) } else { Err(IrqError) }
            }
            // The kernel derives the INTx line from the function (same swizzle as the driver's INTID).
            IrqSource::Line(_) => {
                let bdf = super::pci::BDF.load(core::sync::atomic::Ordering::Relaxed);
                kmod_kapi::irq::request_line(bdf, h, ctx).map(|_| IrqHandle).map_err(|_| IrqError)
            }
        }
    }
    pub fn alloc_vector() -> Option<u8> { kmod_kapi::vgpu::alloc_vector() }
    pub fn free_vector(v: u8) { kmod_kapi::vgpu::free_vector(v) }
    pub fn msi_message(v: u8) -> Option<(u64, u32)> { kmod_kapi::vgpu::msi_message(v) }
    pub fn line_masked(id: u32) -> bool { kmod_kapi::vgpu::line_masked(id) }
    pub fn dispatch_line(id: u32) -> bool { kmod_kapi::vgpu::dispatch_line(id) }
}

pub mod fb {
    /// The surface the kernel console draws on now (after an attach: the RAM surface).
    pub fn get_hardware_fb_info() -> Option<(u64, u32, u32, u32)> {
        kmod_kapi::vgpu::console_fb().map(|f| (f.phys, f.width, f.height, f.pitch))
    }
    /// Console, boot-framebuffer record and VFS to the RAM surface, through `kapi_console_fb_attach`.
    pub fn attach_console(phys: u64, virt: usize, width: u32, height: u32) {
        if kmod_kapi::vgpu::console_fb_attach(phys, virt, width, height, width * 4) == 0 {
            super::note_console_attached(width, height);
        }
    }
}

pub mod drm {
    /// Statistics tracing is compiled out in both builds.
    pub const DRM_STATS: bool = false;
    /// The v3d VA census is kernel state; the kernel's facade appends it to the stats text.
    pub fn v3d_va_stats_text(_s: &mut alloc::string::String) {}
}

pub mod input {
    /// Only read when `DRM_STATS` is on.
    pub fn last_push_us() -> u64 { 0 }
}

pub mod ipi {
    pub use kmod_kapi::blk::env::ipi::*;
    /// Reschedule-IPI one CPU (the caller already excluded itself).
    pub fn kick_cpu(cpu: usize) { if cpu < 64 { kick_cpus(1u64 << cpu) } }
}
