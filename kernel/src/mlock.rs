//! mlock, mlock2, munlock, mlockall and munlockall, and the locks of new mappings (MAP_LOCKED, mlockall(MCL_FUTURE)). The marker of
//! a locked mapping and the count of locked pages are in `mm::vmm`. Errors and their order as on Linux.
//!
//! The limit is checked in the hold of the address space that adds to the count, so that the count never passes it, whatever other
//! threads do. A large range takes several holds. When other threads use up the rest of the limit between two of them, the call
//! fails with ENOMEM and what it locked before stays locked, as it does before a hole. (On Linux one of the threads fails with
//! nothing locked.)

use super::*;
use core::sync::atomic::Ordering;
use mm::vmm::{AddressSpace, LockFill, LockPopulate, LOCK_FUTURE_SPACES, MAP_LOCK_ONFAULT, MAP_MLOCKED};

const PAGE: usize = mm::buddy::PAGE_SIZE;
const EPERM: isize = -1;
const EINTR: isize = -4;
const EAGAIN: isize = -11;
const ENOMEM: isize = -12;
const EINVAL: isize = -22;

/// MAP_LOCKED of mmap(2).
pub const MAP_LOCKED: usize = 0x2000;

const CAP_IPC_LOCK: u32 = 14;

/// The most pages the caller may have locked.
pub fn limit() -> usize {
    let l = sched::current_rlimit(sched::task::RLIMIT_MEMLOCK);
    if l == sched::task::RLIM_INFINITY || sched::caps::host_capable(CAP_IPC_LOCK) { usize::MAX } else { l as usize / PAGE }
}

fn may_lock() -> bool { sched::current_rlimit(sched::task::RLIMIT_MEMLOCK) != 0 || sched::caps::host_capable(CAP_IPC_LOCK) }

/// Would `more` bytes on top of what is locked go over `limit`?
pub fn over(a: &AddressSpace, more: usize, limit: usize) -> bool { a.locked_pages().saturating_add(more.div_ceil(PAGE)) > limit }

/// The lock of a mapping that a system call is about to make or to grow.
#[derive(Clone, Copy, Default)]
pub struct NewLock {
    /// MAP_LOCKED.
    asked: bool,
    /// Looked up before the address space is taken. None: nobody seemed to lock new mappings.
    limit: Option<usize>,
    /// The lock markers it gets, 0 for none. Known after [`Self::admit`].
    bits: u32,
    /// The limit did not allow it: EAGAIN.
    pub refused: bool,
}

impl NewLock {
    #[inline]
    pub fn new(asked: bool) -> Self {
        let limit = if asked || LOCK_FUTURE_SPACES.load(Ordering::Relaxed) != 0 { Some(limit()) } else { None };
        NewLock { asked, limit, bits: 0, refused: false }
    }

    /// May `len` more bytes be mapped? For the hold that maps them, before it takes anything away.
    #[inline]
    pub fn admit(&mut self, a: &AddressSpace, len: usize) -> bool {
        self.bits = a.lock_future() | if self.asked { MAP_MLOCKED } else { 0 };
        self.refused = self.bits != 0 && over(a, len, self.limit.unwrap_or_else(|| a.future_limit()));
        !self.refused
    }

    /// The same ahead of that hold, for an error before any work is done. The errors of mmap(2).
    #[inline]
    pub fn early(&mut self, len: usize) -> Result<(), isize> {
        if self.limit.is_none() { return Ok(()); }
        if self.asked && !may_lock() { return Err(EPERM); }
        if with_current_address_space(|a| self.admit(a, len)) == Some(false) { Err(EAGAIN) } else { Ok(()) }
    }

    /// Mark `[at, at + len)`, in the hold that mapped it.
    #[inline]
    pub fn mark(&self, a: &mut AddressSpace, at: usize, len: usize) {
        if self.bits != 0 { a.lock_new(at, at + len.next_multiple_of(PAGE), self.bits); }
    }

    /// Bring in the pages of the new `[at, at + len)`, after the hold. That one cannot be there is no error.
    #[inline]
    pub fn fill(&self, at: usize, len: usize) {
        if self.bits != 0 { fill(at, at + len.next_multiple_of(PAGE), LockFill::Range, true); }
    }
}

/// Is a mapping in `[at, end)` locked? In bounded holds: what another thread does meanwhile may be seen or not.
pub fn any_locked(at: usize, end: usize) -> bool {
    let mut at = at;
    while at < end {
        let Some(Some(s)) = with_current_address_space(|a| (a.locked_pages() != 0).then(|| a.look(at, end, true))) else { return false };
        if s.locked { return true; }
        at = s.to;
        if at < end { irq_window(); if sched::signal::fatal_signal_pending() { return false; } }
    }
    false
}

/// Set the lock markers of `[at, end)` in bounded holds, each of which checks `limit` for what it locks.
fn mark(at: usize, end: usize, bits: u32, holes: bool, limit: usize) -> Result<(), isize> {
    let mut next = at;
    let r = loop {
        match with_current_address_space_mut(|a| a.lock_step(next, end, bits, holes, limit)).unwrap_or(Err(ENOMEM)) {
            Ok(n) if n >= end => break Ok(()),
            Ok(n) => next = n,
            Err(e) => break Err(e),
        }
        irq_window();
        if sched::signal::fatal_signal_pending() { return Err(EINTR); }
    };
    // What an earlier lock cut may be equal again.
    join_vmas(at, end);
    r
}

/// Would locking the `pages` pages from `start` on go over `limit`? Those among them that are locked already count once.
fn too_many(start: usize, end: usize, pages: usize, limit: usize) -> bool {
    let Some(locked) = with_current_address_space(|a| a.locked_pages()) else { return false };
    if locked.saturating_add(pages) <= limit { return false; }
    let (mut at, mut had) = (start, 0);
    while at < end {
        let Some((n, next)) = with_current_address_space(|a| a.locked_in_step(at, end)) else { return false };
        (had, at) = (had + n, next);
        if at < end { irq_window(); if sched::signal::fatal_signal_pending() { return true; } }
    }
    locked.saturating_sub(had).saturating_add(pages) > limit
}

/// Bring in the pages of `[at, end)`. Unless `ignore`, a page that cannot be there is ENOMEM and a lack of memory EAGAIN.
pub fn fill(at: usize, end: usize, how: LockFill, ignore: bool) -> isize {
    let mut at = at;
    while at < end {
        let mut skip = None;
        match with_current_address_space(|a| a.lock_populate_step(at, end, how)) {
            None => return 0,
            Some(LockPopulate::Next(n)) => at = n,
            Some(LockPopulate::NoAccess(e)) => skip = Some((e, ENOMEM)),
            Some(LockPopulate::Fault(va, write)) => {
                at = va;
                if !sched::prefault_user_page_for(va, write) {
                    let Some(e) = with_current_address_space(|a| a.find(va).map_or(va + PAGE, |r| r.end)) else { return 0 };
                    skip = Some((e, if mm::buddy::below_reserve(1) { EAGAIN } else { ENOMEM }));
                }
            }
        }
        if sched::signal::fatal_signal_pending() { return EINTR; }
        if let Some((e, err)) = skip {
            if !ignore { return err; }
            at = e; // Linux gives up on this mapping and goes on with the next
        }
        irq_window();
    }
    0
}

/// The pages `[addr, addr + len)` touches. The length is rounded as on Linux, where one near the top wraps to nothing.
fn pages_of(addr: usize, len: usize) -> Result<(usize, usize), isize> {
    let len = len.wrapping_add(addr & (PAGE - 1)).wrapping_add(PAGE - 1) & !(PAGE - 1);
    let start = addr & !(PAGE - 1);
    start.checked_add(len).map(|e| (start, e)).ok_or(EINVAL)
}

fn lock(addr: usize, len: usize, bits: u32) -> isize {
    if !may_lock() { return EPERM; }
    let limit = limit();
    let range = pages_of(addr, len);
    let bytes = len.wrapping_add(addr & (PAGE - 1)).wrapping_add(PAGE - 1) & !(PAGE - 1);
    // Linux looks at the limit before the range.
    let (start, end) = range.unwrap_or((0, 0));
    if too_many(start, end, bytes / PAGE, limit) { return ENOMEM; }
    if let Err(e) = range { return e; }
    if start == end { return 0; }
    if let Err(e) = mark(start, end, bits, false, limit) { return e; }
    fill(start, end, LockFill::Range, false)
}

pub fn sys_mlock(addr: usize, len: usize) -> isize { lock(addr, len, MAP_MLOCKED) }

pub fn sys_mlock2(addr: usize, len: usize, flags: usize) -> isize {
    const MLOCK_ONFAULT: u32 = 1;
    match flags as u32 {
        0 => lock(addr, len, MAP_MLOCKED),
        MLOCK_ONFAULT => lock(addr, len, MAP_MLOCKED | MAP_LOCK_ONFAULT),
        _ => EINVAL,
    }
}

pub fn sys_munlock(addr: usize, len: usize) -> isize {
    match pages_of(addr, len) {
        Err(e) => e,
        Ok((start, end)) if start == end => 0,
        Ok((start, end)) => mark(start, end, 0, false, usize::MAX).map_or_else(|e| e, |()| 0),
    }
}

pub fn sys_mlockall(flags: usize) -> isize {
    const MCL_CURRENT: u32 = 1;
    const MCL_FUTURE: u32 = 2;
    const MCL_ONFAULT: u32 = 4;
    let flags = flags as u32;
    if flags == 0 || flags & !(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) != 0 || flags == MCL_ONFAULT { return EINVAL; }
    if !may_lock() { return EPERM; }
    let limit = limit();
    let bits = MAP_MLOCKED | if flags & MCL_ONFAULT != 0 { MAP_LOCK_ONFAULT } else { 0 };
    let current = flags & MCL_CURRENT != 0;
    let future = if flags & MCL_FUTURE != 0 { bits } else { 0 };
    let before = with_current_address_space_mut(|a| {
        if current && a.lockable_pages() > limit { return Err(ENOMEM); }
        let before = (a.lock_future(), a.future_limit());
        a.set_lock_future(future, limit);
        Ok(before)
    }).unwrap_or(Err(ENOMEM));
    let before = match before { Ok(b) => b, Err(e) => return e };
    if !current { return 0; }
    if let Err(e) = mark(0, USER_SPACE_END, bits, true, limit) {
        // As if it had not been called, for the mappings to come.
        with_current_address_space_mut(|a| if a.lock_future() == future { a.set_lock_future(before.0, before.1); });
        return e;
    }
    fill(0, USER_SPACE_END, LockFill::Range, true);
    0
}

pub fn sys_munlockall() -> isize {
    with_current_address_space_mut(|a| a.set_lock_future(0, 0));
    mark(0, USER_SPACE_END, 0, true, usize::MAX).map_or_else(|e| e, |()| 0)
}
