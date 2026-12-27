//! `PageVec` — the per-VMA table of demand-faulted frames (`lazy_pages`).
//!
//! It used to be a dense `Vec<usize>` indexed by page, grown on each fault to
//! `page_idx + 1`. That made a sparse mapping pay for its *span*, not its
//! use: one touch at the top of a 2 GiB `MAP_NORESERVE` reservation (the size
//! SpiderMonkey reserves for JIT code) grew the vector to 512 Ki entries —
//! 4 MiB of kernel heap, and 8 MiB transiently while it doubled. Kernel
//! allocations that large come from physically contiguous buddy blocks, so
//! on a fragmented machine the fault path could fail an order-11 allocation
//! (and `Vec` aborts on allocation failure).
//!
//! `PageVec` keeps the same indexable interface but splits the table into
//! 512-slot chunks (2 MiB of mapping each). A chunk is an ordinary `Vec`
//! that starts empty (no allocation) and grows only up to the highest slot
//! written in it, so a small VMA costs exactly what the dense vector did and
//! a large sparse one pays for the chunks it touches, at most 4 KiB each.
//! The directory of the first 2 GiB is flat, 24 bytes per 2 MiB (24 KiB at
//! most), sized by `resize`, which callers do only up to the highest touched
//! index. Beyond that it is a tree whose nodes appear with the first frame
//! in them, so its size follows the pages in use as well: neighbouring large
//! reservations are joined to one VMA, and one of 10 TiB with a page here and
//! there needed 125 MiB in one block, copied at every growth and in the end
//! refused, with SIGSEGV for the program.

extern crate alloc;
use alloc::vec::Vec;
use core::ops::{Index, IndexMut};

const CHUNK: usize = 512;
/// Passing over this many untouched chunks costs about as much as unmapping one page.
pub const EMPTY_PER_PAGE: usize = 32;

static ZERO: usize = 0;
static NO_CHUNK: Chunk = Vec::new();

/// Chunks of the flat part of the directory, of one group behind it (512 MiB of mapping), and groups of one node (256 GiB). No
/// part of a directory is larger than the flat one: 127 TiB are 508 nodes.
const FLAT: usize = 1024;
const GROUP: usize = 256;
const NODE: usize = 512;

/// Slots; those past its length read as 0. Empty: no slot written, and no memory taken.
type Chunk = Vec<usize>;
/// `GROUP` chunks, or none at all.
type Group = Vec<Chunk>;
/// `NODE` groups, or none at all.
type Node = Vec<Group>;

#[derive(Default)]
pub struct PageVec {
    len: usize,
    /// The first chunks: as many as `len` needs, up to `FLAT`.
    head: Vec<Chunk>,
    /// The chunks from `FLAT` on, as far as anything was written there.
    more: Vec<Node>,
    /// Slots the chunks have memory for, all together.
    room: usize,
    /// How many nodes and groups `more` holds.
    nodes: usize,
    groups: usize,
}

impl Clone for PageVec {
    fn clone(&self) -> Self {
        let mut v = PageVec { len: self.len, head: self.head.clone(), more: self.more.clone(), room: 0, nodes: self.nodes, groups: self.groups };
        v.room = v.chunks_from(0).map(|(_, c)| c.capacity()).sum();
        v
    }
}

/// Place of chunk `ci >= FLAT`: node, group in it, chunk in that.
#[inline]
fn place(ci: usize) -> (usize, usize, usize) {
    let c = ci - FLAT;
    (c / (GROUP * NODE), c / GROUP % NODE, c % GROUP)
}

/// `n` empty lists in `v`, which is empty itself. False: no memory, `v` stays empty.
fn fill<T>(v: &mut Vec<Vec<T>>, n: usize) -> bool {
    if crate::failinj::fail(crate::failinj::PAGEVEC) || !crate::spare::grow(v, n) { return false; }
    v.resize_with(n, Vec::new);
    true
}

impl PageVec {
    pub const fn new() -> Self { PageVec { len: 0, head: Vec::new(), more: Vec::new(), room: 0, nodes: 0, groups: 0 } }

    #[inline]
    pub fn len(&self) -> usize { self.len }

    /// Kernel memory this table takes, in bytes: the directory and the chunks.
    pub fn bytes(&self) -> usize {
        (self.head.capacity() + self.more.capacity() + self.nodes * NODE + self.groups * GROUP) * core::mem::size_of::<Chunk>()
            + self.room * core::mem::size_of::<usize>()
    }

    /// Chunk `ci`; `None` also where the directory has no part for it (no slot written there).
    #[inline]
    fn chunk(&self, ci: usize) -> Option<&Chunk> {
        if ci < FLAT { return self.head.get(ci); }
        let (n, g, c) = place(ci);
        self.more.get(n)?.get(g)?.get(c)
    }

    #[inline]
    fn chunk_mut(&mut self, ci: usize) -> Option<&mut Chunk> {
        if ci < FLAT { return self.head.get_mut(ci); }
        let (n, g, c) = place(ci);
        self.more.get_mut(n)?.get_mut(g)?.get_mut(c)
    }

    /// Give chunk `ci`, below `len`, its place in the directory.
    fn try_place(&mut self, ci: usize) -> bool {
        if ci < FLAT { return true; } // `try_resize` did it
        let (n, g, _) = place(ci);
        if self.more.len() <= n {
            if crate::failinj::fail(crate::failinj::PAGEVEC) || !crate::spare::grow(&mut self.more, n + 1) { return false; }
            self.more.resize_with(n + 1, Vec::new);
        }
        let node = &mut self.more[n];
        if node.is_empty() {
            if !fill(node, NODE) { return false; }
            self.nodes += 1;
        }
        if node[g].is_empty() {
            if !fill(&mut node[g], GROUP) { return false; }
            self.groups += 1;
        }
        true
    }

    /// Room for `need` slots in chunk `ci`, below `len`, all of them readable afterwards.
    fn try_chunk(&mut self, ci: usize, need: usize) -> bool {
        if !self.try_place(ci) { return false; }
        let Some(c) = self.chunk_mut(ci) else { return false };
        if c.len() >= need { return true; }
        let had = c.capacity();
        if had < need {
            let want = need.next_power_of_two().min(CHUNK);
            if crate::failinj::fail(crate::failinj::PAGEVEC) || !crate::spare::grow(c, want) { return false; }
        }
        c.resize(need, 0);
        let got = c.capacity() - had;
        self.room += got;
        true
    }

    /// The chunks with slots, from number `from` on, with their numbers. Parts the directory does not have cost nothing.
    fn chunks_from(&self, from: usize) -> impl Iterator<Item = (usize, &Chunk)> + '_ {
        let (n0, g0, _) = if from < FLAT { (0, 0, 0) } else { place(from) };
        let far = self.more.iter().enumerate().skip(n0).flat_map(move |(n, node)| {
            node.iter().enumerate().skip(if n == n0 { g0 } else { 0 }).flat_map(move |(g, group)| {
                group.iter().enumerate().map(move |(c, v)| (FLAT + (n * NODE + g) * GROUP + c, v))
            })
        });
        self.head.iter().enumerate().skip(from).chain(far).filter(move |&(ci, c)| ci >= from && !c.is_empty())
    }

    /// Where the part of the directory that is missing at chunk `ci` begins and ends; one chunk if none is missing.
    fn gap(&self, ci: usize) -> (usize, usize) {
        if ci < FLAT { return (ci, ci + 1); }
        let (n, g, _) = place(ci);
        let node = FLAT + n * NODE * GROUP;
        let group = node + g * GROUP;
        match self.more.get(n).filter(|v| !v.is_empty()) {
            None => (node, node + NODE * GROUP),
            Some(v) if v[g].is_empty() => (group, group + GROUP),
            Some(_) => (ci, ci + 1),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool { self.len == 0 }

    /// `Some(&frame)` for `i < len` (0 for a never-written slot), else `None`.
    #[inline]
    pub fn get(&self, i: usize) -> Option<&usize> {
        if i >= self.len { return None; }
        Some(self.chunk(i / CHUNK).and_then(|c| c.get(i % CHUNK)).unwrap_or(&ZERO))
    }

    /// Grow or shrink to `n` slots. Only `0` is a valid fill value — every
    /// caller pads with "not present" — and growing allocates no chunk.
    pub fn resize(&mut self, n: usize, fill: usize) {
        debug_assert!(fill == 0);
        let _ = fill;
        let want = n.div_ceil(CHUNK);
        if n < self.len {
            // Drop the cut-off tail of the last kept chunk, so a later regrow
            // reads zeros there as a fresh Vec would.
            if n % CHUNK != 0 {
                if let Some(c) = self.chunk_mut(n / CHUNK) { c.truncate(n % CHUNK); }
            }
            self.drop_from(want);
        }
        self.head.resize_with(want.min(FLAT), Vec::new);
        self.len = n;
    }

    /// Free the chunks from number `from` on and the parts of the directory only they used.
    fn drop_from(&mut self, from: usize) {
        self.room -= self.chunks_from(from).map(|(_, c)| c.capacity()).sum::<usize>();
        self.head.truncate(from);
        if self.more.is_empty() { return; }
        let (n, g, c) = if from <= FLAT { (0, 0, 0) } else { place(from) };
        for (k, node) in self.more.iter_mut().enumerate().skip(n) {
            // The node and the group that `from` cuts keep what is below it.
            let keep = if k == n { g + (c != 0) as usize } else { 0 };
            for group in node.iter_mut().skip(keep) {
                if !group.is_empty() { self.groups -= 1; *group = Vec::new(); }
            }
            if keep == 0 && !node.is_empty() { self.nodes -= 1; *node = Vec::new(); }
        }
        if c != 0 {
            if let Some(group) = self.more.get_mut(n).and_then(|v| v.get_mut(g)) {
                for v in group.iter_mut().skip(c) { *v = Vec::new(); }
            }
        }
        self.more.truncate(n + (g != 0 || c != 0) as usize);
    }

    /// Set `n` consecutive entries from `start` to `base`, `base + 4096`, ...
    /// (a freshly allocated physical run), growing the vector as needed.
    pub fn set_run(&mut self, start: usize, base: usize, n: usize) {
        if self.len < start + n { self.resize(start + n, 0); }
        let mut i = start;
        let end = start + n;
        while i < end {
            let j = i % CHUNK;
            let take = (CHUNK - j).min(end - i);
            let c = self.chunk_for(i / CHUNK, j + take);
            for k in 0..take { c[j + k] = base + (i + k - start) * 4096; }
            i += take;
        }
    }

    /// `(index, frame)` of every non-zero slot, skipping empty chunks.
    pub fn present(&self) -> impl Iterator<Item = (usize, usize)> + '_ { self.present_from(0) }

    /// Like [`present`](Self::present), starting at slot `start` (whole earlier
    /// chunks are skipped without being walked).
    pub fn present_from(&self, start: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.chunks_from(start / CHUNK)
            .flat_map(|(ci, c)| c.iter().enumerate().map(move |(j, &p)| (ci * CHUNK + j, p)))
            .filter(move |&(i, p)| p != 0 && i >= start)
    }

    /// The chunks that hold slot `start` and later ones, each with the number of its first slot (which may be before `start`).
    pub fn chunks_from_slot(&self, start: usize) -> impl Iterator<Item = (usize, &[usize])> + '_ {
        self.chunks_from(start / CHUNK).map(|(ci, c)| (ci * CHUNK, &c[..]))
    }

    /// Take the frames of slots `[from, to)` out of the table, passing each to `f`, at most `max` of them; `max` also bounds the
    /// empty chunks passed over ([`EMPTY_PER_PAGE`] of them count as one frame). `Some(i)`: stopped early, go on at slot `i`.
    pub fn take_range(&mut self, from: usize, to: usize, max: usize, mut f: impl FnMut(usize, usize)) -> Option<usize> {
        let to = to.min(self.len);
        let (mut i, mut taken, mut chunks) = (from, 0usize, 0usize);
        while i < to {
            if chunks >= max.saturating_mul(EMPTY_PER_PAGE) { return Some(i); }
            chunks += 1;
            let (base, j0) = (i - i % CHUNK, i % CHUNK);
            let stop = CHUNK.min(to - base);
            let Some(c) = self.chunk_mut(base / CHUNK) else {
                i = self.gap(base / CHUNK).1 * CHUNK;
                continue;
            };
            for j in j0..stop.min(c.len()) {
                if c[j] == 0 { continue; }
                if taken == max { return Some(base + j); }
                f(base + j, core::mem::replace(&mut c[j], 0));
                taken += 1;
            }
            i = base + stop;
        }
        None
    }

    /// Where the last part of `[from, to)` begins that holds at most `max` frames (and as few empty chunks as [`take_range`](Self::take_range)
    /// allows for that many), at the edge of a chunk. `None`: all of it does.
    pub fn last_part(&self, from: usize, to: usize, max: usize) -> Option<usize> {
        let (mut stop, mut n, mut chunks) = (to.min(self.len), 0usize, 0usize);
        while stop > from {
            let mut base = (stop - 1) / CHUNK * CHUNK;
            let c = self.chunk(base / CHUNK).unwrap_or(&NO_CHUNK);
            let lo = from.max(base) - base;
            if c.is_empty() { base = self.gap(base / CHUNK).0 * CHUNK; }
            n += c.get(lo..(stop - base).min(c.len())).map_or(0, |s| s.iter().filter(|&&p| p != 0).count());
            chunks += 1;
            if n > max || chunks > max.saturating_mul(EMPTY_PER_PAGE) { return Some(stop).filter(|&s| s < to.min(self.len)); }
            stop = base;
        }
        None
    }

    /// Cost of looking for the frames of `span` slots from slot `from`, in frames (see [`take_range`](Self::take_range)).
    pub fn scan_cost(&self, from: usize, span: usize) -> usize {
        let chunks = self.len.saturating_sub(from).min(span) / CHUNK;
        // Behind the flat part only what the directory has is looked at, and each missing part of it once.
        chunks.min(FLAT + self.groups * GROUP + self.nodes * NODE + self.more.len()) / EMPTY_PER_PAGE
    }

    /// The table's chunks, in order (each at most one page of frames).
    pub fn into_chunks(self) -> impl Iterator<Item = Vec<usize>> {
        self.head.into_iter().chain(self.more.into_iter().flatten().flatten()).filter(|c| !c.is_empty())
    }

    /// Number of non-zero slots.
    pub fn count_present(&self) -> usize { self.present().count() }

    /// Fallible `resize`: growing reserves the flat part of the directory
    /// with `try_reserve_exact`; `false` leaves the vector unchanged.
    pub fn try_resize(&mut self, n: usize) -> bool {
        if n > self.len {
            let want = n.div_ceil(CHUNK).min(FLAT);
            if want > self.head.len()
                && (crate::failinj::fail(crate::failinj::PAGEVEC) || !crate::spare::grow(&mut self.head, want)) { return false; }
        }
        self.resize(n, 0);
        true
    }

    /// Make slots `[lo, hi)` writable without allocating: grow to `hi` and
    /// give each touched chunk its backing up to the highest slot used.
    /// After `true`, `self[i] = ..` for `i` in the range never allocates.
    /// `false` (allocation failed) may leave the length grown; harmless.
    pub fn try_prepare(&mut self, lo: usize, hi: usize) -> bool {
        if hi <= lo { return true; }
        if self.len < hi && !self.try_resize(hi) { return false; }
        let mut i = lo;
        while i < hi {
            let take = (CHUNK - i % CHUNK).min(hi - i);
            if !self.try_chunk(i / CHUNK, i % CHUNK + take) { return false; }
            i += take;
        }
        true
    }

    /// Chunk `ci` with at least `need` slots, for a caller that prepared it, or takes the end of the kernel for no memory.
    #[inline]
    fn chunk_for(&mut self, ci: usize, need: usize) -> &mut Chunk {
        if self.chunk(ci).map_or(true, |c| c.len() < need) && !self.try_chunk(ci, need) { panic!("PageVec: no memory for a frame table"); }
        self.chunk_mut(ci).unwrap()
    }

    /// Fallible `set_run`: nothing is allocated after the reservation, so
    /// `false` leaves every slot untouched.
    pub fn try_set_run(&mut self, start: usize, base: usize, n: usize) -> bool {
        if !self.try_prepare(start, start + n) { return false; }
        self.set_run(start, base, n);
        true
    }

    /// Fallible `split_off`: all allocation happens first, `None` leaves
    /// `self` unchanged.
    pub fn try_split_off(&mut self, at: usize) -> Option<PageVec> {
        if at >= self.len { return Some(PageVec::new()); }
        let mut tail = PageVec::new();
        if !tail.try_resize(self.len - at) { return None; }
        if at % CHUNK == 0 {
            let first = at / CHUNK;
            // Places for all of them, then the chunks move without copying.
            for (ci, _) in self.chunks_from(first) { if !tail.try_place(ci - first) { return None; } }
            for ci in first..self.head.len() {
                let c = core::mem::take(&mut self.head[ci]);
                tail.room += c.capacity();
                if !c.is_empty() { *tail.chunk_mut(ci - first).unwrap() = c; }
            }
            for (n, g) in (0..self.more.len()).flat_map(|n| (0..NODE).map(move |g| (n, g))) {
                let base = FLAT + (n * NODE + g) * GROUP;
                if base + GROUP <= first { continue; }
                let Some(group) = self.more[n].get_mut(g) else { continue };
                for (k, c) in group.iter_mut().enumerate().filter(|(k, c)| base + k >= first && !c.is_empty()) {
                    let c = core::mem::take(c);
                    tail.room += c.capacity();
                    *tail.chunk_mut(base + k - first).unwrap() = c;
                }
            }
            self.room -= tail.room;
        } else {
            let mut need: Vec<(usize, usize)> = Vec::new();
            for (i, _) in self.present_from(at) {
                let k = i - at;
                if need.last().map_or(true, |&(c, _)| c != k / CHUNK) {
                    if crate::failinj::fail(crate::failinj::PAGEVEC) || need.try_reserve(1).is_err() { return None; }
                    need.push((k / CHUNK, 0));
                }
                need.last_mut().unwrap().1 = k % CHUNK + 1;
            }
            for &(c, n) in &need {
                if !tail.try_prepare(c * CHUNK + n - 1, c * CHUNK + n) { return None; }
            }
            for (i, p) in self.present_from(at) { tail[i - at] = p; }
        }
        self.resize(at, 0);
        Some(tail)
    }

}

impl Index<usize> for PageVec {
    type Output = usize;
    #[inline]
    fn index(&self, i: usize) -> &usize {
        match self.get(i) {
            Some(p) => p,
            None => panic!("PageVec index {} out of range {}", i, self.len),
        }
    }
}

impl PageVec {
    /// Store `v` at `lo..`, a range [`try_prepare`](Self::try_prepare) made room for.
    pub fn set_frames(&mut self, lo: usize, v: &[usize]) {
        let mut done = 0;
        while done < v.len() {
            let (ci, j) = ((lo + done) / CHUNK, (lo + done) % CHUNK);
            let take = (CHUNK - j).min(v.len() - done);
            self.chunk_for(ci, j + take)[j..j + take].copy_from_slice(&v[done..done + take]);
            done += take;
        }
    }
}

impl IndexMut<usize> for PageVec {
    /// Grows the slot's chunk up to the slot on first write (Vec growth
    /// within a chunk, capped at CHUNK slots).
    fn index_mut(&mut self, i: usize) -> &mut usize {
        if i >= self.len { panic!("PageVec index {} out of range {}", i, self.len); }
        let j = i % CHUNK;
        &mut self.chunk_for(i / CHUNK, j + 1)[j]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;

    const GIB: usize = 1 << 18; // in slots

    fn check(v: &PageVec, model: &BTreeMap<usize, usize>, len: usize) {
        assert_eq!(v.len(), len);
        assert!(v.present().eq(model.iter().map(|(&i, &p)| (i, p))));
        assert_eq!(v.room, v.chunks_from(0).map(|(_, c)| c.capacity()).sum::<usize>());
        assert_eq!(v.nodes, v.more.iter().filter(|n| !n.is_empty()).count());
        assert_eq!(v.groups, v.more.iter().flatten().filter(|g| !g.is_empty()).count());
    }

    /// A page every 8 GiB, up to the end of the address space: the table's size follows the pages, and no part of it is large.
    #[test]
    fn a_sparse_table_stays_small() {
        let mut v = PageVec::new();
        let n = 127 * 1024 / 8;
        for k in 1..=n {
            assert!(v.try_prepare(k * 8 * GIB - 1, k * 8 * GIB));
            v[k * 8 * GIB - 1] = k * 4096;
        }
        assert_eq!(v.count_present(), n);
        assert_eq!(v.get(n * 8 * GIB - 1), Some(&(n * 4096)));
        assert_eq!(v.get(n * 8 * GIB - 2), Some(&0));
        assert_eq!(v.get(n * 8 * GIB), None);
        assert!(v.bytes() < n * 12 * 1024, "{} bytes", v.bytes());
        assert!(v.head.capacity().max(v.more.capacity()).max(NODE) * core::mem::size_of::<Chunk>() <= 32 << 10);
        // One page at the end of 10 TiB: found, and taken out, without a look at every chunk before it.
        let mut one = PageVec::new();
        let end = 10 << 28;
        assert!(one.try_prepare(end - 1, end));
        one[end - 1] = 4096;
        assert!(one.bytes() < 64 << 10);
        assert!(one.scan_cost(0, end) < 100);
        assert_eq!(one.last_part(0, end, 2048), None);
        let mut got = Vec::new();
        assert_eq!(one.take_range(0, end, 2048, |i, p| got.push((i, p))), None);
        assert_eq!(got, [(end - 1, 4096)]);
    }

    /// Random calls against a map of the present slots, around the edges of the parts of the directory.
    #[test]
    fn agrees_with_a_map() {
        let mut x = 0x5eed_f00du64;
        let mut rnd = move |n: usize| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % n as u64) as usize };
        let edges = [0, CHUNK, FLAT * CHUNK, (FLAT + GROUP) * CHUNK, (FLAT + GROUP * NODE) * CHUNK, (FLAT + 2 * GROUP * NODE + 3 * GROUP) * CHUNK];
        for _ in 0..40 {
            let (mut v, mut model, mut len) = (PageVec::new(), BTreeMap::new(), 0usize);
            for _ in 0..60 {
                let mut at = (edges[rnd(edges.len())] + rnd(3 * CHUNK)).saturating_sub(CHUNK);
                if rnd(3) == 0 { at -= at % CHUNK; }
                match rnd(6) {
                    0 | 1 => {
                        let n = 1 + rnd(2 * CHUNK);
                        assert!(v.try_set_run(at, 4096, n));
                        for k in 0..n { model.insert(at + k, 4096 * (k + 1)); }
                        len = len.max(at + n);
                    }
                    2 => { v.resize(at, 0); model.split_off(&at); len = at; }
                    3 => {
                        let tail = v.try_split_off(at).unwrap();
                        let right: BTreeMap<_, _> = model.split_off(&at).into_iter().map(|(i, p)| (i - at, p)).collect();
                        check(&tail, &right, len.saturating_sub(at));
                        len = len.min(at);
                        check(&v, &model, len);
                        if rnd(2) == 0 { (v, model) = (tail, right); len = v.len(); }
                    }
                    4 => {
                        let (to, max) = (at + rnd(1 << 20), 1 + rnd(700));
                        let mut from = at;
                        if let Some(s) = v.last_part(at, to, max) { assert!(s > at && s < to && model.range(s..to).count() <= max); }
                        loop {
                            let mut n = 0;
                            let next = v.take_range(from, to, max, |i, p| { assert_eq!(model.remove(&i), Some(p)); n += 1; });
                            assert!(n <= max);
                            let Some(i) = next else { break };
                            assert!(i > from || n > 0);
                            from = i;
                        }
                        assert_eq!(model.range(at..to).count(), 0);
                    }
                    _ => { let c = v.clone(); check(&c, &model, len); assert!(c.present_from(at).eq(model.range(at..).map(|(&i, &p)| (i, p))));
                        let slots = c.chunks_from_slot(at).flat_map(|(b, s)| s.iter().enumerate().map(move |(j, &p)| (b + j, p)));
                        assert!(slots.filter(|&(i, p)| p != 0 && i >= at).eq(model.range(at..).map(|(&i, &p)| (i, p)))); }
                }
                check(&v, &model, len);
            }
            assert_eq!(v.into_chunks().flatten().filter(|&p| p != 0).count(), model.len());
        }
    }
}
