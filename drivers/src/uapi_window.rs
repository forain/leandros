//! Size window of a DRM ioctl argument whose user size is smaller than the
//! struct the kernel handler reads and writes (Linux `drm_ioctl()`: copy in
//! `min(user, kernel)` and zero-fill the rest, copy out `min(user, kernel)`).
//!
//! The GPU backends that register `user_args` handle the caller's own pointer,
//! so they cannot bounce the struct. Instead the dispatch hook opens a window
//! `[base, base + kern_len)` for the calling thread with `user_len` bytes
//! really owned by the caller, and the backend's user-copy helpers ask
//! `avail()` how much of an access may touch user memory: reads past the end
//! come back zero, writes past it are dropped. Nested pointers lie outside the
//! window and are unaffected. With no window open every access costs one
//! relaxed load.
//!
//! A nested pointer that lands in the gap between the caller's size and ours
//! (inside `[base + user_len, base + kern_len)`) reads as zero and its writes
//! are dropped, like the struct's own tail.
//!
//! One window per thread: `enter` refuses a second one. A thread killed inside
//! a handler never runs its guard, so its slot stays open; the backends call
//! `reset(tid)` on entry to every ioctl, which closes whatever a previous
//! (dead) owner of that tid left, so a reused tid never inherits a window. A
//! slot whose tid is never reused is lost for good (32 slots; the fallback
//! when none is free is the old EINVAL).
//!
//! Lock-free: a slot is only ever read by the thread that owns it.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

const SLOTS: usize = 32;

struct Slot { tid: AtomicU32, base: AtomicU64, user_len: AtomicU64, kern_len: AtomicU64 }

const EMPTY: Slot = Slot { tid: AtomicU32::new(0), base: AtomicU64::new(0), user_len: AtomicU64::new(0), kern_len: AtomicU64::new(0) };
static TABLE: [Slot; SLOTS] = [EMPTY; SLOTS];
static OPEN: AtomicU32 = AtomicU32::new(0);

/// Closes the window on drop.
pub struct Guard(usize);

impl Drop for Guard {
    fn drop(&mut self) {
        TABLE[self.0].tid.store(0, Ordering::Release);
        OPEN.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Close any window `tid` still holds: a live thread entering a top-level
/// ioctl has none, so one found is a dead owner's. The guard of such a
/// window must not run afterwards (it cannot: its thread is gone).
pub fn reset(tid: impl FnOnce() -> u32) {
    if OPEN.load(Ordering::Relaxed) == 0 { return; }
    let tid = tid();
    for s in TABLE.iter() {
        if s.tid.load(Ordering::Acquire) == tid && tid != 0 {
            s.tid.store(0, Ordering::Release);
            OPEN.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Open a window for thread `tid` (non-zero): the struct at `base` is
/// `kern_len` bytes for the handler, `user_len` of them the caller's. None
/// when `tid` is 0, already holds a window, or every slot is taken.
pub fn enter(tid: u32, base: u64, user_len: usize, kern_len: usize) -> Option<Guard> {
    if tid == 0 { return None; }
    if TABLE.iter().any(|s| s.tid.load(Ordering::Acquire) == tid) { return None; }
    for (i, s) in TABLE.iter().enumerate() {
        if s.tid.compare_exchange(0, tid, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            s.base.store(base, Ordering::Relaxed);
            s.user_len.store(user_len as u64, Ordering::Relaxed);
            s.kern_len.store(kern_len as u64, Ordering::Relaxed);
            OPEN.fetch_add(1, Ordering::Relaxed);
            return Some(Guard(i));
        }
    }
    None
}

/// How many of the `n` bytes at `addr` may be read from / written to user
/// memory by thread `tid`: `n` unless the access starts inside the thread's
/// window, where it stops at the caller's `user_len`.
#[inline]
pub fn avail(tid: impl FnOnce() -> u32, addr: u64, n: usize) -> usize {
    if OPEN.load(Ordering::Relaxed) == 0 { return n; }
    let tid = tid();
    for s in TABLE.iter() {
        if s.tid.load(Ordering::Acquire) != tid { continue; }
        let base = s.base.load(Ordering::Relaxed);
        if addr < base || addr - base >= s.kern_len.load(Ordering::Relaxed) { continue; }
        let left = s.user_len.load(Ordering::Relaxed).saturating_sub(addr - base);
        return core::cmp::min(n as u64, left) as usize;
    }
    n
}
