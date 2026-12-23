//! Keyed rings: "all slots with key K" for the task table and the exit
//! records, without a walk over either (threads of a group, children of a
//! process, members of a process group). Linux keeps these as list heads in
//! `signal_struct`, `task_struct` and `struct pid`; here a slot is a number and
//! the key is a pid, so the heads are a small hash.
//!
//! One member per key, the representative, sits in the bucket's chain; the
//! other members hang on it in a circular list. So a lookup passes other KEYS
//! that share the bucket, never the members of their rings. `set` and `find` cost
//! the bucket chain, a walk costs the ring. New members go to the tail: a walk
//! sees them in the order they were added.
//!
//! Nothing here allocates or locks. Writers hold the lock of the table the slots
//! belong to; the fields are atomics only so that a `Node` can live in a shared
//! static (every access is a plain load or store).
//!
//! No kernel dependencies: `sched/ring-tests` tests this file on the host.

use core::sync::atomic::{AtomicU16, AtomicU32, Ordering::Relaxed};

/// `hprev` of the first representative in a bucket. Not a valid link: slots
/// must stay below `MAX_SLOTS`.
const FIRST: u16 = u16::MAX;
/// Slots a ring can hold (links are `slot + 1` in a u16, and `FIRST` is taken).
pub const MAX_SLOTS: usize = u16::MAX as usize - 1;

/// One slot's links in one kind of ring. All-zero = in no ring.
pub struct Node {
    key:   AtomicU32,
    /// Ring neighbours, `slot + 1`.
    next:  AtomicU16,
    prev:  AtomicU16,
    /// Bucket chain, representatives only: `slot + 1`, 0 = end. `hprev` is
    /// non-zero exactly for a representative (`FIRST` for a bucket's first).
    hnext: AtomicU16,
    hprev: AtomicU16,
}

impl Node {
    pub const fn new() -> Self {
        Node { key: AtomicU32::new(0), next: AtomicU16::new(0), prev: AtomicU16::new(0),
               hnext: AtomicU16::new(0), hprev: AtomicU16::new(0) }
    }
    #[inline]
    pub fn key(&self) -> u32 { self.key.load(Relaxed) }
    #[inline]
    fn is_rep(&self) -> bool { self.hprev.load(Relaxed) != 0 }
}

/// Where the nodes of one kind of ring live.
pub trait Nodes {
    fn node(&self, slot: usize) -> &Node;
}

#[inline]
fn link(slot: usize) -> u16 { slot as u16 + 1 }

/// The heads of one kind of ring: `H` buckets (a power of two).
pub struct Ring<const H: usize> { heads: [u16; H] }

impl<const H: usize> Ring<H> {
    pub const fn new() -> Self {
        assert!(H.is_power_of_two());
        Ring { heads: [0; H] }
    }

    #[inline]
    fn bucket(key: u32) -> usize { key as usize & (H - 1) }

    /// First member of ring `key` (0 names no ring).
    #[inline]
    pub fn find(&self, n: &impl Nodes, key: u32) -> Option<usize> {
        if key == 0 { return None; }
        let mut l = self.heads[Self::bucket(key)];
        while l != 0 {
            let s = l as usize - 1;
            let nd = n.node(s);
            if nd.key() == key { return Some(s); }
            l = nd.hnext.load(Relaxed);
        }
        None
    }

    /// The member after `slot`, `None` after the last one.
    #[inline]
    pub fn next(n: &impl Nodes, slot: usize) -> Option<usize> {
        let l = n.node(slot).next.load(Relaxed);
        if l == 0 { return None; }
        let s = l as usize - 1;
        if n.node(s).is_rep() { None } else { Some(s) }
    }

    /// Put `slot` into ring `key`, at the tail; 0 takes it out of its ring.
    /// A slot that is in that ring already keeps its place.
    #[inline]
    pub fn set(&mut self, n: &impl Nodes, slot: usize, key: u32) {
        let old = n.node(slot).key();
        if old == key { return; }
        if old != 0 { self.unlink(n, slot, old); }
        if key != 0 { self.link(n, slot, key); }
    }

    fn link(&mut self, n: &impl Nodes, slot: usize, key: u32) {
        let me = n.node(slot);
        let rep = self.find(n, key);
        me.key.store(key, Relaxed);
        match rep {
            Some(r) => {
                let rep = n.node(r);
                let tail = rep.prev.load(Relaxed);
                me.next.store(link(r), Relaxed);
                me.prev.store(tail, Relaxed);
                n.node(tail as usize - 1).next.store(link(slot), Relaxed);
                rep.prev.store(link(slot), Relaxed);
            }
            None => {
                me.next.store(link(slot), Relaxed);
                me.prev.store(link(slot), Relaxed);
                let h = &mut self.heads[Self::bucket(key)];
                me.hnext.store(*h, Relaxed);
                me.hprev.store(FIRST, Relaxed);
                if *h != 0 { n.node(*h as usize - 1).hprev.store(link(slot), Relaxed); }
                *h = link(slot);
            }
        }
    }

    fn unlink(&mut self, n: &impl Nodes, slot: usize, key: u32) {
        let me = n.node(slot);
        let (next, prev) = (me.next.load(Relaxed), me.prev.load(Relaxed));
        let alone = next == link(slot);
        if me.is_rep() {
            // The next member takes over the place in the bucket; without
            // one the key leaves it.
            let (hn, hp) = (me.hnext.load(Relaxed), me.hprev.load(Relaxed));
            let (to_next, to_prev) = if alone { (hn, hp) } else {
                let s = n.node(next as usize - 1);
                s.hnext.store(hn, Relaxed);
                s.hprev.store(hp, Relaxed);
                (next, next)
            };
            if hp == FIRST { self.heads[Self::bucket(key)] = to_next; }
            else { n.node(hp as usize - 1).hnext.store(to_next, Relaxed); }
            if hn != 0 { n.node(hn as usize - 1).hprev.store(to_prev, Relaxed); }
        }
        if !alone {
            n.node(prev as usize - 1).next.store(next, Relaxed);
            n.node(next as usize - 1).prev.store(prev, Relaxed);
        }
        me.key.store(0, Relaxed);
        me.next.store(0, Relaxed);
        me.prev.store(0, Relaxed);
        me.hnext.store(0, Relaxed);
        me.hprev.store(0, Relaxed);
    }
}
