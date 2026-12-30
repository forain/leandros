//! USB class-driver registry and the tick-callback list.
//!
//! A class driver names the interfaces it wants with id-table entries (vid/pid with 0xffff as
//! wildcard, class/subclass/protocol under a mask, the same shape as `KmodDevId` for USB). At
//! enumerate time [`wants`] tells the xhci layer whether to configure the device for a class
//! driver and [`offer`] hands the configured function to the first driver that claims it. A
//! function nobody claims is kept, and replayed to every driver registered later (a module
//! loaded after enumeration still binds). The built-in drivers live in a static table; module
//! drivers join a runtime list through [`register`].
//!
//! The kernel may load the modules of a new device in the background ([`wants_or_load`]). Until that is done
//! ([`request_done`], then [`settle`]) the device's functions are kept from the catch-all drivers, so that the specific
//! driver that is on its way gets them.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use kmod_abi::KmodId;
use spin::Mutex;

use crate::binding::Left;
use crate::xhci::isoch::UsbFunction;

/// One id-table entry. `vid`/`pid` 0xffff match anything. `class` is class<<16|sub<<8|proto,
/// compared under `mask` against each interface descriptor.
#[derive(Clone, Copy, Debug)]
pub struct IdEntry {
    pub vid: u16,
    pub pid: u16,
    pub class: u32,
    pub mask: u32,
}

impl IdEntry {
    fn matches(&self, vid: u16, pid: u16, intf: u32) -> bool {
        (self.vid == 0xffff || self.vid == vid)
            && (self.pid == 0xffff || self.pid == pid)
            && (intf & self.mask) == (self.class & self.mask)
    }
}

/// What a probe is told about the interface that matched.
#[derive(Clone, Copy, Debug, Default)]
pub struct Match {
    pub bus: u8,
    pub vid: u16,
    pub pid: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub iface: u8,
}

/// Claim the function (`Ok`) or give it back (`Err`).
pub type ProbeFn = fn(UsbFunction, &Match, usize) -> Result<(), UsbFunction>;
/// The device is gone. The driver must compare its functions with [`UsbFunction::is_on`]: another device may have the slot.
pub type DetachFn = fn(&Left, usize);

#[derive(Clone, Copy)]
pub struct Driver {
    pub owner: KmodId,
    pub ids: &'static [IdEntry],
    pub probe: ProbeFn,
    pub detach: Option<DetachFn>,
    pub ctx: usize,
    /// A catch-all driver (usbfs): offered a function only after every specific driver declined it, and
    /// never audio or Bluetooth functions, which the built-in drivers own.
    pub fallback: bool,
}

/// Built-in drivers: video streaming interfaces (class 0x0E, subclass 0x02) go to uvc.
#[cfg(feature = "uvc")]
static BUILTIN: [Driver; 1] = [Driver {
    owner: KmodId(0),
    ids: &[IdEntry { vid: 0xffff, pid: 0xffff, class: 0x0E_02_00, mask: 0xFF_FF_00 }],
    probe: crate::uvc::class_probe,
    detach: Some(crate::uvcenv::class_detach),
    ctx: 0,
    fallback: false,
}];
/// CONFIG_USB_VIDEO_CLASS=m or =n: video interfaces go to the uvc module (or nobody).
#[cfg(not(feature = "uvc"))]
static BUILTIN: [Driver; 0] = [];

static MODULES: Mutex<Vec<Driver>> = Mutex::new(Vec::new());
/// Configured functions that matched a driver's ids but were declined by every driver.
static UNCLAIMED: Mutex<Vec<(Match, UsbFunction)>> = Mutex::new(Vec::new());

fn walk(cfg: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut i = 0usize;
    core::iter::from_fn(move || {
        if i + 2 > cfg.len() { return None; }
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() { return None; }
        let d = &cfg[i..i + len];
        i += len;
        Some(d)
    })
}

fn drivers() -> Vec<Driver> {
    let mut v: Vec<Driver> = BUILTIN.to_vec();
    v.extend(MODULES.lock().iter().copied());
    v.sort_by_key(|d| d.fallback); // stable: specific drivers first, in registration order
    v
}

/// Functions the catch-all drivers must leave to the built-in audio and Bluetooth drivers.
fn builtin_owned(cfg: &[u8]) -> bool {
    crate::xhci::isoch::has_audio_streaming(cfg) || crate::xhci::btusb::scan_bt(cfg).is_some()
}

/// The first interface of `cfg` that `d` wants.
fn find(d: &Driver, cfg: &[u8], vid: u16, pid: u16, bus: u8) -> Option<Match> {
    walk(cfg).filter(|x| x.len() >= 9 && x[1] == 4).find_map(|x| {
        let intf = (x[5] as u32) << 16 | (x[6] as u32) << 8 | x[7] as u32;
        d.ids.iter().any(|e| e.matches(vid, pid, intf))
            .then_some(Match { bus, vid, pid, class: x[5], subclass: x[6], protocol: x[7], iface: x[2] })
    })
}

/// Whether some class driver wants an interface of this device; the class byte of that interface.
pub fn wants(cfg: &[u8], vid: u16, pid: u16) -> Option<u8> {
    let own = builtin_owned(cfg);
    drivers().iter().filter(|d| !(d.fallback && own)).find_map(|d| find(d, cfg, vid, pid, 0)).map(|m| m.class)
}

fn wants_specific(cfg: &[u8], vid: u16, pid: u16) -> Option<u8> {
    drivers().iter().filter(|d| !d.fallback).find_map(|d| find(d, cfg, vid, pid, 0)).map(|m| m.class)
}

fn try_drivers(drv: &[Driver], mut f: UsbFunction, m0: Match) -> Result<Driver, (UsbFunction, bool)> {
    let mut matched = false;
    let own = builtin_owned(&f.cfg);
    for d in drv {
        if d.fallback && own { continue; }
        let Some(m) = find(d, &f.cfg, m0.vid, m0.pid, m0.bus) else { continue };
        matched = true;
        match (d.probe)(f, &m, d.ctx) {
            Ok(()) => return Ok(*d),
            Err(back) => f = back,
        }
    }
    Err((f, matched))
}

/// What happened to an offered function.
pub enum Offer {
    /// A driver took it.
    Claimed,
    /// Matched drivers declined it, or its modules are being loaded; it is kept for them.
    Kept,
    /// No driver wants it.
    NoMatch(UsbFunction),
}

/// (controller address, slot)
type Key = (usize, u8);

fn key_of(f: &UsbFunction) -> Key { (&*f.hc as *const _ as usize, f.slot) }

/// Devices whose modules are being loaded: (device, ticket, the loading is over).
static ASKING: Mutex<Vec<(Key, u32, bool)>> = Mutex::new(Vec::new());
/// Counts drivers that arrived and requests that ended; changed under UNCLAIMED. A function is kept only if neither
/// happened since the drivers were tried: whoever took the kept list meanwhile did not see it.
static CHANGES: AtomicU32 = AtomicU32::new(0);

/// Offer `f` to `only` (None: all drivers) and keep it if a driver declined it, if its modules are on the way, or if
/// `keep`. `seen`: [`CHANGES`] from before the drivers were chosen.
/// Lock order: GONE, UNCLAIMED, then MODULES or ASKING. No probe runs under any of them.
fn place(m0: Match, mut f: UsbFunction, mut only: Option<Driver>, mut seen: u32, keep: bool) -> Offer {
    let key = key_of(&f);
    let (hc, serial) = (f.hc.clone(), f.serial);
    loop {
        let asking = ASKING.lock().iter().any(|a| a.0 == key);
        let mut drv = match only.take() { Some(d) => alloc::vec![d], None => drivers() };
        drv.retain(|d| !(asking && d.fallback));
        let (back, matched) = match try_drivers(&drv, f, m0) {
            Ok(d) => {
                // The device left while no list had it: `detach` may have told the drivers before this one owned the function.
                // Its slot, and with it the entry in GONE, may belong to the next device by now.
                if !crate::xhci::device_there(&hc, key.1, serial) {
                    if let Some(h) = d.detach { h(&Left { hc: key.0, slot: key.1, serial: Some(serial) }, d.ctx); }
                }
                return Offer::Claimed;
            }
            Err(e) => e,
        };
        let gone = GONE.lock();
        let mut kept = UNCLAIMED.lock();
        let now = CHANGES.load(Ordering::Acquire);
        if now != seen { seen = now; f = back; continue; }
        if !(keep || matched || asking) { return Offer::NoMatch(back); }
        if !gone.contains(&key) { kept.push((m0, back)); }
        return Offer::Kept;
    }
}

/// Offer a freshly configured function to the class drivers. Task context.
pub fn offer(f: UsbFunction, bus: u8, vid: u16, pid: u16) -> Offer {
    let key = key_of(&f);
    GONE.lock().retain(|g| *g != key); // a new function on this slot: the old departure no longer applies
    let m0 = Match { bus, vid, pid, ..Default::default() };
    place(m0, f, None, CHANGES.load(Ordering::Acquire), false)
}

/// Add a runtime class driver and replay the unclaimed functions to it. Task context.
pub fn register(d: Driver) {
    let (pending, seen) = {
        let mut kept = UNCLAIMED.lock();
        MODULES.lock().push(d);
        let seen = CHANGES.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        (core::mem::take(&mut *kept), seen)
    };
    for (m0, f) in pending { place(m0, f, Some(d), seen, true); }
}

/// The loading that was asked for under `ticket` is over.
pub fn request_done(ticket: u32) {
    for a in ASKING.lock().iter_mut() { if a.1 == ticket { a.2 = true; } }
}

/// Offer the functions whose modules have been loaded to all drivers, catch-all ones too. Returns those that nobody wants,
/// with their bus. Runs in the thread of the hot-plug scan, which also detaches: a device cannot leave under it.
pub fn settle() -> Vec<(u8, UsbFunction)> {
    let (pending, seen) = {
        let mut kept = UNCLAIMED.lock();
        let mut done: Vec<Key> = Vec::new();
        ASKING.lock().retain(|a| { if a.2 { done.push(a.0); } !a.2 });
        if done.is_empty() { return Vec::new(); }
        let seen = CHANGES.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let (mine, rest): (Vec<_>, Vec<_>) = core::mem::take(&mut *kept).into_iter().partition(|(_, f)| done.contains(&key_of(f)));
        *kept = rest;
        (mine, seen)
    };
    pending.into_iter().filter_map(|(m0, f)| match place(m0, f, None, seen, false) {
        Offer::NoMatch(f) => Some((m0.bus, f)),
        _ => None,
    }).collect()
}

/// Remove a module's class drivers (it is unloading). Probes already running finish; the gate of the
/// module refuses any that start later.
pub fn unregister_owner(owner: KmodId) { MODULES.lock().retain(|d| d.owner != owner); }

/// Keep a function whose driver went away for drivers registered later (reload re-probes it).
/// False (function dropped) when its device already left: the hot-unplug purge ran earlier, and
/// the departure record is checked under the same lock the purge takes.
pub fn requeue(m: Match, f: UsbFunction) -> bool {
    let key = (&*f.hc as *const _ as usize, f.slot);
    let gone = GONE.lock();
    if gone.contains(&key) { return false; }
    UNCLAIMED.lock().push((m, f));
    drop(gone);
    true
}

/// Devices that left (hc address, slot) since their slot was last offered a function.
static GONE: Mutex<Vec<(usize, u8)>> = Mutex::new(Vec::new());

/// An unload that was refused (EBUSY) reopened the module's gate: offer it the functions whose
/// probe was declined while the gate was closed.
pub fn reoffer_owner(owner: KmodId) {
    let Some(d) = MODULES.lock().iter().find(|d| d.owner == owner).copied() else { return };
    let (pending, seen) = {
        let mut kept = UNCLAIMED.lock();
        (core::mem::take(&mut *kept), CHANGES.load(Ordering::Acquire))
    };
    for (m0, f) in pending { place(m0, f, Some(d), seen, true); }
}

/// Asked once per device that has an interface no specific driver wants yet: vid, pid, (class, subclass, protocol) of
/// each interface and a ticket. The kernel's module autoloader installs it. false: what it could load is loaded (their
/// drivers registered from `init`). true: it loads in the background and calls [`request_done`] with the ticket.
pub type AutoloadFn = fn(u16, u16, &[(u8, u8, u8)], u32) -> bool;
static AUTOLOAD: Mutex<Option<AutoloadFn>> = Mutex::new(None);
static TICKET: AtomicU32 = AtomicU32::new(1);

pub fn set_autoload(f: AutoloadFn) { *AUTOLOAD.lock() = Some(f); }

/// Like [`wants`], but when no specific driver wants the device yet the autoload hook gets to load driver modules for its
/// interfaces first (alias match at enumerate). (class, false) as from `wants`; (None, true): the modules are on the way,
/// the caller configures the device and offers the function, which is then kept for them. `dev`: (controller address,
/// slot). Task context, no class locks held.
pub fn wants_or_load(cfg: &[u8], vid: u16, pid: u16, dev: (usize, u8)) -> (Option<u8>, bool) {
    // A catch-all driver must not stop the autoloader from looking for a specific one.
    if let Some(c) = wants_specific(cfg, vid, pid) { return (Some(c), false); }
    let hook = *AUTOLOAD.lock();
    let Some(f) = hook else { return (None, false) };
    let ifs: Vec<(u8, u8, u8)> = walk(cfg).filter(|x| x.len() >= 9 && x[1] == 4).map(|x| (x[5], x[6], x[7])).collect();
    let ticket = TICKET.fetch_add(1, Ordering::Relaxed);
    {
        let mut a = ASKING.lock();
        a.retain(|a| a.0 != dev);
        a.push((dev, ticket, false));
    }
    if f(vid, pid, &ifs, ticket) { return (None, true); }
    ASKING.lock().retain(|a| a.1 != ticket);
    (wants(cfg, vid, pid), false)
}

/// Functions kept for late drivers (for tests and diagnostics).
pub fn unclaimed_count() -> usize { UNCLAIMED.lock().len() }

/// The device on (`hc`, `slot`) left: drop it from the unclaimed list and tell every driver.
pub fn detach(hc: &crate::xhci::Hc, slot: u8) {
    {
        let mut gone = GONE.lock();
        let key = (hc as *const _ as usize, slot);
        if !gone.contains(&key) { gone.push(key); }
        ASKING.lock().retain(|a| a.0 != key);
        UNCLAIMED.lock().retain(|(_, f)| !(core::ptr::eq(&*f.hc, hc) && f.slot == slot));
    }
    // Every function on the slot: it goes to no other device before this returns (`release_slot`).
    let left = Left { hc: hc as *const _ as usize, slot, serial: None };
    for d in drivers() {
        if let Some(h) = d.detach { h(&left, d.ctx); }
    }
}

// ── tick callbacks ──────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct TickCb { owner: KmodId, f: fn(usize), ctx: usize }

static TICKS: Mutex<Vec<TickCb>> = Mutex::new(Vec::new());

/// Run `f(ctx)` on every USB timer tick (IRQ context: must not block).
pub fn tick_register(owner: KmodId, f: fn(usize), ctx: usize) {
    TICKS.lock().push(TickCb { owner, f, ctx });
}

pub fn tick_count() -> usize { TICKS.lock().len() }

static TICK_RUNNING: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Remove every tick callback of `owner` and wait until no CPU is still inside `tick()` with a
/// copy of the old list (failed module init: the code is about to be unmapped). Returns the
/// `ctx` values removed so the caller can free its trampoline boxes.
pub fn tick_unregister_owner(owner: KmodId) -> usize {
    let n = { let mut g = TICKS.lock(); let b = g.len(); g.retain(|c| c.owner != owner); b - g.len() };
    while TICK_RUNNING.load(core::sync::atomic::Ordering::Acquire) != 0 { core::hint::spin_loop(); }
    n
}

/// USB timer tick (IRQ context). A tick that finds the list busy is skipped.
pub fn tick() {
    TICK_RUNNING.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    let Some(g) = TICKS.try_lock() else { TICK_RUNNING.fetch_sub(1, core::sync::atomic::Ordering::AcqRel); return };
    // Copy out under the lock: callbacks are few and the list only grows.
    let mut buf = [None::<TickCb>; 8];
    for (i, c) in g.iter().take(8).enumerate() { buf[i] = Some(*c); }
    drop(g);
    for c in buf.iter().flatten() { let _ = c.owner; (c.f)(c.ctx); }
    TICK_RUNNING.fetch_sub(1, core::sync::atomic::Ordering::AcqRel);
}

/// Leak a slice so a driver's id table can be `'static`.
pub fn leak_ids(v: Vec<IdEntry>) -> &'static [IdEntry] { Box::leak(v.into_boxed_slice()) }
