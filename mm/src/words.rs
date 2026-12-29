//! Bits of a VMA's pages, one word for every 64: the first word needs no memory of its own, so a small mapping never asks the
//! heap for its bitmap.

extern crate alloc;
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};

/// As big as a `Vec`: every VMA has one.
#[derive(Clone)]
pub enum Words {
    /// The only word.
    One(u64),
    /// None, or more than one.
    Many(Vec<u64>),
}
const _: () = assert!(core::mem::size_of::<Words>() == core::mem::size_of::<Vec<u64>>());

impl Words {
    pub const fn new() -> Self { Words::Many(Vec::new()) }

    /// Make it `need` words, the new ones 0; it never gets shorter. False: no memory, nothing changed.
    pub fn grow(&mut self, need: usize) -> bool {
        if self.len() >= need { return true; }
        match self {
            Words::One(w) => {
                let w = *w;
                let mut v = Vec::new();
                if !Self::grow_vec(&mut v, need) { return false; }
                v[0] = w;
                *self = Words::Many(v);
                true
            }
            Words::Many(v) if need == 1 && v.capacity() == 0 => { *self = Words::One(0); true }
            Words::Many(v) => Self::grow_vec(v, need),
        }
    }

    fn grow_vec(v: &mut Vec<u64>, need: usize) -> bool {
        if v.try_reserve(need - v.len()).is_err() && !crate::spare::grow(v, need) { return false; }
        v.resize(need, 0);
        true
    }

    pub fn truncate(&mut self, n: usize) {
        match self {
            Words::One(_) => if n == 0 { *self = Words::new(); },
            Words::Many(v) => v.truncate(n),
        }
    }

    /// `clone` that can fail.
    pub fn try_clone(&self) -> Option<Self> {
        let v = match self { Words::One(w) => return Some(Words::One(*w)), Words::Many(v) => v };
        let mut c = Vec::new();
        c.try_reserve_exact(v.len()).ok()?;
        c.extend_from_slice(v);
        Some(Words::Many(c))
    }

    /// Heap memory it has.
    pub fn bytes(&self) -> usize { match self { Words::One(_) => 0, Words::Many(v) => v.capacity() * 8 } }
}

impl Deref for Words {
    type Target = [u64];
    fn deref(&self) -> &[u64] { match self { Words::One(w) => core::slice::from_ref(w), Words::Many(v) => v } }
}
impl DerefMut for Words {
    fn deref_mut(&mut self) -> &mut [u64] { match self { Words::One(w) => core::slice::from_mut(w), Words::Many(v) => v } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agrees_with_a_vec() {
        for a in 0..4usize { for b in 0..4usize { for cut in 0..4usize {
            let (mut w, mut v) = (Words::new(), Vec::new());
            for need in [a, b] {
                assert!(w.grow(need));
                if v.len() < need { v.resize(need, 0u64); }
                for (i, x) in v.iter_mut().enumerate() { *x += i as u64 + 1; w[i] += i as u64 + 1; }
                assert_eq!(&w[..], &v[..]);
            }
            w.truncate(cut);
            v.truncate(cut);
            assert_eq!(&w[..], &v[..]);
            assert_eq!(&w.try_clone().unwrap()[..], &v[..]);
            assert!(w.grow(b));
            if v.len() < b { v.resize(b, 0); }
            assert_eq!(&w[..], &v[..]);
        } } }
    }
}
