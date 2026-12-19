//! kapi exports: allowlisted cross-CPU MSR read and CPU topology (lane msrcall). Read only, no wrmsr.
//! x86_64 only; other arches return -ENOSYS.
use super::*;

/// Read `msr` on logical CPU `cpu` (`-1` = package scope) into `*out`. 0 ok, -1 (EPERM) MSR not on
/// the allowlist, -19 (ENODEV) no such CPU, -11 (EAGAIN) the CPU did not answer in ~15 ms, -5 (EIO) the
/// MSR faulted, -22 null `out`, -38 not x86_64.
#[no_mangle]
pub extern "C" fn kapi_rdmsr_allowed(cpu: i32, msr: u32, out: *mut u64) -> i64 {
    if out.is_null() { return -22; }
    #[cfg(target_arch = "x86_64")]
    {
        let mut v = 0u64;
        let r = arch_x86_64::msr::rdmsr_allowed_on(cpu, msr, &mut v);
        if r == 0 { unsafe { *out = v; } }
        r
    }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = (cpu, msr); -38 }
}

/// `out[0..4] = [apic id, smt id, core id, package id]` of logical CPU `cpu`. 0 ok, -19 no such CPU.
#[no_mangle]
pub extern "C" fn kapi_cpu_topo(cpu: u32, out: *mut u32) -> i64 {
    if out.is_null() { return -22; }
    #[cfg(target_arch = "x86_64")]
    {
        match arch_x86_64::msr::cpu_topo(cpu as usize) {
            Some(t) => { unsafe { core::ptr::copy_nonoverlapping(t.as_ptr(), out, 4); } 0 }
            None => -19,
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = cpu; -38 }
}

/// Number of logical CPUs that answer (the dense indices `0..n`).
#[no_mangle]
pub extern "C" fn kapi_cpu_count() -> u32 {
    #[cfg(target_arch = "x86_64")]
    { arch_x86_64::cpus::assigned() as u32 }
    #[cfg(not(target_arch = "x86_64"))]
    { 0 }
}

macro_rules! ks { ($n:literal, $f:ident) => { KSym { name: concat!($n, "\0").as_ptr(), addr: $f as *const () } }; }
#[used] #[link_section = ".ksymtab"] static MSR_KSYMS: [KSym; 3] = [
    ks!("kapi_rdmsr_allowed", kapi_rdmsr_allowed),
    ks!("kapi_cpu_topo", kapi_cpu_topo),
    ks!("kapi_cpu_count", kapi_cpu_count),
];
