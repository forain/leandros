//! Per-device I/O accounting for `/proc/diskstats`, shared by the runtime
//! registry (`blkdev.rs`) and the SD-card facade (`blkdev_sdhci.rs`).
//!
//! `[read ios, read sectors, write ios, write sectors]`, sectors in 512-byte
//! units, counted on success only (the fields Linux prints as reads
//! completed, sectors read, writes completed, sectors written).

use core::sync::atomic::{AtomicU64, Ordering};

pub struct IoStats<const N: usize>([[AtomicU64; 4]; N], [AtomicU64; N]);

impl<const N: usize> IoStats<N> {
    pub const fn new() -> Self {
        Self([const { [const { AtomicU64::new(0) }; 4] }; N], [const { AtomicU64::new(0) }; N])
    }

    /// Account one successful request of `bytes` bytes on device `dev_idx`.
    pub fn account(&self, dev_idx: usize, write: bool, bytes: usize) {
        if let Some(s) = self.0.get(dev_idx) {
            let k = if write { 2 } else { 0 };
            s[k].fetch_add(1, Ordering::Relaxed);
            s[k + 1].fetch_add((bytes / 512) as u64, Ordering::Relaxed);
        }
    }

    /// Account `n` writes absorbed into other requests (block-layer merging).
    pub fn account_merges(&self, dev_idx: usize, n: u64) {
        if let Some(m) = self.1.get(dev_idx) { m.fetch_add(n, Ordering::Relaxed); }
    }

    /// Writes merged into other requests on `dev_idx` (the diskstats write-merges column).
    pub fn merges(&self, dev_idx: usize) -> u64 {
        self.1.get(dev_idx).map_or(0, |m| m.load(Ordering::Relaxed))
    }

    /// `[read ios, read sectors, write ios, write sectors]` of `dev_idx`.
    pub fn get(&self, dev_idx: usize) -> [u64; 4] {
        match self.0.get(dev_idx) {
            Some(s) => [s[0].load(Ordering::Relaxed), s[1].load(Ordering::Relaxed),
                        s[2].load(Ordering::Relaxed), s[3].load(Ordering::Relaxed)],
            None => [0; 4],
        }
    }
}
