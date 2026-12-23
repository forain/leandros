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
//! The chunk directory is the only span-proportional part: 24 bytes per
//! 2 MiB of mapping (24 KiB for 2 GiB), sized by `resize`, which callers do
//! only up to the highest touched index.

extern crate alloc;
use alloc::vec::Vec;
use core::ops::{Index, IndexMut};

const CHUNK: usize = 512;
/// Passing over this many untouched chunks costs about as much as unmapping one page.
pub const EMPTY_PER_PAGE: usize = 32;

static ZERO: usize = 0;

#[derive(Default)]
pub struct PageVec {
    len: usize,
    /// `chunks[c][j]` is slot `c * CHUNK + j`; slots past a chunk's length
    /// (including every slot of an empty chunk) read as 0.
    chunks: Vec<Vec<usize>>,
    /// Slots the chunks have memory for, all together.
    room: usize,
}

impl Clone for PageVec {
    fn clone(&self) -> Self {
        let chunks = self.chunks.clone();
        let room = chunks.iter().map(|c| c.capacity()).sum();
        PageVec { len: self.len, chunks, room }
    }
}

impl PageVec {
    pub const fn new() -> Self { PageVec { len: 0, chunks: Vec::new(), room: 0 } }

    #[inline]
    pub fn len(&self) -> usize { self.len }

    /// Kernel memory this table takes, in bytes: the directory, which grows with the span, and the chunks.
    pub fn bytes(&self) -> usize {
        self.chunks.capacity() * core::mem::size_of::<Vec<usize>>() + self.room * core::mem::size_of::<usize>()
    }

    #[inline]
    pub fn is_empty(&self) -> bool { self.len == 0 }

    /// `Some(&frame)` for `i < len` (0 for a never-written slot), else `None`.
    #[inline]
    pub fn get(&self, i: usize) -> Option<&usize> {
        if i >= self.len { return None; }
        Some(self.chunks[i / CHUNK].get(i % CHUNK).unwrap_or(&ZERO))
    }

    /// Grow or shrink to `n` slots. Only `0` is a valid fill value — every
    /// caller pads with "not present" — and growing allocates no chunk.
    pub fn resize(&mut self, n: usize, fill: usize) {
        debug_assert!(fill == 0);
        let _ = fill;
        if n < self.len && n % CHUNK != 0 {
            // Drop the cut-off tail of the last kept chunk, so a later regrow
            // reads zeros there as a fresh Vec would.
            if let Some(c) = self.chunks.get_mut(n / CHUNK) {
                c.truncate(n % CHUNK);
            }
        }
        let want = (n + CHUNK - 1) / CHUNK;
        if want < self.chunks.len() { self.room -= self.chunks[want..].iter().map(|c| c.capacity()).sum::<usize>(); }
        self.chunks.resize_with(want, Vec::new);
        self.len = n;
    }

    /// Every slot in index order, absent ones as 0 — `Vec::iter` semantics.
    /// Walks the whole span; use [`present`](Self::present) to visit only
    /// faulted frames.
    /// Set `n` consecutive entries from `start` to `base`, `base + 4096`, ...
    /// (a freshly allocated physical run), growing the vector as needed.
    pub fn set_run(&mut self, start: usize, base: usize, n: usize) {
        if self.len < start + n { self.resize(start + n, 0); }
        let mut i = start;
        let end = start + n;
        while i < end {
            let ci = i / CHUNK;
            let j = i % CHUNK;
            let take = (CHUNK - j).min(end - i);
            let c = &mut self.chunks[ci];
            if c.len() < j + take {
                let had = c.capacity();
                c.resize(j + take, 0);
                self.room += c.capacity() - had;
            }
            for k in 0..take { c[j + k] = base + (i + k - start) * 4096; }
            i += take;
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &usize> + '_ {
        (0..self.len).map(move |i| self.get(i).unwrap_or(&ZERO))
    }

    /// `(index, frame)` of every non-zero slot, skipping empty chunks.
    pub fn present(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.chunks.iter().enumerate()
            .flat_map(|(ci, c)| c.iter().enumerate().map(move |(j, &p)| (ci * CHUNK + j, p)))
            .filter(|&(_, p)| p != 0)
    }

    /// Like [`present`](Self::present), starting at slot `start` (whole earlier
    /// chunks are skipped without being walked).
    pub fn present_from(&self, start: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.chunks.iter().enumerate().skip(start / CHUNK)
            .flat_map(|(ci, c)| c.iter().enumerate().map(move |(j, &p)| (ci * CHUNK + j, p)))
            .filter(move |&(i, p)| p != 0 && i >= start)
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
            let c = &mut self.chunks[base / CHUNK];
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
            let base = (stop - 1) / CHUNK * CHUNK;
            let c = &self.chunks[base / CHUNK];
            let lo = from.max(base) - base;
            n += c.get(lo..(stop - base).min(c.len())).map_or(0, |s| s.iter().filter(|&&p| p != 0).count());
            chunks += 1;
            if n > max || chunks > max.saturating_mul(EMPTY_PER_PAGE) { return Some(stop).filter(|&s| s < to.min(self.len)); }
            stop = base;
        }
        None
    }

    /// Cost of looking for the frames of `span` slots from slot `from`, in frames (see [`take_range`](Self::take_range)).
    pub fn scan_cost(&self, from: usize, span: usize) -> usize {
        self.len.saturating_sub(from).min(span) / (CHUNK * EMPTY_PER_PAGE)
    }

    /// The table's chunks, in order (each at most one page of frames).
    pub fn into_chunks(self) -> Vec<Vec<usize>> { self.chunks }

    /// Number of non-zero slots.
    pub fn count_present(&self) -> usize { self.present().count() }

    /// Fallible `resize`: growing reserves the chunk-header table with
    /// `try_reserve_exact` (a very large mapping needs a big contiguous
    /// table); `false` leaves the vector unchanged.
    pub fn try_resize(&mut self, n: usize) -> bool {
        if n > self.len {
            let want = (n + CHUNK - 1) / CHUNK;
            if want > self.chunks.len()
                && (crate::failinj::fail(crate::failinj::PAGEVEC) || self.chunks.try_reserve_exact(want - self.chunks.len()).is_err()) { return false; }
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
            let ci = i / CHUNK;
            let take = (CHUNK - i % CHUNK).min(hi - i);
            let need = i % CHUNK + take;
            let c = &mut self.chunks[ci];
            if c.len() < need {
                if c.capacity() < need {
                    let want = need.next_power_of_two().min(CHUNK);
                    let had = c.capacity();
                    if crate::failinj::fail(crate::failinj::PAGEVEC) || c.try_reserve_exact(want - c.len()).is_err() { return false; }
                    self.room += c.capacity() - had;
                }
                c.resize(need, 0);
            }
            i += take;
        }
        true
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
            for (k, c) in self.chunks.drain(first..).enumerate() { tail.room += c.capacity(); tail.chunks[k] = c; }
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

    /// `Vec::split_off`: keep `[0, at)`, return `[at, len)` re-based at 0.
    pub fn split_off(&mut self, at: usize) -> PageVec {
        if at >= self.len { return PageVec::new(); }
        let mut tail = PageVec::new();
        tail.resize(self.len - at, 0);
        if at % CHUNK == 0 {
            // Chunk-aligned: move whole chunks, no copying.
            let moved = self.chunks.split_off(at / CHUNK);
            for (k, c) in moved.into_iter().enumerate() { tail.room += c.capacity(); tail.chunks[k] = c; }
            self.room -= tail.room;
        } else {
            let moving: Vec<(usize, usize)> = self.present().filter(|&(i, _)| i >= at).collect();
            for (i, p) in moving { tail[i - at] = p; }
        }
        self.resize(at, 0);
        tail
    }
}

impl From<Vec<usize>> for PageVec {
    fn from(v: Vec<usize>) -> Self {
        let mut pv = PageVec::new();
        pv.resize(v.len(), 0);
        for (i, p) in v.into_iter().enumerate() {
            if p != 0 { pv[i] = p; }
        }
        pv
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
            self.chunks[ci][j..j + take].copy_from_slice(&v[done..done + take]);
            done += take;
        }
    }
}

impl IndexMut<usize> for PageVec {
    /// Grows the slot's chunk up to the slot on first write (Vec growth
    /// within a chunk, capped at CHUNK slots).
    fn index_mut(&mut self, i: usize) -> &mut usize {
        if i >= self.len { panic!("PageVec index {} out of range {}", i, self.len); }
        let c = &mut self.chunks[i / CHUNK];
        let j = i % CHUNK;
        if c.len() <= j {
            if c.capacity() <= j {
                let want = (j + 1).next_power_of_two().min(CHUNK);
                let had = c.capacity();
                c.reserve_exact(want - c.len());
                self.room += c.capacity() - had;
            }
            c.resize(j + 1, 0);
        }
        &mut c[j]
    }
}
