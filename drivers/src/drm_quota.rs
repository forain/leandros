//! How much buffer memory and how many objects each user holds through the DRM node.
//!
//! Buffer pages are kernel memory that no process has mapped at creation, so
//! nothing else bounds them. Each block of pages is charged to the user who
//! created it until the pages are free again, also when the buffer is shared,
//! still mapped, or the creator has exited. Pure bookkeeping, no locks and no
//! kernel calls, for the host tests in `drivers/uapi-tests`.

use alloc::collections::BTreeMap;

/// Something counted per user.
pub struct Users { map: BTreeMap<u32, usize> }

impl Users {
    pub const fn new() -> Users { Users { map: BTreeMap::new() } }

    /// `n` more for `uid`; false, and nothing counted, if that is above `limit`.
    pub fn add(&mut self, uid: u32, n: usize, limit: usize) -> bool {
        let used = self.used(uid);
        if used.saturating_add(n) > limit { return false; }
        self.map.insert(uid, used + n);
        true
    }

    pub fn sub(&mut self, uid: u32, n: usize) {
        let left = self.used(uid).saturating_sub(n);
        if left == 0 { self.map.remove(&uid); } else { self.map.insert(uid, left); }
    }

    pub fn used(&self, uid: u32) -> usize { self.map.get(&uid).copied().unwrap_or(0) }
}

struct Charge { uid: u32, span: usize, left: usize }

/// Buffer pages. A block is named by its first page frame, an object that has
/// no pages here (it lives in host memory) by its number.
pub struct Ledger {
    blocks: BTreeMap<usize, Charge>,
    objs: BTreeMap<u32, u32>,
    users: Users,
}

impl Ledger {
    pub const fn new() -> Ledger { Ledger { blocks: BTreeMap::new(), objs: BTreeMap::new(), users: Users::new() } }

    /// Charge the `pages` pages from frame `pfn` on to `uid`; false, and
    /// nothing charged, if that takes the user above `limit`.
    pub fn charge(&mut self, uid: u32, pfn: usize, pages: usize, limit: usize) -> bool {
        if !self.users.add(uid, pages, limit) { return false; }
        if let Some(old) = self.blocks.insert(pfn, Charge { uid, span: pages, left: pages }) { self.users.sub(old.uid, old.left); }
        true
    }

    fn block_of(&self, pfn: usize) -> Option<usize> {
        self.blocks.range(..=pfn).next_back().filter(|(b, c)| pfn - **b < c.span).map(|(b, _)| *b)
    }

    /// Is frame `pfn` part of a charged block?
    pub fn is_charged(&self, pfn: usize) -> bool { self.block_of(pfn).is_some() }

    /// `pages` pages from frame `pfn` on, a charged block or a piece of one,
    /// are about to be free. Nothing happens for pages that were never charged.
    pub fn uncharge(&mut self, pfn: usize, pages: usize) {
        let Some(b) = self.block_of(pfn) else { return };
        let c = self.blocks.get_mut(&b).expect("block");
        let n = pages.min(c.left);
        c.left -= n;
        let (uid, done) = (c.uid, c.left == 0);
        if done { self.blocks.remove(&b); }
        self.users.sub(uid, n);
    }

    /// Object `obj` without pages here counts as one page.
    pub fn charge_obj(&mut self, uid: u32, obj: u32, limit: usize) -> bool {
        if !self.users.add(uid, 1, limit) { return false; }
        self.objs.insert(obj, uid);
        true
    }

    pub fn uncharge_obj(&mut self, obj: u32) { if let Some(uid) = self.objs.remove(&obj) { self.users.sub(uid, 1); } }

    pub fn used(&self, uid: u32) -> usize { self.users.used(uid) }
}
