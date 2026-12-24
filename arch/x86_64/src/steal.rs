//! KVM paravirtual steal time (MSR_KVM_STEAL_TIME,
//! Documentation/virt/kvm/x86/msr.rst).
//!
//! Under KVM a vCPU the host descheduled keeps "running" as far as the guest's
//! clock goes, so a busy neighbour on the host charges its wall time to
//! whatever task the guest had on that vCPU. The host publishes, per vCPU, a
//! `kvm_steal_time` record whose `steal` field accumulates the nanoseconds the
//! vCPU was runnable but not running. The scheduler subtracts it from a
//! dispatch's runtime as Linux does (`update_rq_clock_task`), and /proc/stat
//! reports it in the steal column. Absent the feature (TCG, bare metal) every
//! function reports 0 and nothing is registered.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

const MSR_KVM_STEAL_TIME: u32 = 0x4b56_4d03;
/// `kvm_steal_time` is 64 bytes; one cache line per vCPU.
const STRIDE: usize = 64;
/// Order of the buddy allocation holding the records (4 pages).
const ORDER: usize = 2;
const MAX: usize = (4096 << ORDER) / STRIDE;

static ALLOWED: AtomicBool = AtomicBool::new(true);
/// 0 = not probed, 1 = probing, 2 = unavailable, otherwise the records' phys.
static PHYS: AtomicUsize = AtomicUsize::new(0);
static REGISTERED: [AtomicBool; MAX] = [const { AtomicBool::new(false) }; MAX];
static NREG: AtomicU32 = AtomicU32::new(0);
/// The last consistent value read per CPU (returned when the retries run out).
static LAST: [AtomicU64; MAX] = [const { AtomicU64::new(0) }; MAX];

pub fn set_allowed(on: bool) { ALLOWED.store(on, Ordering::Relaxed); }

/// KVM_FEATURE_STEAL_TIME (CPUID.40000001H:EAX bit 5) on a KVM host.
fn available() -> bool { kvm_features() & (1 << 5) != 0 }

/// CPUID.40000001H:EAX, the KVM feature bits; 0 when the host is not KVM.
pub(crate) fn kvm_features() -> u32 {
    use core::arch::x86_64::__cpuid;
    if __cpuid(1).ecx & (1 << 31) == 0 { return 0; }
    let hv = __cpuid(0x4000_0000);
    if hv.ebx != 0x4b4d_564b || hv.ecx != 0x564b_4d56 || hv.edx != 0x4d { return 0; }
    // Old KVM reports 0 as the top leaf and still has the features leaf (Linux does the same).
    if hv.eax != 0 && hv.eax < 0x4000_0001 { return 0; }
    __cpuid(0x4000_0001).eax
}

fn base() -> Option<usize> {
    let p = PHYS.load(Ordering::Acquire);
    if p > 2 { Some(p) } else { None }
}

/// Allocate the records once (first caller wins).
fn probe() -> Option<usize> {
    loop {
        match PHYS.load(Ordering::Acquire) {
            0 => {
                if PHYS.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_err() { continue; }
                if !ALLOWED.load(Ordering::Relaxed) || !available() {
                    PHYS.store(2, Ordering::Release);
                    return None;
                }
                match mm::buddy::alloc(ORDER) {
                    Some(phys) => {
                        unsafe { core::ptr::write_bytes(mm::phys_to_virt(phys) as *mut u8, 0, 4096 << ORDER); }
                        PHYS.store(phys, Ordering::Release);
                        return Some(phys);
                    }
                    None => { PHYS.store(2, Ordering::Release); return None; }
                }
            }
            1 => core::hint::spin_loop(),
            2 => return None,
            p => return Some(p),
        }
    }
}

/// Cumulative steal nanoseconds of `cpu`. Called by `cpu` itself from its
/// scheduler loop: registers the CPU's record with the host on the first call.
/// 0 when the feature is absent.
pub fn steal_ns_self(cpu: usize) -> u64 {
    if cpu >= MAX { return 0; }
    if !REGISTERED[cpu].load(Ordering::Relaxed) {
        let Some(phys) = probe() else { return 0 };
        unsafe { super::apic::wrmsr(MSR_KVM_STEAL_TIME, (phys + cpu * STRIDE) as u64 | 1); }
        REGISTERED[cpu].store(true, Ordering::Relaxed);
        NREG.fetch_add(1, Ordering::Relaxed);
    }
    read(cpu)
}

/// Cumulative steal nanoseconds of `cpu`, read from any CPU (0 until `cpu`
/// has registered).
pub fn steal_ns(cpu: usize) -> u64 {
    if cpu >= MAX || NREG.load(Ordering::Relaxed) == 0 || !REGISTERED[cpu].load(Ordering::Relaxed) { return 0; }
    read(cpu)
}

/// `cpu` has registered its record.
pub fn known(cpu: usize) -> bool { cpu < MAX && REGISTERED[cpu].load(Ordering::Relaxed) }

fn read(cpu: usize) -> u64 {
    let Some(phys) = base() else { return 0 };
    let rec = (mm::phys_to_virt(phys) + cpu * STRIDE) as *const u8;
    // `version` (offset 8) is odd while the host rewrites the record.
    unsafe {
        for _ in 0..1000 {
            let v0 = core::ptr::read_volatile(rec.add(8) as *const u32);
            if v0 & 1 != 0 { core::hint::spin_loop(); continue; }
            core::sync::atomic::fence(Ordering::Acquire);
            let s = core::ptr::read_volatile(rec as *const u64);
            core::sync::atomic::fence(Ordering::Acquire);
            if core::ptr::read_volatile(rec.add(8) as *const u32) == v0 {
                LAST[cpu].store(s, Ordering::Relaxed);
                return s;
            }
        }
    }
    LAST[cpu].load(Ordering::Relaxed)
}

/// Resume from S3, on the CPU itself: the vCPU reset cleared the MSR. The host adds to the value in the record, so the total
/// goes on where it was.
pub fn resume_self(cpu: usize) {
    if cpu >= MAX || !REGISTERED[cpu].load(Ordering::Relaxed) { return; }
    if let Some(phys) = base() {
        unsafe { super::apic::wrmsr(MSR_KVM_STEAL_TIME, (phys + cpu * STRIDE) as u64 | 1); }
    }
}

/// Stop the host writing this CPU's record (call on the CPU itself, on every
/// path that leaves this kernel for good: kexec, reboot, panic halt). The
/// record is ordinary RAM the next kernel may reuse.
pub fn disable_self() {
    if NREG.load(Ordering::Relaxed) == 0 { return; }
    unsafe { super::apic::wrmsr(MSR_KVM_STEAL_TIME, 0); }
}

/// The feature is in use (some vCPU registered).
pub fn active() -> bool { NREG.load(Ordering::Relaxed) != 0 }
