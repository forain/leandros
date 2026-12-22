//! The ACPI thermal zone provider (Linux `drivers/acpi/thermal.c`): one `acpitz` zone per `ThermalZone` object, `_TMP` as
//! the temperature, `_CRT`/`_HOT`/`_PSV`/`_ACx` as trips, `_TZP` as the polling period, Notify 0x80 / 0x81 as events.
//! Shared by the `acpi_thermal` module and the built-in form (`kernel/src/thermal_acpi.rs`): the includer provides
//! `env` (the ACPI + thermal kapi calls) and `decode` (`drivers::thermal::acpi`).
use super::{decode, env};
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, Ordering};
use kmod_abi::thermal::*;

const EAGAIN: i32 = -11;
const ENODEV: i32 = -19;
const EIO: i32 = -5;

struct ZoneCtx { handle: i64, id: AtomicI32 }
/// `_ctx` keeps the context alive that the core's and the notify callbacks point to.
struct Zone { _ctx: Box<ZoneCtx>, zone_id: i32, notify: i64 }

static ZONES: spin::Mutex<Vec<Zone>> = spin::Mutex::new(Vec::new());

extern "C" fn get_temp(ctx: usize, out: *mut i32) -> i32 {
    let z = unsafe { &*(ctx as *const ZoneCtx) };
    match env::eval_int(z.handle, b"_TMP") {
        Ok(dk) => match decode::temp_from_dk(dk) {
            Some(mc) => { unsafe { *out = mc }; 0 }
            None => EAGAIN,
        },
        Err(EAGAIN) => EAGAIN,
        Err(_) => EIO,
    }
}

extern "C" fn get_trips(ctx: usize, out: *mut KTrip, cap: u32) -> i32 {
    let z = unsafe { &*(ctx as *const ZoneCtx) };
    let s = decode::scan_trips(|n| env::eval_int(z.handle, n).ok());
    let n = s.n.min(cap as usize);
    for i in 0..n {
        unsafe { out.add(i).write(KTrip { kind: s.trips[i].kind, temp_mc: s.trips[i].temp_mc, hyst_mc: 0 }) };
    }
    n as i32
}

extern "C" fn on_notify(ctx: usize, code: u32) {
    let z = unsafe { &*(ctx as *const ZoneCtx) };
    let id = z.id.load(Ordering::Acquire);
    if id < 0 { return; }
    match code {
        0x80 => env::update(id as u32),
        0x81 => env::trips_changed(id as u32),
        _ => {} // 0x82 device lists changed: ignored (no fan / passive-cooling control)
    }
}

fn boot_line(path: &str, h: i64, tzp: u64) -> alloc::string::String {
    let mut l = format!("acpitz: {} temp=", path);
    match env::eval_int(h, b"_TMP").ok().and_then(decode::temp_from_dk) {
        Some(mc) => l += &format!("{}", mc),
        None => l += "invalid",
    }
    let s = decode::scan_trips(|n| env::eval_int(h, n).ok());
    l += " trips:";
    for t in &s.trips[..s.n] {
        l += &format!(" {}={}", ["crit", "hot", "psv", "act"][t.kind as usize & 3], t.temp_mc);
    }
    if s.n == 0 { l += " none"; }
    for i in 0..decode::MAX_TRIPS {
        if s.ignored & (1 << i) != 0 { l += &format!(" [ignored {}]", core::str::from_utf8(&decode::TRIP_METHODS[i].0).unwrap_or("?")); }
    }
    l += &format!(" tzp={}", tzp);
    l
}

/// Register one zone per ThermalZone object. 0 when at least one zone is registered, else -ENODEV (no zone, or no thermal core).
pub fn init() -> i32 {
    let mut err = ENODEV;
    for idx in 0..MAX_ZONES as u32 {
        let h = env::find_kind(env::KIND_THERMAL, idx);
        if h <= 0 { break; }
        let mut pbuf = [0u8; 96];
        let pl = env::path(h, &mut pbuf);
        let path = if pl > 0 { core::str::from_utf8(&pbuf[..pl as usize]).unwrap_or("?") } else { "?" };
        let tzp = env::eval_int(h, b"_TZP").unwrap_or(0);
        env::log(&boot_line(path, h, tzp));
        let ctx = Box::new(ZoneCtx { handle: h, id: AtomicI32::new(-1) });
        let ops = KTzOps {
            size: core::mem::size_of::<KTzOps>() as u32,
            ctx: &*ctx as *const ZoneCtx as usize,
            type_name: pad::<20>("acpitz"),
            flags: TZ_SLOW | TZ_NOTIFY,
            poll_ms: decode::poll_ms_from_tzp(tzp),
            get_temp,
            get_trips,
        };
        let id = env::zone_register(&ops);
        if id < 0 { err = id; env::log(&format!("acpitz: {} not registered: {}", path, id)); continue; }
        ctx.id.store(id, Ordering::Release);
        let nid = env::notify_register(h, on_notify, &*ctx as *const ZoneCtx as usize);
        ZONES.lock().push(Zone { _ctx: ctx, zone_id: id, notify: if nid > 0 { nid } else { 0 } });
    }
    if ZONES.lock().is_empty() { return err; }
    0
}

/// Unregister every zone (unload). The core drops the zone after its in-flight `get_temp` calls drain.
#[allow(dead_code)] // unload: only the =m build has one
pub fn exit() {
    let zs: Vec<Zone> = core::mem::take(&mut *ZONES.lock());
    for z in &zs {
        if z.notify > 0 { env::notify_unregister(z.notify); }
        env::zone_unregister(z.zone_id as u32);
    }
    drop(zs);
}
