//! A list in blocks of one page: under a spin lock the heap may refuse a large block at once when memory is fragmented.
//! By index only while it was filled by `push` or `filled` alone.

use alloc::vec::Vec;
use core::ops::{Index, IndexMut};

pub(super) struct Pages<T>(Vec<Vec<T>>);
impl<T> Pages<T> {
    const PIECE: usize = fscore::room::BLOCK / core::mem::size_of::<T>();
    pub const fn new() -> Self { Pages(Vec::new()) }
    pub fn filled(n: usize, x: T) -> Result<Self, i32> where T: Copy {
        let mut v = Self::new();
        for _ in 0..n { v.push(x)?; }
        Ok(v)
    }
    /// Err: no memory.
    pub fn push(&mut self, x: T) -> Result<(), i32> {
        if self.0.last().is_none_or(|p| p.len() >= Self::PIECE) {
            let mut p = Vec::new();
            if p.try_reserve_exact(Self::PIECE).is_err() || self.0.try_reserve(1).is_err() { return Err(-12); }
            self.0.push(p);
        }
        if let Some(p) = self.0.last_mut() { p.push(x); }
        Ok(())
    }
    pub fn pop(&mut self) -> Option<T> {
        while self.0.last()?.is_empty() { self.0.pop(); }
        self.0.last_mut()?.pop()
    }
    pub fn len(&self) -> usize { self.0.iter().map(|p| p.len()).sum() }
    pub fn iter(&self) -> impl Iterator<Item = &T> { self.0.iter().flatten() }
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> { self.0.iter_mut().flatten() }
    /// Room for `n` more. False: no memory.
    pub fn reserve(&mut self, n: usize) -> bool {
        let mut free: usize = self.0.iter().map(|p| p.capacity() - p.len()).sum();
        while free < n {
            let mut p = Vec::new();
            if p.try_reserve_exact(Self::PIECE).is_err() || self.0.try_reserve(1).is_err() { return false; }
            free += p.capacity();
            self.0.push(p);
        }
        true
    }
    /// After `reserve`: allocates nothing.
    pub fn append(&mut self, new: impl IntoIterator<Item = T>) {
        let mut new = new.into_iter();
        for p in &mut self.0 {
            while p.len() < p.capacity() { match new.next() { Some(x) => p.push(x), None => return } }
        }
    }
    /// Moves what `keep` does not want into `old`, as far as that has room.
    pub fn sweep(&mut self, old: &mut Vec<T>, keep: impl Fn(&T) -> bool) {
        for p in &mut self.0 {
            let mut i = 0;
            while i < p.len() && old.len() < old.capacity() {
                if keep(&p[i]) { i += 1; } else { old.push(p.swap_remove(i)); }
            }
        }
        self.0.retain(|p| !p.is_empty());
    }
}
impl<T> IntoIterator for Pages<T> {
    type Item = T;
    type IntoIter = core::iter::Flatten<alloc::vec::IntoIter<Vec<T>>>;
    fn into_iter(self) -> Self::IntoIter { self.0.into_iter().flatten() }
}
impl<T> Index<usize> for Pages<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T { &self.0[i / Self::PIECE][i % Self::PIECE] }
}
impl<T> IndexMut<usize> for Pages<T> {
    fn index_mut(&mut self, i: usize) -> &mut T { &mut self.0[i / Self::PIECE][i % Self::PIECE] }
}
