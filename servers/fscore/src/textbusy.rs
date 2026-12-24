//! Files that are being executed and so cannot be opened for writing (Linux `deny_write_access`, ETXTBSY).
//!
//! One slot per running file with the number of its holders: each process that runs it ([`hold`], [`clone_ref`] at
//! fork) and each exec that is loading it. A write open asks [`busy`]: one atomic load when no running file has the
//! same hash, else a walk of the slots, one per different running program.
//!
//! The lock is a leaf: nothing is allocated, freed or called under it.
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use spin::Mutex;

/// The file: which file system (`Serve::id`, never used twice, or [`POOL`] for the built-in tmpfs), inode, generation. With the
/// generation a new file that got the inode number of a deleted, still running one is not taken for it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Key { pub fs: u64, pub ino: u64, pub gen: u64 }
/// `Key::fs` of the built-in tmpfs pool; its `ino` is the entry's serial, which is never used twice.
pub const POOL: u64 = u64::MAX;
/// `Key::fs` of the files in the initrd; `ino` is where the file lies in memory.
pub const INITRD: u64 = u64::MAX - 1;

#[derive(Clone, Copy)]
struct Slot { key: Key, n: u32 }
static SLOTS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());
const BUCKETS: usize = 256;
/// Running files per hash of their key.
static HELD: [AtomicU32; BUCKETS] = [const { AtomicU32::new(0) }; BUCKETS];

/// Told of new names, so that the names of running programs follow: the old path, the new one (None: removed), and
/// whether the two were exchanged. Called without locks for every directory, and for a file that is [`busy`].
pub static MOVED: spin::Once<fn(&[u8], Option<&[u8]>, bool)> = spin::Once::new();

fn bucket(k: &Key) -> &'static AtomicU32 {
    let h = (k.ino ^ k.fs << 32).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    &HELD[(h >> 56) as usize]
}

/// Count one more user of `key` as a running program: its slot, for [`clone_ref`] and [`put`]. None: out of memory.
pub fn hold(key: Key) -> Option<u32> {
    let mut spare: Vec<Slot> = Vec::new();
    loop {
        let mut t = SLOTS.lock();
        if let Some(i) = t.iter().position(|s| s.n != 0 && s.key == key) { t[i].n += 1; return Some(i as u32); }
        let new = Slot { key, n: 1 };
        let at = t.iter().position(|s| s.n == 0);
        if at.is_none() && t.len() == t.capacity() {
            if spare.capacity() <= t.len() {
                // Grown with the lock dropped; the list may have changed meanwhile, so look again.
                let want = (t.len() * 2).max(64);
                drop(t);
                spare = Vec::new();
                spare.try_reserve_exact(want).ok()?;
                continue;
            }
            spare.extend_from_slice(&t);
            core::mem::swap(&mut *t, &mut spare); // the old list is freed after the lock
        }
        bucket(&key).fetch_add(1, SeqCst);
        let i = match at { Some(i) => { t[i] = new; i } None => { t.push(new); t.len() - 1 } };
        drop(t);
        return Some(i as u32);
    }
}

/// One more user of a held slot.
pub fn clone_ref(slot: u32) { SLOTS.lock()[slot as usize].n += 1; }

/// A user of the slot is gone; with the last one the file can be written again.
pub fn put(slot: u32) {
    let mut t = SLOTS.lock();
    let s = &mut t[slot as usize];
    s.n -= 1;
    if s.n == 0 { bucket(&s.key).fetch_sub(1, SeqCst); }
}

/// Is the file being executed?
pub fn busy(key: Key) -> bool {
    bucket(&key).load(SeqCst) != 0 && SLOTS.lock().iter().any(|s| s.n != 0 && s.key == key)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_and_reuse() {
        let k = |i: u64| Key { fs: 7, ino: i, gen: 1 };
        // More than one growth of the list, twice over the same slots.
        for _ in 0..2 {
            let s: Vec<u32> = (0..200).map(|i| hold(k(i)).unwrap()).collect();
            assert!((0..200).all(|i| busy(k(i))));
            assert!(!busy(k(200)) && !busy(Key { gen: 2, ..k(3) }) && !busy(Key { fs: 8, ..k(3) }));
            assert_eq!(hold(k(5)), Some(s[5]));
            clone_ref(s[5]);
            for x in &s { put(*x); }
            assert!((0..200).all(|i| busy(k(i)) == (i == 5)));
            put(s[5]);
            assert!(busy(k(5)));
            put(s[5]);
            assert!(!busy(k(5)));
        }
        assert!(SLOTS.lock().len() <= 201);
    }
}
