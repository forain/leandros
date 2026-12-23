//! KVM paravirtual clock (pvclock), used as the cross-CPU time reference.
//!
//! Under KVM the hypervisor publishes, per vCPU, a `pvclock_vcpu_time_info`
//! (Documentation/virt/kvm/x86/msr.rst, MSR_KVM_SYSTEM_TIME_NEW): a version
//! (odd while the host rewrites it), the guest TSC value `tsc_timestamp` at
//! which `system_time` (ns on one host-wide timeline) was sampled, the
//! `tsc_to_system_mul` / `tsc_shift` scale, and flags. Bit 0 of the flags
//! (`PVCLOCK_TSC_STABLE_BIT`, advertised by KVM_FEATURE_CLOCKSOURCE_STABLE_BIT)
//! says the host keeps all vCPUs on one master clock, so
//!
//! ```text
//!   ns_i(tsc) = system_time_i + scale(tsc - tsc_timestamp_i)
//! ```
//!
//! gives the same answer on every vCPU whatever offset each vCPU's TSC has.
//!
//! The kernel clock is the TSC (`timer::monotonic_ns`, the vDSO, every timer
//! deadline), so what matters is that all vCPUs' TSCs agree. A ping-pong over a
//! cache line (smp.rs `tsc_sync_*`) cannot do that better than the hypervisor's
//! scheduling jitter (microseconds under KVM). The pvclock pages can: with one
//! system_time, two vCPUs' TSCs differ by exactly
//! `tsc_timestamp_0 - tsc_timestamp_i + scale^-1(system_time_i - system_time_0)`,
//! so each AP reads its own page and the BSP's, removes the difference through
//! `IA32_TSC_ADJUST`, and re-reads to confirm. Afterwards all TSCs tick on one
//! timeline to within a few cycles, and userspace may read it directly.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use super::apic;
use super::pvwatch::{self, Snap, Verdict, Watch, FLAG_STABLE};

/// MSR_KVM_SYSTEM_TIME_NEW (KVM_FEATURE_CLOCKSOURCE2).
const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;
const MSR_TSC_ADJUST: u32 = 0x3B;
const MSR_IA32_TSC: u32 = 0x10;
/// Bytes between consecutive vCPUs' records (one cache line each).
const STRIDE: usize = 64;
const MAX: usize = 4096 / STRIDE;
/// Residual (TSC cycles) above which a CPU is considered unaligned.
const FAIL_CYCLES: i64 = 2_000;

static ALLOWED: AtomicBool = AtomicBool::new(true);
/// Physical page of the per-CPU records; 0 = pvclock not in use.
static PHYS: AtomicUsize = AtomicUsize::new(0);
/// APs whose TSC could not be aligned (or whose clock is not stable).
static FAILED: AtomicU32 = AtomicU32::new(0);
/// The records showed after start-up that the TSCs are not on one timeline any more (`watch`).
static DEGRADED: AtomicBool = AtomicBool::new(false);
/// `tsc_to_system_mul` and `tsc_shift` of the BSP at start-up (`mul << 8 | shift`).
static BOOT_RATE: AtomicU64 = AtomicU64::new(0);
/// Largest residual seen on any AP, in TSC cycles (diagnostic).
static WORST: AtomicU32 = AtomicU32::new(0);

pub fn set_allowed(on: bool) { ALLOWED.store(on, Ordering::Relaxed); }

fn page() -> Option<*const u8> {
    let p = PHYS.load(Ordering::Acquire);
    if p == 0 { None } else { Some(mm::phys_to_virt(p) as *const u8) }
}

fn snap(cpu: usize) -> Option<Snap> { snap_tries(cpu, 1_000_000) }

/// `None` when the record was never written, or stayed under rewrite for `tries` reads.
fn snap_tries(cpu: usize, tries: u32) -> Option<Snap> {
    if cpu >= MAX { return None; }
    let rec = unsafe { page()?.add(cpu * STRIDE) };
    for _ in 0..tries {
        unsafe {
            let v0 = core::ptr::read_volatile(rec as *const u32);
            if v0 & 1 != 0 || v0 == 0 { core::hint::spin_loop(); continue; }
            core::sync::atomic::fence(Ordering::Acquire);
            let s = Snap {
                ts: core::ptr::read_volatile(rec.add(8) as *const u64),
                st: core::ptr::read_volatile(rec.add(16) as *const u64),
                mul: core::ptr::read_volatile(rec.add(24) as *const u32),
                shift: core::ptr::read_volatile(rec.add(28) as *const i8),
                flags: core::ptr::read_volatile(rec.add(29)),
                ver: v0,
            };
            core::sync::atomic::fence(Ordering::Acquire);
            if core::ptr::read_volatile(rec as *const u32) == v0 { return Some(s); }
        }
    }
    None
}

/// KVM with the paravirtual clock and its stability promise.
pub fn available() -> bool {
    use core::arch::x86_64::__cpuid;
    if __cpuid(1).ecx & (1 << 31) == 0 { return false; }
    let hv = __cpuid(0x4000_0000);
    if hv.ebx != 0x4b4d_564b || hv.ecx != 0x564b_4d56 || hv.edx != 0x4d { return false; }
    if hv.eax < 0x4000_0001 { return false; }
    let f = __cpuid(0x4000_0001).eax;
    f & (1 << 3) != 0 && f & (1 << 24) != 0
}

fn register(cpu: usize) {
    let p = PHYS.load(Ordering::Acquire);
    unsafe { apic::wrmsr(MSR_KVM_SYSTEM_TIME_NEW, (p + cpu * STRIDE) as u64 | 1); }
}

/// BSP: register its record and check the host calls the clock stable. After
/// this `aligned()` is true until an AP fails to line up. Needs the buddy
/// allocator.
pub unsafe fn bsp_init() -> bool {
    if !ALLOWED.load(Ordering::Relaxed) || !available() { return false; }
    let Some(phys) = mm::buddy::alloc(0) else { return false };
    core::ptr::write_bytes(mm::phys_to_virt(phys) as *mut u8, 0, 4096);
    PHYS.store(phys, Ordering::Release);
    register(0);
    match snap(0) {
        Some(s) if s.flags & FLAG_STABLE != 0 => {
            BOOT_RATE.store((s.mul as u64) << 8 | s.shift as u8 as u64, Ordering::Relaxed);
            true
        }
        _ => {
            apic::wrmsr(MSR_KVM_SYSTEM_TIME_NEW, 0);
            PHYS.store(0, Ordering::Release);
            mm::buddy::free(phys, 0);
            false
        }
    }
}

/// Every vCPU's TSC is on the one pvclock timeline.
pub fn aligned() -> bool {
    PHYS.load(Ordering::Acquire) != 0 && FAILED.load(Ordering::Acquire) == 0 && !DEGRADED.load(Ordering::Acquire)
}
/// pvclock is the reference at all (BSP registered and stable).
pub fn active() -> bool { PHYS.load(Ordering::Acquire) != 0 }
/// Largest AP residual in TSC cycles (diagnostic).
pub fn worst_residual() -> u32 { WORST.load(Ordering::Relaxed) }

/// `tsc(cpu0) - tsc(cpu)` at one instant, in cycles, or `None`.
fn delta_to_bsp(cpu: usize) -> Option<(i64, Snap)> {
    let (s0, si) = (snap(0)?, snap(cpu)?);
    if s0.flags & si.flags & FLAG_STABLE == 0 { return None; }
    Some((pvwatch::delta(&s0, &si), si))
}

/// AP, early (before it has a CPU slot elsewhere): register `idx`'s record and
/// shift this CPU's TSC onto the BSP's timeline. Returns false when pvclock is
/// not in use (caller falls back to the ping-pong); a CPU that is in use but
/// could not be aligned counts against `aligned()`.
pub unsafe fn sync_ap(idx: usize, has_adjust: bool, khz: u64) -> bool {
    if !active() { return false; }
    if idx >= MAX { FAILED.fetch_add(1, Ordering::AcqRel); return true; }
    register(idx);
    let mut resid = i64::MAX;
    for pass in 0..4 {
        let Some((d, si)) = delta_to_bsp(idx) else { break };
        resid = d;
        if d.abs() <= 3 { break; }
        if pass == 3 { break; }
        if has_adjust {
            let cur = apic::rdmsr(MSR_TSC_ADJUST);
            apic::wrmsr(MSR_TSC_ADJUST, cur.wrapping_add(d as u64));
        } else {
            apic::wrmsr(MSR_IA32_TSC, core::arch::x86_64::_rdtsc().wrapping_add(d as u64));
        }
        // The host rewrites the record on the next VM entry: wait for it.
        for _ in 0..2_000_000 {
            match snap(idx) { Some(n) if n.ver != si.ver => break, _ => core::hint::spin_loop() }
        }
    }
    let ok = resid.abs() <= FAIL_CYCLES;
    WORST.fetch_max(resid.unsigned_abs().min(u32::MAX as u64) as u32, Ordering::Relaxed);
    if !ok { FAILED.fetch_add(1, Ordering::AcqRel); }
    let ns = if khz != 0 { (resid.unsigned_abs() as u128 * 1_000_000 / khz as u128) as u64 } else { 0 };
    super::cpus::log("[TSCSYNC] cpu ");
    super::cpus::log_dec(idx as u64);
    super::cpus::log(if ok { " pvclock-aligned, residual " } else { " pvclock-UNALIGNED, residual " });
    super::cpus::log_dec(ns);
    super::cpus::log(" ns\n");
    true
}

/// BSP tick, about once a second: do the records still say what `sync_ap` found? One read of each
/// CPU's record, no wait. Follows a live migration or a host suspend (see `pvwatch.rs`); a changed
/// TSC rate is only reported, the clock keeps the rate of start-up.
pub fn watch(khz: u64) {
    // Only the BSP's tick handler gets here, never nested.
    static mut WATCH: Watch = Watch::new();
    static RATE_LOGGED: AtomicBool = AtomicBool::new(false);
    if !active() { return; }
    let Some(s0) = snap_tries(0, 4) else { return };
    let limit = khz / 100; // 10 us
    let mut v = Verdict::Coherent;
    for cpu in 1..MAX {
        // Never written: not started. Under rewrite: the next check sees it.
        let Some(si) = snap_tries(cpu, 4) else { continue };
        match pvwatch::judge(&s0, &si, limit) {
            Verdict::Coherent => {}
            bad => { v = bad; if bad == Verdict::Unstable { break; } }
        }
    }
    if s0.flags & FLAG_STABLE == 0 { v = Verdict::Unstable; }
    let b = BOOT_RATE.load(Ordering::Relaxed);
    if pvwatch::rate_changed(((b >> 8) as u32, b as u8 as i8), (s0.mul, s0.shift)) && !RATE_LOGGED.swap(true, Ordering::Relaxed) {
        super::cpus::log("[TSCSYNC] the host changed the TSC rate: the clock runs at the old one until reboot\n");
    }
    // SAFETY: one user, see above.
    if let Some(degraded) = unsafe { (*core::ptr::addr_of_mut!(WATCH)).step(v, || super::timer::raw_passed_clamp(limit)) } {
        DEGRADED.store(degraded, Ordering::Release);
        super::timer::update_coherence();
        sched::clock_publish(); // user mode stops or resumes reading the TSC
        super::cpus::log(match (degraded, v) {
            (false, _) => "[TSCSYNC] the TSCs agree again: direct TSC reads on\n",
            (true, Verdict::Unstable) => "[TSCSYNC] the host's clock is not stable any more: clamped clock, vDSO off\n",
            (true, _) => "[TSCSYNC] the vCPUs' TSCs drifted apart: clamped clock, vDSO off\n",
        });
    }
}

/// Resume from S3, IRQs off, on the CPU itself: the sleep reset the vCPU and with it the MSR, so the host stopped writing the
/// record and `watch` would judge the values from before the sleep. Only the boot CPU sleeps (S3 needs `nosmp`); a CPU
/// started later registers in `sync_ap`. The rate of start-up stays: the clock keeps it too.
pub fn resume_self(cpu: usize) {
    if !active() || cpu >= MAX { return; }
    let before = snap_tries(cpu, 4).map(|s| s.ver);
    register(cpu);
    // The host writes the record before it runs this vCPU again; a record that did not change is the old one.
    let now = snap_tries(cpu, 1000);
    super::cpus::log(match &now {
        Some(s) if Some(s.ver) == before => "[TSCSYNC] resume: the host does not write the clock record\n",
        Some(s) if s.flags & FLAG_STABLE != 0 => "[TSCSYNC] resume: clock record registered again\n",
        Some(_) => "[TSCSYNC] resume: clock record registered again, not stable\n",
        None => "[TSCSYNC] resume: the clock record is not readable\n",
    });
}

/// Stop the host updating this CPU's kvmclock record (call on the CPU itself
/// on every path that leaves this kernel for good: kexec, reboot, panic
/// halt). The record is ordinary RAM the next kernel may reuse.
pub fn disable_self() {
    if PHYS.load(Ordering::Acquire) == 0 { return; }
    unsafe { apic::wrmsr(MSR_KVM_SYSTEM_TIME_NEW, 0); }
}
