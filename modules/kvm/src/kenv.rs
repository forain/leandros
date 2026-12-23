//! Module-side kernel-service seam of the KVM body (modsplit2 K5). Same function names and signatures as
//! `kernel/src/kvm/kenv.rs` (the in-kernel build forwards to sched/mm/ipc/arch); here every function is a
//! `kapi_kvm_*` call (or, for plain data, local code). Hooks and closures are flattened to `extern "C"`
//! trampolines over a context pointer. Per guest exit the body costs ~8 of these (owner-checked ones are one
//! atomic load in the kernel).
use super::*;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use kmod_abi::sys;

#[inline(always)] fn owner() -> kmod_abi::KmodId { kmod_kapi::owner() }

// ---- sched ----
#[inline(always)] pub fn tgid_of(pid: u32) -> u32 { unsafe { sys::kapi_kvm_tgid_of(pid) } }
#[inline(always)] pub fn monotonic_ns() -> u64 { unsafe { sys::kapi_monotonic_ns() } }
#[cfg(target_arch = "x86_64")]
#[inline(always)] pub fn monotonic_raw_ns() -> u64 { unsafe { sys::kapi_kvm_monotonic_raw_ns() } }
#[inline(always)] pub fn realtime_ns() -> u64 { unsafe { sys::kapi_realtime_ns() } }
#[inline(always)] pub fn preempt_check() { unsafe { sys::kapi_kvm_preempt_check() } }
#[inline(always)] pub fn signal_pending() -> bool { unsafe { sys::kapi_kvm_has_signal() } }
#[inline(always)] pub fn fatal_signal_pending() -> bool { unsafe { sys::kapi_kvm_fatal_signal() } }
#[inline(always)] pub fn host_admin() -> bool { unsafe { sys::kapi_host_capable(21) } }
#[inline(always)] pub fn must_finish(on: bool) { unsafe { sys::kapi_kvm_must_finish(on) } }
#[inline(always)] pub unsafe fn cpu_id() -> usize { unsafe { sys::kapi_kvm_cpu_id() } }
#[inline(always)] pub fn set_vcpu_in_guest(in_guest: bool) { unsafe { sys::kapi_kvm_set_vcpu_mode(in_guest) } }
#[inline(always)] pub fn block_on_poll_prepare_masked(deadline_ns: u64, tag: u64) { unsafe { sys::kapi_kvm_block_prepare(deadline_ns, tag) } }
#[inline(always)] pub fn block_on_poll_commit() { unsafe { sys::kapi_kvm_block_commit() } }
#[inline(always)] pub fn block_on_poll_cancel() { unsafe { sys::kapi_kvm_block_cancel() } }
#[inline(always)] pub fn wake_poll_tagged(tag: u64) { unsafe { sys::kapi_kvm_wake_tagged(tag) } }
#[inline(always)] pub fn yield_now(reason: &str) { unsafe { sys::kapi_kvm_yield_now(reason.as_ptr(), reason.len()) } }
#[inline(always)] pub fn prefault_user_page(hva: usize, write: bool) -> bool { unsafe { sys::kapi_kvm_prefault(hva, write) } }
/// The kernel installs the kick hook (and, on aarch64, the GIC SGI/PPI handlers) itself: `f` is what it runs.
#[inline(always)] pub fn set_kick_hook(_f: fn(usize)) { unsafe { sys::kapi_kvm_hook(owner(), 4, true) }; }
#[inline(always)] pub fn irq_save() -> usize { unsafe { sys::kapi_kvm_irq_save() } }
#[inline(always)] pub fn irq_restore(flags: usize) { unsafe { sys::kapi_kvm_irq_restore(flags) } }
/// The `kvm.*=N` boot-cmdline line, if any.
pub fn boot_cmdline() -> Option<&'static str> { let s = kmod_kapi::cmdline(); if s.is_empty() { None } else { Some(s) } }

// ---- address space ----
#[inline(always)]
pub fn as_root() -> Option<usize> {
    let mut r = 0usize;
    if unsafe { sys::kapi_kvm_as_root(&mut r) } { Some(r) } else { None }
}
#[inline(always)]
pub fn as_id() -> Option<u64> {
    let mut n = 0u64;
    if unsafe { sys::kapi_kvm_as_id(&mut n) } { Some(n) } else { None }
}

pub const PIN_OK: u8 = 0;
pub const PIN_BAD: u8 = 1;
struct PinCall { cb: unsafe fn(*mut u8, usize) -> u8, ctx: *mut u8 }
extern "C" fn pin_tramp(c: *mut u8, pa: usize) -> u8 { let c = unsafe { &*(c as *const PinCall) }; unsafe { (c.cb)(c.ctx, pa) } }
/// See the kernel's `kenv::pin_user_page_with`: `cb(ctx, pa)` runs with the address space still locked.
#[inline(always)]
pub fn pin_user_page_with(hva: usize, write: bool, mte_check: bool, cb: unsafe fn(*mut u8, usize) -> u8, ctx: *mut u8) -> Option<u8> {
    let mut c = PinCall { cb, ctx };
    let r = unsafe { sys::kapi_kvm_pin_user_page_with(owner(), hva, write, mte_check, pin_tramp, &mut c as *mut PinCall as *mut u8) };
    if r < 0 { None } else { Some(r as u8) }
}
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub fn pin_user_block_with(hva: usize, cb: unsafe fn(*mut u8, usize) -> u8, ctx: *mut u8) -> Option<u8> {
    let mut c = PinCall { cb, ctx };
    let r = unsafe { sys::kapi_kvm_pin_user_block_with(owner(), hva, pin_tramp, &mut c as *mut PinCall as *mut u8) };
    if r < 0 { None } else { Some(r as u8) }
}
#[inline(always)]
pub fn map_shared_frames(virt: usize, len: usize, fixed: bool, place: MmapCand, frames: &[usize], pf: PageFlags) -> (bool, Option<usize>) {
    let place = match place { MmapCand::Any => kmod_abi::kvm::KKVM_PLACE_ANY, MmapCand::Hint => kmod_abi::kvm::KKVM_PLACE_HINT, MmapCand::Exact => kmod_abi::kvm::KKVM_PLACE_EXACT };
    let mut at = 0usize;
    let r = unsafe { sys::kapi_kvm_map_shared(owner(), virt, len, fixed, place, frames.as_ptr(), frames.len(), pf, &mut at) };
    (r & 1 != 0, if r & 2 != 0 { Some(at) } else { None })
}

// ---- mm ----
/// The direct map is linear: `phys_to_virt(pa) = pa + offset`, the offset read once from the kernel at init.
static PHYS_OFFSET: AtomicUsize = AtomicUsize::new(0);
pub(crate) fn init_phys_offset() { PHYS_OFFSET.store(kmod_kapi::mm::phys_to_virt(0), Ordering::Release); }
#[inline(always)] pub fn phys_to_virt(pa: usize) -> usize { pa.wrapping_add(PHYS_OFFSET.load(Ordering::Relaxed)) }
#[inline(always)]
pub fn buddy_alloc(order: usize) -> Option<usize> { let mut pa = 0usize; if unsafe { sys::kapi_kvm_buddy_alloc(owner(), order, &mut pa) } { Some(pa) } else { None } }
#[inline(always)] pub fn buddy_free(pa: usize, order: usize) { unsafe { sys::kapi_kvm_buddy_free(owner(), pa, order) } }
#[inline(always)] pub fn pageref_inc(pa: usize) { unsafe { sys::kapi_kvm_pageref_inc(owner(), pa) } }
#[inline(always)] pub fn pageref_unref_or_free(pa: usize) { unsafe { sys::kapi_kvm_pageref_unref(owner(), pa) } }
#[inline(always)] pub fn unpin_user_page(pa: usize) { unsafe { sys::kapi_kvm_unpin_user_page(owner(), pa) } }

static RANGE_INVALIDATE: AtomicUsize = AtomicUsize::new(0);
pub(crate) fn call_range_invalidate(as_id: usize, va: usize, len: usize) {
    let p = RANGE_INVALIDATE.load(Ordering::Acquire);
    if p != 0 { unsafe { core::mem::transmute::<usize, fn(usize, usize, usize)>(p)(as_id, va, len) } }
}
#[inline(always)]
pub fn set_range_invalidate_hook(f: fn(usize, usize, usize)) { RANGE_INVALIDATE.store(f as usize, Ordering::Release); unsafe { sys::kapi_kvm_hook(owner(), 0, true) }; }

// ---- ipc ----
pub type Port = u32;
pub fn port_create() -> Option<Port> { let r = unsafe { sys::kapi_kvm_port_create(owner()) }; if r < 0 { None } else { Some(r as u32) } }
type HandlerFn = fn(&crate::Message, u32, u32) -> crate::Message;
static PORT_HANDLER: AtomicUsize = AtomicUsize::new(0);
pub(crate) fn call_port_handler(m: &crate::Message, caller: u32, target: u32) -> Option<crate::Message> {
    let p = PORT_HANDLER.load(Ordering::Acquire);
    if p == 0 { None } else { Some(unsafe { core::mem::transmute::<usize, HandlerFn>(p)(m, caller, target) }) }
}
pub fn port_register_handler(port: Port, h: HandlerFn) -> bool {
    PORT_HANDLER.store(h as usize, Ordering::Release);
    unsafe { sys::kapi_kvm_port_attach(owner(), port) }
}

// ---- x86 arch ----
#[cfg(target_arch = "x86_64")]
pub mod x86 {
    use super::*;
    pub use ::kvm::x86::svmabi as svm;
    use ::kvm::x86::svmabi::{HostCaps, HwVcpu, Raw, RunErr, RunOut};
    pub fn svm_raw() -> Raw { let mut r = MaybeUninit::<Raw>::uninit(); unsafe { sys::kapi_kvm_x86_raw(r.as_mut_ptr() as *mut u8); r.assume_init() } }
    pub fn svm_selftest_counts() -> (u32, u32) { let mut o = [0u32; 2]; unsafe { sys::kapi_kvm_x86_selftest_counts(o.as_mut_ptr()) }; (o[0], o[1]) }
    /// Probed once by the kernel (before /dev/kvm exists); cached here: it is read on exits.
    pub fn caps() -> Option<HostCaps> {
        static STATE: AtomicUsize = AtomicUsize::new(0); // 0 unknown, 1 none, 2 have
        static mut CAPS: MaybeUninit<HostCaps> = MaybeUninit::uninit();
        match STATE.load(Ordering::Acquire) {
            1 => None,
            2 => Some(unsafe { (*core::ptr::addr_of!(CAPS)).assume_init() }),
            _ => {
                let mut c = MaybeUninit::<HostCaps>::uninit();
                if unsafe { sys::kapi_kvm_x86_caps(c.as_mut_ptr() as *mut u8) } {
                    // Racing first callers write the same value.
                    unsafe { (*core::ptr::addr_of_mut!(CAPS)).write(c.assume_init()) };
                    STATE.store(2, Ordering::Release);
                    Some(unsafe { c.assume_init() })
                } else { STATE.store(1, Ordering::Release); None }
            }
        }
    }
    pub fn set_ibpb_exit(on: bool) { unsafe { sys::kapi_kvm_x86_ibpb(owner(), 0, on as u64) }; }
    pub fn ibpb_exit() -> bool { unsafe { sys::kapi_kvm_x86_ibpb(owner(), 1, 0) != 0 } }
    pub fn ibpb_exit_count() -> u64 { unsafe { sys::kapi_kvm_x86_ibpb(owner(), 2, 0) } }
    pub fn kick(cpu: usize) { unsafe { sys::kapi_kvm_x86_kick(cpu) } }
    pub fn arm_deadline(ns: u64) { unsafe { sys::kapi_kvm_x86_arm_deadline(ns) } }
    pub fn tsc_coherent() -> bool { unsafe { sys::kapi_kvm_x86_tsc_coherent() } }
    extern "C" fn abort_tramp(ctx: *mut u8) -> bool { let f = unsafe { &*(ctx as *const &dyn Fn() -> bool) }; f() }
    pub unsafe fn run(hw: &mut HwVcpu, check: bool, abort: Option<&dyn Fn() -> bool>) -> Result<RunOut, RunErr> {
        let mut o = MaybeUninit::<Result<RunOut, RunErr>>::uninit();
        let (f, ctx): (Option<extern "C" fn(*mut u8) -> bool>, *mut u8) = match abort.as_ref() {
            Some(a) => (Some(abort_tramp), a as *const &dyn Fn() -> bool as *mut u8),
            None => (None, core::ptr::null_mut()),
        };
        if !unsafe { sys::kapi_kvm_x86_run(owner(), hw as *mut HwVcpu as *mut u8, check, f, ctx, o.as_mut_ptr() as *mut u8) } { return Err(RunErr::NoSvm); }
        unsafe { o.assume_init() }
    }
}

// ---- aarch64 arch ----
#[cfg(target_arch = "aarch64")]
pub mod a64 {
    use super::*;
    pub use super::super::vgic_hw::{V2Hw, V3Hw};
    use ::kvm::hw::{IchState, RawExit, VcpuHw};
    pub const SGI_KVM_KICK: u32 = 2;
    pub const PPI_KVM_MAINT: u32 = 25;

    /// `[is_v3, gicd, gich, gicv, maint_intid, ppi_virt_timer_guest]`: boot-time constants, read on demand.
    fn info(i: usize) -> u64 {
        static READY: AtomicUsize = AtomicUsize::new(0);
        static V: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
        if READY.load(Ordering::Acquire) == 0 {
            let mut v = [0u64; 6];
            unsafe { sys::kapi_kvm_a64_gic_info(v.as_mut_ptr()) };
            for k in 0..6 { V[k].store(v[k], Ordering::Relaxed); }
            READY.store(1, Ordering::Release);
        }
        V[i].load(Ordering::Relaxed)
    }
    pub fn gic_is_v3() -> bool { info(0) != 0 }
    /// The kernel installs the kick SGI, maintenance PPI and vtimer PPI handlers with `set_kick_hook`.
    pub fn gic_register_handler(_id: u32, _f: fn()) {}
    pub fn gic_send_sgi(cpu: usize, id: u32) { unsafe { sys::kapi_kvm_a64_gic_send_sgi(owner(), cpu, id) } }
    pub fn gic_ppi_virt_timer_guest() -> u32 { info(5) as u32 }
    pub fn gic_ppi_set_enabled(id: u32, on: bool) { unsafe { sys::kapi_kvm_a64_gic_ppi_enable(owner(), id, on) } }
    pub fn gic_gicd_base() -> usize { info(1) as usize }
    pub fn gic_gich_base() -> usize { info(2) as usize }
    pub fn gic_gicv_base() -> usize { info(3) as usize }
    pub fn gic_maint_intid() -> u32 { info(4) as u32 }
    pub fn gic_set_v2_frames(gich: usize, gicv: usize, maint: u32) { unsafe { sys::kapi_kvm_a64_gic_v2_frames(owner(), gich, gicv, maint) } }
    /// The kernel walks the device tree (and applies the Pi 5 GIC-400 fallback): `[gich, gicv, maint]`.
    pub fn gicv2_dt_frames() -> Option<(usize, usize, u32)> {
        let mut v = [0u64; 3];
        if unsafe { sys::kapi_kvm_a64_gicv2_dt(v.as_mut_ptr()) } { Some((v[0] as usize, v[1] as usize, v[2] as u32)) } else { None }
    }
    pub unsafe fn fpsimd_save_live(buf: *mut u8) { unsafe { sys::kapi_kvm_a64_fpsimd(owner(), 0, buf) } }
    pub unsafe fn fpsimd_load_live(buf: *const u8) { unsafe { sys::kapi_kvm_a64_fpsimd(owner(), 1, buf as *mut u8) } }
    // timer / hyp
    pub fn timer_freq() -> u64 {
        static F: AtomicU64 = AtomicU64::new(0);
        let f = F.load(Ordering::Relaxed);
        if f != 0 { return f; }
        let f = unsafe { sys::kapi_kvm_a64_timer_freq() }; F.store(f, Ordering::Relaxed); f
    }
    pub fn timer_arm_deadline(ns: u64) { unsafe { sys::kapi_kvm_a64_timer_arm_deadline(ns) } }
    pub fn hyp_vhe() -> bool { unsafe { sys::kapi_kvm_a64_hyp_vhe() } }
    // world switch, tlb, bhb; the ICH_* accessors and the GICH frame code are the module's own copy of vgic_hw.rs
    pub unsafe fn enter(hw: &mut VcpuHw) -> RawExit {
        let mut o = MaybeUninit::<RawExit>::uninit();
        unsafe { sys::kapi_kvm_a64_enter(owner(), hw as *mut VcpuHw as *mut u8, o.as_mut_ptr() as *mut u8); o.assume_init() }
    }
    pub unsafe fn tlbi_all() { unsafe { sys::kapi_kvm_a64_tlbi(owner(), 0, 0, 0, 0) } }
    pub unsafe fn tlbi_ipa(vttbr: u64, ipa: u64) { unsafe { sys::kapi_kvm_a64_tlbi(owner(), 1, vttbr, ipa, 0) } }
    pub unsafe fn tlbi_range(vttbr: u64, ipa: u64, len: u64) { unsafe { sys::kapi_kvm_a64_tlbi(owner(), 2, vttbr, ipa, len) } }
    pub unsafe fn tlbi_vmid(vttbr: u64) { unsafe { sys::kapi_kvm_a64_tlbi(owner(), 3, vttbr, 0, 0) } }
    pub unsafe fn tlbi_local_vcpu(vttbr: u64) { unsafe { sys::kapi_kvm_a64_tlbi(owner(), 4, vttbr, 0, 0) } }
    pub fn bhb_init() -> ::kvm::bhb::Mitigation {
        let mut o = MaybeUninit::<::kvm::bhb::Mitigation>::uninit();
        unsafe { sys::kapi_kvm_a64_bhb_init(owner(), o.as_mut_ptr() as *mut u8); o.assume_init() }
    }
    pub fn gich_va() -> usize { super::super::vgic_hw::gich_va() }
    pub fn set_gich_va(va: usize) { super::super::vgic_hw::set_gich_va(va) }
    pub fn v3_vtr() -> u64 { super::super::vgic_hw::v3_vtr() }
    pub fn enable_v3_guest_access() { super::super::vgic_hw::enable_v3_guest_access() }
    pub fn restore_v3(st: &IchState) { super::super::vgic_hw::restore_v3(st) }
    pub fn save_v3(st: &mut IchState) { super::super::vgic_hw::save_v3(st) }

    // mm / address space
    pub fn ioremap_uncached(pa: u64, len: usize) -> Option<usize> { let mut va = 0usize; if unsafe { sys::kapi_kvm_a64_ioremap_uncached(owner(), pa, len, &mut va) } { Some(va) } else { None } }
    pub fn vmap_tagged(pa: u64) -> Option<usize> { let mut va = 0usize; if unsafe { sys::kapi_kvm_a64_vmap_tagged(owner(), pa, &mut va) } { Some(va) } else { None } }
    pub fn iounmap(va: usize) { unsafe { sys::kapi_kvm_a64_iounmap(owner(), va) } }
    pub fn mtetag_is_marked(pa: usize) -> bool { unsafe { sys::kapi_kvm_a64_mtetag_is_marked(pa) } }
    /// The kernel's copy hook calls `MTE_COPY` through the ops table's `mte_copy`.
    pub fn mtetag_set_copy_hook(f: fn(usize, usize) -> bool) { super::super::MTE_COPY.store(f as usize, Ordering::Release); unsafe { sys::kapi_kvm_hook(owner(), 1, true) }; }
    struct WriteCall { f: fn(*mut u8) -> bool, ctx: *mut u8 }
    extern "C" fn write_tramp(c: *mut u8) -> bool { let c = unsafe { &*(c as *const WriteCall) }; (c.f)(c.ctx) }
    pub fn mtetag_set_tagged(pa: usize, write: fn(*mut u8) -> bool, ctx: *mut u8) -> bool {
        let mut c = WriteCall { f: write, ctx };
        unsafe { sys::kapi_kvm_a64_mtetag_set_tagged(owner(), pa, write_tramp, &mut c as *mut WriteCall as *mut u8) }
    }
    static CLEAR: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn clear_tramp(pa: usize) -> bool { let p = CLEAR.load(Ordering::Acquire); if p == 0 { false } else { unsafe { core::mem::transmute::<usize, fn(usize) -> bool>(p)(pa) } } }
    /// `clear` is the one static function of the body: storing it before every call is idempotent.
    pub fn mtetag_prepare(pa: usize, clear: fn(usize) -> bool) -> bool {
        CLEAR.store(clear as usize, Ordering::Release);
        unsafe { sys::kapi_kvm_a64_mtetag_prepare(owner(), pa, clear_tramp) }
    }
    pub fn pin_user_page(hva: usize, write: bool) -> Option<usize> {
        let mut pa = 0usize; if unsafe { sys::kapi_kvm_pin_user_page(owner(), hva, write, &mut pa) } { Some(pa) } else { None }
    }
    pub fn vma_range_mte_allowed(hva: u64, len: u64) -> bool { unsafe { sys::kapi_kvm_vma_range_mte(hva, len) } }
}
