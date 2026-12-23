//! Merged directory listings: how they are kept in memory, and how many. Everything here is sized by what a layer answers, so
//! every allocation may fail (ENOMEM), and a mount keeps a bounded number of listings.
use alloc::sync::Arc;
use alloc::vec::Vec;
use fscore::*;

struct Ent { at: usize, len: u16, hidden: bool, kind: DirKind, ino: u64 }

/// The names of a merged directory in the order of the layers. Positions stay as they are: a hidden entry keeps its own.
#[derive(Default)]
pub(crate) struct Snap {
    bytes: Vec<u8>,
    ents: Vec<Ent>,
    /// Entries of the layers above the current one, sorted by name, whiteouts among them. Then those of the current one.
    order: Vec<u32>,
    sorted: usize,
}
impl Snap {
    fn name(&self, i: u32) -> &[u8] { let e = &self.ents[i as usize]; &self.bytes[e.at..e.at + e.len as usize] }

    fn push(&mut self, name: &[u8], ino: u64, kind: DirKind, hidden: bool) -> R<()> {
        let len = u16::try_from(name.len()).map_err(|_| ENAMETOOLONG)?;
        if self.ents.len() >= super::MAX_NAMES || self.bytes.len() + name.len() > super::MAX_NAME_BYTES { return Err(ENOMEM); }
        self.bytes.try_reserve(name.len()).map_err(|_| ENOMEM)?;
        self.ents.try_reserve(1).map_err(|_| ENOMEM)?;
        self.order.try_reserve(1).map_err(|_| ENOMEM)?;
        self.order.push(self.ents.len() as u32);
        self.ents.push(Ent { at: self.bytes.len(), len, hidden, kind, ino });
        self.bytes.extend_from_slice(name);
        Ok(())
    }
    pub(crate) fn add(&mut self, name: &[u8], ino: u64, kind: DirKind) -> R<()> { self.push(name, ino, kind, false) }
    /// A whiteout: `name` of the layers below does not show.
    pub(crate) fn hide(&mut self, name: &[u8]) -> R<()> { self.push(name, 0, DirKind::Unknown, true) }

    /// Did a layer above the current one have `name`?
    pub(crate) fn above(&self, name: &[u8]) -> bool { self.order[..self.sorted].binary_search_by(|&i| self.name(i).cmp(name)).is_ok() }

    /// The current layer is complete. A layer that gave a name twice shows the first one.
    pub(crate) fn layer_done(&mut self) -> R<()> {
        if self.order.len() == self.sorted { return Ok(()); }
        let mut order = core::mem::take(&mut self.order);
        order.sort_unstable_by(|&a, &b| self.name(a).cmp(self.name(b)).then(a.cmp(&b)));
        let mut kept = 0;
        for k in 0..order.len() {
            let i = order[k];
            if kept > 0 && self.name(order[kept - 1]) == self.name(i) { self.ents[i as usize].hidden = true; continue; }
            order[kept] = i;
            kept += 1;
        }
        order.truncate(kept);
        self.sorted = kept;
        self.order = order;
        Ok(())
    }
    /// No layer follows.
    pub(crate) fn finish(&mut self) {
        self.order = Vec::new();
        self.sorted = 0;
    }

    /// Names that show.
    pub(crate) fn names(&self) -> usize { self.ents.iter().filter(|e| !e.hidden).count() }
    fn size(&self) -> usize { self.bytes.capacity() + self.ents.capacity() * core::mem::size_of::<Ent>() }
    /// (position, name, inode number, kind) from position `at`.
    pub(crate) fn from(&self, at: u64) -> impl Iterator<Item = (u64, &[u8], u64, DirKind)> {
        let at = usize::try_from(at).unwrap_or(usize::MAX).min(self.ents.len());
        self.ents[at..].iter().enumerate().filter(|(_, e)| !e.hidden)
            .map(move |(i, e)| ((at + i) as u64, &self.bytes[e.at..e.at + e.len as usize], e.ino, e.kind))
    }
}

/// Listings that somebody is in the middle of. A reader that comes back for one that is gone gets a new one; its place is right
/// unless the directory changed.
const KEEP: usize = 256;
const KEEP_BYTES: usize = 64 << 20;

/// The most recently used last.
#[derive(Default)]
pub(crate) struct Snaps { v: Vec<(u64, Arc<Snap>)>, bytes: usize }
impl Snaps {
    pub(crate) fn get(&mut self, dir: u64) -> Option<Arc<Snap>> {
        let i = self.v.iter().position(|x| x.0 == dir)?;
        self.v[i..].rotate_left(1);
        self.v.last().map(|x| x.1.clone())
    }
    /// Returns what had to go, for the caller to drop without the lock. The new one stays however big it is.
    #[must_use]
    pub(crate) fn put(&mut self, dir: u64, s: Arc<Snap>) -> Vec<Arc<Snap>> {
        let mut old = Vec::new();
        if self.v.try_reserve(1).is_err() { return old; } // not kept: the next call makes it again
        old.extend(self.remove(dir));
        while !self.v.is_empty() && (self.v.len() >= KEEP || self.bytes + s.size() > KEEP_BYTES) {
            let (_, o) = self.v.remove(0);
            self.bytes -= o.size();
            old.push(o);
        }
        self.bytes += s.size();
        self.v.push((dir, s));
        old
    }
    /// A reader of `s` is at the end.
    #[must_use]
    pub(crate) fn done(&mut self, dir: u64, s: &Arc<Snap>) -> Option<Arc<Snap>> {
        if self.v.iter().any(|x| x.0 == dir && Arc::ptr_eq(&x.1, s)) { self.remove(dir) } else { None }
    }
    #[must_use]
    pub(crate) fn remove(&mut self, dir: u64) -> Option<Arc<Snap>> {
        let i = self.v.iter().position(|x| x.0 == dir)?;
        let (_, s) = self.v.remove(i);
        self.bytes -= s.size();
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snap(n: usize) -> Arc<Snap> {
        let mut s = Snap::default();
        for i in 0..n { s.add(alloc::format!("{i:0200}").as_bytes(), i as u64, DirKind::Reg).unwrap(); }
        s.finish();
        Arc::new(s)
    }
    #[test]
    fn layers_hide_what_is_below() {
        let mut s = Snap::default();
        for n in ["b", "a", "b"] { s.add(n.as_bytes(), 1, DirKind::Reg).unwrap(); }
        s.hide(b"w").unwrap();
        s.layer_done().unwrap();
        assert!(s.above(b"a") && s.above(b"b") && s.above(b"w") && !s.above(b"c"));
        s.add(b"c", 2, DirKind::Dir).unwrap();
        s.layer_done().unwrap();
        assert!(s.above(b"a") && s.above(b"c") && s.above(b"w"));
        s.finish();
        let all: Vec<_> = s.from(0).map(|x| (x.0, x.1.to_vec())).collect();
        assert_eq!(all, [(0, b"b".to_vec()), (1, b"a".to_vec()), (4, b"c".to_vec())]);
        assert_eq!((s.names(), s.from(2).count(), s.from(9).count()), (3, 1, 0));
    }
    #[test]
    fn few_listings_are_kept() {
        let mut k = Snaps::default();
        for d in 0..600 { let _ = k.put(d, snap(10)); assert!(k.get(0).is_some(), "{d}"); }
        assert_eq!(k.v.len(), KEEP);
        assert!(k.get(1).is_none() && k.get(599).is_some());
        // by size
        for d in 1000..1040 { let _ = k.put(d, snap(20_000)); }
        assert!(k.bytes <= KEEP_BYTES && k.v.len() < 20 && k.get(1039).is_some());
        // one that is too big alone is kept alone
        let big = snap(300_000);
        let _ = k.put(3000, big.clone());
        assert_eq!(k.v.len(), 1);
        assert!(k.done(3000, &snap(1)).is_none() && k.done(3000, &big).is_some());
        assert_eq!((k.v.len(), k.bytes), (0, 0));
    }
}
