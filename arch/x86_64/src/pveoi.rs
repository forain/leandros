//! KVM paravirtual EOI (MSR_KVM_PV_EOI_EN, Documentation/virt/kvm/x86/msr.rst).
//!
//! Without a hardware-virtualised APIC every end-of-interrupt is an MSR write that leaves the guest. The host can
//! instead set bit 0 of a word in guest memory when it injects an interrupt whose EOI it need not see at once: the
//! guest clears the bit and skips the write, the host finds it cleared at its next exit. Bit not set: the real EOI
//! is needed. Only the vCPU itself touches its word (the host while the vCPU does not run), so one
//! instruction without a lock prefix is enough. `pveoi=0` turns it off; TCG and bare metal never have it.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const MSR_KVM_PV_EOI_EN: u32 = 0x4b56_4d04;
/// A cache line per vCPU: the word is written on every interrupt.
const STRIDE: usize = 64;
const MAX: usize = 4096 / STRIDE;
const _: () = assert!(super::cpus::MAX_CPUS <= MAX);

static ALLOWED: AtomicBool = AtomicBool::new(true);
/// Kernel address of the page with the words; 0 = none (no feature, no memory, not probed yet).
static WORDS: AtomicUsize = AtomicUsize::new(0);
/// 0 = not probed, 1 = a CPU is probing, 2 = done.
static PROBE: AtomicUsize = AtomicUsize::new(0);
/// CPUs that made their one attempt (bit = cpu).
static TRIED: AtomicU64 = AtomicU64::new(0);

pub fn set_allowed(on: bool) { ALLOWED.store(on, Ordering::Relaxed); }

/// Give the host this CPU's word. Called by `cpu` itself from its scheduler loop; does nothing after the first call.
#[inline]
pub fn enable_self(cpu: usize) {
    if cpu >= MAX || TRIED.load(Ordering::Relaxed) & (1 << cpu) != 0 { return; }
    enable_slow(cpu);
}

#[cold]
fn enable_slow(cpu: usize) {
    if PROBE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        // KVM_FEATURE_PV_EOI: CPUID.40000001H:EAX bit 6.
        if ALLOWED.load(Ordering::Relaxed) && super::steal::kvm_features() & (1 << 6) != 0 {
            if let Some(phys) = mm::buddy::alloc(0) {
                let v = mm::phys_to_virt(phys);
                unsafe { core::ptr::write_bytes(v as *mut u8, 0, 4096); }
                WORDS.store(v, Ordering::Release);
                super::cpus::log("[CPUS] KVM paravirtual EOI on\n");
            }
        }
        PROBE.store(2, Ordering::Release);
    }
    // Another CPU is still probing: try again on the next dispatch.
    if PROBE.load(Ordering::Acquire) != 2 { return; }
    TRIED.fetch_or(1 << cpu, Ordering::Relaxed);
    let base = WORDS.load(Ordering::Acquire);
    if base == 0 { return; }
    unsafe { super::apic::wrmsr(MSR_KVM_PV_EOI_EN, mm::virt_to_phys(base + cpu * STRIDE) as u64 | 1); }
}

/// The host said that this interrupt needs no EOI write (and is told that it is finished). Interrupt handlers only:
/// IRQs masked, kernel GS.
#[inline]
pub fn take() -> bool {
    let base = WORDS.load(Ordering::Relaxed);
    if base == 0 { return false; }
    let cpu = unsafe { super::smp::arch_cpu_id() };
    if cpu >= MAX { return false; }
    let set: u8;
    unsafe {
        core::arch::asm!("btr dword ptr [{}], 0", "setc {}", in(reg) base + cpu * STRIDE, out(reg_byte) set, options(nostack));
    }
    set != 0
}

/// Stop the host writing this CPU's word (see `pv_disable_self`).
pub fn disable_self() {
    if active() { unsafe { super::apic::wrmsr(MSR_KVM_PV_EOI_EN, 0); } }
}

pub fn active() -> bool { WORDS.load(Ordering::Relaxed) != 0 }
