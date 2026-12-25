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

/// Largest block of the tables that have to grow whatever happens: one page. For more pages in a row the heap gives up after a few
/// rounds when memory is fragmented, also where it may wait.
pub const BLOCK: usize = 4096;

/// A list of any length in blocks of at most `BLOCK` bytes.
pub struct Long<T>(Vec<Vec<T>>);
impl<T> Long<T> {
    const PIECE: usize = { let n = BLOCK / core::mem::size_of::<T>(); if n == 0 { 1 } else { n } };
    /// Empty, with room for `n` entries.
    pub fn with_room(n: usize) -> Self {
        Long((0..n.div_ceil(Self::PIECE)).map(|i| Vec::with_capacity((n - i * Self::PIECE).min(Self::PIECE))).collect()) // bounded: a page each
    }
    pub fn room(&self) -> usize { self.0.iter().map(|p| p.capacity()).sum() }
    /// Allocates nothing while there is room, and else a block twice as long as the last one.
    pub fn push(&mut self, x: T) {
        match self.0.iter_mut().find(|p| p.len() < p.capacity()) {
            Some(p) => p.push(x),
            None => {
                let mut p = Vec::with_capacity(self.0.last().map_or(4, |p| p.capacity() * 2).min(Self::PIECE)); // bounded: a page
                p.push(x);
                self.0.push(p);
            }
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = &T> { self.0.iter().flatten() }
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> { self.0.iter_mut().flatten() }
}
impl<T> FromIterator<T> for Long<T> {
    fn from_iter<I: IntoIterator<Item = T>>(i: I) -> Self { let mut l = Long(Vec::new()); for x in i { l.push(x); } l }
}
impl<T> IntoIterator for Long<T> {
    type Item = T;
    type IntoIter = core::iter::Flatten<alloc::vec::IntoIter<Vec<T>>>;
    fn into_iter(self) -> Self::IntoIter { self.0.into_iter().flatten() }
}

/// What `fill` puts into a list under the lock that `lock` takes: `count` entries at most. The list's memory is taken without the lock.
pub fn gather<T, G>(lock: impl Fn() -> G, count: impl Fn(&G) -> usize, fill: impl FnOnce(&mut G, &mut Long<T>)) -> Long<T> {
    let mut l = Long::with_room(0);
    loop {
        let mut g = lock();
        let n = count(&g);
        if n <= l.room() { fill(&mut g, &mut l); return l; }
        drop(g);
        l = Long::with_room(n + n / 8);
    }
}

/// `v.push(x)`, or ENOMEM.
pub fn push<T>(v: &mut Vec<T>, x: T) -> Result<(), i32> {
    v.try_reserve(1).map_err(|_| ENOMEM)?;
    v.push(x);
    Ok(())
}

/// `Arc::new(x)`, or ENOMEM.
pub fn arc<T>(x: T) -> Result<alloc::sync::Arc<T>, i32> { alloc::sync::Arc::try_new(x).map_err(|_| ENOMEM) }
/// `x` on the heap, or ENOMEM.
pub fn one<T>(x: T) -> Result<Box<T>, i32> { Box::try_new(x).map_err(|_| ENOMEM) }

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
    pub fn iter(&self) -> impl Iterator<Item = (u32, &V)> { self.flat.iter().map(|e| (e.0, &e.1)).chain(self.more.iter().map(|(k, v)| (*k, v))) }
    pub fn values(&self) -> impl Iterator<Item = &V> { self.flat.iter().map(|e| &e.1).chain(self.more.values()) }
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> { self.flat.iter_mut().map(|e| &mut e.1).chain(self.more.values_mut()) }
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

    /// The flat part takes 64 entries, the 65th goes to the tree, and a place that becomes free is used again.
    #[test]
    fn table_at_its_flat_size() {
        let mut t = Table::new();
        for k in 0..64u32 { assert_eq!(t.insert(k, k), None); }
        assert_eq!((t.flat.len(), t.more.len(), t.len()), (64, 0, 64));
        assert!(t.get(64).is_none() && t.get_mut(64).is_none() && t.remove(64).is_none());
        assert_eq!(t.insert(64, 64), None);
        assert_eq!((t.flat.len(), t.more.len(), t.len()), (64, 1, 65));
        assert_eq!((t.get(63), t.get(64)), (Some(&63), Some(&64)));
        assert_eq!((t.insert(64, 1), t.insert(63, 2)), (Some(64), Some(63)));
        *t.get_mut(64).unwrap() = 7;
        assert_eq!(t.remove(0), Some(0));
        assert_eq!((t.insert(65, 65), t.get(64), t.flat.len(), t.more.len()), (None, Some(&7), 64, 1));
        assert_eq!((t.remove(64), t.remove(64), t.len()), (Some(7), None, 64));
        assert_eq!(t.values().count(), 64);
    }

    #[test]
    fn long_lists_are_in_blocks() {
        const P: usize = BLOCK / 8;
        for (n, blocks) in [(0, 0), (1, 1), (P, 1), (P + 1, 2), (2 * P, 2), (2 * P + 1, 3)] {
            let mut l = Long::<u64>::with_room(n);
            assert_eq!((l.0.len(), l.room()), (blocks, n));
            for i in 0..n { l.push(i as u64); }
            assert_eq!((l.0.len(), l.room()), (blocks, n));
            l.push(n as u64); // beyond the room
            assert!(l.0.iter().all(|p| p.capacity() <= P) && l.iter().copied().eq(0..=n as u64));
            assert!(l.into_iter().eq(0..=n as u64));
        }
        // Without room it starts small and doubles.
        let l: Long<u64> = (0..2 * P as u64).collect();
        assert_eq!(l.0.iter().map(|p| p.capacity()).take(9).collect::<Vec<_>>(), [4, 8, 16, 32, 64, 128, 256, 512, 512]);
        assert!(l.into_iter().eq(0..2 * P as u64));
    }

    /// The table may grow between the count and the lock: `gather` starts again.
    #[test]
    fn gather_takes_all() {
        let (m, first) = (Mutex::new((0..10u32).collect::<Vec<_>>()), core::cell::Cell::new(true));
        let l = gather(|| { let mut g = m.lock(); if !first.replace(false) && g.len() < 30 { g.extend(10..30); } g }, |g| g.len(), |g, l| for x in g.iter() { l.push(*x); });
        assert!(l.into_iter().eq(0..30));
    }

    #[test]
    fn a_refusal_leaves_the_table_alone() {
        let m = Mutex::new(alloc::vec![1u64, 2]);
        assert_eq!(lock_room(&m, usize::MAX / 16).err(), Some(-12));
        assert_eq!(*m.lock(), [1, 2]);
    }
}
