//! How long the parts of a checkpoint's first phase take, which holds the volume lock: `cp1_*` in `/proc/f2fsstat`.

use crate::kenv::{sched, vfs_server::{F2FS_CP1, F2FS_CP1_BLOCKS}};
use core::sync::atomic::Ordering::Relaxed;

/// A part, in the order of [`F2FS_CP1`]; the last entry there is their sum.
#[derive(Clone, Copy)]
pub(crate) enum Part {
    /// The free segments, Linux's log heads and tables, with the blocks read for them.
    Scan,
    /// The list of the blocks to write, sorted, and where each goes.
    List,
    /// All the memory.
    Alloc,
    /// The copy of the blocks.
    Copy,
    /// The commit block and Linux's blocks beside it, the snapshot of the lists, and what comes before the scan.
    Rest,
}
const PARTS: usize = 5;

/// The time since the last [`Laps::lap`] goes to the part named there. A part can have several laps.
pub(crate) struct Laps { at: [u64; 2], ns: [[u64; 2]; PARTS] }

/// Wall time, and CPU time of this thread (0 in a module: the kernel has no call for it).
fn now() -> [u64; 2] { [sched::monotonic_ns(), sched::thread_cpu_ns(sched::current_pid())] }

impl Laps {
    pub(crate) fn start() -> Laps { Laps { at: now(), ns: [[0; 2]; PARTS] } }

    pub(crate) fn lap(&mut self, p: Part) {
        let at = now();
        for k in 0..2 { self.ns[p as usize][k] += at[k].saturating_sub(self.at[k]); }
        self.at = at;
    }

    /// The phase succeeded and copied `blocks`: show it. One that failed is not counted.
    pub(crate) fn done(mut self, blocks: u32) {
        self.lap(Part::Rest);
        let sum = self.ns.iter().fold([0; 2], |a, p| [a[0] + p[0], a[1] + p[1]]);
        F2FS_CP1_BLOCKS[0].store(blocks as u64, Relaxed);
        F2FS_CP1_BLOCKS[1].fetch_max(blocks as u64, Relaxed);
        for (to, ns) in F2FS_CP1.iter().zip(self.ns.iter().chain([&sum])) {
            for k in 0..2 {
                to[k][0].store(ns[k], Relaxed);
                to[k][1].fetch_max(ns[k], Relaxed);
            }
        }
    }
}
