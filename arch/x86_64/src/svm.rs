//! AMD SVM host side, part 1 (lane svmvmcb of orch/designs/svm.md): feature probe and the per-CPU
//! enable path (EFER.SVME + VM_HSAVE_PA). There is no VMRUN here. Every CPU runs `init_cpu` at boot:
//! on a CPU without SVM (Intel, TCG, a hypervisor that hides it) it reads CPUID and stops, so the
//! code is inert; with SVM it enables the CPU once as a self-test, logs the result, and disables it
//! again (the design enables per CPU on the first KVM_CREATE_VM, `svm.probe=0` skips even the test).
//! The pure CPUID parsing lives in the `kvm` crate (`kvm::x86::caps`), checked against the golden
//! CPUID dumps; this module only gathers the raw values.
use core::arch::x86_64::__cpuid_count;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::cpufreq::{rdmsr_safe, wrmsr_safe};
use super::cpus::{log, log_dec, MAX_CPUS};

const MSR_EFER: u32 = 0xC000_0080;
const MSR_VM_CR: u32 = 0xC001_0114;
const MSR_VM_HSAVE_PA: u32 = 0xC001_0117;
const EFER_SVME: u64 = 1 << 12;
const VM_CR_SVMDIS: u64 = 1 << 4;

static PROBE: AtomicBool = AtomicBool::new(true);
/// Physical address of each CPU's host-save page (0 = none yet).
static HSAVE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// CPUs where SVME was enabled by `enable_this_cpu` and not disabled again.
static ENABLED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static SELFTEST_OK: AtomicU32 = AtomicU32::new(0);
static SELFTEST_FAIL: AtomicU32 = AtomicU32::new(0);

// The BSP's raw probe values, for the kernel's KVM backend to parse (kvm::x86::caps::SvmRaw).
static RAW_MAX_EXT: AtomicU32 = AtomicU32::new(0);
static RAW_EXT1_ECX: AtomicU32 = AtomicU32::new(0);
static RAW_EAX: AtomicU32 = AtomicU32::new(0);
static RAW_EBX: AtomicU32 = AtomicU32::new(0);
static RAW_EDX: AtomicU32 = AtomicU32::new(0);
static RAW_VM_CR: AtomicU64 = AtomicU64::new(0);

/// Raw SVM probe inputs of the BSP.
#[derive(Clone, Copy, Debug, Default)]
pub struct Raw { pub max_ext_leaf: u32, pub ext1_ecx: u32, pub eax: u32, pub ebx: u32, pub edx: u32, pub vm_cr: u64 }

/// `svm.probe=0` on the command line turns the whole module off.
pub fn configure(probe: Option<u64>) { if let Some(p) = probe { PROBE.store(p != 0, Ordering::Relaxed); } }

/// The BSP's probe values (valid after `init_cpu(0)`).
pub fn raw() -> Raw {
    Raw {
        max_ext_leaf: RAW_MAX_EXT.load(Ordering::Relaxed),
        ext1_ecx: RAW_EXT1_ECX.load(Ordering::Relaxed),
        eax: RAW_EAX.load(Ordering::Relaxed),
        ebx: RAW_EBX.load(Ordering::Relaxed),
        edx: RAW_EDX.load(Ordering::Relaxed),
        vm_cr: RAW_VM_CR.load(Ordering::Relaxed),
    }
}

/// (CPUs whose enable self-test passed, CPUs where it failed).
pub fn selftest_counts() -> (u32, u32) { (SELFTEST_OK.load(Ordering::Relaxed), SELFTEST_FAIL.load(Ordering::Relaxed)) }

fn read_raw() -> Raw {
    let max_ext = unsafe { __cpuid_count(0x8000_0000, 0) }.eax;
    let ext1 = if max_ext >= 0x8000_0001 { unsafe { __cpuid_count(0x8000_0001, 0) }.ecx } else { 0 };
    let (mut eax, mut ebx, mut edx) = (0, 0, 0);
    if ext1 & (1 << 2) != 0 && max_ext >= 0x8000_000A {
        let r = unsafe { __cpuid_count(0x8000_000A, 0) };
        eax = r.eax; ebx = r.ebx; edx = r.edx;
    }
    let vm_cr = if ext1 & (1 << 2) != 0 { rdmsr_safe(MSR_VM_CR).unwrap_or(0) } else { 0 };
    Raw { max_ext_leaf: max_ext, ext1_ecx: ext1, eax, ebx, edx, vm_cr }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableErr { NoSvm, DisabledByFirmware, NoMemory, HsaveRejected, EferRejected }

/// Enable SVM on the calling CPU: allocate (once) its host-save page, point VM_HSAVE_PA at it, set
/// EFER.SVME and read it back. Must run with the IDT loaded; the caller keeps the CPU pinned.
/// Idempotent.
pub fn enable_this_cpu(cpu: usize) -> Result<(), EnableErr> {
    let cpu = cpu.min(MAX_CPUS - 1);
    let r = read_raw();
    if r.ext1_ecx & (1 << 2) == 0 { return Err(EnableErr::NoSvm); }
    if r.vm_cr & VM_CR_SVMDIS != 0 { return Err(EnableErr::DisabledByFirmware); }
    let mut pa = HSAVE[cpu].load(Ordering::Relaxed);
    if pa == 0 {
        let p = mm::buddy::alloc(0).ok_or(EnableErr::NoMemory)?;
        unsafe { core::ptr::write_bytes(mm::phys_to_virt(p) as *mut u8, 0, 4096); }
        pa = p as u64;
        HSAVE[cpu].store(pa, Ordering::Relaxed);
    }
    if !wrmsr_safe(MSR_VM_HSAVE_PA, pa) { return Err(EnableErr::HsaveRejected); }
    let efer = rdmsr_safe(MSR_EFER).ok_or(EnableErr::EferRejected)?;
    if efer & EFER_SVME == 0 && !wrmsr_safe(MSR_EFER, efer | EFER_SVME) { return Err(EnableErr::EferRejected); }
    if rdmsr_safe(MSR_EFER).map_or(true, |e| e & EFER_SVME == 0) { return Err(EnableErr::EferRejected); }
    ENABLED[cpu].store(true, Ordering::Release);
    Ok(())
}

/// Disable SVM on the calling CPU (kexec, reboot, S3 and panic use this lane's later glue).
pub fn disable_this_cpu(cpu: usize) {
    let cpu = cpu.min(MAX_CPUS - 1);
    if let Some(efer) = rdmsr_safe(MSR_EFER) {
        if efer & EFER_SVME != 0 { let _ = wrmsr_safe(MSR_EFER, efer & !EFER_SVME); }
    }
    ENABLED[cpu].store(false, Ordering::Release);
}

pub fn enabled(cpu: usize) -> bool { ENABLED[cpu.min(MAX_CPUS - 1)].load(Ordering::Acquire) }

/// Boot-time probe and enable self-test of CPU `cpu` (the caller is that CPU, IDT loaded).
pub fn init_cpu(cpu: usize) {
    if !PROBE.load(Ordering::Relaxed) { return; }
    let r = read_raw();
    if cpu == 0 {
        RAW_MAX_EXT.store(r.max_ext_leaf, Ordering::Relaxed);
        RAW_EXT1_ECX.store(r.ext1_ecx, Ordering::Relaxed);
        RAW_EAX.store(r.eax, Ordering::Relaxed);
        RAW_EBX.store(r.ebx, Ordering::Relaxed);
        RAW_EDX.store(r.edx, Ordering::Relaxed);
        RAW_VM_CR.store(r.vm_cr, Ordering::Relaxed);
    }
    if r.ext1_ecx & (1 << 2) == 0 { return; } // no SVM: stay silent and inert
    log("[svm] cpu"); log_dec(cpu as u64);
    match enable_this_cpu(cpu) {
        Ok(()) => {
            log(": enable ok (EFER.SVME set, VM_HSAVE_PA=0x");
            hex(HSAVE[cpu.min(MAX_CPUS - 1)].load(Ordering::Relaxed));
            log(")\n");
            disable_this_cpu(cpu);
            SELFTEST_OK.fetch_add(1, Ordering::Relaxed);
        }
        Err(e) => {
            log(": enable FAILED: ");
            log(match e {
                EnableErr::NoSvm => "no SVM",
                EnableErr::DisabledByFirmware => "disabled by firmware (VM_CR.SVMDIS)",
                EnableErr::NoMemory => "no memory for the host-save page",
                EnableErr::HsaveRejected => "VM_HSAVE_PA write rejected",
                EnableErr::EferRejected => "EFER.SVME did not stick",
            });
            log("\n");
            SELFTEST_FAIL.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn hex(mut v: u64) {
    let mut buf = [0u8; 16];
    for i in (0..16).rev() { buf[i] = b"0123456789abcdef"[(v & 15) as usize]; v >>= 4; }
    let start = buf.iter().position(|&c| c != b'0').unwrap_or(15);
    log(core::str::from_utf8(&buf[start..]).unwrap_or("?"));
}
