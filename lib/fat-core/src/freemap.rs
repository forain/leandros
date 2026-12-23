//! Used and free clusters of a mounted volume, one bit per cluster.
use crate::error::{Error, Result};
use alloc::vec::Vec;

pub struct FreeMap {
    /// Bit set = used. Bit i = cluster i + 2; the bits past the last cluster are set.
    w: Vec<u64>,
    count: u32,
    free: u32,
    /// Where the next search begins (a bit number).
    next: u32,
}

impl FreeMap {
    /// All clusters free.
    pub fn new(count: u32) -> Result<FreeMap> {
        let n = (count as usize).div_ceil(64);
        let mut w = Vec::new();
        w.try_reserve_exact(n).map_err(|_| Error::NoMem)?;
        w.resize(n, 0u64);
        if count % 64 != 0 {
            if let Some(l) = w.last_mut() {
                *l = !0 << (count % 64);
            }
        }
        Ok(FreeMap { w, count, free: count, next: 0 })
    }
    pub fn free(&self) -> u32 {
        self.free
    }
    /// The cluster the next search starts at.
    pub fn next_cluster(&self) -> u32 {
        self.next + 2
    }
    pub fn set_next(&mut self, c: u32) {
        if c >= 2 && c - 2 < self.count {
            self.next = c - 2;
        }
    }
    pub fn is_used(&self, c: u32) -> bool {
        let Some(i) = c.checked_sub(2) else { return true };
        i >= self.count || self.w.get(i as usize / 64).map_or(true, |w| w >> (i % 64) & 1 != 0)
    }
    /// Mark cluster `c`; true when it changed.
    fn set(&mut self, c: u32, used: bool) -> bool {
        let Some(i) = c.checked_sub(2).filter(|i| *i < self.count) else { return false };
        let Some(w) = self.w.get_mut(i as usize / 64) else { return false };
        let b = 1u64 << (i % 64);
        if (*w & b != 0) == used {
            return false;
        }
        *w ^= b;
        true
    }
    /// Mark a cluster used (loading the map).
    pub fn mark(&mut self, c: u32) {
        if self.set(c, true) {
            self.free -= 1;
        }
    }
    /// Give a run back. False when a cluster of it was free already (a damaged volume).
    pub fn release(&mut self, start: u32, len: u32) -> bool {
        let mut ok = true;
        for c in start..start.saturating_add(len) {
            if self.set(c, false) {
                self.free += 1;
            } else {
                ok = false;
            }
        }
        ok
    }
    /// First free bit at or after `from`.
    fn find(&self, from: u32) -> Option<u32> {
        let mut i = from as usize / 64;
        let mut w = !*self.w.get(i)? & (!0u64 << (from % 64));
        loop {
            if w != 0 {
                return Some(i as u32 * 64 + w.trailing_zeros());
            }
            i += 1;
            w = !*self.w.get(i)?;
        }
    }
    /// Take up to `want` adjacent clusters: right at `goal` when that one is free, else the next free run.
    pub fn take(&mut self, want: u32, goal: Option<u32>) -> Option<(u32, u32)> {
        if self.free == 0 || want == 0 {
            return None;
        }
        let first = match goal {
            Some(g) if !self.is_used(g) => g,
            _ => {
                let next = if self.next < self.count { self.next } else { 0 };
                self.find(next).or_else(|| self.find(0))? + 2
            }
        };
        let mut n = 0;
        while n < want && first.checked_add(n).is_some_and(|c| !self.is_used(c)) {
            self.set(first + n, true);
            n += 1;
        }
        self.free -= n;
        self.next = first + n - 2;
        Some((first, n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn runs() {
        let mut m = FreeMap::new(130).unwrap();
        assert_eq!(m.free(), 130);
        assert!(m.is_used(0) && m.is_used(1) && !m.is_used(2) && !m.is_used(131) && m.is_used(132));
        assert_eq!(m.take(10, None), Some((2, 10)));
        assert_eq!(m.take(5, Some(12)), Some((12, 5)));
        assert_eq!(m.take(500, Some(3)), Some((17, 115)));
        assert_eq!(m.take(1, None), None);
        assert!(m.release(4, 2));
        assert!(!m.release(4, 1));
        assert_eq!(m.free(), 2);
        assert_eq!(m.take(9, None), Some((4, 2)));
        m.mark(7);
        assert_eq!(m.free(), 0);
    }
}
