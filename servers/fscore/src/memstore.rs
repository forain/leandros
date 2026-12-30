//! [`MemStore`]: a heap page cache with the semantics of `mm::pagecache` (FILLING placeholders,
//! stale fills, pins, dirty sequence numbers, truncate), for host tests and as the executable spec
//! of what [`PageStore`] implementations must do.
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use spin::Mutex;

use crate::filemap::*;

#[derive(Clone, Copy)]
struct P { phys: usize, token: u32, filling: bool, stale: bool, dirty: bool, seq: u16 }
struct F { dirty_epoch: u64, size: Option<u64>, pages: BTreeMap<u64, P>, ra_next: u64, ra_win: usize }
struct Inner {
    files: BTreeMap<u64, F>,
    used: Vec<bool>,
    refs: BTreeMap<usize, u32>,
    next_token: u32,
    epoch: u64,
    /// One counter for all files (a refusal only costs a retry).
    shrinks: u32,
}

pub struct MemStore {
    #[allow(dead_code)]
    arena: Vec<u8>,
    base: usize,
    inner: Mutex<Inner>,
    pub dirty_limit: core::sync::atomic::AtomicUsize,
    /// Fault injection: the source of a copy is bad from its middle on, also for the next try of that copy or of its rest.
    pub fail_copy_from: core::sync::atomic::AtomicBool,
    /// Where it is bad (0: not yet known).
    bad_src: core::sync::atomic::AtomicUsize,
    /// Pins count as cheap and `read_copy` works, as in the kernel's store.
    pub cheap_pins: core::sync::atomic::AtomicBool,
    /// Fault injection: the destination of a read is absent: `copy_to_nofault` copies half and reports up to 63 bytes too many.
    pub absent_dst: core::sync::atomic::AtomicBool,
    /// Fault injection: the address of one absent page of the reader, which `copy_to` brings in (0: none).
    pub absent_page: core::sync::atomic::AtomicUsize,
    /// Bytes that went to a reader through `copy_to`, not from pinned pages.
    pub bounced: core::sync::atomic::AtomicUsize,
    /// Fault injection: the source of a write is absent: `copy_from_nofault` does as `copy_to_nofault` with `absent_dst`.
    pub absent_src: core::sync::atomic::AtomicBool,
    /// Fault injection: the next `copy_from` outside `critical` finds the cache emptied (0 = off, else the key whose pages go).
    pub drop_in_copy_from: core::sync::atomic::AtomicU64,
    /// Fault injection: the destination of a read is no memory at all: `copy_to` copies nothing.
    pub fail_copy_to: core::sync::atomic::AtomicBool,
    /// Fault injection: the reader is killed where `copy_to` sleeps (a panic: nothing after it runs).
    pub kill_in_copy_to: core::sync::atomic::AtomicBool,
    /// Fault injection: the writer is killed at the n-th `copy_from` (a panic; 0: never). In a `critical` section a kill waits,
    /// so the calls there do not count.
    pub kill_in_copy_from: core::sync::atomic::AtomicUsize,
    /// Writes to cached pages copy under the store's lock (`write_from`), as in the kernel's store with `fscore.onecopy=2`.
    pub locked_writes: core::sync::atomic::AtomicBool,
    /// Fault injection: the next `pin_run` that finds pages is followed by a truncate to this size (`u64::MAX`: none).
    pub truncate_at_pin: core::sync::atomic::AtomicU64,
    /// What `mapped_writable` answers.
    /// `settle_faults` dirties this page (key, page): a store that had its permission before the mount went read-only.
    pub late_store: Mutex<Option<(u64, u64)>>,
    pub mapped_rw: core::sync::atomic::AtomicBool,
    /// Fault injection: a fatal signal is pending.
    pub fatal: core::sync::atomic::AtomicBool,
    /// Open `critical` sections.
    pub critical: core::sync::atomic::AtomicIsize,
    /// Fake clock: `wait` advances it by `tick_ns` (0, the default: no clock).
    pub tick_ns: core::sync::atomic::AtomicU64,
    now: core::sync::atomic::AtomicU64,
    /// Fake shortage: no room before this time of the clock (0: none); the OOM policy lets the writer go on, and `oom_hope` changes
    /// each time `hope_ns` have passed (0: never).
    pub room_at: core::sync::atomic::AtomicU64,
    pub hope_ns: core::sync::atomic::AtomicU64,
    /// Test knob: `take_dirty_from` cannot tell (a module on an old kernel).
    pub scan_refused: core::sync::atomic::AtomicBool,
    /// Test knob: a written page is published first and dirty after that (a module on an old kernel); `after_fill` runs in between.
    pub split_dirty: core::sync::atomic::AtomicBool,
    /// Test hook: runs once when the next fill has ended (its page is published, or given up), before the caller goes on.
    pub after_fill: Mutex<Option<alloc::boxed::Box<dyn FnOnce() + Send>>>,
    /// Test hooks by file, the last one first: each runs once between a `still_dirty` of that file that says yes and its caller.
    pub after_live: Mutex<Vec<(u64, alloc::boxed::Box<dyn FnOnce() + Send>)>>,
    pub stat_fills: core::sync::atomic::AtomicUsize,
    /// Calls of `file_size`.
    pub stat_sizes: core::sync::atomic::AtomicUsize,
    /// Bytes cleaned out of the CPU's caches.
    pub stat_flushed: core::sync::atomic::AtomicUsize,
    /// Calls of `make_room`, each of which may scan the whole cache in the kernel.
    pub stat_rooms: core::sync::atomic::AtomicUsize,
    pub stat_fill_pages: core::sync::atomic::AtomicUsize,
}

impl MemStore {
    /// `fail_copy_from`: the bytes of `src` before the bad address. A copy that does not reach it gets a new one.
    fn until_bad(&self, src: *const u8, len: usize) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        let (src, bad) = (src as usize, self.bad_src.load(Relaxed));
        if (src..src + len).contains(&bad) { return bad - src; }
        self.bad_src.store(src + len / 2, Relaxed);
        len / 2
    }
    /// A store with `pages` frames (a fill past that is `NoRoom`: served uncached).
    pub fn new(pages: usize) -> MemStore {
        let arena = alloc::vec![0u8; (pages + 1) * PG];
        let base = (arena.as_ptr() as usize + PG - 1) & !(PG - 1);
        MemStore { arena, base, inner: Mutex::new(Inner { files: BTreeMap::new(), used: alloc::vec![false; pages],
            refs: BTreeMap::new(), next_token: 1, epoch: 0, shrinks: 0 }), dirty_limit: core::sync::atomic::AtomicUsize::new(usize::MAX),
            fail_copy_from: Default::default(), cheap_pins: Default::default(), absent_dst: Default::default(), absent_page: Default::default(), bounced: Default::default(), absent_src: Default::default(), bad_src: Default::default(), drop_in_copy_from: Default::default(), fail_copy_to: Default::default(), kill_in_copy_to: Default::default(), kill_in_copy_from: Default::default(), locked_writes: Default::default(),
            truncate_at_pin: core::sync::atomic::AtomicU64::new(u64::MAX), late_store: Mutex::new(None), mapped_rw: Default::default(), fatal: Default::default(), critical: Default::default(), tick_ns: Default::default(), now: Default::default(), room_at: Default::default(), hope_ns: Default::default(), scan_refused: Default::default(), split_dirty: Default::default(), after_fill: Mutex::new(None), after_live: Mutex::new(Vec::new()), stat_fills: Default::default(), stat_flushed: Default::default(), stat_sizes: Default::default(), stat_rooms: Default::default(), stat_fill_pages: Default::default() }
    }
    /// `end_fill` (0: pages published) and `end_fill_dirty` (1: pages from the first on published dirty) under one lock.
    fn publish(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize, dirty: bool) -> (usize, usize) {
        use core::sync::atomic::Ordering::Relaxed;
        let mut g = self.inner.lock();
        let epoch = g.epoch;
        let mut freed = Vec::new();
        let (mut published, mut dirtied) = (0usize, 0usize);
        for (i, &ph) in frames.iter().enumerate() {
            let k = pg + i as u64;
            let ours = g.files.get(&key).and_then(|f| f.pages.get(&k)).map_or(false, |p| p.filling && p.token == token);
            if !ours { freed.push(ph); continue; }
            let f = g.files.get_mut(&key).unwrap();
            let clean = !f.pages.values().any(|p| p.dirty);
            let p = f.pages.get_mut(&k).unwrap();
            if p.stale || i * PG >= valid { f.pages.remove(&k); freed.push(ph); continue; }
            p.phys = ph; p.filling = false; published += 1;
            if dirty && dirtied == i {
                p.seq = p.seq.wrapping_add(1);
                p.dirty = true;
                dirtied += 1;
                if clean { f.dirty_epoch = epoch; }
            }
        }
        self.free_pages_of(&mut g, freed);
        self.stat_fills.fetch_add(1, Relaxed);
        self.stat_fill_pages.fetch_add(published, Relaxed);
        (published, dirtied)
    }
    fn run_after_fill(&self) {
        let hook = self.after_fill.lock().take();
        if let Some(f) = hook { f(); }
    }
    fn idx(&self, phys: usize) -> usize { (phys - self.base) / PG }
    /// The first dirty page of `key` from page `from` on (`mm::pagecache::first_dirty`).
    pub fn first_dirty(&self, key: u64, from: u64) -> Option<u64> {
        self.inner.lock().files.get(&key)?.pages.range(from..).find(|(_, p)| p.dirty).map(|(pg, _)| *pg)
    }
    fn unref(&self, g: &mut Inner, phys: usize) {
        let c = g.refs.get_mut(&phys).expect("unref of a free frame");
        *c -= 1;
        if *c == 0 { g.refs.remove(&phys); let i = self.idx(phys); g.used[i] = false; }
    }
    fn free_pages_of(&self, g: &mut Inner, v: Vec<usize>) { for p in v { self.unref(g, p); } }
    /// Frames in use (cache + pins + fills): leak check for tests.
    pub fn frames_in_use(&self) -> usize { self.inner.lock().used.iter().filter(|&&u| u).count() }
    /// Cached (published) pages of `key`.
    pub fn cached_of(&self, key: u64) -> usize {
        self.inner.lock().files.get(&key).map_or(0, |f| f.pages.values().filter(|p| !p.filling).count())
    }
    pub fn is_cached(&self, key: u64, pg: u64) -> bool {
        self.inner.lock().files.get(&key).map_or(false, |f| f.pages.get(&pg).map_or(false, |p| !p.filling))
    }
    pub fn dirty_of(&self, key: u64) -> usize {
        self.inner.lock().files.get(&key).map_or(0, |f| f.pages.values().filter(|p| p.dirty).count())
    }
}

impl PageStore for MemStore {
    fn flush(&self, _: *mut u8, len: usize) { self.stat_flushed.fetch_add(len, core::sync::atomic::Ordering::Relaxed); }
    fn file_size(&self, key: u64) -> Option<u64> { self.stat_sizes.fetch_add(1, core::sync::atomic::Ordering::Relaxed); self.inner.lock().files.get(&key).and_then(|f| f.size) }
    fn set_size(&self, key: u64, size: u64) {
        let mut g = self.inner.lock();
        let f = g.files.entry(key).or_insert(F { dirty_epoch: 0, size: None, pages: BTreeMap::new(), ra_next: u64::MAX, ra_win: 0 });
        f.size = Some(size);
    }
    fn note_size(&self, key: u64, size: u64) {
        if let Some(f) = self.inner.lock().files.get_mut(&key) { if f.size.is_some() { f.size = Some(size); } }
    }
    fn shrink_seq(&self, _key: u64) -> u32 { self.inner.lock().shrinks }
    fn set_size_if(&self, key: u64, size: u64, seq: u32) -> bool {
        let mut g = self.inner.lock();
        if g.shrinks != seq { return false; }
        let f = g.files.entry(key).or_insert(F { dirty_epoch: 0, size: None, pages: BTreeMap::new(), ra_next: u64::MAX, ra_win: 0 });
        f.size = Some(f.size.map_or(size, |s| s.max(size)));
        true
    }
    fn note_grown_if(&self, key: u64, size: u64, seq: u32) -> bool {
        let mut g = self.inner.lock();
        if g.shrinks != seq { return false; }
        if let Some(f) = g.files.get_mut(&key) { f.size = f.size.map(|s| s.max(size)); }
        true
    }
    fn pin_run(&self, key: u64, pg: u64, out: &mut [usize]) -> Run {
        let mut g = self.inner.lock();
        let Some(f) = g.files.get(&key) else { return Run::Miss };
        let mut n = 0usize;
        let mut first_filling = false;
        for (&k, p) in f.pages.range(pg..) {
            if k != pg + n as u64 || n == out.len() { break; }
            if n == 0 { first_filling = p.filling; }
            if p.filling { break; }
            out[n] = p.phys;
            n += 1;
        }
        if n == 0 { return if first_filling { Run::Busy } else { Run::Miss }; }
        for &ph in &out[..n] { *g.refs.get_mut(&ph).unwrap() += 1; }
        drop(g);
        let to = self.truncate_at_pin.swap(u64::MAX, core::sync::atomic::Ordering::Relaxed);
        if to != u64::MAX { self.truncate(key, to); }
        Run::Hit(n)
    }
    fn pins_cheap(&self) -> bool { self.cheap_pins.load(core::sync::atomic::Ordering::Relaxed) }
    fn read_copy(&self, key: u64, pos: u64, out: &mut [u8]) -> Option<usize> {
        if !self.pins_cheap() { return None; }
        let g = self.inner.lock();
        let Some(f) = g.files.get(&key) else { return Some(0) };
        let mut done = 0;
        while done < out.len() {
            let at = pos + done as u64;
            let Some(p) = f.pages.get(&(at / PAGE)).filter(|p| !p.filling) else { break };
            let off = (at % PAGE) as usize;
            let n = (PG - off).min(out.len() - done);
            unsafe { core::ptr::copy_nonoverlapping((p.phys + off) as *const u8, out[done..].as_mut_ptr(), n); }
            done += n;
        }
        Some(done)
    }
    fn unpin(&self, frames: &[usize]) { let mut g = self.inner.lock(); for &p in frames { self.unref(&mut g, p); } }
    fn page_ptr(&self, phys: usize) -> *mut u8 { phys as *mut u8 }
    fn ra_window(&self, key: u64, pg: u64, req: usize, max: usize) -> usize {
        let mut g = self.inner.lock();
        let Some(f) = g.files.get_mut(&key) else { return req.max(1) };
        let win = if pg == f.ra_next { (f.ra_win * 2).max(16) } else { 16 }.min(max.max(1));
        f.ra_win = win;
        let n = req.max(win).min(max.max(req)).max(1);
        f.ra_next = pg + n as u64;
        n
    }
    fn make_room(&self, _n: usize, _over: bool) -> bool {
        self.stat_rooms.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        self.now_ns() >= self.room_at.load(core::sync::atomic::Ordering::Relaxed)
    }
    fn begin_fill(&self, key: u64, pg: u64, want: usize) -> Option<(u32, usize)> {
        let mut g = self.inner.lock();
        let token = g.next_token; g.next_token += 1;
        let f = g.files.get_mut(&key)?;
        let size = f.size?;
        if size == 0 { return None; }
        let last = (size - 1) / PAGE;
        let mut n = 0usize;
        while n < want && pg + n as u64 <= last && !f.pages.contains_key(&(pg + n as u64)) {
            f.pages.insert(pg + n as u64, P { phys: 0, token, filling: true, stale: false, dirty: false, seq: 0 });
            n += 1;
        }
        if n == 0 { None } else { Some((token, n)) }
    }
    fn alloc_run(&self, n: usize) -> (usize, usize) {
        let mut g = self.inner.lock();
        let mut want = n;
        while want > 0 {
            let total = g.used.len();
            let mut i = 0;
            while i + want <= total {
                if g.used[i..i + want].iter().all(|u| !u) {
                    for k in i..i + want { g.used[k] = true; let ph = self.base + k * PG; g.refs.insert(ph, 1); }
                    return (self.base + i * PG, want);
                }
                i += 1;
            }
            want /= 2;
        }
        (0, 0)
    }
    fn free_run(&self, base: usize, n: usize) {
        let mut g = self.inner.lock();
        for i in 0..n { self.unref(&mut g, base + i * PG); }
    }
    fn end_fill(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize {
        self.publish(key, token, pg, frames, valid, false).0
    }
    fn end_fill_dirty(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize {
        if !self.split_dirty.load(core::sync::atomic::Ordering::Relaxed) { return self.publish(key, token, pg, frames, valid, true).1; }
        self.end_fill(key, token, pg, frames, valid);
        self.run_after_fill();
        self.dirty_run(key, pg, frames.len(), token)
    }
    fn abort_fill(&self, key: u64, token: u32, pg: u64, n: usize) {
        let mut g = self.inner.lock();
        if let Some(f) = g.files.get_mut(&key) {
            for i in 0..n as u64 {
                if f.pages.get(&(pg + i)).map_or(false, |p| p.filling && p.token == token) { f.pages.remove(&(pg + i)); }
            }
        }
    }
    fn truncate(&self, key: u64, size: u64) {
        let mut g = self.inner.lock();
        g.shrinks += 1;
        let mut gone = Vec::new();
        if let Some(f) = g.files.get_mut(&key) {
            if f.size.is_some() { f.size = Some(size); }
            let first_gone = (size + PAGE - 1) / PAGE;
            let doomed: Vec<u64> = f.pages.range(first_gone..).map(|(k, _)| *k).collect();
            for k in doomed {
                let p = f.pages[&k];
                if p.filling { f.pages.get_mut(&k).unwrap().stale = true; continue; }
                f.pages.remove(&k);
                gone.push(p.phys);
            }
            let off = (size % PAGE) as usize;
            if off != 0 {
                if let Some(p) = f.pages.get_mut(&(size / PAGE)) {
                    if p.filling { p.stale = true; }
                    else { unsafe { core::ptr::write_bytes((p.phys + off) as *mut u8, 0, PG - off); } }
                }
            }
        }
        self.free_pages_of(&mut g, gone);
    }
    fn extend(&self, key: u64, from: u64, upto: u64) {
        if upto <= from || from % PAGE == 0 { return; }
        let pg = from / PAGE;
        let off = (from % PAGE) as usize;
        let end = ((upto - pg * PAGE) as usize).min(PG);
        let mut g = self.inner.lock();
        if let Some(p) = g.files.get_mut(&key).and_then(|f| f.pages.get_mut(&pg)) {
            if p.filling { p.stale = true; return; }
            if end > off { unsafe { core::ptr::write_bytes((p.phys + off) as *mut u8, 0, end - off); } }
        }
    }
    fn update_cached(&self, key: u64, pos: u64, src: &[u8]) {
        let mut g = self.inner.lock();
        let Some(f) = g.files.get_mut(&key) else { return };
        let end = pos + src.len() as u64;
        for (&pg, p) in f.pages.range_mut(pos / PAGE..=(end - 1) / PAGE) {
            if p.filling { p.stale = true; continue; }
            let ps = pg * PAGE;
            let lo = pos.max(ps); let hi = end.min(ps + PAGE);
            unsafe { core::ptr::copy_nonoverlapping(src.as_ptr().add((lo - pos) as usize), (p.phys + (lo - ps) as usize) as *mut u8, (hi - lo) as usize); }
        }
    }
    fn dirty_filled(&self, key: u64, pg: u64, token: u32) -> Option<bool> { Some(self.dirty_run(key, pg, 1, token) == 1) }
    fn dirty_run(&self, key: u64, pg: u64, n: usize, token: u32) -> usize {
        for i in 0..n {
            let ph = match self.inner.lock().files.get(&key).and_then(|f| f.pages.get(&(pg + i as u64))) { Some(p) if !p.filling && p.token == token => p.phys, _ => return i };
            if !self.mark_dirty(key, pg + i as u64, ph) { return i; }
        }
        n
    }
    fn mark_dirty(&self, key: u64, pg: u64, phys: usize) -> bool {
        let mut g = self.inner.lock();
        let epoch = g.epoch;
        let Some(f) = g.files.get_mut(&key) else { return false };
        if !f.pages.get(&pg).map_or(false, |p| !p.filling && p.phys == phys) { return false; }
        if !f.pages.values().any(|p| p.dirty) { f.dirty_epoch = epoch; }
        let p = f.pages.get_mut(&pg).unwrap();
        p.seq = p.seq.wrapping_add(1);
        p.dirty = true;
        true
    }
    fn write_pinned(&self) -> bool { !self.locked_writes.load(core::sync::atomic::Ordering::Relaxed) }
    fn write_from(&self, key: u64, pg: u64, poff: usize, src: *const u8, len: usize) -> Option<Option<usize>> {
        if self.write_pinned() { return None; }
        let mut g = self.inner.lock();
        let epoch = g.epoch;
        let Some(f) = g.files.get_mut(&key) else { return Some(None) };
        let clean = !f.pages.values().any(|p| p.dirty);
        let Some(p) = f.pages.get_mut(&pg).filter(|p| !p.filling) else { return Some(None) };
        // SAFETY: the frame is the cache's while the lock is held.
        let n = len - self.copy_from_nofault(unsafe { (p.phys as *mut u8).add(poff) }, src, len).min(len);
        p.seq = p.seq.wrapping_add(1);
        p.dirty = true;
        if clean { f.dirty_epoch = epoch; }
        Some(Some(n))
    }
    fn take_dirty(&self, lo: u64, hi: u64, mapped: bool, max: usize, out: &mut Vec<WbPage>) {
        let mut g = self.inner.lock();
        let mut pins = Vec::new();
        let g = &mut *g;
        for (&key, f) in g.files.range(lo..=hi) {
            for (&pg, p) in f.pages.iter() {
                if out.len() >= max { break; }
                if p.filling || !p.dirty { continue; }
                let held = g.refs[&p.phys] > 1;
                if held && !mapped { continue; }
                out.push(WbPage { key, pgoff: pg, phys: p.phys, seq: p.seq, mapped: false });
                pins.push(p.phys);
            }
        }
        for ph in pins { *g.refs.get_mut(&ph).unwrap() += 1; }
    }
    fn wb_epoch(&self) -> u64 { let mut g = self.inner.lock(); g.epoch += 1; g.epoch }
    fn take_dirty_from(&self, s: &WbScan, out: &mut [WbPage]) -> Option<usize> {
        if self.scan_refused.load(core::sync::atomic::Ordering::Relaxed) { return None; }
        let mut g = self.inner.lock();
        let g = &mut *g;
        let mut n = 0;
        'files: for (&key, f) in g.files.range(s.key..=s.hi) {
            if f.dirty_epoch >= s.epoch { continue; }
            for (&pg, p) in f.pages.iter() {
                if n == out.len() { break 'files; }
                if key == s.key && (pg < s.pgoff || pg >= s.end) { continue; }
                let r = g.refs.get_mut(&p.phys);
                if p.filling || !p.dirty { continue; }
                let r = r.unwrap();
                if *r > 1 && !s.mapped { continue; }
                *r += 1;
                out[n] = WbPage { key, pgoff: pg, phys: p.phys, seq: p.seq, mapped: false };
                n += 1;
            }
        }
        Some(n)
    }
    fn still_dirty(&self, key: u64, pg: u64, phys: usize) -> bool {
        let yes = self.inner.lock().files.get(&key).and_then(|f| f.pages.get(&pg)).map_or(false, |p| !p.filling && p.phys == phys && p.dirty);
        let hook = if yes { let mut h = self.after_live.lock(); h.iter().rposition(|h| h.0 == key).map(|i| h.remove(i)) } else { None };
        if let Some((_, f)) = hook { f(); }
        yes
    }
    fn writeback_done(&self, d: &WbPage, ok: bool) {
        let mut g = self.inner.lock();
        if let Some(p) = g.files.get_mut(&d.key).and_then(|f| f.pages.get_mut(&d.pgoff)) {
            if ok && p.phys == d.phys && p.dirty && p.seq == d.seq { p.dirty = false; }
        }
        self.unref(&mut g, d.phys);
    }
    fn dirty_pages(&self) -> usize {
        self.inner.lock().files.values().map(|f| f.pages.values().filter(|p| p.dirty).count()).sum()
    }
    fn dirty_in(&self, lo: u64, hi: u64) -> usize {
        self.inner.lock().files.range(lo..=hi).map(|(_, f)| f.pages.values().filter(|p| p.dirty).count()).sum()
    }
    fn invalidate_range(&self, key: u64, first: u64, last: u64) {
        let mut g = self.inner.lock();
        let mut gone = Vec::new();
        if let Some(f) = g.files.get_mut(&key) {
            let doomed: Vec<u64> = f.pages.range(first..=last).map(|(k, _)| *k).collect();
            for k in doomed {
                let p = f.pages[&k];
                if p.filling { f.pages.get_mut(&k).unwrap().stale = true; continue; }
                f.pages.remove(&k);
                gone.push(p.phys);
            }
        }
        self.free_pages_of(&mut g, gone);
    }
    fn invalidate_clean_range(&self, key: u64, first: u64, last: u64) {
        let mut g = self.inner.lock();
        let mut gone = Vec::new();
        if let Some(f) = g.files.get_mut(&key) {
            f.pages.retain(|&k, p| {
                if k < first || k > last || p.dirty { return true; }
                if p.filling { p.stale = true; return true; }
                gone.push(p.phys);
                false
            });
        }
        self.free_pages_of(&mut g, gone);
    }
    fn settle_faults(&self) {
        let Some((key, pg)) = self.late_store.lock().take() else { return };
        let mut f = [0usize; 1];
        self.pin_run(key, pg, &mut f);
        assert!(self.mark_dirty(key, pg, f[0]));
        self.unpin(&f);
    }
    fn mapped_writable(&self, _: u64, _: u64) -> bool { self.mapped_rw.load(core::sync::atomic::Ordering::Relaxed) }
    fn dirty_limit(&self) -> usize { self.dirty_limit.load(core::sync::atomic::Ordering::Relaxed) }
    fn drop_file(&self, key: u64) {
        let mut g = self.inner.lock();
        g.shrinks += 1;
        let Some(f) = g.files.remove(&key) else { return };
        let v: Vec<usize> = f.pages.values().filter(|p| !p.filling).map(|p| p.phys).collect();
        // Fills in flight must not publish into a recreated entry: they find no placeholder and free.
        self.free_pages_of(&mut g, v);
    }
    fn wait(&self) { core::hint::spin_loop(); self.now.fetch_add(self.tick_ns.load(core::sync::atomic::Ordering::Relaxed), core::sync::atomic::Ordering::Relaxed); }
    fn now_ns(&self) -> u64 { self.now.load(core::sync::atomic::Ordering::Relaxed) }
    fn oom_stall(&self) -> bool { self.room_at.load(core::sync::atomic::Ordering::Relaxed) != 0 }
    fn oom_hope(&self) -> usize { self.now_ns().checked_div(self.hope_ns.load(core::sync::atomic::Ordering::Relaxed)).unwrap_or(0) as usize }
    fn critical(&self, enter: bool) {
        self.critical.fetch_add(if enter { 1 } else { -1 }, core::sync::atomic::Ordering::SeqCst);
        if !enter { self.run_after_fill(); }
    }
    fn fatal(&self) -> bool { self.fatal.load(core::sync::atomic::Ordering::Relaxed) }
    fn copy_to(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        if self.kill_in_copy_to.load(Relaxed) { panic!("the reader is killed"); }
        if self.fail_copy_to.load(Relaxed) { return len; }
        self.bounced.fetch_add(len, Relaxed);
        let absent = self.absent_page.load(Relaxed);
        if absent < dst as usize + len && absent + 4096 > dst as usize { self.absent_page.store(0, Relaxed); }
        unsafe { core::ptr::copy_nonoverlapping(src, dst, len); } 0
    }
    fn copy_to_nofault(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        let n = if self.fail_copy_to.load(Relaxed) { 0 } else if self.absent_dst.load(Relaxed) { len / 2 } else { len };
        let absent = self.absent_page.load(Relaxed);
        let n = if absent < dst as usize + n && absent + 4096 > dst as usize { absent.saturating_sub(dst as usize) } else { n };
        unsafe { core::ptr::copy_nonoverlapping(src, dst, n); }
        if n < len { len - n + 63 } else { 0 }
    }
    fn copy_from_nofault(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        let absent = self.absent_src.load(Relaxed);
        let n = if self.fail_copy_from.load(Relaxed) { self.until_bad(src, len) } else if absent { len / 2 } else { len };
        unsafe { core::ptr::copy_nonoverlapping(src, dst, n); }
        if n < len && absent { len - n + 63 } else { len - n }
    }
    fn copy_from(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        if self.critical.load(Relaxed) == 0 {
            let n = self.kill_in_copy_from.load(Relaxed);
            if n != 0 { self.kill_in_copy_from.store(n - 1, Relaxed); }
            if n == 1 { panic!("the writer is killed"); }
            let key = self.drop_in_copy_from.swap(0, Relaxed);
            if key != 0 { let size = self.file_size(key).unwrap_or(0); self.truncate(key, 0); self.set_size(key, size); }
        }
        if self.fail_copy_from.load(Relaxed) {
            let h = self.until_bad(src, len);
            unsafe { core::ptr::copy_nonoverlapping(src, dst, h); }
            return len - h;
        }
        unsafe { core::ptr::copy_nonoverlapping(src, dst, len); } 0
    }
}
