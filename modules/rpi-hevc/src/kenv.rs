//! The `kenv::hevc` names the shared driver source expects, over kmod-kapi.
pub mod hevc {
    use core::cell::UnsafeCell;
    pub use kmod_kapi::mm::dma_cache;
    pub use kmod_kapi::pci::serial_debug;

    pub mod mm { pub use kmod_kapi::mm::{buddy, kva, phys_to_virt}; }

    /// Clean + invalidate (the kapi has the two halves).
    pub fn dcache_clean_inval(va: usize, len: usize) {
        dma_cache::clean_range(va, len);
        dma_cache::invalidate_range(va, len);
    }

    pub mod sched {
        pub use kmod_kapi::sched::monotonic_ns;
        pub mod irqctx { pub fn might_sleep() -> bool { kmod_kapi::sys_common::can_sleep() } }
        pub mod ksync {
            use kmod_kapi::ksync::{KMutexGuard, KSemaphore};
            /// Same shape as the kernel's `KMutex::new(v)`.
            pub struct KMutex<T>(kmod_kapi::ksync::KMutex<T>);
            impl<T> KMutex<T> {
                pub const fn new(v: T) -> Self { KMutex(kmod_kapi::ksync::KMutex::new("rpi_hevc", v)) }
                pub fn lock(&self) -> KMutexGuard<'_, T> { self.0.lock() }
                pub fn try_lock(&self) -> Option<KMutexGuard<'_, T>> { self.0.try_lock() }
            }
            /// Wake-all wait queue over one semaphore: every wake adds a permit, waiters re-check their condition.
            pub struct KWaitQueue(KSemaphore);
            impl KWaitQueue {
                pub const fn new() -> Self { KWaitQueue(KSemaphore::new(0)) }
                pub fn wake_all(&self) { self.0.up() }
                pub fn wait_event_deadline<F: FnMut() -> bool>(&self, mut cond: F, deadline: u64) -> bool {
                    loop {
                        if cond() { return true; }
                        if super::monotonic_ns() >= deadline { return false; }
                        self.0.down_deadline(deadline);
                    }
                }
                pub fn wait_event_timeout<F: FnMut() -> bool>(&self, cond: F, timeout_ns: u64) -> bool {
                    self.wait_event_deadline(cond, super::monotonic_ns().saturating_add(timeout_ns))
                }
            }
        }
    }

    pub mod irq {
        pub use kmod_kapi::irq::{IrqReturn, IrqSource};
        /// GIC SPI interrupt (`kapi_irq_request_spi`); `IrqSource::Line(n)` is the intid.
        pub fn request_irq(src: IrqSource, h: kmod_kapi::irq::IrqHandler, ctx: usize) -> Result<(), i32> {
            let IrqSource::Line(n) = src;
            // SAFETY: IrqReturn is repr(u32) 0/1, same shape as KIrqHandler's u32.
            let raw: kmod_abi::KIrqHandler = unsafe { core::mem::transmute(h) };
            kmod_kapi::v3d::irq_request_spi(n, raw, ctx).map(|_| ()).map_err(|e| e as i32)
        }
    }

    /// The kernel owns the mailbox window; the module only needs the physical base for its ioremap.
    pub mod rpi_mailbox {
        pub const MBOX_BASE_PHYS: usize = 0x10_7C01_3880;
        pub fn set_mbox_virt(_virt: usize) {}
    }

    #[derive(Debug, Clone, Copy)]
    pub enum MboxError { Err(#[allow(dead_code)] i64) } // only printed
    struct Reply(UnsafeCell<[u32; 36]>);
    unsafe impl Sync for Reply {}
    static REPLY: Reply = Reply(UnsafeCell::new([0; 36]));
    static REPLY_LOCK: spin::Mutex<()> = spin::Mutex::new(());

    /// Firmware call through `kapi_mbox_property` (the kernel's lock); `hhdm` is unused. The returned
    /// slice is a static buffer: callers use it before the next call.
    pub unsafe fn mbox_property(_hhdm: usize, words: &[u32]) -> Result<&'static [u32], MboxError> {
        let _g = REPLY_LOCK.lock();
        let buf = &mut *REPLY.0.get();
        match kmod_kapi::v3d::mbox_property(words, buf) {
            n if n >= 0 => Ok(&buf[..(n as usize).min(buf.len())]),
            e => Err(MboxError::Err(e)),
        }
    }
}

static QUIESCE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
extern "C" fn quiesce_tramp(_ctx: usize) -> bool {
    let f = QUIESCE.load(core::sync::atomic::Ordering::Acquire);
    if f == 0 { return true; }
    // SAFETY: stored from a `fn() -> bool` below.
    let f: fn() -> bool = unsafe { core::mem::transmute(f) };
    f()
}
/// Register the kexec bus-master stop hook (device stage) through `kapi_dma_quiesce_register`.
pub fn dma_quiesce_register(name: &'static str, f: fn() -> bool) {
    use kmod_kapi::plat;
    QUIESCE.store(f as usize, core::sync::atomic::Ordering::Release);
    let _ = plat::dma_quiesce_register(name, plat::quiesce_stage::DEVICE, quiesce_tramp, 0);
}

static REFUSE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
extern "C" fn refuse_tramp(_ctx: usize) -> bool {
    let f = REFUSE.load(core::sync::atomic::Ordering::Acquire);
    if f == 0 { return true; }
    // SAFETY: stored from a `fn() -> bool` below.
    let f: fn() -> bool = unsafe { core::mem::transmute(f) };
    f()
}
/// Register a hook that refuses a kexec by answering false. False when the kernel did not take it.
pub fn kexec_refuse_register(name: &'static str, f: fn() -> bool) -> bool {
    use kmod_kapi::plat;
    REFUSE.store(f as usize, core::sync::atomic::Ordering::Release);
    plat::dma_quiesce_register(name, plat::quiesce_stage::BEFORE, refuse_tramp, 0).is_ok()
}
