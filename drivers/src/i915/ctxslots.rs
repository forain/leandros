//! Who holds the logical contexts of the engines.
//!
//! Every (engine, context, engine-map slot) that runs a request has a context
//! image and a ring at a fixed place in the global GTT, and there are only so
//! many places. Each one is charged here to the open and the user it belongs to,
//! from the first request until the context is gone and its last request is
//! done, so one client cannot leave the others without any. Pure bookkeeping,
//! for the host tests in `drivers/i915-tests`.

use alloc::collections::BTreeMap;

/// (`uapi::Open::gen`, context id, engine-map slot), as `exec::Key`.
pub type Key = (u32, u32, u32);

/// Context places of one open file: three per OpenGL context.
pub const PER_OPEN: usize = 384;
/// Context places of one user, over all their open files. Root has no such limit.
pub const PER_USER: usize = 768;

pub struct Ledger {
    /// (engine, context) -> user
    held: BTreeMap<(usize, Key), u32>,
    /// user -> places
    users: BTreeMap<u32, usize>,
}

impl Ledger {
    pub const fn new() -> Ledger { Ledger { held: BTreeMap::new(), users: BTreeMap::new() } }

    /// May `key` of user `uid` run on engine `eng`? Charges the place unless it
    /// has one already. `total`: places there are for all clients.
    pub fn admit(&mut self, eng: usize, key: Key, uid: u32, total: usize) -> bool {
        if self.held.contains_key(&(eng, key)) { return true; }
        let mine = self.of_user(uid);
        if self.held.len() >= total || self.of_open(key.0) >= PER_OPEN || (uid != 0 && mine >= PER_USER) { return false; }
        self.held.insert((eng, key), uid);
        self.users.insert(uid, mine + 1);
        true
    }

    /// The place is free again. Nothing happens for one that is not held.
    pub fn put(&mut self, eng: usize, key: Key) {
        let Some(uid) = self.held.remove(&(eng, key)) else { return };
        let left = self.of_user(uid).saturating_sub(1);
        if left == 0 { self.users.remove(&uid); } else { self.users.insert(uid, left); }
    }

    /// The contexts on engine `eng` for which `pred` holds.
    pub fn select(&self, eng: usize, pred: impl Fn(Key) -> bool) -> alloc::vec::Vec<Key> {
        self.held.keys().filter(|k| k.0 == eng && pred(k.1)).map(|k| k.1).collect()
    }

    pub fn of_open(&self, gen: u32) -> usize { self.held.keys().filter(|k| k.1 .0 == gen).count() }
    pub fn of_user(&self, uid: u32) -> usize { self.users.get(&uid).copied().unwrap_or(0) }
}
