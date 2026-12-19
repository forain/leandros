//! Intel RAPL powercap provider: the SAME source is built into the kernel (`CONFIG_INTEL_RAPL=y`, `kernel/src/powercap_rapl.rs`)
//! and into `modules/intel-rapl` (`=m`). It serves `/sys/class/powercap/intel-rapl:*` (energy counters, long-term power limits)
//! through `env::register`. Every MSR access goes through the kernel's allowlisted exports (`env::rdmsr` / `env::wrmsr`:
//! reads of the RAPL / residency / thermal MSRs, writes of the RAPL power-limit MSRs only); the sysfs server checks
//! CAP_SYS_ADMIN before it calls `set_limit_uw`. `rapl.sim=1` swaps the MSR backend for a fake one (QEMU has no RAPL).
use super::env;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use kmod_abi::powercap::{KPowercapOps, DOM_COUNT};

const MSR_RAPL_POWER_UNIT: u32 = 0x606;
/// Energy MSR and long-term limit MSR per domain (package, core, uncore, psys).
const ENERGY: [u32; DOM_COUNT as usize] = [0x611, 0x639, 0x641, 0x64D];
const LIMIT: [u32; DOM_COUNT as usize] = [0x610, 0x638, 0x640, 0x65C];
const EAGAIN: i32 = -11;
const EIO: i32 = -5;
const ENODEV: i32 = -19;
const EACCES: i32 = -13;
const EINVAL: i32 = -22;
const EOPNOTSUPP: i32 = -95;
const PL1_MASK: u64 = 0x7FFF;
const LOCK_BIT: u64 = 1 << 63;

static DOMAINS: AtomicU32 = AtomicU32::new(0);
/// Energy-status unit exponent (energy unit = 1/2^ESU J) and power unit exponent (1/2^PU W).
static ESU: AtomicU32 = AtomicU32::new(0);
static PU: AtomicU32 = AtomicU32::new(0);
static SIM: AtomicU32 = AtomicU32::new(0);

// Fake backend (`rapl.sim=1`): a tiny MSR file with the same write allowlist as the kernel.
static SIM_ENERGY: AtomicU64 = AtomicU64::new(0);
static SIM_LIMIT: [AtomicU64; DOM_COUNT as usize] = [const { AtomicU64::new(0) }; DOM_COUNT as usize];

fn sim_read(msr: u32) -> Result<u64, i64> {
    match msr {
        MSR_RAPL_POWER_UNIT => Ok(0x000A_0E03), // power 1/8 W, energy 1/16384 J, time 1/1024 s
        0x611 | 0x639 | 0x641 | 0x64D => Ok(SIM_ENERGY.fetch_add(4096, Ordering::Relaxed) & 0xFFFF_FFFF),
        m => match LIMIT.iter().position(|&l| l == m) { Some(i) => Ok(SIM_LIMIT[i].load(Ordering::Relaxed)), None => Err(-5) },
    }
}
fn sim_write(msr: u32, val: u64) -> Result<(), i64> {
    match LIMIT.iter().position(|&l| l == msr) { Some(i) => { SIM_LIMIT[i].store(val, Ordering::Relaxed); Ok(()) } None => Err(-1) }
}

fn rd(msr: u32) -> Result<u64, i64> { if SIM.load(Ordering::Relaxed) != 0 { sim_read(msr) } else { env::rdmsr(-1, msr) } }
fn wr(msr: u32, v: u64) -> Result<(), i64> { if SIM.load(Ordering::Relaxed) != 0 { sim_write(msr, v) } else { env::wrmsr(-1, msr, v) } }

extern "C" fn domains(_ctx: usize) -> u32 { DOMAINS.load(Ordering::Acquire) }

extern "C" fn energy_uj(_ctx: usize, dom: u32, out: *mut u64) -> i32 {
    if dom >= DOM_COUNT || out.is_null() || DOMAINS.load(Ordering::Acquire) & (1 << dom) == 0 { return ENODEV; }
    match rd(ENERGY[dom as usize]) {
        Ok(v) => { unsafe { *out = ((v & 0xFFFF_FFFF) * 1_000_000) >> ESU.load(Ordering::Relaxed) }; 0 }
        Err(e) => if e == -11 { EAGAIN } else { EIO },
    }
}

extern "C" fn max_range_uj(_ctx: usize) -> u64 { ((1u64 << 32) * 1_000_000) >> ESU.load(Ordering::Relaxed) }

extern "C" fn get_limit_uw(_ctx: usize, dom: u32, out: *mut u64) -> i32 {
    if dom >= DOM_COUNT || out.is_null() || DOMAINS.load(Ordering::Acquire) & (1 << dom) == 0 { return ENODEV; }
    match rd(LIMIT[dom as usize]) {
        Ok(v) => { unsafe { *out = (v & PL1_MASK) * 1_000_000 >> PU.load(Ordering::Relaxed) }; 0 }
        Err(_) => EOPNOTSUPP,
    }
}

/// Set PL1 of `dom` to `uw` microwatts, other fields (enable, clamp, window, PL2) untouched. -EACCES when the firmware locked it.
extern "C" fn set_limit_uw(_ctx: usize, dom: u32, uw: u64) -> i32 {
    if dom >= DOM_COUNT || DOMAINS.load(Ordering::Acquire) & (1 << dom) == 0 { return ENODEV; }
    let pu = PU.load(Ordering::Relaxed);
    let units = match uw.checked_shl(pu) { Some(x) => x / 1_000_000, None => return EINVAL };
    if units == 0 || units > PL1_MASK { return EINVAL; }
    let msr = LIMIT[dom as usize];
    let old = match rd(msr) { Ok(v) => v, Err(_) => return EOPNOTSUPP };
    if old & LOCK_BIT != 0 { return EACCES; }
    match wr(msr, (old & !PL1_MASK) | units) { Ok(()) => 0, Err(e) => if e == -11 { EAGAIN } else { EIO } }
}

fn is_intel() -> bool {
    #[cfg(target_arch = "x86_64")]
    { let r = core::arch::x86_64::__cpuid_count(0, 0); (r.ebx, r.edx, r.ecx) == (0x756e_6547, 0x4965_6e69, 0x6c65_746e) } // "GenuineIntel"
    #[cfg(not(target_arch = "x86_64"))]
    { false }
}

/// True when this machine should have RAPL (an Intel CPU, or `rapl.sim=1`): the module announcement condition.
pub fn wanted(cmdline: &str) -> bool { sim_requested(cmdline) || is_intel() }

fn sim_requested(cmdline: &str) -> bool { cmdline.split_ascii_whitespace().any(|t| t == "rapl.sim=1") }

/// Probe the MSRs and register. 0, or -ENODEV without RAPL (QEMU TCG, most VMs, non-Intel), -errno from the core.
pub fn init() -> i32 {
    SIM.store(sim_requested(env::cmdline()) as u32, Ordering::Relaxed);
    if SIM.load(Ordering::Relaxed) == 0 && !is_intel() { return ENODEV; }
    let unit = match rd(MSR_RAPL_POWER_UNIT) { Ok(u) => u, Err(_) => return ENODEV };
    ESU.store(((unit >> 8) & 0x1F) as u32, Ordering::Relaxed);
    PU.store((unit & 0xF) as u32, Ordering::Relaxed);
    if rd(ENERGY[0]).is_err() { return ENODEV; }
    let mut m = 1u32;
    for i in 1..DOM_COUNT as usize {
        // psys reads 0 where unimplemented.
        if rd(ENERGY[i]).is_ok_and(|v| i != 3 || v != 0) { m |= 1 << i; }
    }
    DOMAINS.store(m, Ordering::Release);
    let ops = KPowercapOps {
        size: core::mem::size_of::<KPowercapOps>() as u32, ctx: 0, domains, energy_uj, max_range_uj, get_limit_uw, set_limit_uw,
    };
    let r = env::register(&ops);
    if r == 0 { env::log(&alloc::format!("intel_rapl: domains {:#x}{}", m, if SIM.load(Ordering::Relaxed) != 0 { " (sim)" } else { "" })); }
    r
}

pub fn exit() { env::unregister(); DOMAINS.store(0, Ordering::Release); }
