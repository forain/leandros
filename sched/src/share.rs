//! A share for each user in a table that all users have in common.
//!
//! The table's entry stores who pays for it, and entry and count change in the same hold of the table's lock: whoever frees the entry
//! gives the place back for the stored user, whatever happened to that user's processes, credentials or descriptors in between.
//!
//! Who pays: `cred::payer`. Pure code without other parts of the kernel: `sched/share-tests` runs it on the host.

use alloc::{boxed::Box, vec::Vec};

/// Who pays for a new entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Payer {
    /// Real user in the initial user namespace.
    pub uid: u32,
    /// May exceed the share and use the reserve: CAP_SYS_ADMIN or CAP_SYS_RESOURCE in the initial user namespace.
    pub privileged: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// The user has its share.
    Share,
    /// No place left, or only the reserve.
    Full,
}

/// Limits of one table: `max` entries, of which the last `reserve` are for privileged payers; one user holds `share` at most.
#[derive(Clone, Copy)]
pub struct Limits { pub max: usize, pub reserve: usize, pub share: usize }

impl Limits {
    /// May `p`, who has `mine` of the `used` entries, take one more?
    pub fn check(&self, p: Payer, mine: usize, used: usize) -> Result<(), Refused> {
        let max = if p.privileged { self.max } else { self.max.saturating_sub(self.reserve) };
        if used >= max { return Err(Refused::Full); }
        if !p.privileged && mine >= self.share { return Err(Refused::Share); }
        Ok(())
    }
}

/// `next` is a number of [`Shares::at`]: the next user in the bucket, or the next free record. 0 = none.
#[derive(Clone, Copy)]
struct User { uid: u32, n: u32, next: u32 }

/// Records in a chunk: at most one page, so that growing never needs several free pages in a row.
const CHUNK: usize = 4096 / core::mem::size_of::<User>();
const BUCKETS: usize = 256;

/// Entries of a table by user, behind the table's lock. Only users that have some take a record.
pub struct Shares { head: [u32; BUCKETS], chunks: Vec<Box<[User]>>, free: u32, total: usize }

impl Shares {
    pub const fn new() -> Self { Self { head: [0; BUCKETS], chunks: Vec::new(), free: 0, total: 0 } }

    fn at(&self, n: u32) -> &User { let i = n as usize - 1; &self.chunks[i / CHUNK][i % CHUNK] }
    fn at_mut(&mut self, n: u32) -> &mut User { let i = n as usize - 1; &mut self.chunks[i / CHUNK][i % CHUNK] }

    #[inline]
    fn bucket(uid: u32) -> usize { (uid.wrapping_mul(0x9E37_79B9) >> 24) as usize }

    /// The record of `uid` and the one before it in the bucket; 0 = none.
    fn find(&self, uid: u32) -> (u32, u32) {
        let (mut prev, mut n) = (0, self.head[Self::bucket(uid)]);
        while n != 0 {
            let u = self.at(n);
            if u.uid == uid { break; }
            prev = n;
            n = u.next;
        }
        (n, prev)
    }

    /// Entries of `uid`.
    pub fn of(&self, uid: u32) -> usize { match self.find(uid).0 { 0 => 0, n => self.at(n).n as usize } }

    /// Entries of all users.
    pub fn total(&self) -> usize { self.total }

    /// One more entry for `uid`. False: no memory for a new user's record, and nothing is counted.
    #[must_use]
    pub fn add(&mut self, uid: u32) -> bool { self.add_n(uid, 1) }

    /// `k` more entries for `uid`, all or none.
    #[must_use]
    pub fn add_n(&mut self, uid: u32, k: usize) -> bool {
        if k == 0 { return true; }
        let mut n = self.find(uid).0;
        if n == 0 {
            if self.free == 0 && !self.grow() { return false; }
            n = self.free;
            let b = Self::bucket(uid);
            self.free = self.at(n).next;
            *self.at_mut(n) = User { uid, n: 0, next: self.head[b] };
            self.head[b] = n;
        }
        self.at_mut(n).n += k as u32;
        self.total += k;
        true
    }

    /// One entry of `uid` is gone.
    pub fn sub(&mut self, uid: u32) { self.sub_n(uid, 1); }

    /// `k` entries of `uid` are gone.
    pub fn sub_n(&mut self, uid: u32, k: usize) {
        let (n, prev) = self.find(uid);
        if n == 0 || k == 0 { return; }
        let k = k.min(self.at(n).n as usize);
        self.total -= k;
        let u = self.at_mut(n);
        u.n -= k as u32;
        if u.n != 0 { return; }
        let next = u.next;
        self.at_mut(n).next = self.free;
        self.free = n;
        if prev == 0 { self.head[Self::bucket(uid)] = next; } else { self.at_mut(prev).next = next; }
    }

    fn grow(&mut self) -> bool {
        let base = self.chunks.len() * CHUNK;
        let mut c = Vec::new();
        if self.chunks.try_reserve(1).is_err() || c.try_reserve_exact(CHUNK).is_err() { return false; }
        for i in 0..CHUNK { c.push(User { uid: 0, n: 0, next: if i + 1 < CHUNK { (base + i + 2) as u32 } else { 0 } }); }
        // Exactly as long as its capacity, so this does not allocate.
        self.chunks.push(c.into_boxed_slice());
        self.free = base as u32 + 1;
        true
    }
}
