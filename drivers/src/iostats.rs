//! Per-device I/O accounting for `/proc/diskstats`, shared by the runtime
//! registry (`blkdev.rs`) and the SD-card facade (`blkdev_sdhci.rs`), so every
//! backend (virtio-blk, NVMe, USB storage, SD) goes through the same counters.
//!
//! Lock-free: one set of relaxed atomics per device, no allocation. A request
//! is bracketed by [`IoStats::begin`] / [`IoStats::end`]; the in-flight gauge,
//! `io_ticks` (time with at least one request in flight) and the weighted
//! `time_in_queue` (sum of in-flight x time) are integrated at each event, as
//! Linux `update_io_ticks`/`part_stat_*` do. Completed counts are incremented
//! on success only; time and in-flight cover failed requests as well.
//!
//! The block layer merges adjacent writes ([`IoStats::account_merges`]). Discards are counted
//! apart ([`IoStats::discards`]); their time is part of `io_ticks` like that of any request.

use core::sync::atomic::{AtomicU64, Ordering};

/// Number of values returned by [`IoStats::get`]:
/// `[read ios, read sectors, write ios, write sectors, read ms, write ms,
/// flush ios, flush ms, in flight, io ms, weighted ms]`; sectors are 512-byte units.
pub const NSTAT: usize = 11;
/// Position of the in-flight gauge in [`IoStats::get`]; the others only grow.
pub const IN_FLIGHT: usize = 8;

const RIOS: usize = 0;
const RSEC: usize = 1;
const WIOS: usize = 2;
const WSEC: usize = 3;
const RNS: usize = 4;
const WNS: usize = 5;
const FIOS: usize = 6;
const FNS: usize = 7;
const INFL: usize = 8;
const IONS: usize = 9;
const WTNS: usize = 10;
const LAST: usize = 11;
/// Writes absorbed into another request by the block-layer batch (not in `get`).
const MERGES: usize = 12;
/// Discards: requests, sectors, ns (not in `get`).
const DIOS: usize = 13;
const DSEC: usize = 14;
const DNS: usize = 15;
const FIELDS: usize = 16;

/// Kind of request for [`IoStats::end`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind { Read, Write, Flush, Discard }

pub struct IoStats<const N: usize>([[AtomicU64; FIELDS]; N]);

#[inline]
fn now_ns() -> u64 { sched::monotonic_ns() }

impl<const N: usize> IoStats<N> {
    pub const fn new() -> Self {
        Self([const { [const { AtomicU64::new(0) }; FIELDS] }; N])
    }

    /// Integrate io_ticks / weighted queue time up to `now`.
    #[inline]
    fn tick(s: &[AtomicU64; FIELDS], now: u64) {
        let prev = s[LAST].swap(now, Ordering::Relaxed);
        let infl = s[INFL].load(Ordering::Relaxed);
        if infl > 0 && prev != 0 && now > prev {
            let d = now - prev;
            s[IONS].fetch_add(d, Ordering::Relaxed);
            s[WTNS].fetch_add(d * infl, Ordering::Relaxed);
        }
    }

    /// A request starts on `dev_idx`; returns the token for [`end`](Self::end).
    #[inline]
    pub fn begin(&self, dev_idx: usize) -> u64 {
        let now = now_ns();
        if let Some(s) = self.0.get(dev_idx) {
            Self::tick(s, now);
            s[INFL].fetch_add(1, Ordering::Relaxed);
        }
        now
    }

    /// The request begun at `t0` finished; counts it when `ok`.
    #[inline]
    pub fn end(&self, dev_idx: usize, kind: Kind, bytes: usize, t0: u64, ok: bool) {
        let now = now_ns();
        let Some(s) = self.0.get(dev_idx) else { return };
        Self::tick(s, now);
        let _ = s[INFL].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_sub(1)));
        if !ok { return; }
        let dt = now.saturating_sub(t0);
        match kind {
            Kind::Read => {
                s[RIOS].fetch_add(1, Ordering::Relaxed);
                s[RSEC].fetch_add((bytes / 512) as u64, Ordering::Relaxed);
                s[RNS].fetch_add(dt, Ordering::Relaxed);
            }
            Kind::Write => {
                s[WIOS].fetch_add(1, Ordering::Relaxed);
                s[WSEC].fetch_add((bytes / 512) as u64, Ordering::Relaxed);
                s[WNS].fetch_add(dt, Ordering::Relaxed);
            }
            Kind::Flush => {
                s[FIOS].fetch_add(1, Ordering::Relaxed);
                s[FNS].fetch_add(dt, Ordering::Relaxed);
            }
            Kind::Discard => {
                s[DIOS].fetch_add(1, Ordering::Relaxed);
                s[DSEC].fetch_add((bytes / 512) as u64, Ordering::Relaxed);
                s[DNS].fetch_add(dt, Ordering::Relaxed);
            }
        }
    }

    /// Account `n` writes absorbed into other requests (block-layer merging).
    pub fn account_merges(&self, dev_idx: usize, n: u64) {
        if let Some(s) = self.0.get(dev_idx) { s[MERGES].fetch_add(n, Ordering::Relaxed); }
    }

    /// Writes merged into other requests on `dev_idx` (the diskstats write-merges column).
    pub fn merges(&self, dev_idx: usize) -> u64 {
        self.0.get(dev_idx).map_or(0, |s| s[MERGES].load(Ordering::Relaxed))
    }

    /// `[discard ios, sectors, ms]` of `dev_idx`.
    pub fn discards(&self, dev_idx: usize) -> [u64; 3] {
        self.0.get(dev_idx).map_or([0; 3], |s| [s[DIOS].load(Ordering::Relaxed), s[DSEC].load(Ordering::Relaxed),
            s[DNS].load(Ordering::Relaxed) / 1_000_000])
    }

    /// Time `f` as one request of `kind`; `f` returns success.
    #[inline]
    pub fn timed(&self, dev_idx: usize, kind: Kind, bytes: usize, f: impl FnOnce() -> bool) -> bool {
        let t0 = self.begin(dev_idx);
        let ok = f();
        self.end(dev_idx, kind, bytes, t0, ok);
        ok
    }

    /// See [`NSTAT`]; times in milliseconds.
    pub fn get(&self, dev_idx: usize) -> [u64; NSTAT] {
        let Some(s) = self.0.get(dev_idx) else { return [0; NSTAT] };
        let l = |i: usize| s[i].load(Ordering::Relaxed);
        // Fold the open interval in so io_ticks advances while a request is stuck.
        let mut io = l(IONS);
        let mut wt = l(WTNS);
        let infl = l(INFL);
        let last = l(LAST);
        if infl > 0 && last != 0 {
            let d = now_ns().saturating_sub(last);
            io += d;
            wt += d * infl;
        }
        [l(RIOS), l(RSEC), l(WIOS), l(WSEC), l(RNS) / 1_000_000, l(WNS) / 1_000_000,
         l(FIOS), l(FNS) / 1_000_000, infl, io / 1_000_000, wt / 1_000_000]
    }
}
