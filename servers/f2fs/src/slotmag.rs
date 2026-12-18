//! The per-mount magazine of pre-reserved ("parked") open-file slots (lane f2fsmag, design
//! `fsmeta-f2fsmlock.md` sections 2.1/7). Pure data and state transitions, free of any kernel or device access, so the
//! host tests in `servers/f2fs-tests` include it verbatim.
//!
//! A parked slot is reserved out of the locked allocator (`open_files[s]` is `in_use, parked`) and is owned by the
//! magazine or by one open file. Its life is a small state machine kept in `SlotFast.state`, moved only by CAS:
//!
//! ```text
//!   NONE    --park-->     IN_MAG    (refill; under F2FS_MOUNTS, in a run that is kept; then pushed on the magazine)
//!   IN_MAG  --take-->     TRANSIT   (removed from the magazine by the opener)
//!   TRANSIT --publish-->  OWNED     (the open file now names an inode; SlotFast.ino != 0)
//!   OWNED   --release-->  TRANSIT   (close, any context; SlotFast.ino swapped to 0 first)
//!   TRANSIT --give_back-> IN_MAG    (then pushed on the magazine again)
//!   TRANSIT --unpark-->   NONE      (the slot leaves the magazine for good: allocator hand-out, drain)
//!   any     --reset-->    NONE      (unmount/mount of the per-index tables)
//! ```
//!
//! TRANSIT is held by exactly one thread (the one whose CAS entered it), so a double close or a double push fails
//! its CAS and is counted (`bad`) instead of corrupting the magazine.

// Pop, `unpark` use and the lock-free backout belong to the fast-open lane that follows; the host tests exercise them.
#![allow(dead_code)]

use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

/// Not a magazine slot.
pub const ST_NONE: u8 = 0;
/// Reserved, on the magazine.
pub const ST_IN_MAG: u8 = 1;
/// Held by one thread between the magazine and an owner (or back).
pub const ST_TRANSIT: u8 = 2;
/// Owned by an open file (`SlotFast.ino != 0`).
pub const ST_OWNED: u8 = 3;

/// Cap on the parked slots of one mount (in the magazine or owned). The magazine's capacity equals it, so a push
/// of a parked slot can never find it full.
pub const PARKED_MAX: usize = 64;
/// A refill runs when the magazine holds fewer than this many slots.
pub const REFILL_LOW: usize = 8;
/// Slots parked by one refill (bounded by `PARKED_MAX`).
pub const REFILL_BATCH: usize = 16;

/// One mount's magazine. Under a lock owned by the caller (an IRQ-safe spinlock in the kernel: a close can come from
/// a context that cannot sleep).
pub struct Mag {
    /// The port of the mount that owns this magazine; 0 = none (unmounted).
    pub port: u32,
    len: u16,
    /// Slots parked on this mount: on the magazine or owned. `len <= parked <= PARKED_MAX`.
    parked: u16,
    slots: [u16; PARKED_MAX],
}

impl Mag {
    pub const fn new() -> Self { Mag { port: 0, len: 0, parked: 0, slots: [0; PARKED_MAX] } }
    pub fn len(&self) -> usize { self.len as usize }
    pub fn parked(&self) -> usize { self.parked as usize }
    /// Another slot may be parked on this mount.
    pub fn can_park(&self) -> bool { (self.parked as usize) < PARKED_MAX }

    /// A new parked slot enters the magazine (refill). False: wrong port or the cap is reached.
    pub fn park(&mut self, port: u32, s: u16) -> bool {
        if port == 0 || port != self.port || !self.can_park() { return false; }
        self.slots[self.len as usize] = s;
        self.len += 1;
        self.parked += 1;
        true
    }
    /// A parked slot comes back (close, backout). False: wrong port (the mount went away and maybe came back)
    /// or the magazine is full (cannot happen while the cap holds; counted by the caller).
    pub fn give_back(&mut self, port: u32, s: u16) -> bool {
        if port == 0 || port != self.port || self.len as usize >= PARKED_MAX || self.len >= self.parked { return false; }
        self.slots[self.len as usize] = s;
        self.len += 1;
        true
    }
    /// The slot a pop would return (the most recently pushed: cache-warm), without removing it.
    pub fn peek(&self) -> Option<u16> {
        if self.len == 0 { None } else { Some(self.slots[self.len as usize - 1]) }
    }
    pub fn pop(&mut self) -> Option<u16> {
        if self.len == 0 { return None; }
        self.len -= 1;
        Some(self.slots[self.len as usize])
    }
    /// Remove slot `s` wherever it is (a peeked slot may have a newer one above it by now).
    pub fn remove(&mut self, s: u16) -> bool {
        let n = self.len as usize;
        match self.slots[..n].iter().rposition(|&x| x == s) {
            Some(i) => { self.slots[i] = self.slots[n - 1]; self.len -= 1; true }
            None => false,
        }
    }
    /// A slot left the parked set for good (after `remove`/`pop` and `unpark`).
    pub fn forget_one(&mut self) { self.parked = self.parked.saturating_sub(1); }
    /// Empty the magazine for a new owner (`port` 0 at unmount; the new port at mount).
    pub fn reset(&mut self, port: u32) { self.port = port; self.len = 0; self.parked = 0; }
    /// The parked slots on the magazine (drain).
    pub fn listed(&self) -> &[u16] { &self.slots[..self.len as usize] }
}

/// `NONE -> IN_MAG`. The slot's `ino` is zeroed first (a doomed run may have left a stale value on a free slot).
pub fn park(state: &AtomicU8, ino: &AtomicU32) -> bool {
    ino.store(0, Ordering::Relaxed);
    state.compare_exchange(ST_NONE, ST_IN_MAG, Ordering::AcqRel, Ordering::Acquire).is_ok()
}
/// `IN_MAG -> TRANSIT`: the caller has removed the slot from the magazine.
pub fn take(state: &AtomicU8) -> bool {
    state.compare_exchange(ST_IN_MAG, ST_TRANSIT, Ordering::AcqRel, Ordering::Acquire).is_ok()
}
/// `TRANSIT -> OWNED`: publish `ino` (the open file exists from here on).
pub fn publish(state: &AtomicU8, ino_cell: &AtomicU32, ino: u32) -> bool {
    if state.load(Ordering::Acquire) != ST_TRANSIT { return false; }
    ino_cell.store(ino, Ordering::Release);
    state.compare_exchange(ST_TRANSIT, ST_OWNED, Ordering::AcqRel, Ordering::Acquire).is_ok()
}
/// `OWNED -> TRANSIT` and the owner inode is cleared: the close of an open file. `Some(old ino)` for the one thread
/// that moved the state; `None` = the slot was not owned (a double close, an unmounted index): nothing was touched.
pub fn release(state: &AtomicU8, ino_cell: &AtomicU32) -> Option<u32> {
    if state.compare_exchange(ST_OWNED, ST_TRANSIT, Ordering::AcqRel, Ordering::Acquire).is_err() { return None; }
    Some(ino_cell.swap(0, Ordering::AcqRel))
}
/// `TRANSIT -> IN_MAG`: the caller pushes the slot right after.
pub fn give_back(state: &AtomicU8) -> bool {
    state.compare_exchange(ST_TRANSIT, ST_IN_MAG, Ordering::AcqRel, Ordering::Acquire).is_ok()
}
/// `TRANSIT -> NONE`: the slot is an ordinary slot again.
pub fn unpark(state: &AtomicU8, ino_cell: &AtomicU32) -> bool {
    ino_cell.store(0, Ordering::Relaxed);
    state.compare_exchange(ST_TRANSIT, ST_NONE, Ordering::AcqRel, Ordering::Acquire).is_ok()
}
/// `any -> NONE`, for the per-index tables at unmount and mount.
pub fn reset(state: &AtomicU8, ino_cell: &AtomicU32) {
    ino_cell.store(0, Ordering::Relaxed);
    state.store(ST_NONE, Ordering::Release);
}
