//! How much buffer memory each user holds through the DRM node.
//!
//! Buffer pages are kernel memory that no process has mapped at creation, so
//! nothing else bounds them. Each buffer object is charged to the user who
//! created it until the object is gone, also when it is shared or the creator
//! has exited. Pure bookkeeping, no locks and no kernel calls, for the host
//! tests in `drivers/uapi-tests`.

use alloc::collections::BTreeMap;

pub struct Ledger {
    /// object id -> (user, pages)
    objs: BTreeMap<u32, (u32, usize)>,
    /// user -> pages
    users: BTreeMap<u32, usize>,
}

impl Ledger {
    pub const fn new() -> Ledger { Ledger { objs: BTreeMap::new(), users: BTreeMap::new() } }

    /// Charge `pages` (at least one) for object `obj` to `uid`; false, and
    /// nothing charged, if that takes the user above `limit`.
    pub fn charge(&mut self, uid: u32, obj: u32, pages: usize, limit: usize) -> bool {
        let pages = pages.max(1);
        let used = self.used(uid);
        if used.saturating_add(pages) > limit { return false; }
        self.users.insert(uid, used + pages);
        self.objs.insert(obj, (uid, pages));
        true
    }

    /// Object `obj` is gone. Nothing happens for one that was never charged.
    pub fn uncharge(&mut self, obj: u32) {
        let Some((uid, pages)) = self.objs.remove(&obj) else { return };
        let left = self.used(uid).saturating_sub(pages);
        if left == 0 { self.users.remove(&uid); } else { self.users.insert(uid, left); }
    }

    pub fn used(&self, uid: u32) -> usize { self.users.get(&uid).copied().unwrap_or(0) }
}
