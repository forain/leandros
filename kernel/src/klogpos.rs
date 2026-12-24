//! Positions of the log ring: how far it is reserved, and how far it is written.
//!
//! A writer reserves its bytes and then copies them, so the bytes below the reserved end are all there only while no writer is at
//! work. A reader that finds one at work for too long gets the end of before; [`Pos::done`] then tells the last writer to wake
//! it, also when that one ends no line: a younger writer, whose line was finished first, has woken the reader in vain.
//!
//! Only `core` is used here: `sched/edge-tests` runs this file on the host.
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::{Relaxed, SeqCst}};

pub struct Pos {
    head: AtomicUsize,
    /// Writers between their reservation and the end of their copy.
    writers: AtomicUsize,
    /// The last end at which no writer was at work.
    last: AtomicUsize,
    /// A reader was given `last` because of a writer.
    held: AtomicBool,
}

impl Pos {
    pub const fn new() -> Self { Self { head: AtomicUsize::new(0), writers: AtomicUsize::new(0), last: AtomicUsize::new(0), held: AtomicBool::new(false) } }

    /// Bytes reserved since boot.
    pub fn head(&self) -> usize { self.head.load(SeqCst) }

    /// Room for `n` bytes: where. Any context. SeqCst both: with less the reservation could be seen before the writer.
    #[inline]
    pub fn reserve(&self, n: usize) -> usize {
        self.writers.fetch_add(1, SeqCst);
        self.head.fetch_add(n, SeqCst)
    }

    /// The bytes are there. True: a reader stopped short of them, and nobody else will tell it.
    #[inline]
    pub fn done(&self) -> bool {
        self.writers.fetch_sub(1, SeqCst) == 1 && self.held.load(SeqCst) && self.held.swap(false, SeqCst)
    }

    /// The end of what is written, after at most `spins` looks for a moment without a writer.
    pub fn stable(&self, spins: u32) -> usize {
        for _ in 0..spins {
            if let Some(h) = self.quiet() { return h; }
            core::hint::spin_loop();
        }
        // First the mark, then one more look: a writer that is done in between is seen here or sees the mark.
        self.held.store(true, SeqCst);
        self.quiet().unwrap_or_else(|| self.last.load(SeqCst))
    }

    fn quiet(&self) -> Option<usize> {
        if self.writers.load(SeqCst) != 0 { return None; }
        let h = self.head();
        if self.writers.load(SeqCst) != 0 { return None; }
        // Never back: a CPU that looked earlier may store later.
        self.last.fetch_max(h, Relaxed);
        Some(h)
    }
}
