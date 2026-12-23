//! Growing a table that lives behind a spin lock.
//!
//! Under a spin lock the heap cannot wait: a block above 32 KiB may be refused at once when memory is fragmented, and `Vec::push`
//! then panics the kernel. [`lock_room`] takes the memory before the lock and says ENOMEM instead.
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use spin::{Mutex, MutexGuard};

const ENOMEM: i32 = -12;

/// An empty Vec for `len` entries now and room to double, or for exactly `len` when that much is refused.
pub fn grown<T>(len: usize) -> Result<Vec<T>, i32> {
    let mut v = Vec::new();
    if v.try_reserve_exact((len + len / 2).max(8)).is_err() && v.try_reserve_exact(len).is_err() { return Err(ENOMEM); }
    Ok(v)
}

/// `t` has room for `n` more entries, if need be by moving into `spare` (which then holds the old block). No allocation.
pub fn fits<T>(t: &mut Vec<T>, spare: &mut Vec<T>, n: usize) -> bool {
    if t.capacity() - t.len() >= n { return true; }
    if spare.capacity() < t.len() + n { return false; }
    spare.append(t);
    core::mem::swap(t, spare);
    true
}

/// Lock `m` with room for `n` more entries: that many `push`es under this lock allocate nothing.
pub fn lock_room<T>(m: &Mutex<Vec<T>>, n: usize) -> Result<MutexGuard<'_, Vec<T>>, i32> {
    let mut spare = Vec::new();
    loop {
        let mut g = m.lock();
        if fits(&mut g, &mut spare, n) { return Ok(g); }
        let want = g.len() + n;
        drop(g);
        spare = grown(want)?;
    }
}

/// `v.push(x)`, or ENOMEM.
pub fn push<T>(v: &mut Vec<T>, x: T) -> Result<(), i32> {
    v.try_reserve(1).map_err(|_| ENOMEM)?;
    v.push(x);
    Ok(())
}

/// A copy of `s`, or ENOMEM.
pub fn copy(s: &[u8]) -> Result<Vec<u8>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(s.len()).map_err(|_| ENOMEM)?;
    v.extend_from_slice(s);
    Ok(v)
}
/// [`copy`], boxed (the capacity is exact, so nothing is allocated again).
pub fn boxed(s: &[u8]) -> Result<Box<[u8]>, i32> { copy(s).map(Vec::into_boxed_slice) }

/// Entries of a [`Table`] in its flat part.
const FLAT: usize = 64;

/// A map by number for tables searched on every open, stat or close. The first `FLAT` entries lie in one small array that never
/// grows and is searched first (for a few entries a scan beats a tree, and an insert allocates nothing); the others are in a tree, so
/// no block grows with the number of entries. The tree's code stays out of line: inlined it made its callers three times as long.
pub struct Table<V> { flat: Vec<(u32, V)>, more: BTreeMap<u32, V> }
impl<V> Table<V> {
    pub const fn new() -> Self { Table { flat: Vec::new(), more: BTreeMap::new() } }
    #[cold]
    #[inline(never)]
    fn tree_get(&self, k: u32) -> Option<&V> { self.more.get(&k) }
    #[cold]
    #[inline(never)]
    fn tree_get_mut(&mut self, k: u32) -> Option<&mut V> { self.more.get_mut(&k) }
    #[cold]
    #[inline(never)]
    fn tree_insert(&mut self, k: u32, v: V) -> Option<V> { self.more.insert(k, v) }
    #[cold]
    #[inline(never)]
    fn tree_remove(&mut self, k: u32) -> Option<V> { self.more.remove(&k) }
    #[inline]
    pub fn get(&self, k: u32) -> Option<&V> {
        match self.flat.iter().find(|e| e.0 == k) {
            Some(e) => Some(&e.1),
            None if self.more.is_empty() => None,
            None => self.tree_get(k),
        }
    }
    #[inline]
    pub fn get_mut(&mut self, k: u32) -> Option<&mut V> {
        match self.flat.iter().position(|e| e.0 == k) {
            Some(i) => Some(&mut self.flat[i].1),
            None if self.more.is_empty() => None,
            None => self.tree_get_mut(k),
        }
    }
    /// Set the value of `k`; the old one is returned.
    pub fn insert(&mut self, k: u32, v: V) -> Option<V> {
        if let Some(o) = self.get_mut(k) { return Some(core::mem::replace(o, v)); }
        if self.flat.capacity() == 0 { self.flat.reserve_exact(FLAT); }
        if self.flat.len() < FLAT { self.flat.push((k, v)); None } else { self.tree_insert(k, v) }
    }
    pub fn remove(&mut self, k: u32) -> Option<V> {
        match self.flat.iter().position(|e| e.0 == k) {
            Some(i) => Some(self.flat.swap_remove(i).1),
            None => self.tree_remove(k),
        }
    }
    pub fn values(&self) -> impl Iterator<Item = &V> { self.flat.iter().map(|e| &e.1).chain(self.more.values()) }
    pub fn len(&self) -> usize { self.flat.len() + self.more.len() }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Table` is a map, below and above `FLAT` entries, and its flat part never moves.
    #[test]
    fn table_is_a_map() {
        let (mut t, mut want, mut x) = (Table::new(), BTreeMap::new(), 1u32);
        t.insert(1000, 0); want.insert(1000, 0);
        let p = t.flat.as_ptr();
        for i in 0..20_000u32 {
            x ^= x << 13; x ^= x >> 17; x ^= x << 5;
            let k = x % if i % 4000 < 2000 { 300 } else { 40 };
            if x >> 16 & 1 == 0 { assert_eq!(t.insert(k, i), want.insert(k, i)); } else { assert_eq!(t.remove(k), want.remove(&k)); }
            assert_eq!((t.len(), t.get(k)), (want.len(), want.get(&k)));
            assert_eq!(t.get_mut(k), want.get_mut(&k));
        }
        let (mut a, mut b): (Vec<_>, Vec<_>) = (t.values().collect(), want.values().collect());
        a.sort(); b.sort();
        assert_eq!(a, b);
        assert!(p == t.flat.as_ptr() && t.flat.capacity() == FLAT);
    }

    #[test]
    fn pushes_after_lock_room_do_not_move_the_table() {
        let m = Mutex::new(Vec::new());
        for i in 0..1000 {
            let mut g = lock_room(&m, 3).unwrap();
            let p = g.as_ptr();
            for k in 0..3 { g.push(i * 3 + k); }
            assert_eq!(p, g.as_ptr());
        }
        assert!(m.lock().iter().copied().eq(0..3000));
    }

    #[test]
    fn a_refusal_leaves_the_table_alone() {
        let m = Mutex::new(alloc::vec![1u64, 2]);
        assert_eq!(lock_room(&m, usize::MAX / 16).err(), Some(-12));
        assert_eq!(*m.lock(), [1, 2]);
    }
}
