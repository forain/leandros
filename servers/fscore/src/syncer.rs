//! Whole-mount write-back for `WritePolicy::Back` mounts (xfsrw-wiring W3), independent of the kernel: every
//! function takes the [`Fm`] (page store + address-space ops + error sequences) and the filesystem, so host tests
//! drive them with a `MemStore`, a fake server and a fake clock.
//!
//! * [`sync_mount`] / [`syncfs`]: sync(2) / syncfs(2). Every dirty file of the mount (mapped pages too) goes through
//!   `writepages`, and only then `SuperOps::sync_fs`: data before metadata.
//! * [`flush_tick`]: the periodic flusher of one mount. A mount is written when it kept dirty pages for a whole
//!   period (age) or holds more than half the dirty limit (amount); at most [`FLUSH_MAX_PAGES`] per round. The server's
//!   `sync_fs(false)` runs every period, dirty pages or not: changes of metadata alone must reach the log too.
//! * [`finalize_all`]: reboot / poweroff / kexec. Every mount runs on its own thread; a mount that does not answer
//!   within the limit is abandoned so it cannot hold the reboot.
//!
//! None of these takes an inode lock: `writepages` never takes the inode write lock (the rule of `balance_dirty`
//! and of the bufwait stall path in `filemap`), and no cache lock is held across a filesystem call.
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, Ordering};

use crate::errno::*;
use crate::filemap::{self, Fm};
use crate::traits::SuperOps;
use crate::types::*;

/// Period of the background flusher.
pub const FLUSH_PERIOD_NS: u64 = 5_000_000_000;
/// Pages one round writes per mount (16 MiB): a big dirty set is written over several rounds, the sleeper in between.
pub const FLUSH_MAX_PAGES: usize = 4096;
/// Time all mounts together get to finish at reboot, poweroff and kexec.
pub const FINALIZE_LIMIT_NS: u64 = 8_000_000_000;

fn range(fm: &Fm) -> Option<(u64, u64)> {
    Some((crate::fast::key_of(fm.sb, 0)?, crate::fast::key_of(fm.sb, filemap::INO_MASK)?))
}

/// Write back the pages of the files with keys in `lo..=hi` that are dirty now. Pages dirtied after the start are the next
/// sync's (Linux writes the pages it tagged at the start), so a task that keeps dirtying cannot hold the caller; only pages the
/// filesystem deferred are tried again. Err: the first error of a page that could not be written (it is marked clean and its data
/// is lost, as on Linux: the caller must not report success); EIO: pages stay deferred; EINTR: a fatal signal (`killable` only).
/// `killable` is also for who can come back: a device that keeps failing ends it, and pages stay dirty. Without it (umount, reboot)
/// every page is tried or given up.
pub fn write_back(fm: &Fm, lo: u64, hi: u64, killable: bool) -> R<()> {
    let p = filemap::writeback_all_pass(fm, lo, hi, killable, !killable);
    if p.killed { return Err(Errno(4)); }
    match p.err { Some(e) => Err(e), None if p.deferred != 0 => Err(EIO), None => Ok(()) }
}

/// [`write_back`] of the whole mount.
pub fn write_back_all(fm: &Fm, killable: bool) -> R<()> {
    match range(fm) { Some((lo, hi)) => write_back(fm, lo, hi, killable), None => Ok(()) }
}

/// sync(2) of one mount: dirty data first, then the server's `sync_fs(wait)`. `sync_fs` runs even when pages
/// could not be written (it must still commit what it has); the first error is returned. Write-back errors of
/// single pages are also in `fm.maps.sb` for syncfs.
pub fn sync_mount(fm: &Fm, fs: &dyn SuperOps, wait: bool) -> R<()> {
    let data = write_back_all(fm, true);
    let meta = if wait { fs.sync_fs_killable(&|| fm.store.fatal()) } else { fs.sync_fs(false) };
    data.and(meta)
}

/// [`sync_mount`] of a mount that goes away (umount, reboot): a fatal signal of the caller does not stop it.
pub fn sync_mount_final(fm: &Fm, fs: &dyn SuperOps) -> R<()> {
    let data = write_back_all(fm, false);
    let meta = fs.sync_fs(true);
    data.and(meta)
}

/// syncfs(2): [`sync_mount`], then the write-back error sequence of the mount as seen by this open file
/// (`since` is the file's sample: an error is reported once per opener, as Linux's `errseq_check_and_advance`).
pub fn syncfs(fm: &Fm, fs: &dyn SuperOps, since: &mut u32) -> R<()> {
    let r = sync_mount(fm, fs, true);
    let e = fm.maps.sb.check(since);
    r?;
    e
}

/// State of the periodic flusher of one mount.
pub struct FlushState {
    next: u64,
    was_dirty: bool,
}
impl FlushState {
    pub fn new(now: u64) -> FlushState { FlushState { next: now.saturating_add(FLUSH_PERIOD_NS), was_dirty: false } }
}

/// One step of the flusher of a mount at time `now` (any monotonic ns clock). Returns the pages written or failed
/// (0: nothing due, nothing dirty, not yet aged, or not a writable `Back` mount).
pub fn flush_tick(fm: &Fm, fs: &dyn SuperOps, st: &mut FlushState, now: u64, ro: bool) -> usize {
    if now < st.next { return 0; }
    st.next = now.saturating_add(FLUSH_PERIOD_NS);
    let Some((lo, hi)) = range(fm) else { return 0 };
    if ro || fm.policy != WritePolicy::Back { st.was_dirty = false; return 0; }
    let dirty = fm.store.dirty_in(lo, hi);
    // Age: dirty for a whole period already. Amount: past half the throttle limit, so writers rarely reach it.
    let due = dirty != 0 && (st.was_dirty || dirty > fm.store.dirty_limit() / 2);
    let (w, f) = if due { filemap::writeback(fm, lo, hi, FLUSH_MAX_PAGES, true, false) } else { (0, 0) };
    // Every period, also without data to write: the server forces its log (a mkdir or chmod alone dirties no page), without
    // waiting for the home writes. Its failure is a background error.
    if let Err(e) = fs.sync_fs(false) { fm.maps.sb.set(e); }
    st.was_dirty = fm.store.dirty_in(lo, hi) != 0;
    w + f
}

/// Memory is short: write the mount's dirty data now, whatever its age, at most `max` pages. Returns the pages written. The
/// server's log is left alone: that costs memory and frees none.
pub fn flush_now(fm: &Fm, ro: bool, max: usize) -> usize {
    if ro || fm.policy != WritePolicy::Back { return 0; }
    match range(fm) { Some((lo, hi)) => filemap::writeback(fm, lo, hi, max, true, true).0, None => 0 }
}

// ── finalise ─────────────────────────────────────────────────────────────────────────────────────

/// One mount to finish at reboot.
pub trait FinalJob: Send + Sync {
    fn name(&self) -> String;
    /// Stop new mutations, write everything back, tell the server to finish. May sleep for a long time.
    fn run(&self) -> R<()>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome { Done, Failed(Errno), TimedOut, NotStarted }

/// Wait for a started job up to `ns`; true once it has finished.
pub type Waiter = Box<dyn Fn(u64) -> bool + Send>;

struct Cell { state: AtomicU8, errno: core::sync::atomic::AtomicI32 }

/// Run every job on its own thread (`start` returns None when no thread can be had: the job then runs inline) and
/// wait for all of them for at most `limit_ns` in total. A job past the limit is abandoned (its thread may finish
/// later); the others are reported as they ended. Jobs run in parallel, one stuck mount costs the limit once.
pub fn finalize_all(jobs: Vec<Arc<dyn FinalJob>>, start: &dyn Fn(Box<dyn FnOnce() + Send>) -> Option<Waiter>,
                    now: &dyn Fn() -> u64, limit_ns: u64) -> Vec<(String, Outcome)> {
    let deadline = now().saturating_add(limit_ns);
    let mut started: Vec<(String, Arc<Cell>, Option<Waiter>)> = Vec::new();
    for j in jobs {
        let cell = Arc::new(Cell { state: AtomicU8::new(0), errno: core::sync::atomic::AtomicI32::new(0) });
        let (c2, j2) = (cell.clone(), j.clone());
        let body: Box<dyn FnOnce() + Send> = Box::new(move || {
            match j2.run() {
                Ok(()) => c2.state.store(1, Ordering::Release),
                Err(e) => { c2.errno.store(e.0, Ordering::Relaxed); c2.state.store(2, Ordering::Release) }
            }
        });
        match start(body) {
            Some(w) => started.push((j.name(), cell, Some(w))),
            None => {
                // No thread: run it here (a stuck server then blocks, but that beats skipping the commit).
                match j.run() {
                    Ok(()) => cell.state.store(1, Ordering::Release),
                    Err(e) => { cell.errno.store(e.0, Ordering::Relaxed); cell.state.store(2, Ordering::Release) }
                }
                started.push((j.name(), cell, None));
            }
        }
    }
    let mut out = Vec::new();
    for (name, cell, w) in started {
        if let Some(w) = w {
            let left = deadline.saturating_sub(now());
            let _ = w(left);
        }
        let o = match cell.state.load(Ordering::Acquire) {
            1 => Outcome::Done,
            2 => Outcome::Failed(Errno(cell.errno.load(Ordering::Relaxed))),
            _ => Outcome::TimedOut,
        };
        out.push((name, o));
    }
    out
}
