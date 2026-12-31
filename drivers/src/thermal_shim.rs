//! Kernel seam of the thermal/hwmon framework (lane thermcore, orch/designs/lapthermal.md section 1).
//! Always built in. It holds the `KThermalClassOps` table the thermal core (`thermal_core`, built in or
//! the `thermal` module) registers, forwards provider registrations to it (the `kapi_thermal_*` exports
//! and the built-in providers both land here), and lets the sysfs server and `/proc/thermal` read through
//! it. Until a core is registered every call answers -ENODEV (-19) / empty, like a kernel without THERMAL.
use core::sync::atomic::{AtomicUsize, Ordering};
use crate::perm_table::PermTable;
use crate::thermal_records::Records;
use kmod_abi::thermal::*;
use sched::kmodgen::Entered;

static OPS: PermTable<KThermalClassOps> = PermTable::new();
/// Called whenever the set of zones/chips (or an attribute list) changes; the kernel points it at
/// `sysfs_ev::emit(THERMAL)` (drivers cannot reach the VFS crate).
static CHANGED: AtomicUsize = AtomicUsize::new(0);

pub fn set_change_hook(f: fn()) { CHANGED.store(f as usize, Ordering::Release); }

/// The kernel's `power::hw_protection_poweroff` (drivers cannot reach `kernel/src/power.rs`).
static HWPROT: AtomicUsize = AtomicUsize::new(0);
pub fn set_hwprot_hook(f: fn(&str)) { HWPROT.store(f as usize, Ordering::Release); }
/// Emergency power-off for a critical temperature (`kapi_hw_protection_poweroff`); no-op without the hook.
pub fn hw_protection_poweroff(reason: &str) {
    let p = HWPROT.load(Ordering::Acquire);
    if p != 0 { let f: fn(&str) = unsafe { core::mem::transmute(p) }; f(reason); }
}

/// The core tells the world the registry changed.
pub fn changed() {
    let p = CHANGED.load(Ordering::Acquire);
    if p != 0 { let f: fn() = unsafe { core::mem::transmute(p) }; f(); }
}

/// True once a core is registered.
pub fn present() -> bool { OPS.present() }

/// `kapi_thermal_class_register`: 0, -17 already registered, -22 short table. The table is copied (leaked)
/// so a module's stack/static can go away. `gen`: the module generation of the core, 0 = built in.
///
/// Calls of the core run as its module (`PermTable::enter`); its calls back into a provider run as the provider
/// (`Prov`), whose callbacks may read its command line (its parameters) or use exports that ask for the owner.
pub fn class_register(gen: u16, t: &KThermalClassOps) -> i32 {
    if (t.size as usize) < core::mem::size_of::<KThermalClassOps>() { return -22; }
    let b = alloc::boxed::Box::leak(alloc::boxed::Box::new(*t));
    if !OPS.register(gen, b) { return -17; }
    changed();
    0
}

/// A provider's table with the generation of its module. The core gets a copy whose callbacks are the `extern "C"`
/// functions below and whose `ctx` is the address of this record.
struct Prov<T> { gen: u16, ops: T }

extern "C" fn tz_get_temp(ctx: usize, out: *mut i32) -> i32 {
    // SAFETY: the record is freed only after the core has withdrawn the object and waited for its running callbacks.
    let p = unsafe { &*(ctx as *const Prov<KTzOps>) };
    let _in = Entered::enter(p.gen);
    (p.ops.get_temp)(p.ops.ctx, out)
}
extern "C" fn tz_get_trips(ctx: usize, out: *mut KTrip, cap: u32) -> i32 {
    let p = unsafe { &*(ctx as *const Prov<KTzOps>) }; // SAFETY: see `tz_get_temp`
    let _in = Entered::enter(p.gen);
    (p.ops.get_trips)(p.ops.ctx, out, cap)
}
extern "C" fn hw_attrs(ctx: usize, chan: u32) -> u32 {
    let p = unsafe { &*(ctx as *const Prov<KHwmonOps>) }; // SAFETY: see `tz_get_temp`
    let _in = Entered::enter(p.gen);
    (p.ops.attrs)(p.ops.ctx, chan)
}
extern "C" fn hw_read(ctx: usize, chan: u32, attr: u32, out: *mut i64) -> i32 {
    let p = unsafe { &*(ctx as *const Prov<KHwmonOps>) }; // SAFETY: see `tz_get_temp`
    let _in = Entered::enter(p.gen);
    (p.ops.read)(p.ops.ctx, chan, attr, out)
}
extern "C" fn hw_label(ctx: usize, chan: u32, buf: *mut u8, cap: usize) -> usize {
    let p = unsafe { &*(ctx as *const Prov<KHwmonOps>) }; // SAFETY: see `tz_get_temp`
    let _in = Entered::enter(p.gen);
    (p.ops.label)(p.ops.ctx, chan, buf, cap)
}

type ProvList<T> = spin::Mutex<Records<alloc::boxed::Box<Prov<T>>>>;
/// The records of the registered zones and chips.
static ZONES: ProvList<KTzOps> = spin::Mutex::new(Records::new());
static CHIPS: ProvList<KHwmonOps> = spin::Mutex::new(Records::new());

/// Ask the core to withdraw object `id`, with its record out of the list meanwhile. The record is dropped only after the core
/// has withdrawn the object and waited for its running callbacks.
fn withdraw<T>(l: &ProvList<T>, owner: u32, id: u32, ask: impl FnOnce() -> i32) -> i32 {
    let held = l.lock().take(id, owner);
    let r = ask();
    if r == 0 {
        drop(held);
        changed();
    } else if let Some(h) = held {
        l.lock().put_back(h);
    }
    r
}

/// Zone id or -errno (-19 no core, -22 short table). `owner`: the module generation of the provider, 0 = built in.
pub fn zone_register(owner: u32, t: &KTzOps) -> i32 {
    if (t.size as usize) < core::mem::size_of::<KTzOps>() { return -22; }
    let p = alloc::boxed::Box::new(Prov { gen: owner as u16, ops: *t });
    let c = KTzOps { ctx: &*p as *const Prov<KTzOps> as usize, get_temp: tz_get_temp, get_trips: tz_get_trips, ..*t };
    let r = match OPS.enter() { Some((o, _in)) => (o.zone_register)(o.ctx, owner, &c), None => -19 };
    if r >= 0 { ZONES.lock().push(r as u32, owner, p); changed(); }
    r
}
pub fn zone_unregister(owner: u32, id: u32) -> i32 {
    withdraw(&ZONES, owner, id, || match OPS.enter() { Some((o, _in)) => (o.zone_unregister)(o.ctx, owner, id), None => -19 })
}
pub fn hwmon_register(owner: u32, t: &KHwmonOps) -> i32 {
    if (t.size as usize) < core::mem::size_of::<KHwmonOps>() { return -22; }
    let p = alloc::boxed::Box::new(Prov { gen: owner as u16, ops: *t });
    let c = KHwmonOps { ctx: &*p as *const Prov<KHwmonOps> as usize, attrs: hw_attrs, read: hw_read, label: hw_label, ..*t };
    let r = match OPS.enter() { Some((o, _in)) => (o.hwmon_register)(o.ctx, owner, &c), None => -19 };
    if r >= 0 { CHIPS.lock().push(r as u32, owner, p); changed(); }
    r
}
pub fn hwmon_unregister(owner: u32, id: u32) -> i32 {
    withdraw(&CHIPS, owner, id, || match OPS.enter() { Some((o, _in)) => (o.hwmon_unregister)(o.ctx, owner, id), None => -19 })
}
pub fn update(id: u32) { if let Some((o, _in)) = OPS.enter() { (o.update)(o.ctx, id) } }
pub fn trips_changed(id: u32) { if let Some((o, _in)) = OPS.enter() { (o.trips_changed)(o.ctx, id); changed(); } }

/// Ids of `kind` (ascending).
pub fn list(kind: u32, out: &mut [u32]) -> usize {
    match OPS.enter() { Some((o, _in)) => ((o.list)(o.ctx, kind, out.as_mut_ptr(), out.len() as u32) as usize).min(out.len()), None => 0 }
}
/// The `idx`-th attribute file name.
pub fn attr_name(kind: u32, id: u32, idx: u32, out: &mut [u8]) -> Option<usize> {
    let (o, _in) = OPS.enter()?;
    let r = (o.attr_name)(o.ctx, kind, id, idx, out.as_mut_ptr(), out.len());
    if r < 0 { None } else { Some((r as usize).min(out.len())) }
}
pub fn attr_mode(kind: u32, id: u32, name: &str) -> u32 {
    match OPS.enter() { Some((o, _in)) => (o.attr_mode)(o.ctx, kind, id, name.as_ptr(), name.len()), None => 0 }
}
/// Attribute text, or -errno.
pub fn show(kind: u32, id: u32, name: &str, out: &mut [u8]) -> Result<usize, i32> {
    let (o, _in) = OPS.enter().ok_or(-19)?;
    // A sensor may sleep, and the end of its driver waits until nobody is inside: a killed reader must get out.
    let _stay = sched::ksync::must_finish();
    let r = (o.show)(o.ctx, kind, id, name.as_ptr(), name.len(), out.as_mut_ptr(), out.len());
    if r < 0 { Err(r as i32) } else { Ok((r as usize).min(out.len())) }
}
pub fn store(kind: u32, id: u32, name: &str, data: &[u8]) -> i32 {
    let _stay = sched::ksync::must_finish(); // see `show`
    match OPS.enter() { Some((o, _in)) => (o.store)(o.ctx, kind, id, name.as_ptr(), name.len(), data.as_ptr(), data.len()), None => -19 }
}
/// Registration generation of an object (0 = gone).
pub fn gen(kind: u32, id: u32) -> u64 {
    match OPS.enter() { Some((o, _in)) => (o.gen)(o.ctx, kind, id), None => 0 }
}
/// Extra `/proc/thermal` lines.
pub fn proc_report(out: &mut [u8]) -> usize {
    match OPS.enter() { Some((o, _in)) => (o.proc_report)(o.ctx, out.as_mut_ptr(), out.len()).min(out.len()), None => 0 }
}
