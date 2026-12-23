//! Kernel seam of the thermal/hwmon framework (lane thermcore, orch/designs/lapthermal.md section 1).
//! Always built in. It holds the `KThermalClassOps` table the thermal core (`thermal_core`, built in or
//! the `thermal` module) registers, forwards provider registrations to it (the `kapi_thermal_*` exports
//! and the built-in providers both land here), and lets the sysfs server and `/proc/thermal` read through
//! it. Until a core is registered every call answers -ENODEV (-19) / empty, like a kernel without THERMAL.
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use kmod_abi::thermal::*;

static OPS: AtomicPtr<KThermalClassOps> = AtomicPtr::new(core::ptr::null_mut());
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

fn ops() -> Option<&'static KThermalClassOps> { unsafe { OPS.load(Ordering::Acquire).as_ref() } }

/// True once a core is registered.
pub fn present() -> bool { ops().is_some() }

/// `kapi_thermal_class_register`: 0, -17 already registered, -22 short table. The table is copied (leaked)
/// so a module's stack/static can go away.
pub fn class_register(t: &KThermalClassOps) -> i32 {
    if (t.size as usize) < core::mem::size_of::<KThermalClassOps>() { return -22; }
    let b = alloc::boxed::Box::leak(alloc::boxed::Box::new(*t));
    match OPS.compare_exchange(core::ptr::null_mut(), b, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => { changed(); 0 }
        Err(_) => -17,
    }
}

/// Zone id or -errno (-19 no core, -22 short table).
pub fn zone_register(owner: u32, t: &KTzOps) -> i32 {
    if (t.size as usize) < core::mem::size_of::<KTzOps>() { return -22; }
    let r = match ops() { Some(o) => (o.zone_register)(o.ctx, owner, t), None => -19 };
    if r >= 0 { changed(); }
    r
}
pub fn zone_unregister(owner: u32, id: u32) -> i32 {
    let r = match ops() { Some(o) => (o.zone_unregister)(o.ctx, owner, id), None => -19 };
    if r == 0 { changed(); }
    r
}
pub fn hwmon_register(owner: u32, t: &KHwmonOps) -> i32 {
    if (t.size as usize) < core::mem::size_of::<KHwmonOps>() { return -22; }
    let r = match ops() { Some(o) => (o.hwmon_register)(o.ctx, owner, t), None => -19 };
    if r >= 0 { changed(); }
    r
}
pub fn hwmon_unregister(owner: u32, id: u32) -> i32 {
    let r = match ops() { Some(o) => (o.hwmon_unregister)(o.ctx, owner, id), None => -19 };
    if r == 0 { changed(); }
    r
}
pub fn update(id: u32) { if let Some(o) = ops() { (o.update)(o.ctx, id) } }
pub fn trips_changed(id: u32) { if let Some(o) = ops() { (o.trips_changed)(o.ctx, id); changed(); } }

/// Ids of `kind` (ascending).
pub fn list(kind: u32, out: &mut [u32]) -> usize {
    match ops() { Some(o) => ((o.list)(o.ctx, kind, out.as_mut_ptr(), out.len() as u32) as usize).min(out.len()), None => 0 }
}
/// The `idx`-th attribute file name.
pub fn attr_name(kind: u32, id: u32, idx: u32, out: &mut [u8]) -> Option<usize> {
    let o = ops()?;
    let r = (o.attr_name)(o.ctx, kind, id, idx, out.as_mut_ptr(), out.len());
    if r < 0 { None } else { Some((r as usize).min(out.len())) }
}
pub fn attr_mode(kind: u32, id: u32, name: &str) -> u32 {
    match ops() { Some(o) => (o.attr_mode)(o.ctx, kind, id, name.as_ptr(), name.len()), None => 0 }
}
/// Attribute text, or -errno.
pub fn show(kind: u32, id: u32, name: &str, out: &mut [u8]) -> Result<usize, i32> {
    let o = ops().ok_or(-19)?;
    // A sensor may sleep, and the end of its driver waits until nobody is inside: a killed reader must get out.
    let _stay = sched::ksync::must_finish();
    let r = (o.show)(o.ctx, kind, id, name.as_ptr(), name.len(), out.as_mut_ptr(), out.len());
    if r < 0 { Err(r as i32) } else { Ok((r as usize).min(out.len())) }
}
pub fn store(kind: u32, id: u32, name: &str, data: &[u8]) -> i32 {
    let _stay = sched::ksync::must_finish(); // see `show`
    match ops() { Some(o) => (o.store)(o.ctx, kind, id, name.as_ptr(), name.len(), data.as_ptr(), data.len()), None => -19 }
}
/// Registration generation of an object (0 = gone).
pub fn gen(kind: u32, id: u32) -> u64 {
    match ops() { Some(o) => (o.gen)(o.ctx, kind, id), None => 0 }
}
/// Extra `/proc/thermal` lines.
pub fn proc_report(out: &mut [u8]) -> usize {
    match ops() { Some(o) => (o.proc_report)(o.ctx, out.as_mut_ptr(), out.len()).min(out.len()), None => 0 }
}
