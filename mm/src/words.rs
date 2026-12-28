//! Bits of a VMA's pages, one word for every 64: the first word needs no memory of its own, so a small mapping never asks the
//! heap for its bitmap.

extern crate alloc;
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};

#[derive(Clone, Default)]
pub struct Words {
    /// The words, once there are more than one (then `one` is not used).
    v:    Vec<u64>,
    one:  u64,
    /// `one` is the only word. False with an empty `v`: no word.
    only: bool,
}

impl Words {
    pub const fn new() -> Self { Words { v: Vec::new(), one: 0, only: false } }

    /// Make it `need` words, the new ones 0; it never gets shorter. False: no memory, nothing changed.
    pub fn grow(&mut self, need: usize) -> bool {
        if self.len() >= need { return true; }
        if need == 1 { (self.one, self.only) = (0, true); return true; }
        if self.v.try_reserve(need - self.v.len()).is_err() && !crate::spare::grow(&mut self.v, need) { return false; }
        if self.only { self.v.push(self.one); self.only = false; }
        self.v.resize(need, 0);
        true
    }

    pub fn truncate(&mut self, n: usize) {
        if n == 0 { self.only = false; }
        self.v.truncate(n);
    }

    /// `clone` that can fail.
    pub fn try_clone(&self) -> Option<Self> {
        let mut v = Vec::new();
        v.try_reserve_exact(self.v.len()).ok()?;
        v.extend_from_slice(&self.v);
        Some(Words { v, one: self.one, only: self.only })
    }

    /// Heap memory it has.
    pub fn bytes(&self) -> usize { self.v.capacity() * 8 }
}

impl Deref for Words {
    type Target = [u64];
    fn deref(&self) -> &[u64] { if self.only { core::slice::from_ref(&self.one) } else { &self.v } }
}
impl DerefMut for Words {
    fn deref_mut(&mut self) -> &mut [u64] { if self.only { core::slice::from_mut(&mut self.one) } else { &mut self.v } }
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
