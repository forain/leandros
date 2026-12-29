//! The thermal core (CONFIG_THERMAL, tristate; lane thermcore, orch/designs/lapthermal.md).
//!
//! One registry of thermal zones and hwmon chips behind the `KThermalClassOps` table it hands to
//! `thermal_shim`. Providers register `KTzOps` / `KHwmonOps` (repr(C), no `dyn` across the module
//! boundary); the core owns numbering (lowest free id, Linux ida), the temperature cache (250 ms, 1 s for
//! `TZ_SLOW`), the thermal_hwmon bridge (one chip per zone type), `emul_temp`, and renders every sysfs
//! attribute as text for `servers/sysfs`. The same source is built into the kernel (`thermal-core`
//! feature) and into `modules/thermal`; the module build supplies its own `kenv`. Permanent: no unload.
//!
//! Policy (critical shutdown, polling thread `kthermald`) is lane thermcrit: `policy.rs` has the rules, `kthermald` below applies them.
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use kmod_abi::thermal::*;
use spin::Mutex;

use crate::kenv;

pub mod policy;
pub mod text;

const TTL_MS: u64 = 250;
const TTL_SLOW_MS: u64 = 1000;
const EAGAIN: i32 = 11;
const ENOENT: i32 = 2;
const EINVAL: i32 = 22;
const EACCES: i32 = 13;
const ENODEV: i32 = 19;

fn now_ms() -> u64 { kenv::sched::monotonic_ns() / 1_000_000 }
fn log(s: &str) { kenv::serial_raw(s); }

#[derive(Clone, Copy, Default)]
struct Cache { at: u64, val: i64, err: i32, valid: bool }
impl Cache {
    fn fresh(&self, ttl: u64) -> Option<Result<i64, i32>> {
        if !self.valid || now_ms().wrapping_sub(self.at) >= ttl { return None; }
        Some(if self.err == 0 { Ok(self.val) } else { Err(self.err) })
    }
    fn put(&mut self, r: Result<i64, i32>) {
        *self = match r { Ok(v) => Cache { at: now_ms(), val: v, err: 0, valid: true }, Err(e) => Cache { at: now_ms(), val: 0, err: e, valid: true } };
    }
}

struct Zone {
    id: u32,
    gen: u64,
    owner: u32,
    ops: KTzOps,
    trips: Vec<KTrip>,
    enabled: bool,
    emul: i32,
    cache: Cache,
    inflight: Arc<AtomicU32>,
}

enum ChipKind {
    Prov { ops: KHwmonOps, inflight: Arc<AtomicU32>, cache: Vec<(u32, u32, Cache)> },
    /// thermal_hwmon bridge: one chip per zone type; channel k = the k-th bridged zone of that type.
    Bridge { name: String },
}
struct Chip { id: u32, gen: u64, owner: u32, kind: ChipKind }

static GEN: AtomicU64 = AtomicU64::new(1);
/// A fresh registration generation (never 0, never reused): the sysfs identity token of a zone / chip.
fn next_gen() -> u64 { GEN.fetch_add(1, Ordering::Relaxed) }

struct Registry { zones: Vec<Zone>, chips: Vec<Chip> }
static REG: Mutex<Registry> = Mutex::new(Registry { zones: Vec::new(), chips: Vec::new() });

fn lowest_free(used: impl Iterator<Item = u32>, max: usize) -> Option<u32> {
    let mut v: Vec<u32> = used.collect();
    v.sort_unstable();
    let mut n = 0u32;
    for u in v { if u == n { n += 1; } else if u > n { break; } }
    if (n as usize) < max { Some(n) } else { None }
}

fn bridge_name(type_name: &str) -> String { type_name.replace('-', "_") }

impl Registry {
    fn zone(&self, id: u32) -> Option<&Zone> { self.zones.iter().find(|z| z.id == id) }
    fn zone_mut(&mut self, id: u32) -> Option<&mut Zone> { self.zones.iter_mut().find(|z| z.id == id) }
    fn chip(&self, id: u32) -> Option<&Chip> { self.chips.iter().find(|c| c.id == id) }
    /// Bridged zone ids of the chip named `name`, ascending.
    fn bridged(&self, name: &str) -> Vec<u32> {
        let mut v: Vec<u32> = self.zones.iter()
            .filter(|z| z.ops.flags & TZ_NO_HWMON == 0 && bridge_name(cstr(&z.ops.type_name)) == name).map(|z| z.id).collect();
        v.sort_unstable();
        v
    }
    /// Create / drop bridge chips so that exactly the types with a bridged zone have one.
    fn sync_bridges(&mut self) {
        let mut names: Vec<String> = Vec::new();
        for z in &self.zones {
            if z.ops.flags & TZ_NO_HWMON != 0 { continue; }
            let n = bridge_name(cstr(&z.ops.type_name));
            if !names.contains(&n) { names.push(n); }
        }
        self.chips.retain(|c| match &c.kind { ChipKind::Bridge { name } => names.contains(name), _ => true });
        for n in names {
            let have = self.chips.iter().any(|c| matches!(&c.kind, ChipKind::Bridge { name } if *name == n));
            if have { continue; }
            if let Some(id) = lowest_free(self.chips.iter().map(|c| c.id), MAX_CHIPS) {
                self.chips.push(Chip { id, gen: next_gen(), owner: 0, kind: ChipKind::Bridge { name: n } });
            }
        }
        self.chips.sort_by_key(|c| c.id);
    }
}

/// Wait until no provider callback is running. Unbounded: success is never reported while `inflight > 0`
/// (the caller unmaps the provider's code right after).
fn wait_idle(a: &Arc<AtomicU32>) {
    while a.load(Ordering::Acquire) != 0 { kenv::sched::kthread::msleep(1); }
}

/// Decrements an inflight counter on drop.
struct Guard(Arc<AtomicU32>);
impl Drop for Guard { fn drop(&mut self) { self.0.fetch_sub(1, Ordering::AcqRel); } }
/// Take an inflight reference; call with `REG` still held so an unregister cannot slip in between.
fn enter(a: &Arc<AtomicU32>) -> Guard { a.fetch_add(1, Ordering::AcqRel); Guard(a.clone()) }

fn load_trips(ops: &KTzOps) -> Vec<KTrip> {
    let mut buf = [KTrip::default(); MAX_TRIPS];
    let n = (ops.get_trips)(ops.ctx, buf.as_mut_ptr(), MAX_TRIPS as u32);
    let n = if n < 0 { 0 } else { (n as usize).min(MAX_TRIPS) };
    let mut v: Vec<KTrip> = buf[..n].to_vec();
    v.sort_by_key(|t| t.kind); // stable: critical, hot, passive, active (Linux order)
    v
}

// ---- provider registration ------------------------------------------------------------------------

extern "C" fn c_zone_register(_c: usize, owner: u32, ops: *const KTzOps) -> i32 {
    let ops = unsafe { *ops };
    let trips = load_trips(&ops);
    let mut r = REG.lock();
    let Some(id) = lowest_free(r.zones.iter().map(|z| z.id), MAX_ZONES) else { return -28 };
    r.zones.push(Zone { id, gen: next_gen(), owner, ops, trips, enabled: true, emul: 0, cache: Cache::default(), inflight: Arc::new(AtomicU32::new(0)) });
    r.zones.sort_by_key(|z| z.id);
    r.sync_bridges();
    drop(r);
    log(&alloc::format!("[thermal] zone{} {} registered\n", id, cstr(&ops.type_name)));
    id as i32
}

extern "C" fn c_zone_unregister(_c: usize, owner: u32, id: u32) -> i32 {
    let gone = {
        let mut r = REG.lock();
        match r.zones.iter().position(|z| z.id == id && (owner == 0 || z.owner == owner)) {
            Some(i) => { let z = r.zones.remove(i); r.sync_bridges(); Some(z.inflight) }
            None => None,
        }
    };
    match gone { Some(a) => { wait_idle(&a); 0 } None => -ENOENT }
}

extern "C" fn c_hwmon_register(_c: usize, owner: u32, ops: *const KHwmonOps) -> i32 {
    let ops = unsafe { *ops };
    let name = cstr(&ops.name);
    if name.is_empty() || name.contains('-') || ops.nchan == 0 { return -EINVAL; }
    let mut r = REG.lock();
    let Some(id) = lowest_free(r.chips.iter().map(|c| c.id), MAX_CHIPS) else { return -28 };
    r.chips.push(Chip { id, gen: next_gen(), owner, kind: ChipKind::Prov { ops, inflight: Arc::new(AtomicU32::new(0)), cache: Vec::new() } });
    r.chips.sort_by_key(|c| c.id);
    drop(r);
    log(&alloc::format!("[thermal] hwmon{} {} registered\n", id, name));
    id as i32
}

extern "C" fn c_hwmon_unregister(_c: usize, owner: u32, id: u32) -> i32 {
    let gone = {
        let mut r = REG.lock();
        match r.chips.iter().position(|c| c.id == id && matches!(c.kind, ChipKind::Prov { .. }) && (owner == 0 || c.owner == owner)) {
            Some(i) => match r.chips.remove(i).kind { ChipKind::Prov { inflight, .. } => Some(inflight), _ => None },
            None => None,
        }
    };
    match gone { Some(a) => { wait_idle(&a); 0 } None => -ENOENT }
}

extern "C" fn c_update(_c: usize, id: u32) { if let Some(z) = REG.lock().zone_mut(id) { z.cache.valid = false; } }

extern "C" fn c_trips_changed(_c: usize, id: u32) {
    // An unregister waits until the provider's callback is through, and may give the id to another zone meanwhile.
    let (ops, guard) = match REG.lock().zone(id) { Some(z) => (z.ops, enter(&z.inflight)), None => return };
    let infl = guard.0.clone();
    let t = load_trips(&ops);
    drop(guard);
    if let Some(z) = REG.lock().zone_mut(id) { if Arc::ptr_eq(&z.inflight, &infl) { z.trips = t; } }
}

// ---- reading ---------------------------------------------------------------------------------------

/// Zone temperature in m°C (emul_temp wins), through the cache.
fn read_zone(id: u32) -> Result<i32, i32> {
    let (ops, guard) = {
        let r = REG.lock();
        let z = r.zone(id).ok_or(-ENOENT)?;
        if z.emul != 0 { return Ok(z.emul); }
        let ttl = if z.ops.flags & TZ_SLOW != 0 { TTL_SLOW_MS } else { TTL_MS };
        if let Some(c) = z.cache.fresh(ttl) { return c.map(|v| v as i32); }
        (z.ops, enter(&z.inflight))
    };
    let infl = guard.0.clone();
    let mut v = 0i32;
    let rc = (ops.get_temp)(ops.ctx, &mut v);
    drop(guard);
    let res = if rc == 0 { Ok(v) } else { Err(if rc < 0 { rc } else { -EAGAIN }) };
    if let Some(z) = REG.lock().zone_mut(id) {
        if Arc::ptr_eq(&z.inflight, &infl) { z.cache.put(res.map(|v| v as i64)); }
    }
    res
}

/// One attribute of a provider chip, through its per-(channel, attr) cache.
fn read_chip(id: u32, chan: u32, attr: u32) -> Result<i64, i32> {
    let (ops, guard) = {
        let r = REG.lock();
        let c = r.chip(id).ok_or(-ENOENT)?;
        let ChipKind::Prov { ops, inflight, cache } = &c.kind else { return Err(-ENOENT) };
        if let Some(e) = cache.iter().find(|e| e.0 == chan && e.1 == attr) { if let Some(v) = e.2.fresh(TTL_MS) { return v; } }
        (*ops, enter(inflight))
    };
    let infl = guard.0.clone();
    let mut v = 0i64;
    let rc = (ops.read)(ops.ctx, chan, attr, &mut v);
    drop(guard);
    let res = if rc == 0 { Ok(v) } else { Err(if rc < 0 { rc } else { -EAGAIN }) };
    let mut r = REG.lock();
    if let Some(Chip { kind: ChipKind::Prov { inflight, cache, .. }, .. }) = r.chips.iter_mut().find(|c| c.id == id) {
        if Arc::ptr_eq(inflight, &infl) {
            match cache.iter_mut().find(|e| e.0 == chan && e.1 == attr) {
                Some(e) => e.2.put(res),
                None => { let mut c = Cache::default(); c.put(res); cache.push((chan, attr, c)); }
            }
        }
    }
    res
}

/// Channels and attribute bits of a chip: (channel count, attrs of channel c).
fn chip_attrs(id: u32, chan: u32) -> Option<(u32, u32)> {
    let (ops, bridged) = {
        let r = REG.lock();
        let c = r.chip(id)?;
        match &c.kind {
            ChipKind::Prov { ops, inflight, .. } => (Some((*ops, enter(inflight))), Vec::new()),
            ChipKind::Bridge { name } => (None, r.bridged(name).iter().filter_map(|z| r.zone(*z).map(|z| z.trips.iter().any(|t| t.kind == TRIP_CRITICAL))).collect()),
        }
    };
    match ops {
        Some((o, _g)) => Some((o.nchan, if chan < o.nchan { (o.attrs)(o.ctx, chan) } else { 0 })),
        None => Some((bridged.len() as u32, bridged.get(chan as usize).map_or(0, |crit| HW_INPUT | if *crit { HW_CRIT } else { 0 }))),
    }
}

// ---- sysfs text ------------------------------------------------------------------------------------

extern "C" fn c_list(_c: usize, kind: u32, out: *mut u32, cap: u32) -> u32 {
    let r = REG.lock();
    let ids: Vec<u32> = if kind == KIND_ZONE { r.zones.iter().map(|z| z.id).collect() } else { r.chips.iter().map(|c| c.id).collect() };
    for (i, id) in ids.iter().take(cap as usize).enumerate() { unsafe { out.add(i).write(*id); } }
    ids.len() as u32
}

/// All attribute names of an object, in listing order.
fn names(kind: u32, id: u32) -> Option<Vec<String>> {
    let mut v: Vec<String> = Vec::new();
    if kind == KIND_ZONE {
        let ntrips = REG.lock().zone(id)?.trips.len();
        for n in ["type", "temp", "mode", "policy", "available_policies"] { v.push(n.into()); }
        for k in 0..ntrips { for s in ["type", "temp", "hyst"] { v.push(alloc::format!("trip_point_{}_{}", k, s)); } }
        v.push("emul_temp".into());
        v.push("uevent".into());
    } else {
        v.push("name".into());
        let (n, _) = chip_attrs(id, 0)?;
        for c in 0..n {
            let a = chip_attrs(id, c).map_or(0, |x| x.1);
            for (bit, s) in [(HW_INPUT, "input"), (HW_LABEL, "label"), (HW_CRIT, "crit"), (HW_MAX, "max"), (HW_CRIT_ALARM, "crit_alarm")] {
                if a & bit != 0 { v.push(alloc::format!("temp{}_{}", c + 1, s)); }
            }
        }
        v.push("uevent".into());
    }
    Some(v)
}

extern "C" fn c_attr_name(_c: usize, kind: u32, id: u32, idx: u32, buf: *mut u8, cap: usize) -> i32 {
    let Some(v) = names(kind, id) else { return -ENOENT };
    let Some(n) = v.get(idx as usize) else { return -ENOENT };
    let n = n.as_bytes();
    if n.len() > cap { return -EINVAL; }
    unsafe { core::ptr::copy_nonoverlapping(n.as_ptr(), buf, n.len()); }
    n.len() as i32
}

unsafe fn name_str<'a>(p: *const u8, n: usize) -> &'a str { core::str::from_utf8(core::slice::from_raw_parts(p, n)).unwrap_or("") }

extern "C" fn c_attr_mode(_c: usize, kind: u32, id: u32, name: *const u8, len: usize) -> u32 {
    let name = unsafe { name_str(name, len) };
    match names(kind, id) {
        Some(v) if v.iter().any(|n| n == name) => match name { "mode" => 0o644, "emul_temp" => 0o200, _ => 0o444 },
        _ => 0,
    }
}

fn put(out: &mut [u8], s: &str) -> isize {
    let n = s.len().min(out.len());
    out[..n].copy_from_slice(&s.as_bytes()[..n]);
    n as isize
}

fn trip_kind_str(k: u8) -> &'static str {
    match k { TRIP_CRITICAL => "critical", TRIP_HOT => "hot", TRIP_PASSIVE => "passive", _ => "active" }
}

fn show_zone(id: u32, name: &str, out: &mut [u8]) -> Result<String, i32> {
    match name {
        "type" => { let r = REG.lock(); let z = r.zone(id).ok_or(-ENOENT)?; Ok(alloc::format!("{}\n", cstr(&z.ops.type_name))) }
        "temp" => read_zone(id).map(|v| alloc::format!("{}\n", v)),
        "mode" => { let r = REG.lock(); Ok(if r.zone(id).ok_or(-ENOENT)?.enabled { "enabled\n".into() } else { "disabled\n".into() }) }
        "policy" | "available_policies" => Ok("step_wise\n".into()),
        "emul_temp" => { let r = REG.lock(); Ok(alloc::format!("{}\n", r.zone(id).ok_or(-ENOENT)?.emul)) }
        "uevent" => Ok(String::new()),
        _ => {
            let rest = name.strip_prefix("trip_point_").ok_or(-ENOENT)?;
            let (k, what) = rest.split_once('_').ok_or(-ENOENT)?;
            let k: usize = text::parse_u32(k).ok_or(-ENOENT)? as usize;
            let r = REG.lock();
            let t = *r.zone(id).ok_or(-ENOENT)?.trips.get(k).ok_or(-ENOENT)?;
            let _ = &out;
            match what {
                "type" => Ok(alloc::format!("{}\n", trip_kind_str(t.kind))),
                "temp" => Ok(alloc::format!("{}\n", t.temp_mc)),
                "hyst" => Ok(alloc::format!("{}\n", t.hyst_mc)),
                _ => Err(-ENOENT),
            }
        }
    }
}

fn show_chip(id: u32, name: &str) -> Result<String, i32> {
    if name == "uevent" { return Ok(String::new()); }
    if name == "name" {
        let r = REG.lock();
        return Ok(match &r.chip(id).ok_or(-ENOENT)?.kind {
            ChipKind::Prov { ops, .. } => alloc::format!("{}\n", cstr(&ops.name)),
            ChipKind::Bridge { name } => alloc::format!("{}\n", name),
        });
    }
    let (chan, suffix) = text::parse_temp_attr(name).ok_or(-ENOENT)?;
    let (_, mask) = chip_attrs(id, chan).ok_or(-ENOENT)?;
    let bit = match suffix { "input" => HW_INPUT, "label" => HW_LABEL, "crit" => HW_CRIT, "max" => HW_MAX, "crit_alarm" => HW_CRIT_ALARM, _ => return Err(-ENOENT) };
    if mask & bit == 0 { return Err(-ENOENT); }
    enum K { Prov(KHwmonOps, Guard), Bridge(Option<u32>) }
    let k = {
        let r = REG.lock();
        match &r.chip(id).ok_or(-ENOENT)?.kind {
            ChipKind::Prov { ops, inflight, .. } => K::Prov(*ops, enter(inflight)),
            ChipKind::Bridge { name } => K::Bridge(r.bridged(name).get(chan as usize).copied()),
        }
    };
    match k {
        K::Prov(ops, guard) => {
            if bit == HW_LABEL {
                let mut b = [0u8; 48];
                let n = (ops.label)(ops.ctx, chan, b.as_mut_ptr(), b.len()).min(b.len());
                drop(guard);
                return Ok(alloc::format!("{}\n", core::str::from_utf8(&b[..n]).unwrap_or("")));
            }
            drop(guard);
            read_chip(id, chan, bit).map(|v| alloc::format!("{}\n", v))
        }
        K::Bridge(zid) => {
            let zid = zid.ok_or(-ENOENT)?;
            match bit {
                HW_INPUT => read_zone(zid).map(|v| alloc::format!("{}\n", v)),
                HW_CRIT => {
                    let r = REG.lock();
                    let t = r.zone(zid).ok_or(-ENOENT)?.trips.iter().find(|t| t.kind == TRIP_CRITICAL).ok_or(-ENOENT)?;
                    Ok(alloc::format!("{}\n", t.temp_mc))
                }
                _ => Err(-ENOENT),
            }
        }
    }
}

extern "C" fn c_show(_c: usize, kind: u32, id: u32, name: *const u8, len: usize, buf: *mut u8, cap: usize) -> isize {
    let name = unsafe { name_str(name, len) };
    let out = unsafe { core::slice::from_raw_parts_mut(buf, cap) };
    let r = if kind == KIND_ZONE { show_zone(id, name, &mut []) } else { show_chip(id, name) };
    match r { Ok(s) => put(out, &s), Err(e) => e as isize }
}

extern "C" fn c_store(_c: usize, kind: u32, id: u32, name: *const u8, len: usize, data: *const u8, dlen: usize) -> i32 {
    let name = unsafe { name_str(name, len) };
    let data = unsafe { core::slice::from_raw_parts(data, dlen) };
    if kind != KIND_ZONE { return -EACCES; }
    let s = core::str::from_utf8(data).unwrap_or("").trim();
    let mut r = REG.lock();
    let Some(z) = r.zone_mut(id) else { return -ENOENT };
    match name {
        "mode" => match s { "enabled" => { z.enabled = true; 0 } "disabled" => { z.enabled = false; 0 } _ => -EINVAL },
        "emul_temp" => match text::parse_i32(s) { Some(v) => { z.emul = v; z.cache.valid = false; KICK.store(true, Ordering::Release); 0 } None => -EINVAL },
        _ => -EACCES,
    }
}

extern "C" fn c_gen(_c: usize, kind: u32, id: u32) -> u64 {
    let r = REG.lock();
    if kind == KIND_ZONE { r.zone(id).map_or(0, |z| z.gen) } else { r.chip(id).map_or(0, |c| c.gen) }
}

extern "C" fn c_proc_report(_c: usize, buf: *mut u8, cap: usize) -> usize {
    let ids: Vec<(u32, String)> = REG.lock().zones.iter().map(|z| (z.id, String::from(cstr(&z.ops.type_name)))).collect();
    let mut s = String::new();
    for (id, ty) in ids {
        match read_zone(id) {
            Ok(v) => s.push_str(&alloc::format!("zone{} {}: {}\n", id, ty, v)),
            Err(_) => s.push_str(&alloc::format!("zone{} {}: invalid\n", id, ty)),
        }
    }
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

static CLASS: KThermalClassOps = KThermalClassOps {
    size: core::mem::size_of::<KThermalClassOps>() as u32,
    ctx: 0,
    zone_register: c_zone_register,
    zone_unregister: c_zone_unregister,
    hwmon_register: c_hwmon_register,
    hwmon_unregister: c_hwmon_unregister,
    update: c_update,
    trips_changed: c_trips_changed,
    list: c_list,
    attr_name: c_attr_name,
    attr_mode: c_attr_mode,
    show: c_show,
    store: c_store,
    proc_report: c_proc_report,
    gen: c_gen,
};

// ---- critical policy thread -------------------------------------------------------------------------

/// Set by an `emul_temp` write: kthermald samples every zone at once instead of at its next due time.
static KICK: AtomicBool = AtomicBool::new(false);

struct ZState { id: u32, streak: u32, due: u64 }

/// Zones with a valid critical trip: (id, crit, poll_ms, type name), skipping `mode = disabled` zones.
fn crit_zones() -> Vec<(u32, i32, u32, String)> {
    let r = REG.lock();
    r.zones.iter().filter(|z| z.enabled).filter_map(|z| {
        let c = z.trips.iter().find(|t| t.kind == TRIP_CRITICAL)?.temp_mc;
        if policy::valid_crit(c) { Some((z.id, c, z.ops.poll_ms, String::from(cstr(&z.ops.type_name)))) } else { None }
    }).collect()
}

/// A fresh reading (cache dropped) of zone `id`.
fn sample(id: u32) -> Result<i32, i32> {
    if let Some(z) = REG.lock().zone_mut(id) { z.cache.valid = false; }
    read_zone(id)
}

fn kthermald() {
    let action = policy::parse_action(kenv::cmdline());
    let mut st: Vec<ZState> = Vec::new();
    loop {
        if kenv::sched::kthread::should_stop() { return; }
        kenv::sched::kthread::msleep(100);
        let kick = KICK.swap(false, Ordering::AcqRel);
        let now = now_ms();
        let zones = crit_zones();
        st.retain(|s| zones.iter().any(|z| z.0 == s.id));
        for (id, crit, poll_ms, ty) in zones {
            let i = match st.iter().position(|s| s.id == id) {
                Some(i) => i,
                None => { st.push(ZState { id, streak: 0, due: 0 }); st.len() - 1 }
            };
            if kick { st[i].streak = 0; st[i].due = 0; }
            if now < st[i].due { continue; }
            let rd = sample(id);
            let v = policy::judge(crit, rd, &mut st[i].streak);
            st[i].due = now + policy::next_delay_ms(crit, rd, st[i].streak, poll_ms);
            if v != policy::Verdict::Trip { continue; }
            let t = rd.unwrap_or(0);
            let reason = alloc::format!("thermal: {} zone{} {} C >= crit {} C", ty, id, t / 1000, crit / 1000);
            match action {
                policy::CritAction::Poweroff => { kenv::thermal::hw_protection_poweroff(&reason); }
                policy::CritAction::Log => log(&alloc::format!("[thermal] {} (thermal.crit_action=log: no action)\n", reason)),
            }
            return; // once: the machine is going down (or the diagnosis line is out)
        }
    }
}

/// Register the core with the kernel seam (built-in: called from kernel init; module: the module's `init`).
pub fn init() -> i32 {
    let r = kenv::thermal::class_register(&CLASS);
    if r != 0 { log(&alloc::format!("[thermal] class register failed: {}\n", r)); return r; }
    if kenv::sched::kthread::spawn("kthermald", kthermald).is_none() { log("[thermal] kthermald failed to start\n"); }
    log("[thermal] core up\n");
    0
}

#[allow(dead_code)]
const _: i32 = ENODEV;
