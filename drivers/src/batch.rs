//! Block-layer write plug: queue contiguous writes, merge them into segmented requests, submit
//! them with one `submit_batch`. Registry-independent core (`blkdev::Batch` wraps it with the
//! partition offset, read-only/fence checks and accounting); host-tested in `drivers/flush-tests`.
//!
//! Ordering invariants (the durability contract, every one pinned by a host test):
//!
//! 1. A batch never spans a flush: `finish` returns only after every queued write COMPLETED, so a
//!    `flush` issued afterwards covers all of them (`BlockDevice::flush` contract).
//! 2. Only plain writes are accepted. FUA/PREFLUSH writes are never batched, merged or reordered:
//!    callers `finish` first and issue them alone (the type has no flags parameter).
//! 3. A device without a volatile write cache, or one that does not really queue, runs serially:
//!    each write completes before the next is issued (today's order, which is an ordering
//!    guarantee on a VWC=0 device).
//! 4. Writes inside one batch are unordered; therefore two writes whose sector ranges overlap are
//!    never in one batch (the later one forces a `finish` first), so content is deterministic.
//! 5. Merging joins only exactly adjacent ranges, in LBA order, and never beyond the device's
//!    advertised `max_transfer`, so a merged request is one command-sized unit of failure. A
//!    single write larger than `max_transfer` is passed through unmerged and split by the driver.
//! 6. A failed merged request fails EVERY originating write (error fan-out); no write is
//!    reported done that did not complete.
//! 7. The batch is bounded (`MAX_BATCH_BYTES` / `MAX_BATCH_REQS`): at the bound it auto-finishes
//!    first, so the memory and the lock-hold time stay bounded.
//! 8. `Drop` without `finish` still submits (a queued write is never lost) but is a caller bug: it
//!    is counted (`DROPPED_UNFINISHED`), and a failure it hides is counted (`DROPPED_ERRORS`).
//!    Callers must call `finish` and check it before any flush/commit that depends on the writes.

use crate::blockdev::{BlkBuf, BlkErr, BlkReq, DevRef};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// Batches dropped without `finish` (a safety net, a caller bug).
pub static DROPPED_UNFINISHED: AtomicU64 = AtomicU64::new(0);
/// Writes that failed while a batch was dropped without `finish`: nobody saw the error.
pub static DROPPED_ERRORS: AtomicU64 = AtomicU64::new(0);

pub const MAX_BATCH_REQS: usize = 1024;
pub const MAX_BATCH_BYTES: usize = 16 << 20;

/// One merged request: `segs` are in ascending LBA order and exactly adjacent.
pub struct Merged<S> {
    pub lba: u64,
    pub nsec: u64,
    /// `(origin index, sectors, segment)`.
    pub segs: Vec<(usize, u64, S)>,
}

/// Outcome of [`Merger::add`].
#[derive(Debug, PartialEq, Eq)]
pub enum Add {
    /// Queued as a new request.
    New,
    /// Merged into an existing request.
    Merged,
    /// Filled the gap between two queued requests and joined them (two requests absorbed).
    Bridged,
    /// Overlaps a queued range, or a bound was hit: the caller must `take` and submit first.
    Full,
}

/// Room for `n` more in `v`. False: no memory (or `nomem`, the tests' failure injection, says so).
fn room<T>(v: &mut Vec<T>, n: usize, nomem: fn() -> bool) -> bool {
    v.capacity() - v.len() >= n || (!nomem() && v.try_reserve(n).is_ok())
}

/// Requests per `submit_batch` when there is no memory for the tables of a longer one (each then fits one page). Bytes do not
/// matter: a driver that splits requests into commands must not need memory for that (NVMe: `exec_reqs`).
const SHORT_SUBMIT: usize = 32;

/// Pure merge planner. It never needs memory it cannot do without: a table that cannot grow answers `Full` (submit
/// and start over) or keeps a write as a request of its own.
pub struct Merger<S> {
    pub reqs: Vec<Merged<S>>,
    max_sectors: u64,
    bytes: usize,
    ss: usize,
    limit_bytes: usize,
    limit_reqs: usize,
    /// Asked whenever a table must grow; true = pretend there is no memory.
    pub nomem: fn() -> bool,
}

impl<S> Merger<S> {
    /// `max_bytes`: the largest merged request; `ss`: sector size.
    pub fn new(ss: usize, max_bytes: usize, limit_bytes: usize, limit_reqs: usize) -> Self {
        Self { reqs: Vec::new(), max_sectors: (max_bytes / ss).max(1) as u64, bytes: 0, ss, limit_bytes, limit_reqs, nomem: || false }
    }
    pub fn is_empty(&self) -> bool { self.reqs.is_empty() }
    /// Queue `nsec` sectors at `lba` for origin `origin`.
    pub fn add(&mut self, lba: u64, nsec: u64, origin: usize, seg: S) -> Add {
        let end = lba.saturating_add(nsec);
        let nb = nsec as usize * self.ss;
        if self.bytes + nb > self.limit_bytes && !self.reqs.is_empty() { return Add::Full; }
        let mut back: Option<usize> = None;
        let mut front: Option<usize> = None;
        for (i, r) in self.reqs.iter().enumerate() {
            let rend = r.lba + r.nsec;
            if lba < rend && r.lba < end { return Add::Full; }
            if rend == lba && r.nsec + nsec <= self.max_sectors { back = Some(i); }
            if end == r.lba && r.nsec + nsec <= self.max_sectors { front = Some(i); }
        }
        // The new write exactly fills the gap between two queued requests: join all three.
        if let (Some(i), Some(j)) = (back, front) {
            let more = self.reqs[j].segs.len() + 1;
            if i != j && self.reqs[i].nsec + nsec + self.reqs[j].nsec <= self.max_sectors
                && room(&mut self.reqs[i].segs, more, self.nomem) {
                let mut tail = self.reqs.remove(j);
                let i = if j < i { i - 1 } else { i };
                let r = &mut self.reqs[i];
                r.nsec += nsec + tail.nsec;
                r.segs.push((origin, nsec, seg));
                r.segs.append(&mut tail.segs);
                self.bytes += nb;
                return Add::Bridged;
            }
        }
        if let Some(i) = back.filter(|&i| room(&mut self.reqs[i].segs, 1, self.nomem)) {
            let r = &mut self.reqs[i];
            r.nsec += nsec;
            r.segs.push((origin, nsec, seg));
            self.bytes += nb;
            return Add::Merged;
        }
        if let Some(i) = front.filter(|&i| room(&mut self.reqs[i].segs, 1, self.nomem)) {
            let r = &mut self.reqs[i];
            r.lba = lba;
            r.nsec += nsec;
            r.segs.insert(0, (origin, nsec, seg));
            self.bytes += nb;
            return Add::Merged;
        }
        if self.reqs.len() >= self.limit_reqs { return Add::Full; }
        if !self.reqs.is_empty() && !room(&mut self.reqs, 1, self.nomem) { return Add::Full; }
        self.reqs.push(Merged { lba, nsec, segs: alloc::vec![(origin, nsec, seg)] });
        self.bytes += nb;
        Add::New
    }
    /// Drain the queued requests.
    pub fn take(&mut self) -> Vec<Merged<S>> {
        self.bytes = 0;
        core::mem::take(&mut self.reqs)
    }
}

/// Error fan-out: the origins of every merged request that failed.
pub fn fan_out<S>(merged: &[Merged<S>], results: &[Result<(), BlkErr>], mut fail: impl FnMut(usize)) {
    for (i, m) in merged.iter().enumerate() {
        // A missing result counts as a failure (a driver that returned too few).
        if !matches!(results.get(i), Some(Ok(()))) {
            for s in &m.segs { fail(s.0); }
        }
    }
}

/// Counters a wrapper feeds into `/proc/diskstats`.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    /// Requests that completed OK (one per merged request, or per serial write).
    pub ios: u64,
    /// Bytes of those requests.
    pub bytes: u64,
    /// Writes absorbed into another request.
    pub merges: u64,
}

/// The batch engine over one device. `lba` arguments are absolute device sectors.
pub struct Core<'a> {
    dev: DevRef<'a>,
    ss: usize,
    serial: bool,
    m: Merger<&'a [u8]>,
    next: usize,
    /// Origins whose write failed.
    pub failed: Vec<usize>,
    /// Failed writes `failed` had no room for: (the first one, how many).
    unlisted: Option<(usize, usize)>,
    pub counts: Counts,
    submits: u64,
    finished: bool,
    /// Where a drop without `finish` is counted: (unfinished, errors). A test puts counters of its own here.
    pub dropped: (&'static AtomicU64, &'static AtomicU64),
}

impl<'a> Core<'a> {
    /// `max_bytes` caps a merged request (callers pass `dev.max_transfer()`); `limit_bytes` caps
    /// the whole batch. Serial when the device neither queues nor has a volatile cache.
    pub fn new(dev: impl Into<DevRef<'a>>, limit_bytes: usize) -> Self {
        let dev = dev.into();
        let ss = dev.sector_size() as usize;
        let serial = !(dev.queued() && dev.has_volatile_cache());
        let mx = dev.max_transfer().max(ss);
        Self { dev, ss, serial, m: Merger::new(ss, mx, limit_bytes.min(MAX_BATCH_BYTES), MAX_BATCH_REQS), next: 0,
               failed: Vec::new(), unlisted: None, counts: Counts::default(), submits: 0, finished: false,
               dropped: (&DROPPED_UNFINISHED, &DROPPED_ERRORS) }
    }
    pub fn is_serial(&self) -> bool { self.serial }
    /// How many `submit_batch` calls reached the device.
    pub fn submits(&self) -> u64 { self.submits }
    /// Queue a plain write. Returns the origin index (counted from 0), `None` for a bad buffer.
    pub fn write(&mut self, lba: u64, buf: &'a [u8]) -> Option<usize> {
        if buf.is_empty() || buf.len() % self.ss != 0 { return None; }
        let origin = self.next;
        self.next += 1;
        if self.serial {
            match self.dev.write_sectors(lba, buf) {
                Ok(()) => { self.counts.ios += 1; self.counts.bytes += buf.len() as u64; }
                Err(_) => self.fail(origin),
            }
            return Some(origin);
        }
        let nsec = (buf.len() / self.ss) as u64;
        loop {
            match self.m.add(lba, nsec, origin, buf) {
                Add::Merged => { self.counts.merges += 1; return Some(origin); }
                Add::Bridged => { self.counts.merges += 2; return Some(origin); }
                Add::New => return Some(origin),
                Add::Full => {
                    if self.m.is_empty() { return Some(origin); } // cannot happen: empty never answers Full
                    self.submit();
                }
            }
        }
    }
    /// Asked whenever a table must grow; true = pretend there is no memory (failure injection).
    pub fn set_nomem(&mut self, f: fn() -> bool) { self.m.nomem = f; }
    fn fail(&mut self, origin: usize) {
        if room(&mut self.failed, 1, self.m.nomem) { self.failed.push(origin); return; }
        let (first, n) = self.unlisted.unwrap_or((origin, 0));
        self.unlisted = Some((first.min(origin), n + 1));
    }
    /// Submit what is queued and wait for all of it.
    pub fn submit(&mut self) {
        let merged = self.m.take();
        if merged.is_empty() { return; }
        // The tables here and in the driver grow with the number of requests (up to about 90 bytes each: NVMe's `Req`).
        let step = if merged.len() <= SHORT_SUBMIT || room(&mut Vec::<[u64; 12]>::new(), merged.len(), self.m.nomem) { merged.len() } else { SHORT_SUBMIT };
        for part in merged.chunks(step) { self.submit_part(part); }
    }
    fn submit_part(&mut self, merged: &[Merged<&'a [u8]>]) {
        let segv: Vec<Vec<&[u8]>> = merged.iter().map(|m| m.segs.iter().map(|s| s.2).collect()).collect();
        let mut reqs: Vec<BlkReq<'_>> = merged.iter().zip(segv.iter())
            .map(|(m, v)| BlkReq { lba: m.lba, buf: if v.len() == 1 { BlkBuf::Write(v[0]) } else { BlkBuf::WriteV(v) } })
            .collect();
        let res = self.dev.submit_batch(&mut reqs);
        drop(reqs);
        self.submits += 1;
        for (i, m) in merged.iter().enumerate() {
            if matches!(res.get(i), Some(Ok(()))) {
                self.counts.ios += 1;
                self.counts.bytes += m.nsec * self.ss as u64;
            }
        }
        fan_out(merged, &res, |origin| self.fail(origin));
    }
    /// Finish: every queued write completed (or failed) when this returns.
    /// `Err(first failed origin, number failed)`.
    pub fn finish(&mut self) -> Result<(), (usize, usize)> {
        self.finished = true;
        self.submit();
        let (first, n) = self.unlisted.unwrap_or((usize::MAX, 0));
        if self.failed.is_empty() && n == 0 { return Ok(()); }
        Err((self.failed.iter().copied().min().unwrap_or(first).min(first), self.failed.len() + n))
    }
}

impl Drop for Core<'_> {
    fn drop(&mut self) {
        if self.finished { return; }
        self.dropped.0.fetch_add(1, Ordering::Relaxed);
        self.submit();
        let n = self.failed.len() + self.unlisted.map_or(0, |u| u.1);
        if n != 0 { self.dropped.1.fetch_add(n as u64, Ordering::Relaxed); }
    }
}
