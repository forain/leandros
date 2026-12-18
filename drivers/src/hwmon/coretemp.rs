//! coretemp: Intel digital thermal sensors (per core + package) as hwmon chip `coretemp` and zone
//! `x86_pkg_temp` (lane coretemp, orch/designs/lapthermal.md section 3.1). One source for the built-in
//! driver (`CONFIG_SENSORS_CORETEMP=y`) and `modules/coretemp`; `crate::kenv::coretemp` is the seam.
//!
//! Registers only the tables of `kmod_abi::thermal`; the thermal core (lane thermcore) owns sysfs.
//! Read-only: no thresholds or interrupts are programmed.
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use kmod_abi::thermal::*;
use super::coretemp_logic as logic;
use crate::kenv::coretemp as env;

const EAGAIN: i32 = -11;
const ENODEV: i32 = -19;
/// Highest core id exposed (hwmon channel = 1 + core id).
const MAX_CORES: usize = 32;

static UP: AtomicBool = AtomicBool::new(false);
static TJMAX_C: AtomicU32 = AtomicU32::new(logic::DEFAULT_TJMAX_C);
static TTARGET_MC: AtomicI32 = AtomicI32::new(0);
static TTARGET_OK: AtomicBool = AtomicBool::new(false);
static NCORE_IDS: AtomicU32 = AtomicU32::new(0);
static HAVE_PKG: AtomicBool = AtomicBool::new(false);
/// Core id -> first CPU index of that core + 1 (0 = no such core).
static CPU_OF_CORE: [AtomicU32; MAX_CORES] = [const { AtomicU32::new(0) }; MAX_CORES];
static ZONE_ID: AtomicI32 = AtomicI32::new(-1);
static CHIP_ID: AtomicI32 = AtomicI32::new(-1);

fn cpuid(leaf: u32, sub: u32) -> core::arch::x86_64::CpuidResult {
    // SAFETY: CPUID is always available on x86_64.
    unsafe { core::arch::x86_64::__cpuid_count(leaf, sub) }
}

fn is_intel() -> bool {
    let r = cpuid(0, 0);
    r.ebx == 0x756e_6547 && r.edx == 0x4965_6e69 && r.ecx == 0x6c65_746e
}

/// Intel with the digital thermal sensor (CPUID.06H:EAX[0]) or the package sensor (EAX[6]).
pub fn supported() -> bool {
    if !is_intel() || cpuid(0, 0).eax < 6 { return false; }
    cpuid(6, 0).eax & ((1 << 0) | (1 << 6)) != 0
}

fn pkg_cpu() -> u32 { 0 }

fn read_status(cpu: u32, msr: u32) -> Result<u64, i32> {
    let v = env::rdmsr_on(cpu, msr);
    if v < 0 { Err(if v == EAGAIN as i64 { EAGAIN } else { v as i32 }) } else { Ok(v as u64) }
}

fn temp_of(cpu: u32, msr: u32) -> Result<i32, i32> {
    let st = read_status(cpu, msr)?;
    logic::temp_mc(st, TJMAX_C.load(Ordering::Relaxed)).ok_or(EAGAIN)
}

fn chan_cpu(chan: u32) -> Option<(u32, u32)> {
    if chan == 0 { return if HAVE_PKG.load(Ordering::Relaxed) { Some((pkg_cpu(), logic::MSR_PKG_THERM_STATUS)) } else { None }; }
    let core = (chan - 1) as usize;
    let c = CPU_OF_CORE.get(core)?.load(Ordering::Relaxed);
    if c == 0 { None } else { Some((c - 1, logic::MSR_THERM_STATUS)) }
}

extern "C" fn zone_get_temp(_ctx: usize, out: *mut i32) -> i32 {
    match temp_of(pkg_cpu(), logic::MSR_PKG_THERM_STATUS) {
        Ok(t) => { unsafe { *out = t; } 0 }
        Err(e) => e,
    }
}
extern "C" fn zone_get_trips(_ctx: usize, _out: *mut KTrip, _cap: u32) -> i32 { 0 }

extern "C" fn hw_attrs(_ctx: usize, chan: u32) -> u32 {
    if chan_cpu(chan).is_none() { return 0; }
    let mut a = HW_INPUT | HW_LABEL | HW_CRIT | HW_CRIT_ALARM;
    if TTARGET_OK.load(Ordering::Relaxed) { a |= HW_MAX; }
    a
}

extern "C" fn hw_read(_ctx: usize, chan: u32, attr: u32, out: *mut i64) -> i32 {
    let Some((cpu, msr)) = chan_cpu(chan) else { return -22 };
    let v: i64 = match attr {
        HW_INPUT => match temp_of(cpu, msr) { Ok(t) => t as i64, Err(e) => return e },
        HW_CRIT => TJMAX_C.load(Ordering::Relaxed) as i64 * 1000,
        HW_MAX => TTARGET_MC.load(Ordering::Relaxed) as i64,
        HW_CRIT_ALARM => match read_status(cpu, msr) { Ok(s) => logic::crit_alarm(s) as i64, Err(e) => return e },
        _ => return -22,
    };
    unsafe { *out = v; }
    0
}

extern "C" fn hw_label(_ctx: usize, chan: u32, buf: *mut u8, cap: usize) -> usize {
    let mut tmp = [0u8; 24];
    let n = if chan == 0 {
        let s = b"Package id 0"; tmp[..s.len()].copy_from_slice(s); s.len()
    } else {
        let s = b"Core "; tmp[..s.len()].copy_from_slice(s);
        let mut n = s.len();
        let id = chan - 1;
        if id >= 10 { tmp[n] = b'0' + (id / 10) as u8; n += 1; }
        tmp[n] = b'0' + (id % 10) as u8;
        n + 1
    };
    let n = n.min(cap);
    unsafe { core::ptr::copy_nonoverlapping(tmp.as_ptr(), buf, n); }
    n
}

/// Probe and register. 0, or -19 when the CPU has no digital sensor / the MSR is unreadable.
pub fn init() -> i32 {
    if UP.load(Ordering::Acquire) { return 0; }
    if !supported() { return ENODEV; }
    let dts = cpuid(6, 0).eax & 1 != 0;
    let ptm = cpuid(6, 0).eax & (1 << 6) != 0;
    // SMT shift: CPUID.0BH subleaf 0 EAX[4:0] (0 when the leaf is missing).
    let smt = if cpuid(0, 0).eax >= 0xb { cpuid(0xb, 0).eax & 0x1f } else { 0 };

    // TODO(T0 msrcall): rdmsr_on reads on the local CPU only until lane T0 lands the IPI path; other
    // CPUs answer -EAGAIN, so a core channel reads only when its first CPU happens to be the caller's.
    match read_status(pkg_cpu(), logic::MSR_TEMPERATURE_TARGET) {
        Ok(t) => {
            let tj = logic::tjmax_c(t);
            TJMAX_C.store(tj, Ordering::Relaxed);
            TTARGET_MC.store(logic::ttarget_mc(t, tj), Ordering::Relaxed);
            TTARGET_OK.store(true, Ordering::Relaxed);
        }
        Err(e) if e == EAGAIN => {} // keep defaults; cross-CPU read not available yet
        Err(_) => {}                // unreadable: TjMax 100, no tempN_max
    }

    if ptm { HAVE_PKG.store(true, Ordering::Relaxed); }
    let ncpu = env::cpu_count().min(256);
    let mut maxcore = 0u32;
    if dts {
        for cpu in 0..ncpu {
            let apic = env::cpu_topo(cpu);
            if apic < 0 { continue; }
            let core = logic::core_of(apic as u32, smt) as usize;
            if core >= MAX_CORES { continue; }
            if CPU_OF_CORE[core].load(Ordering::Relaxed) == 0 {
                CPU_OF_CORE[core].store(cpu + 1, Ordering::Relaxed);
                maxcore = maxcore.max(core as u32 + 1);
            }
        }
    }
    NCORE_IDS.store(maxcore, Ordering::Relaxed);
    if !HAVE_PKG.load(Ordering::Relaxed) && maxcore == 0 { return ENODEV; }

    let nchan = 1 + maxcore;
    let hw = KHwmonOps {
        size: core::mem::size_of::<KHwmonOps>() as u32, ctx: 0,
        name: pad("coretemp"), parent: PARENT_PLATFORM, parent_id: pad("coretemp.0"),
        nchan, attrs: hw_attrs, read: hw_read, label: hw_label,
    };
    let id = env::hwmon_register(&hw);
    if id < 0 { return id; }
    CHIP_ID.store(id, Ordering::Relaxed);
    if HAVE_PKG.load(Ordering::Relaxed) {
        let tz = KTzOps {
            size: core::mem::size_of::<KTzOps>() as u32, ctx: 0, type_name: pad("x86_pkg_temp"),
            flags: TZ_NO_HWMON, poll_ms: 0, get_temp: zone_get_temp, get_trips: zone_get_trips,
        };
        let z = env::zone_register(&tz);
        if z >= 0 { ZONE_ID.store(z, Ordering::Relaxed); }
    }
    UP.store(true, Ordering::Release);
    env::log(&format_args_line(maxcore, HAVE_PKG.load(Ordering::Relaxed), TJMAX_C.load(Ordering::Relaxed)));
    0
}

/// Unregister (module unload). The core waits for in-flight reads.
pub fn shutdown() {
    if !UP.swap(false, Ordering::AcqRel) { return; }
    let z = ZONE_ID.swap(-1, Ordering::Relaxed);
    if z >= 0 { env::zone_unregister(z as u32); }
    let c = CHIP_ID.swap(-1, Ordering::Relaxed);
    if c >= 0 { env::hwmon_unregister(c as u32); }
    for c in CPU_OF_CORE.iter() { c.store(0, Ordering::Relaxed); }
    HAVE_PKG.store(false, Ordering::Relaxed);
    TTARGET_OK.store(false, Ordering::Relaxed);
}

fn format_args_line(cores: u32, pkg: bool, tjmax: u32) -> LogBuf {
    let mut b = LogBuf { b: [0; 80], n: 0 };
    use core::fmt::Write;
    let _ = write!(b, "coretemp: {} core ids, package={}, TjMax {} C", cores, pkg as u8, tjmax);
    b
}

pub struct LogBuf { b: [u8; 80], n: usize }
impl core::fmt::Write for LogBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let m = s.len().min(self.b.len() - self.n);
        self.b[self.n..self.n + m].copy_from_slice(&s.as_bytes()[..m]);
        self.n += m;
        Ok(())
    }
}
impl core::ops::Deref for LogBuf {
    type Target = str;
    fn deref(&self) -> &str { core::str::from_utf8(&self.b[..self.n]).unwrap_or("") }
}
