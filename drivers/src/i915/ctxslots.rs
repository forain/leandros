//! The logical contexts of the engines: whose they are, and which of them have
//! a place in the global GTT.
//!
//! Every (engine, context, engine-map slot) that runs a request has a context
//! image and a ring. Their memory is charged here (`Ledger`) to the open and
//! the user it belongs to, from the first request until the context is gone and
//! its last request is done, so one client cannot take it all. The GPU reaches
//! them through a place in the global GTT, and there are fewer places than
//! there may be contexts: a context gets one when it runs (`Places`) and, once
//! idle, gives it to the next that needs one. Pure bookkeeping, for the host
//! tests in `drivers/i915-tests`.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// (`uapi::Open::gen`, context id, engine map and slot), as `exec::Key`.
pub type Key = (u32, u32, u32);

/// Context memory of all clients, KiB, on a machine with `ram` KiB. It lies
/// below 4 GiB, as do the buffers of many devices: an eighth of what a PC has
/// there at least, of its first 2 GiB.
pub fn total(ram: usize) -> usize { ram.min(2 << 20) / 8 }
/// Of `total`, for one open file.
pub fn per_open(total: usize) -> usize { total / 3 }
/// Of `total`, for one user, over all their open files. Root has no such limit.
pub fn per_user(total: usize) -> usize { total / 3 * 2 }

pub struct Ledger {
    /// (engine, context) -> (user, KiB)
    held: BTreeMap<(usize, Key), (u32, usize)>,
    /// open -> KiB, user -> KiB, and all of it
    opens: BTreeMap<u32, usize>,
    users: BTreeMap<u32, usize>,
    sum: usize,
}

fn less(m: &mut BTreeMap<u32, usize>, k: u32, kib: usize) {
    match m.get_mut(&k) { Some(v) if *v > kib => *v -= kib, _ => { m.remove(&k); } }
}

impl Ledger {
    pub const fn new() -> Ledger { Ledger { held: BTreeMap::new(), opens: BTreeMap::new(), users: BTreeMap::new(), sum: 0 } }

    /// May `key` of user `uid` have `kib` of context memory on engine `eng`,
    /// with `total` for all? Charges what goes beyond its present charge.
    pub fn admit(&mut self, eng: usize, key: Key, uid: u32, kib: usize, total: usize) -> bool {
        // A context stays with the user it was first charged to.
        let (uid, had) = self.held.get(&(eng, key)).copied().unwrap_or((uid, 0));
        if had != 0 && had >= kib { return true; }
        let more = kib - had;
        if self.sum + more > total || self.of_open(key.0) + more > per_open(total)
            || (uid != 0 && self.of_user(uid) + more > per_user(total)) { return false; }
        self.held.insert((eng, key), (uid, kib));
        *self.opens.entry(key.0).or_insert(0) += more;
        *self.users.entry(uid).or_insert(0) += more;
        self.sum += more;
        true
    }

    /// The memory is free again. Nothing happens for a context that has none.
    pub fn put(&mut self, eng: usize, key: Key) {
        let Some((uid, kib)) = self.held.remove(&(eng, key)) else { return };
        less(&mut self.opens, key.0, kib);
        less(&mut self.users, uid, kib);
        self.sum -= kib;
    }

    /// The logical contexts on engine `eng` of context `ctx` (None: of every context) of the open `gen`.
    pub fn select(&self, eng: usize, gen: u32, ctx: Option<u32>) -> Vec<Key> {
        let (lo, hi) = (ctx.unwrap_or(0), ctx.unwrap_or(u32::MAX));
        self.held.range((eng, (gen, lo, 0))..=(eng, (gen, hi, u32::MAX))).map(|(k, _)| k.1).collect()
    }

    pub fn of_open(&self, gen: u32) -> usize { self.opens.get(&gen).copied().unwrap_or(0) }
    pub fn of_user(&self, uid: u32) -> usize { self.users.get(&uid).copied().unwrap_or(0) }
    pub fn of_all(&self) -> usize { self.sum }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place { Free, Driver, Ctx { who: (usize, Key), used: u64 } }

/// The places for context images and rings in the global GTT.
pub struct Places { at: Vec<Place>, clock: u64 }

impl Places {
    pub fn new(n: usize) -> Places { Places { at: alloc::vec![Place::Free; n], clock: 0 } }

    /// A place for good, for the driver itself.
    pub fn fix(&mut self) -> Option<usize> {
        let i = self.at.iter().position(|p| *p == Place::Free)?;
        self.at[i] = Place::Driver;
        Some(i)
    }

    /// A place for context `who`, and the context that lost it: a free one, or
    /// that of the context that ran longest ago and is not `busy`.
    pub fn take(&mut self, who: (usize, Key), busy: impl Fn((usize, Key)) -> bool) -> Option<(usize, Option<(usize, Key)>)> {
        let free = self.at.iter().position(|p| *p == Place::Free).map(|i| (i, None));
        let (i, out) = free.or_else(|| self.at.iter().enumerate()
            .filter_map(|(i, p)| match *p { Place::Ctx { who, used } if !busy(who) => Some((used, i, who)), _ => None })
            .min().map(|(_, i, w)| (i, Some(w))))?;
        self.clock += 1;
        self.at[i] = Place::Ctx { who, used: self.clock };
        Some((i, out))
    }

    /// The context at place `i` runs again.
    pub fn touch(&mut self, i: usize) {
        self.clock += 1;
        if let Place::Ctx { used, .. } = &mut self.at[i] { *used = self.clock; }
    }

    pub fn free(&mut self, i: usize) { self.at[i] = Place::Free; }
}
