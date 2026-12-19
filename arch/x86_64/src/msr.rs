//! Cross-CPU MSR read (`rdmsr_on_cpu`), one allowlist for every reader.
//!
//! The caller on CPU A asks CPU B for an MSR through a single global request slot and IPI vector
//! [`MSR_CALL_VECTOR`]; B's handler runs [`cpufreq::rdmsr_safe`] and publishes the result. The
//! caller spins up to ~15 ms (TSC-bounded), then cancels the request and gives up (`-EAGAIN`). Writes go through the
//! same slot but only for the RAPL power-limit MSRs ([`wrmsr_allowed`]; the powercap provider is the one user).
//! Used by the thermal (coretemp) and powercap/PMC drivers through the `kapi_rdmsr_allowed` / `kapi_wrmsr_allowed` exports.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::{apic, cpufreq, cpus};

/// IPI vector of the cross-CPU call (next to 0xFD TLB shootdown and 0xFC KVM kick).
pub const MSR_CALL_VECTOR: u32 = 0xFB;

pub const EPERM: i64 = -1;
pub const EIO: i64 = -5;
pub const EAGAIN: i64 = -11;
pub const ENODEV: i64 = -19;

const IDLE: u32 = 0;
const PENDING: u32 = 1;
const OK: u32 = 2;
const FAULT: u32 = 3;
const BUSY: u32 = 4;

static LOCK: AtomicBool = AtomicBool::new(false);
static STATE: AtomicU32 = AtomicU32::new(IDLE);
static TARGET: AtomicU32 = AtomicU32::new(0);
static MSR: AtomicU32 = AtomicU32::new(0);
static VALUE: AtomicU64 = AtomicU64::new(0);
/// 0 = read `MSR`, 1 = write `WVAL` to it.
static OP: AtomicU32 = AtomicU32::new(0);
static WVAL: AtomicU64 = AtomicU64::new(0);

/// Timeout in TSC cycles (~15 ms at 4 GHz). A halted vCPU under KVM can take well over 1 ms to wake, so the
/// 1 ms of the design measured as -EAGAIN on the first call; real answers come back in microseconds.
const TIMEOUT_TSC: u64 = 60_000_000;

/// The read-only MSRs a module or userspace reader may ask for.
pub fn rdmsr_allowed(msr: u32) -> bool {
    matches!(msr,
        0x10                                   // IA32_TIME_STAMP_COUNTER
        | 0xCE                                 // MSR_PLATFORM_INFO
        | 0xE2                                 // MSR_PKG_CST_CONFIG_CONTROL
        | 0x19C                                // IA32_THERM_STATUS
        | 0x1A2                                // MSR_TEMPERATURE_TARGET
        | 0x1B1                                // IA32_PACKAGE_THERM_STATUS
        | 0x1FC                                // MSR_POWER_CTL
        | 0xC000_0103                          // IA32_TSC_AUX (per-CPU id; the msrcall ktest tags CPUs with it)
        | 0x3F8..=0x3FA | 0x3FC..=0x3FE        // package C3/C6/C7, core C3/C6/C7 residency
        | 0x60D                                // package C2 residency
        | 0x630..=0x632                        // package C8/C9/C10 residency
        | 0x606 | 0x610 | 0x611 | 0x614        // RAPL: unit, PKG limit, PKG energy, PKG info
        | 0x619 | 0x639 | 0x641               // RAPL: DRAM, PP0, PP1 energy
        | 0x618 | 0x638 | 0x640 | 0x64D | 0x65C) // RAPL: DRAM / PP0 / PP1 / PSYS limit (read-modify-write), PSYS energy
}

/// The only MSRs a module may write: the RAPL power limits (PKG, DRAM, PP0, PP1, PSYS).
pub fn wrmsr_allowed(msr: u32) -> bool { matches!(msr, 0x610 | 0x618 | 0x638 | 0x640 | 0x65C) }

/// IPI target handler body (vector 0xFB), runs on the CPU being asked.
pub fn call_irq_body() {
    let me = unsafe { crate::smp::arch_cpu_id() } as u32;
    if TARGET.load(Ordering::Acquire) != me { return; } // cheap pre-check: do not disturb a request for another CPU
    // Claim first, then re-check the target: a late IPI must not answer a request meant for another CPU.
    if STATE.compare_exchange(PENDING, BUSY, Ordering::AcqRel, Ordering::Relaxed).is_err() { return; }
    if TARGET.load(Ordering::Acquire) != me { STATE.store(PENDING, Ordering::Release); return; }
    if OP.load(Ordering::Relaxed) == 1 {
        let ok = cpufreq::wrmsr_safe(MSR.load(Ordering::Relaxed), WVAL.load(Ordering::Relaxed));
        STATE.store(if ok { OK } else { FAULT }, Ordering::Release);
        return;
    }
    match cpufreq::rdmsr_safe(MSR.load(Ordering::Relaxed)) {
        Some(v) => { VALUE.store(v, Ordering::Relaxed); STATE.store(OK, Ordering::Release); }
        None => STATE.store(FAULT, Ordering::Release),
    }
}

/// Read `msr` on logical CPU `cpu` (no allowlist check). 0 ok / negative errno.
fn rdmsr_on(cpu: usize, msr: u32, out: &mut u64) -> i64 { msr_on(cpu, 0, msr, 0, out) }

/// `op` 0 = read, 1 = write `val`.
fn msr_on(cpu: usize, op: u32, msr: u32, val: u64, out: &mut u64) -> i64 {
    let dest = cpus::apic_id_of(cpu);
    if dest == cpus::NO_APIC || cpu >= cpus::assigned() { return ENODEV; }
    sched::preempt_disable();
    let r = rdmsr_on_pinned(cpu, dest, op, msr, val, out);
    sched::preempt_enable();
    r
}

fn rdmsr_on_pinned(cpu: usize, dest: u32, op: u32, msr: u32, val: u64, out: &mut u64) -> i64 {
    if unsafe { crate::smp::arch_cpu_id() } == cpu {
        if op == 1 { return if cpufreq::wrmsr_safe(msr, val) { 0 } else { EIO }; }
        return match cpufreq::rdmsr_safe(msr) { Some(v) => { *out = v; 0 } None => EIO };
    }
    // Syscalls run with IF=0: while spinning, serve the holder's IPI work (and TLB shootdowns) by hand.
    if sched::irqctx::in_irq() {
        if LOCK.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { return EAGAIN; }
    } else {
        while LOCK.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            call_irq_body();
            super::paging::arch_tlb_service_pending();
            core::hint::spin_loop();
        }
    }
    TARGET.store(cpu as u32, Ordering::Relaxed);
    MSR.store(msr, Ordering::Relaxed);
    OP.store(op, Ordering::Relaxed);
    WVAL.store(val, Ordering::Relaxed);
    STATE.store(PENDING, Ordering::Release);
    unsafe { apic::send_ipi(dest, apic::ICR_ASSERT | MSR_CALL_VECTOR); }
    let start = unsafe { core::arch::x86_64::_rdtsc() };
    let mut r = EAGAIN;
    let mut last = start;
    loop {
        let s = STATE.load(Ordering::Acquire);
        if s == OK { if op == 0 { *out = VALUE.load(Ordering::Relaxed); } r = 0; break; }
        if s == FAULT { r = EIO; break; }
        if s == PENDING && unsafe { core::arch::x86_64::_rdtsc() }.wrapping_sub(start) > TIMEOUT_TSC {
            // Cancel; if the target claimed it meanwhile, wait for its (short) result.
            if STATE.compare_exchange(PENDING, IDLE, Ordering::AcqRel, Ordering::Relaxed).is_ok() { break; }
            continue;
        }
        // Re-send the IPI every ~1 ms (about 4M cycles) while still unclaimed: it is idempotent (CAS), and it
        // repairs an IPI swallowed by a late handler that claimed and restored the slot.
        if s == PENDING && unsafe { core::arch::x86_64::_rdtsc() }.wrapping_sub(last) > 4_000_000 {
            last = unsafe { core::arch::x86_64::_rdtsc() };
            unsafe { apic::send_ipi(dest, apic::ICR_ASSERT | MSR_CALL_VECTOR); }
        }
        // We hold LOCK, so nobody targets us: only the TLB side needs serving here.
        super::paging::arch_tlb_service_pending();
        core::hint::spin_loop();
    }
    STATE.store(IDLE, Ordering::Release);
    LOCK.store(false, Ordering::Release);
    r
}

/// Allowlisted cross-CPU read. `cpu < 0` = package scope (the boot CPU). 0 ok, -EPERM (not
/// allowlisted), -ENODEV (no such CPU), -EAGAIN (target did not answer), -EIO (the MSR faulted).
pub fn rdmsr_allowed_on(cpu: i32, msr: u32, out: &mut u64) -> i64 {
    if !rdmsr_allowed(msr) { return EPERM; }
    rdmsr_on(if cpu < 0 { 0 } else { cpu as usize }, msr, out)
}

/// Allowlisted cross-CPU write (RAPL power limits only). Same errors as [`rdmsr_allowed_on`]. Callers enforce
/// CAP_SYS_ADMIN (the sysfs server checks the writer's caps before calling the powercap provider).
pub fn wrmsr_allowed_on(cpu: i32, msr: u32, val: u64) -> i64 {
    if !wrmsr_allowed(msr) { return EPERM; }
    let mut dummy = 0u64;
    msr_on(if cpu < 0 { 0 } else { cpu as usize }, 1, msr, val, &mut dummy)
}

/// (apic id, smt id, core id, package id) of logical CPU `cpu`, from CPUID leaf 0xB level shifts.
pub fn cpu_topo(cpu: usize) -> Option<[u32; 4]> {
    let apic = cpus::apic_id_of(cpu);
    if apic == cpus::NO_APIC || cpu >= cpus::assigned() { return None; }
    let (mut smt_bits, mut pkg_bits) = (0u32, 0u32);
    unsafe {
        if core::arch::x86_64::__cpuid(0).eax >= 0xB {
            let l0 = core::arch::x86_64::__cpuid_count(0xB, 0);
            let l1 = core::arch::x86_64::__cpuid_count(0xB, 1);
            if (l0.ecx >> 8) & 0xFF == 1 && l0.ebx != 0 { smt_bits = l0.eax & 0x1F; }
            pkg_bits = if (l1.ecx >> 8) & 0xFF == 2 && l1.ebx != 0 { l1.eax & 0x1F } else { smt_bits };
        }
    }
    let mask = |b: u32| if b >= 32 { u32::MAX } else { (1u32 << b) - 1 };
    Some([apic, apic & mask(smt_bits), (apic >> smt_bits) & mask(pkg_bits - smt_bits.min(pkg_bits)),
          if pkg_bits >= 32 { 0 } else { apic >> pkg_bits }])
}
