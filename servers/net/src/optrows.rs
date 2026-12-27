//! What sockets differ in from the default, one row for each open file description that changed an option.
//!
//! A row lives as long as its description: it goes with the last put ([`Rows::forget`]), and a new description begins without one.
//!
//! Leaf lock: taken under SOCK_TABLES and a stack lock, never held while taking another one.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{fence, AtomicU32, Ordering::{Acquire, Relaxed, Release}};
use spin::Mutex;

const BUCKETS: usize = 1024;

/// Lock-free front of the rows: `cnt` rows hash to this bucket (0: default options, no lock), and `val` is a seqlock copy of the
/// one stored last (valid while `key` matches). Writers hold the lock of the map, so there is one at a time; a reader
/// that meets one, or another key, asks the map.
struct Bucket<T> { seq: AtomicU32, key: AtomicU32, cnt: AtomicU32, val: UnsafeCell<MaybeUninit<T>> }

pub(crate) struct Rows<T: 'static> {
    default: T,
    map:     Mutex<alloc::collections::BTreeMap<u32, T>>,
    front:   [Bucket<T>; BUCKETS],
}
// SAFETY: `val` is written under the lock of the map only and read as a seqlock.
unsafe impl<T: Copy + Send> Sync for Rows<T> {}

#[inline]
pub(crate) fn bucket(id: u32) -> usize { (id.wrapping_mul(0x9E37_79B1) >> 22) as usize & (BUCKETS - 1) }

impl<T: Copy + PartialEq> Rows<T> {
    pub(crate) const fn new(default: T) -> Self {
        Self {
            default,
            map: Mutex::new(alloc::collections::BTreeMap::new()),
            front: [const { Bucket { seq: AtomicU32::new(0), key: AtomicU32::new(0), cnt: AtomicU32::new(0), val: UnsafeCell::new(MaybeUninit::uninit()) } }; BUCKETS],
        }
    }

    /// The options of description `id` (0: none, so the default ones).
    pub(crate) fn get(&self, id: u32) -> T {
        if id == 0 { return self.default; }
        let b = &self.front[bucket(id)];
        if b.cnt.load(Acquire) == 0 { return self.default; }
        for _ in 0..4 {
            let q = b.seq.load(Acquire);
            if q & 1 != 0 || b.key.load(Relaxed) != id { break; }
            // SAFETY: read as raw bytes; it is a value only if no writer came meanwhile, which `seq` tells.
            let v = unsafe { core::ptr::read_volatile(b.val.get()) };
            fence(Acquire);
            // SAFETY: `key` is `id`, so a value was stored, and it is whole.
            if b.seq.load(Relaxed) == q && b.key.load(Relaxed) == id { return unsafe { v.assume_init() }; }
        }
        self.map.lock().get(&id).copied().unwrap_or(self.default)
    }

    /// Store `f` of the options of `id`. Nothing to key by (`id` 0): not remembered.
    pub(crate) fn update(&self, id: u32, f: impl FnOnce(T) -> T) {
        if id == 0 { return; }
        let mut m = self.map.lock();
        let v = f(m.get(&id).copied().unwrap_or(self.default));
        if v == self.default { return self.remove(&mut m, id); }
        let b = &self.front[bucket(id)];
        if m.insert(id, v).is_none() { b.cnt.fetch_add(1, Release); }
        let q = b.seq.load(Relaxed);
        b.seq.store(q.wrapping_add(1), Relaxed);
        fence(Release);
        b.key.store(id, Relaxed);
        // SAFETY: the only writer; readers look at `seq`.
        unsafe { core::ptr::write_volatile(b.val.get(), MaybeUninit::new(v)); }
        b.seq.store(q.wrapping_add(2), Release);
    }

    /// Description `id` is gone, or is new: no row.
    #[inline]
    pub(crate) fn forget(&self, id: u32) {
        // A row is stored by calls that hold the description, so before its last put.
        if id == 0 || self.front[bucket(id)].cnt.load(Acquire) == 0 { return; }
        self.remove(&mut self.map.lock(), id);
    }

    /// Store what `f` makes of each row, None: it stays. For an `f` that has nothing to change in its own result.
    pub(crate) fn change(&self, f: impl Fn(&T) -> Option<T>) {
        let mut id = 0;
        while let Some(next) = self.next(id, |o| f(o).is_some()) {
            self.update(next, |o| f(&o).unwrap_or(o));
            id = next;
        }
    }

    /// The first description after `after` with options that `want` picks. Without a list, as that may find no memory.
    fn next(&self, after: u32, want: impl Fn(&T) -> bool) -> Option<u32> {
        self.map.lock().range(after.checked_add(1)?..).find(|x| want(x.1)).map(|x| *x.0)
    }

    fn remove(&self, m: &mut alloc::collections::BTreeMap<u32, T>, id: u32) {
        if m.remove(&id).is_none() { return; }
        let b = &self.front[bucket(id)];
        if b.key.load(Relaxed) == id {
            b.seq.fetch_add(2, Release);
            b.key.store(0, Release);
        }
        b.cnt.fetch_sub(1, Release);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize { self.map.lock().len() }
}
