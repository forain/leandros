//! Powercap (Intel RAPL) provider ABI: the `intel_rapl` driver (built in or module) hands the kernel one table; the sysfs
//! server renders `/sys/class/powercap/intel-rapl:*` from it. One provider at a time.

/// Domain indices of every table call: 0 package, 1 core (PP0), 2 uncore (PP1), 3 psys.
pub const DOM_PACKAGE: u32 = 0;
pub const DOM_CORE: u32 = 1;
pub const DOM_UNCORE: u32 = 2;
pub const DOM_PSYS: u32 = 3;
pub const DOM_COUNT: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KPowercapOps {
    pub size: u32,
    pub ctx: usize,
    /// Bitmask of present domains (bit i = domain i); bit 0 is the gate.
    pub domains: extern "C" fn(ctx: usize) -> u32,
    /// Energy counter of domain `dom` in microjoules (wraps at `max_range_uj`): 0 or -errno.
    pub energy_uj: extern "C" fn(ctx: usize, dom: u32, out: *mut u64) -> i32,
    /// Wrap range of the energy counters in microjoules.
    pub max_range_uj: extern "C" fn(ctx: usize) -> u64,
    /// Long-term power limit of domain `dom` in microwatts: 0 or -errno (-95 = domain has no limit).
    pub get_limit_uw: extern "C" fn(ctx: usize, dom: u32, out: *mut u64) -> i32,
    /// Set the long-term power limit (the caller already checked CAP_SYS_ADMIN): 0 or -errno.
    pub set_limit_uw: extern "C" fn(ctx: usize, dom: u32, uw: u64) -> i32,
}
