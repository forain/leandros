//! Kernel seam of the powercap (RAPL) provider (lane thermdrv2). Always built in: it holds the one `KPowercapOps`
//! table the `intel_rapl` driver (built in, or `modules/intel-rapl`) registers, and answers the sysfs server's
//! `arch_powercap_*` hooks through it. With no provider every hook answers "no RAPL" (no domains), as before.
//! Calls into the provider hold the read side of a lock so an unload (write side) waits for in-flight sysfs reads.
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use kmod_abi::powercap::KPowercapOps;
use spin::RwLock;

static OPS: RwLock<Option<KPowercapOps>> = RwLock::new(None);
static GEN: AtomicU64 = AtomicU64::new(1);
static CHANGED: AtomicUsize = AtomicUsize::new(0);

/// The kernel points this at `sysfs_ev::emit(POWERCAP)` (drivers cannot reach the VFS crate).
pub fn set_change_hook(f: fn()) { CHANGED.store(f as usize, Ordering::Release); }

fn changed() {
    GEN.fetch_add(1, Ordering::AcqRel);
    let p = CHANGED.load(Ordering::Acquire);
    if p != 0 { let f: fn() = unsafe { core::mem::transmute(p) }; f(); }
}

/// 0, -17 a provider is already registered, -22 short table.
pub fn register(t: &KPowercapOps) -> i32 {
    if (t.size as usize) < core::mem::size_of::<KPowercapOps>() { return -22; }
    {
        let mut g = OPS.write();
        if g.is_some() { return -17; }
        *g = Some(*t);
    }
    changed();
    0
}

/// Withdraw the provider (waits for readers). 0, or -2 when none is registered.
pub fn unregister() -> i32 {
    let had = OPS.write().take().is_some();
    if had { changed(); 0 } else { -2 }
}

pub fn present() -> bool { OPS.read().is_some() }
pub fn domains() -> u32 { match OPS.read().as_ref() { Some(o) => (o.domains)(o.ctx), None => 0 } }
pub fn energy_uj(dom: u32) -> Option<u64> {
    let g = OPS.read();
    let o = g.as_ref()?;
    let mut v = 0u64;
    if (o.energy_uj)(o.ctx, dom, &mut v) == 0 { Some(v) } else { None }
}
pub fn max_range_uj() -> u64 { match OPS.read().as_ref() { Some(o) => (o.max_range_uj)(o.ctx), None => 0 } }
pub fn limit_uw(dom: u32) -> Option<u64> {
    let g = OPS.read();
    let o = g.as_ref()?;
    let mut v = 0u64;
    if (o.get_limit_uw)(o.ctx, dom, &mut v) == 0 { Some(v) } else { None }
}
pub fn set_limit_uw(dom: u32, uw: u64) -> i32 {
    match OPS.read().as_ref() { Some(o) => (o.set_limit_uw)(o.ctx, dom, uw), None => -19 }
}
/// Registration generation (changes on every register / unregister).
pub fn gen() -> u64 { GEN.load(Ordering::Acquire) }

// sysfs server hooks (servers/sysfs/src/powercap.rs).
/// Bitmask of RAPL domains (bit 0 package, 1 core, 2 uncore, 3 psys); 0 = no provider / no RAPL.
#[no_mangle] pub extern "C" fn arch_powercap_domains() -> u32 { domains() }
/// Energy of domain `i` in microjoules (u64::MAX = unreadable).
#[no_mangle] pub extern "C" fn arch_powercap_energy_uj(i: usize) -> u64 { energy_uj(i as u32).unwrap_or(u64::MAX) }
/// Wrap range of the energy counters in microjoules (0 = unavailable).
#[no_mangle] pub extern "C" fn arch_powercap_max_range_uj() -> u64 { max_range_uj() }
/// Long-term power limit of domain `i` in microwatts (u64::MAX = domain has none).
#[no_mangle] pub extern "C" fn arch_powercap_limit_uw(i: usize) -> u64 { limit_uw(i as u32).unwrap_or(u64::MAX) }
/// Set the limit (caps already checked by the caller): 0 or -errno.
#[no_mangle] pub extern "C" fn arch_powercap_set_limit_uw(i: usize, uw: u64) -> i64 { set_limit_uw(i as u32, uw) as i64 }
/// Registration generation.
#[no_mangle] pub extern "C" fn arch_powercap_gen() -> u64 { gen() }
