//! Interim cross-CPU MSR read and CPU topology for the thermal providers (lane coretemp).
//! TODO(T0 msrcall): lane T0 replaces both with the IPI-backed `rdmsr_on` and `kapi_cpu_topo`
//! (orch/designs/lapthermal.md 4.1) and this file is deleted at that merge (same symbol names).
//! Until then only the calling CPU can be read; any other CPU answers -EAGAIN (-11).
use super::*;

/// MSRs a module may read through `kapi_rdmsr_allowed`: therm status, package therm status, temperature target.
const ALLOW: [u32; 3] = [0x19C, 0x1B1, 0x1A2];

/// Value (>= 0) of an allow-listed MSR on `cpu`, else -errno: -1 not allowed, -19 no such CPU / no MSR, -11 not reachable.
#[no_mangle]
pub extern "C" fn kapi_rdmsr_allowed(cpu: u32, msr: u32) -> i64 {
    #[cfg(target_arch = "x86_64")]
    {
        if !ALLOW.contains(&msr) { return -1; }
        if cpu as usize >= sched::active_cpu_count() { return -19; }
        sched::preempt_disable();
        let here = unsafe { sched::cpu_id() } == cpu as usize;
        let r = if here { arch_x86_64::cpufreq::rdmsr_safe(msr).map(|v| (v & (i64::MAX as u64)) as i64).ok_or(-19i64) } else { Err(-11i64) };
        sched::preempt_enable();
        match r { Ok(v) => v, Err(e) => e }
    }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = (cpu, msr, ALLOW); -38 }
}

/// APIC id of dense CPU index `cpu`, or -19.
#[no_mangle]
pub extern "C" fn kapi_cpu_topo(cpu: u32) -> i64 {
    #[cfg(target_arch = "x86_64")]
    {
        let a = arch_x86_64::cpus::apic_id_of(cpu as usize);
        if a == arch_x86_64::cpus::NO_APIC { -19 } else { a as i64 }
    }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = cpu; -38 }
}
