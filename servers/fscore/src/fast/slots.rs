//! The slots of the fast mount table: port -> (superblock, backend, alive), read without a lock.
//!
//! A slot belongs to one mount until its place is given to another one. A mount that is gone leaves a dead slot behind: its
//! superblock can still be asked for while the pages of the mount are torn down. The `KEEP` youngest dead slots stay; beyond
//! that a new mount takes the oldest one, so the table grows with the mounts there are and not with those there ever were.
//!
//! Readers and reuse: the slots of a bucket hang on `head`, which carries a counter in its upper half. Before a slot is written
//! again it leaves its bucket and the counter goes up. A reader that may have seen the new contents therefore finds `head`
//! changed afterwards and starts again. The memory of a slot is never given back, and all fields are atomics.
use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};

/// Slots per block of memory (2.5 KiB, so a block can be had when memory is fragmented).
const CH: usize = 64;
/// Superblock of a slot that is being written.
const NO_SB: u32 = u32::MAX;

struct Slot {
    port: AtomicU32,
    sb: AtomicU32,
    /// The bucket's next older slot (index + 1, 0 = none).
    prev: AtomicU32,
    /// A dead slot: the one that died next (index + 1). Only under the writer lock.
    next_dead: AtomicU32,
    /// The backend as two words, 0 = none; the first is written last.
    ops: [AtomicUsize; 2],
    alive: AtomicBool,
}
impl Slot {
    const EMPTY: Slot = Slot { port: AtomicU32::new(0), sb: AtomicU32::new(NO_SB), prev: AtomicU32::new(0), next_dead: AtomicU32::new(0),
        ops: [AtomicUsize::new(0), AtomicUsize::new(0)], alive: AtomicBool::new(false) };
    fn set_ops(&self, o: [usize; 2]) { self.ops[1].store(o[1], Relaxed); self.ops[0].store(o[0], Release); }
}

/// The dead slots, oldest first (index + 1, 0 = none).
struct Dead { first: u32, last: u32, n: usize }

/// What a slot says. `ops` is `[0, 0]` while no backend is attached.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Hit { pub sb: u32, pub alive: bool, pub ops: [usize; 2] }

pub struct Slots<const HB: usize, const NCH: usize, const KEEP: usize> {
    chunks: [AtomicPtr<Slot>; NCH],
    /// Newest slot of each port bucket (index + 1) in the lower half, the reuse counter in the upper one.
    head: [AtomicU64; HB],
    /// Slots that were ever used.
    len: AtomicUsize,
    /// Serialises the writers; lookups never take it.
    w: spin::Mutex<Dead>,
}

impl<const HB: usize, const NCH: usize, const KEEP: usize> Slots<HB, NCH, KEEP> {
    pub const fn new() -> Self {
        Slots { chunks: [const { AtomicPtr::new(core::ptr::null_mut()) }; NCH], head: [const { AtomicU64::new(0) }; HB],
                len: AtomicUsize::new(0), w: spin::Mutex::new(Dead { first: 0, last: 0, n: 0 }) }
    }

    /// The slot with index `i - 1`; `i` came out of the table.
    #[inline]
    fn slot(&self, i: u32) -> &Slot {
        let i = i as usize - 1;
        // SAFETY: an index is published (Release) after the block it lies in, and blocks are never freed.
        unsafe { &*self.chunks[i / CH].load(Acquire).add(i % CH) }
    }

    /// The newest slot of `port`, alive or dead.
    #[inline]
    pub fn get(&self, port: u32) -> Option<Hit> {
        if port == 0 { return None; }
        let head = &self.head[port as usize % HB];
        loop {
            let h = head.load(Acquire);
            let mut i = h as u32;
            let mut hit = None;
            while i != 0 {
                let s = self.slot(i);
                if s.port.load(Acquire) == port {
                    let o = s.ops[0].load(Acquire);
                    hit = Some(Hit { sb: s.sb.load(Acquire), alive: s.alive.load(Acquire), ops: [o, if o == 0 { 0 } else { s.ops[1].load(Acquire) }] });
                    break;
                }
                i = s.prev.load(Acquire);
            }
            // Every load above is an Acquire (cheaper than a fence on ARM) and pairs with the fence in `oldest_dead`: who read
            // something written after a reuse sees the new counter here.
            if head.load(Relaxed) == h { return hit; }
            core::hint::spin_loop();
        }
    }

    /// The port superblock `sb` was served on, 0 when no slot knows it (any more).
    pub fn port_of_sb(&self, sb: u32) -> u32 {
        if sb == NO_SB { return 0; }
        for i in (1..=self.len.load(Acquire) as u32).rev() {
            let s = self.slot(i);
            if s.sb.load(Acquire) != sb { continue; }
            let port = s.port.load(Relaxed);
            fence(Acquire);
            // An id is given again only when no slot names it: still the same one, so the port is its port.
            if s.sb.load(Relaxed) == sb { return port; }
        }
        0
    }

    /// Every superblock a slot names.
    pub fn each_sb(&self, mut f: impl FnMut(u32)) {
        for i in 1..=self.len.load(Acquire) as u32 { f(self.slot(i).sb.load(Acquire)); }
    }

    /// Slots in use or dead.
    #[cfg(test)]
    pub fn slots(&self) -> usize { self.len.load(Relaxed) }

    /// Memory for at least `CH - 1` slots more than are in use, so that `set` finds one. False when there is none.
    pub fn reserve(&self) -> bool {
        let mut spare = Vec::new();
        loop {
            let w = self.w.lock();
            if w.n > KEEP { return true; }
            let Some(c) = self.chunks.get((self.len.load(Relaxed) + CH - 1) / CH) else { return w.n > 0 };
            if !c.load(Relaxed).is_null() { return true; }
            if !spare.is_empty() { c.store(spare.leak().as_mut_ptr(), Release); return true; }
            drop(w);
            if spare.try_reserve_exact(CH).is_err() { return false; }
            spare.extend([const { Slot::EMPTY }; CH]);
        }
    }

    /// Tie `port` to `sb`. With `ops` (`[0, 0]` = none) it also gets a backend, and one that has a backend already a new slot.
    /// False when there is no memory for a slot: the port is not in the table then.
    pub fn set(&self, port: u32, sb: u32, ops: [usize; 2]) -> bool {
        if port == 0 || sb == NO_SB { return false; }
        let (mut spare, mut refused) = (Vec::new(), false);
        loop {
            let mut w = self.w.lock();
            let mut old = self.head[port as usize % HB].load(Relaxed) as u32;
            while old != 0 && self.slot(old).port.load(Relaxed) != port { old = self.slot(old).prev.load(Relaxed); }
            if old != 0 {
                let s = self.slot(old);
                if s.alive.load(Relaxed) && s.sb.load(Relaxed) == sb {
                    if ops[0] == 0 { return true; }
                    if s.ops[0].load(Relaxed) == 0 { s.set_ops(ops); return true; }
                }
            }
            let n = self.len.load(Relaxed);
            let c = self.chunks.get(n / CH);
            if w.n <= KEEP && !refused && c.map_or(false, |c| c.load(Relaxed).is_null()) && spare.is_empty() {
                // The block for the next slots is allocated without the lock.
                drop(w);
                refused = spare.try_reserve_exact(CH).is_err();
                if !refused { spare.extend([const { Slot::EMPTY }; CH]); }
                continue;
            }
            // From here on the port is no longer what it was, whether there is a slot for it or not.
            if old != 0 { self.kill(&mut w, old); }
            let i = match c {
                Some(c) if w.n <= KEEP && (!c.load(Relaxed).is_null() || !spare.is_empty()) => {
                    if c.load(Relaxed).is_null() { c.store(core::mem::take(&mut spare).leak().as_mut_ptr(), Release); }
                    n as u32 + 1
                }
                _ => self.oldest_dead(&mut w),
            };
            if i == 0 { return false; }
            let (s, head) = (self.slot(i), &self.head[port as usize % HB]);
            let h = head.load(Relaxed);
            s.port.store(port, Relaxed);
            s.prev.store(h as u32, Release);
            s.set_ops(ops);
            s.alive.store(true, Relaxed);
            s.sb.store(sb, Release);
            if i as usize > n { self.len.store(i as usize, Release); }
            head.store(h >> 32 << 32 | i as u64, Release);
            return true;
        }
    }

    /// The mount on `port` is gone.
    pub fn detach(&self, port: u32) {
        if port == 0 { return; }
        let mut w = self.w.lock();
        let mut i = self.head[port as usize % HB].load(Relaxed) as u32;
        while i != 0 && self.slot(i).port.load(Relaxed) != port { i = self.slot(i).prev.load(Relaxed); }
        if i != 0 { self.kill(&mut w, i); }
    }

    /// Slot `i` is dead from now on (it may have been before).
    fn kill(&self, w: &mut Dead, i: u32) {
        let s = self.slot(i);
        if !s.alive.swap(false, Release) { return; }
        s.next_dead.store(0, Relaxed);
        if w.last == 0 { w.first = i; } else { self.slot(w.last).next_dead.store(i, Relaxed); }
        w.last = i;
        w.n += 1;
    }

    /// Take the slot that is dead for the longest time out of its bucket, for another mount. 0 = none.
    fn oldest_dead(&self, w: &mut Dead) -> u32 {
        let i = w.first;
        if i == 0 { return 0; }
        let s = self.slot(i);
        w.first = s.next_dead.load(Relaxed);
        if w.first == 0 { w.last = 0; }
        w.n -= 1;
        let head = &self.head[s.port.load(Relaxed) as usize % HB];
        let (h, prev) = (head.load(Relaxed), s.prev.load(Relaxed));
        let mut first = h as u32;
        if first == i {
            first = prev;
        } else {
            let mut p = self.slot(first);
            while p.prev.load(Relaxed) != i { p = self.slot(p.prev.load(Relaxed)); }
            p.prev.store(prev, Release);
        }
        head.store((h >> 32).wrapping_add(1) << 32 | first as u64, Release);
        // Nobody may see what is written into the slot from here on without seeing the counter move.
        fence(Release);
        s.sb.store(NO_SB, Relaxed);
        fence(Release); // the same for `port_of_sb`, which looks at `sb` again
        i
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::HashMap;

    fn ops(sb: u32) -> [usize; 2] { [sb as usize * 2 + 1, sb as usize * 3] }

    /// Against a model: what is mounted is found with its superblock and backend, what is gone is dead or unknown.
    #[test]
    fn like_a_map() {
        let t: Slots<4, 16, 8> = Slots::new();
        let (mut live, mut x) = (HashMap::new(), 1u32);
        for sb in 1..50_000u32 {
            x ^= x << 13; x ^= x >> 17; x ^= x << 5;
            let port = x % 40 + 1;
            match x >> 16 & 3 {
                0 => { assert!(t.set(port, sb, [0, 0])); live.insert(port, (sb, [0, 0])); }
                1 => { assert!(t.set(port, sb, ops(sb))); live.insert(port, (sb, ops(sb))); }
                2 => if let Some(e) = live.get_mut(&port) { assert!(t.set(port, e.0, ops(e.0))); e.1 = ops(e.0); },
                _ => { t.detach(port); live.remove(&port); }
            }
            for p in 1..=40 {
                let g = t.get(p);
                match live.get(&p) {
                    Some(&(sb, ops)) => { assert_eq!(g, Some(Hit { sb, alive: true, ops })); assert_eq!(t.port_of_sb(sb), p); }
                    None => assert!(g.map_or(true, |h| !h.alive)),
                }
            }
        }
        assert!(t.slots() <= 40 + 8 + 2, "{}", t.slots());
    }

    /// The youngest dead slots still answer, and the table does not grow with the mounts since boot.
    #[test]
    fn dead_slots_are_kept_for_a_while_and_then_used_again() {
        let t: Slots<16, 8, 100> = Slots::new();
        assert!(t.set(7, 1, ops(1)));
        for sb in 2..200_000u32 {
            let port = 100 + sb;
            assert!(t.set(port, sb, ops(sb)));
            t.detach(port);
            t.detach(port); // twice is once
            assert_eq!(t.get(port), Some(Hit { sb, alive: false, ops: ops(sb) }));
            if sb > 101 { assert_eq!((t.get(port - 99).map(|h| h.sb), t.port_of_sb(sb - 99)), (Some(sb - 99), port - 99)); }
            if sb > 110 { assert_eq!((t.get(port - 105), t.port_of_sb(sb - 105)), (None, 0)); }
        }
        assert_eq!(t.get(7), Some(Hit { sb: 1, alive: true, ops: ops(1) }));
        assert!(t.slots() <= 103, "{}", t.slots());
        assert_eq!((t.port_of_sb(NO_SB), t.get(0)), (0, None));
    }

    /// Full of mounts: refused, the others stay, and the first one that goes makes room.
    #[test]
    fn a_full_table_refuses() {
        let t: Slots<4, 1, 8> = Slots::new();
        for p in 1..=CH as u32 { assert!(t.set(p, p, ops(p))); }
        assert!(!t.reserve() && !t.set(1000, 1000, ops(1000)));
        assert_eq!(t.get(1000), None);
        for p in 1..=CH as u32 { assert_eq!(t.get(p).map(|h| (h.sb, h.alive)), Some((p, true))); }
        t.detach(5);
        assert!(t.reserve() && t.set(1000, 1000, ops(1000)));
        assert_eq!((t.get(1000).map(|h| h.sb), t.get(5)), (Some(1000), None));
    }

    /// Lookups while slots are used again and again: a port's answer is never mixed from two mounts, and a mount that stays is
    /// always found.
    #[test]
    fn readers_never_see_two_mounts_in_one() {
        static T: Slots<2, 8, 2> = Slots::new();
        static STOP: AtomicBool = AtomicBool::new(false);
        assert!(T.set(1, 1, ops(1)) && T.set(2, 2, ops(2)));
        let readers: Vec<_> = (0..3).map(|k| std::thread::spawn(move || {
            let (mut n, mut port) = (0u64, k);
            while !STOP.load(Relaxed) {
                for p in [1, 2] { assert_eq!(T.get(p), Some(Hit { sb: p, alive: true, ops: ops(p) })); }
                port = port % 20 + 1;
                // The superblocks of port p are p, p + 20, p + 40 ...
                if let Some(h) = T.get(port + 100) { assert_eq!((h.sb % 20, h.ops), (port % 20, ops(h.sb))); }
                assert_eq!((T.port_of_sb(1), T.port_of_sb(2)), (1, 2));
                n += 1;
            }
            n
        })).collect();
        for sb in 21..300_000u32 {
            let port = (sb - 1) % 20 + 1 + 100;
            assert!(T.set(port, sb, ops(sb)));
            if sb % 3 != 0 { T.detach(port); }
        }
        STOP.store(true, Relaxed);
        for r in readers { assert!(r.join().unwrap() > 0); }
    }
}
