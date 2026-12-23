//! One directory in memory: the names with a hash index, and the slots that are free. Built from the slots as the writer sees
//! them (`stage.rs`) and changed together with them, so that a create does not read the directory again. It can be dropped at
//! any time: building it again gives the same.
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

/// One entry, keyed by the index of its first slot.
pub struct DEnt {
    /// The name as shown.
    pub name: Vec<u16>,
    /// FAT: the raw 8.3 name.
    pub short: Option<[u8; 11]>,
    /// The 8.3 name differs from `name` and finds the entry too.
    pub alias: bool,
    /// Slots of the entry.
    pub n: u32,
    pub is_dir: bool,
}

/// The slots a new entry can use.
pub struct FreeSlots {
    /// Runs of removed slots: first slot -> length.
    pub runs: BTreeMap<u32, u32>,
    /// First slot that was never used (the end mark), or the size of the directory.
    pub end: u32,
}

#[derive(Default)]
pub struct DirMap {
    pub ents: BTreeMap<u32, DEnt>,
    /// (hash of the folded name, first slot, true for the 8.3 alias).
    idx: BTreeSet<(u32, u32, bool)>,
    pub free: Option<FreeSlots>,
    pub nsub: u32,
    /// There are entries that cannot be shown (a name with a slash): the directory is not empty.
    pub hidden: bool,
    /// Last use, for dropping the least used one.
    pub stamp: u64,
}

pub fn hash(units: impl Iterator<Item = u16>) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for u in units {
        h = (h ^ (u & 0xff) as u32).wrapping_mul(0x0100_0193);
        h = (h ^ (u >> 8) as u32).wrapping_mul(0x0100_0193);
    }
    h
}

impl DirMap {
    /// Add an entry. `hname`, `halias`: the hashes of its folded names.
    pub fn insert(&mut self, slot: u32, e: DEnt, hname: u32, halias: u32) {
        self.idx.insert((hname, slot, false));
        if e.alias {
            self.idx.insert((halias, slot, true));
        }
        if e.is_dir {
            self.nsub += 1;
        }
        self.ents.insert(slot, e);
    }
    pub fn remove(&mut self, slot: u32, hname: u32, halias: u32) -> Option<DEnt> {
        let e = self.ents.remove(&slot)?;
        self.idx.remove(&(hname, slot, false));
        if e.alias {
            self.idx.remove(&(halias, slot, true));
        }
        if e.is_dir {
            self.nsub = self.nsub.saturating_sub(1);
        }
        Some(e)
    }
    /// Entries whose name (false) or alias (true) has hash `h`.
    pub fn hits(&self, h: u32) -> impl Iterator<Item = (u32, bool, &DEnt)> {
        self.idx.range((h, 0, false)..=(h, u32::MAX, true)).filter_map(|(_, s, a)| self.ents.get(s).map(|e| (*s, *a, e)))
    }
}

impl FreeSlots {
    pub fn give(&mut self, slot: u32, n: u32) {
        let (mut a, mut l) = (slot, n);
        if let Some((s, m)) = self.runs.range(..slot).next_back().map(|(s, m)| (*s, *m)) {
            if s + m == slot {
                self.runs.remove(&s);
                (a, l) = (s, m + l);
            }
        }
        if let Some(m) = self.runs.remove(&(slot + n)) {
            l += m;
        }
        self.runs.insert(a, l);
    }
    /// Take `n` adjacent slots out of the removed ones. `ok(first)`: may an entry begin there? Else the next slot must do.
    pub fn take(&mut self, n: u32, ok: impl Fn(u32) -> bool) -> Option<u32> {
        let (s, l, at) = self.runs.iter().find_map(|(s, l)| {
            let at = if ok(*s) { *s } else { *s + 1 };
            (at + n <= *s + *l).then_some((*s, *l, at))
        })?;
        self.runs.remove(&s);
        if at > s {
            self.runs.insert(s, at - s);
        }
        if at + n < s + l {
            self.runs.insert(at + n, s + l - at - n);
        }
        Some(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn free_slots() {
        let mut f = FreeSlots { runs: BTreeMap::new(), end: 40 };
        f.give(4, 2);
        f.give(8, 2);
        f.give(6, 2);
        assert_eq!(f.runs.iter().map(|(a, b)| (*a, *b)).collect::<Vec<_>>(), [(4, 6)]);
        assert_eq!(f.take(7, |_| true), None);
        assert_eq!(f.take(3, |s| s != 4), Some(5));
        assert_eq!(f.runs.iter().map(|(a, b)| (*a, *b)).collect::<Vec<_>>(), [(4, 1), (8, 2)]);
    }
}
