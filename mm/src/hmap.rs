//! A map for tables behind a spin lock whose entries are allocated before the lock is taken.
//!
//! Under a spin lock the heap cannot wait for memory, and `BTreeMap::insert` makes its nodes there. Here an entry is a block of
//! its own ([`Node`]), made by the caller without the lock and only linked in under it. No block grows with the number of
//! entries: the chains are part of the map itself, `B` groups of `G`. A map with an entry for each process needs about as many
//! chains as there can be processes: one fork looks into several of them. What goes through all entries looks at one word for
//! each group and then only at the chains in use, so many chains do not make it slower.
extern crate alloc;
use alloc::boxed::Box;
use spin::Mutex;

/// What can be a key: a number, or what has one (keys that differ may have the same).
pub trait Key: Copy + Eq { fn bits(self) -> usize; }
impl Key for u32 { fn bits(self) -> usize { self as usize } }
impl Key for usize { fn bits(self) -> usize { self } }

/// An entry that is not in a map yet, or not any more.
pub struct Node<K, V> { pub key: K, pub val: V, next: Option<Box<Node<K, V>>> }
impl<K, V> Node<K, V> {
    /// For callers that have no error to return: outside a lock the heap waits for memory.
    pub fn new(key: K, val: V) -> Box<Self> { Box::new(Node { key, val, next: None }) }
    /// None: no memory.
    pub fn try_new(key: K, val: V) -> Option<Box<Self>> { Box::try_new(Node { key, val, next: None }).ok() }
}

/// `used`: one word for each group, with a bit for each of its chains that is not empty.
pub struct HMap<K, V, const B: usize, const G: usize = 1> { heads: [[Option<Box<Node<K, V>>>; G]; B], used: [u64; B], len: usize }
impl<K: Key, V, const B: usize, const G: usize> HMap<K, V, B, G> {
    pub const fn new() -> Self {
        const { assert!(G >= 1 && G <= 64); }
        HMap { heads: [const { [const { None }; G] }; B], used: [0; B], len: 0 }
    }
    /// The chain of `k`: (group, place in it). Numbers that are given out in turn, and block numbers in steps of a power of two,
    /// spread over the chains.
    fn at(k: K) -> (usize, usize) { let c = (k.bits() ^ (k.bits() >> 12)) % (B * G); (c / G, c % G) }
    fn head(&self, k: K) -> Option<&Node<K, V>> { let (g, i) = Self::at(k); self.heads[g][i].as_deref() }
    pub fn len(&self) -> usize { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }
    pub fn iter(&self) -> impl Iterator<Item = (K, &V)> {
        self.heads.iter().zip(&self.used).flat_map(|(h, &u)| chains(u).map(move |i| &h[i]))
            .flat_map(|h| core::iter::successors(h.as_deref(), |n| n.next.as_deref())).map(|n| (n.key, &n.val))
    }
    /// The entries whose keys have the same `bits` as `k`, for keys of which only a part is looked for.
    pub fn like(&self, k: K) -> impl Iterator<Item = (K, &V)> {
        core::iter::successors(self.head(k), |n| n.next.as_deref()).filter(move |n| n.key.bits() == k.bits()).map(|n| (n.key, &n.val))
    }
    pub fn values(&self) -> impl Iterator<Item = &V> { self.iter().map(|e| e.1) }
    /// `f` for each entry.
    pub fn each_mut(&mut self, mut f: impl FnMut(K, &mut V)) {
        for (h, &u) in self.heads.iter_mut().zip(&self.used) {
            for i in chains(u) {
                let mut n = h[i].as_deref_mut();
                while let Some(e) = n { f(e.key, &mut e.val); n = e.next.as_deref_mut(); }
            }
        }
    }
    pub fn get(&self, k: K) -> Option<&V> {
        let mut n = self.head(k);
        while let Some(e) = n { if e.key == k { return Some(&e.val); } n = e.next.as_deref(); }
        None
    }
    pub fn get_mut(&mut self, k: K) -> Option<&mut V> {
        let (g, i) = Self::at(k);
        let mut n = self.heads[g][i].as_deref_mut();
        while let Some(e) = n { if e.key == k { return Some(&mut e.val); } n = e.next.as_deref_mut(); }
        None
    }
    /// The next entry from `at` on that `f` takes, in the order of the chains and of the keys in a chain. `at` is then its place:
    /// (chain, least key), so that a search that lets go of the lock in between goes on there. A key that is put in meanwhile may
    /// lie before `at`.
    pub fn next_from(&mut self, at: &mut (usize, usize), f: impl Fn(&V) -> bool) -> Option<(K, &mut V)> {
        while at.0 < B * G {
            let (g, i) = (at.0 / G, at.0 % G);
            match chains(self.used[g] >> i).next() {
                Some(0) => {}
                Some(n) => *at = (at.0 + n, 0),
                None => { *at = ((g + 1) * G, 0); continue; }
            }
            let hit = core::iter::successors(self.heads[g][at.0 % G].as_deref(), |n| n.next.as_deref())
                .filter(|n| n.key.bits() >= at.1 && f(&n.val)).map(|n| n.key).min_by_key(|k| k.bits());
            if let Some(k) = hit { at.1 = k.bits(); return self.get_mut(k).map(|v| (k, v)); }
            *at = (at.0 + 1, 0);
        }
        None
    }
    pub fn contains(&self, k: K) -> bool { self.get(k).is_some() }
    /// Link `n` in. An entry its key had comes back, to be freed without the lock.
    pub fn insert(&mut self, mut n: Box<Node<K, V>>) -> Option<Box<Node<K, V>>> {
        let old = self.take(n.key);
        let (g, i) = Self::at(n.key);
        let h = &mut self.heads[g][i];
        n.next = h.take();
        *h = Some(n);
        self.used[g] |= 1 << i;
        self.len += 1;
        old
    }
    /// Unlink the entry of `k`.
    pub fn take(&mut self, k: K) -> Option<Box<Node<K, V>>> {
        let (g, i) = Self::at(k);
        let mut at = &mut self.heads[g][i];
        while at.as_ref().is_some_and(|n| n.key != k) { at = &mut at.as_mut().unwrap().next; }
        let mut n = at.take()?;
        *at = n.next.take();
        if self.heads[g][i].is_none() { self.used[g] &= !(1 << i); }
        self.len -= 1;
        Some(n)
    }
    pub fn remove(&mut self, k: K) -> Option<V> { self.take(k).map(|n| n.val) }
}

/// A map with an entry for each process or thread: 16384 chains (128 KiB), half of `sched::MAX_TASKS`.
pub type ByPid<V> = HMap<u32, V, 256, 64>;

/// The chains a word of `HMap::used` names.
fn chains(used: u64) -> impl Iterator<Item = usize> {
    core::iter::successors(Some(used), |u| Some(u & u.wrapping_sub(1))).take_while(|&u| u != 0).map(|u| u.trailing_zeros() as usize)
}

/// Set the value of `k` in the map behind `m`; the old one comes back. An entry that is there is changed in place, and a new one
/// is allocated without the lock.
pub fn put<K: Key, V, const B: usize, const G: usize>(m: &Mutex<HMap<K, V, B, G>>, k: K, v: V) -> Option<V> {
    let v = match swap(m, k, v) { Ok(old) => return Some(old), Err(v) => v };
    let n = Node::new(k, v);
    let old = m.lock().insert(n);
    old.map(|n| n.val)
}
/// [`put`], but Err when there is no memory for a new entry.
pub fn try_put<K: Key, V, const B: usize, const G: usize>(m: &Mutex<HMap<K, V, B, G>>, k: K, v: V) -> Result<Option<V>, ()> {
    let v = match swap(m, k, v) { Ok(old) => return Ok(Some(old)), Err(v) => v };
    let n = Node::try_new(k, v).ok_or(())?;
    let old = m.lock().insert(n);
    Ok(old.map(|n| n.val))
}
fn swap<K: Key, V, const B: usize, const G: usize>(m: &Mutex<HMap<K, V, B, G>>, k: K, v: V) -> Result<V, V> {
    match m.lock().get_mut(k) { Some(o) => Ok(core::mem::replace(o, v)), None => Err(v) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;

    /// The same answers as a `BTreeMap`, with long chains too.
    #[test]
    fn is_a_map() {
        like_a_btreemap(<HMap<u32, u32, 4>>::new());
        like_a_btreemap(HMap::<u32, u32, 2, 3>::new());
        like_a_btreemap(HMap::<u32, u32, 3, 64>::new());
    }
    fn like_a_btreemap<const B: usize, const G: usize>(mut t: HMap<u32, u32, B, G>) {
        let (mut want, mut x) = (BTreeMap::new(), 1u32);
        for i in 0..20_000u32 {
            x ^= x << 13; x ^= x >> 17; x ^= x << 5;
            let k = x % 90;
            if x >> 16 & 1 == 0 { assert_eq!(t.insert(Node::new(k, i)).map(|n| n.val), want.insert(k, i)); }
            else { assert_eq!(t.remove(k), want.remove(&k)); }
            assert_eq!((t.len(), t.get(k).copied(), t.contains(k)), (want.len(), want.get(&k).copied(), want.contains_key(&k)));
        }
        t.each_mut(|k, v| *v ^= k);
        let mut a: Vec<_> = t.iter().map(|(k, v)| (k, *v)).collect();
        a.sort();
        assert!(!a.is_empty() && a.into_iter().eq(want.into_iter().map(|(k, v)| (k, v ^ k))));
    }

    /// A search that goes on from its last hit finds each entry once, also when entries go meanwhile.
    #[test]
    fn next_from_goes_on() {
        goes_on(<HMap<u32, u32, 8>>::new());
        goes_on(HMap::<u32, u32, 2, 5>::new());
        goes_on(HMap::<u32, u32, 4, 64>::new());
    }
    fn goes_on<const B: usize, const G: usize>(mut t: HMap<u32, u32, B, G>) {
        for i in (0..100).rev() { t.insert(Node::new(i, i)); }
        let (mut at, mut seen) = ((0, 0), Vec::new());
        while let Some((k, v)) = t.next_from(&mut at, |v| v % 3 == 0) {
            assert_eq!(k, *v);
            // Without a step the same entry is found again.
            assert_eq!(t.next_from(&mut at, |v| v % 3 == 0).map(|e| e.0), Some(k));
            at.1 += 1;
            seen.push(k);
            if k % 2 == 0 { t.remove(k); }
        }
        seen.sort();
        assert!(seen.into_iter().eq((0..100).filter(|k| k % 3 == 0)));
    }

    /// With a chain for each process the entries of pids given out in turn do not share one, also after the numbers went on.
    #[test]
    fn pids_have_a_chain_each() {
        let mut t = alloc::boxed::Box::new(ByPid::<u32>::new());
        for first in [1u32, 5000, 300_000, 4_000_000] {
            for p in first..first + 16000 { t.insert(Node::new(p, p)); }
            let longest = t.heads.iter().flatten().map(|h| core::iter::successors(h.as_deref(), |n| n.next.as_deref()).count()).max();
            assert!(longest <= Some(4), "from {first}: {longest:?}");
            for p in first..first + 16000 { assert_eq!(t.remove(p), Some(p)); }
            assert!(t.is_empty() && t.used.iter().all(|&u| u == 0));
        }
    }

    /// All entries of one number, though others share the chain and the numbers.
    #[test]
    fn like_finds_a_part() {
        #[derive(Clone, Copy, PartialEq, Eq)]
        struct K(usize, u32);
        impl Key for K { fn bits(self) -> usize { self.0 } }
        let mut t = <HMap<K, u32, 2>>::new();
        for i in 0..30 { t.insert(Node::new(K(i as usize % 5, i), i)); }
        let mut v: Vec<u32> = t.like(K(3, 0)).map(|e| *e.1).collect();
        v.sort();
        assert_eq!(v, [3, 8, 13, 18, 23, 28]);
        assert_eq!((t.take(K(3, 8)).map(|n| n.val), t.like(K(3, 0)).count(), t.get(K(3, 9)).is_none()), (Some(8), 5, true));
    }

    /// An entry moves to another key in its own block, and a value that is there is replaced in place.
    #[test]
    fn entries_keep_their_block() {
        let m = Mutex::new(<HMap<u32, u32, 8>>::new());
        assert_eq!(put(&m, 3, 30), None);
        let p = m.lock().get(3).unwrap() as *const u32;
        assert_eq!((put(&m, 3, 31), try_put(&m, 3, 32)), (Some(30), Ok(Some(31))));
        let mut n = m.lock().take(3).unwrap();
        n.key = 11;
        assert!(m.lock().insert(n).is_none());
        let g = m.lock();
        assert_eq!((g.get(3), g.get(11), g.len()), (None, Some(&32), 1));
        assert_eq!(g.get(11).unwrap() as *const u32, p);
    }
}
