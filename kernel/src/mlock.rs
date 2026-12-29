//! mlock, mlock2, munlock, mlockall and munlockall, and the locks of new mappings (MAP_LOCKED, mlockall(MCL_FUTURE)). The marker of
//! a locked mapping and the count of locked pages are in `mm::vmm`. Errors and their order as on Linux.

use super::*;
use core::sync::atomic::Ordering;
use mm::vmm::{AddressSpace, LockFill, LockPopulate, ANY_LOCK_FUTURE, MAP_LOCK_ONFAULT, MAP_MLOCKED};

const PAGE: usize = mm::buddy::PAGE_SIZE;
const EPERM: isize = -1;
const EINTR: isize = -4;
const EAGAIN: isize = -11;
const ENOMEM: isize = -12;
const EINVAL: isize = -22;

/// MAP_LOCKED of mmap(2).
pub const MAP_LOCKED: usize = 0x2000;
/// Kernel-private bit in the `flags` of the mmap functions: the mapping will be locked.
pub const MMAP_LOCK: usize = 1 << 40;

const CAP_IPC_LOCK: u32 = 14;

/// The most pages the caller may have locked.
pub fn limit() -> usize {
    let l = sched::current_rlimit(sched::task::RLIMIT_MEMLOCK);
    if l == sched::task::RLIM_INFINITY || sched::caps::host_capable(CAP_IPC_LOCK) { usize::MAX } else { l as usize / PAGE }
}

fn may_lock() -> bool { sched::current_rlimit(sched::task::RLIMIT_MEMLOCK) != 0 || sched::caps::host_capable(CAP_IPC_LOCK) }

/// Would `more` bytes on top of what is locked go over `limit`?
pub fn over(a: &AddressSpace, more: usize, limit: usize) -> bool { a.locked_pages().saturating_add(more.div_ceil(PAGE)) > limit }

/// The lock markers a new mapping gets, 0 for none. Without MAP_LOCKED only a program that used MCL_FUTURE takes the address space.
pub fn of_new(map_locked: bool) -> u32 {
    let future = if ANY_LOCK_FUTURE.load(Ordering::Relaxed) { with_current_address_space(|a| a.lock_future()).unwrap_or(0) } else { 0 };
    if map_locked { future | MAP_MLOCKED } else { future }
}

/// May `len` more bytes be mapped locked? The errors of mmap(2).
pub fn may_map(map_locked: bool, len: usize) -> Result<(), isize> {
    if map_locked && !may_lock() { return Err(EPERM); }
    let limit = limit();
    if with_current_address_space(|a| over(a, len, limit)) == Some(true) { return Err(EAGAIN); }
    Ok(())
}

/// Lock the new mapping `[at, at + len)` and bring its pages in, whose absence is no error. If it cannot be locked it goes again.
pub fn new_mapping(at: usize, len: usize, bits: u32) -> Result<(), isize> {
    let end = at + len.div_ceil(PAGE) * PAGE;
    let limit = limit();
    let marked = mark(at, end, bits, true, |a| if over(a, end - at, limit) { Err(EAGAIN) } else { Ok(()) });
    if let Err(e) = marked { unmap_chunked(at, end - at); return Err(e); }
    fill(at, end, LockFill::Range, true);
    Ok(())
}

/// Set the lock markers of `[at, end)` in bounded holds; `first` decides in the first of them.
fn mark(at: usize, end: usize, bits: u32, holes: bool, first: impl FnOnce(&mut AddressSpace) -> Result<(), isize>) -> Result<(), isize> {
    let (mut next, mut first) = (at, Some(first));
    let r = loop {
        let step = with_current_address_space_mut(|a| {
            if let Some(f) = first.take() { f(a)?; }
            a.lock_step(next, end, bits, holes)
        }).unwrap_or(Err(ENOMEM));
        match step {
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
    let fits = |a: &mut AddressSpace| {
        if !over(a, bytes, limit) { return Ok(()); }
        let (start, end) = range.unwrap_or((0, 0));
        if a.locked_pages().saturating_sub(a.locked_in(start, end)).saturating_add(bytes / PAGE) > limit { Err(ENOMEM) } else { Ok(()) }
    };
    let (start, end) = match range {
        Ok(r) if r.0 != r.1 => r,
        other => return match with_current_address_space_mut(fits) {
            Some(Err(e)) => e,
            _ => other.map_or_else(|e| e, |_| 0),
        },
    };
    if let Err(e) = mark(start, end, bits, false, fits) { return e; }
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
        Ok((start, end)) => mark(start, end, 0, false, |_| Ok(())).map_or_else(|e| e, |()| 0),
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
    let begin = |a: &mut AddressSpace| {
        if current && a.lockable_pages() > limit { return Err(ENOMEM); }
        a.set_lock_future(if flags & MCL_FUTURE != 0 { bits } else { 0 });
        Ok(())
    };
    if !current { return with_current_address_space_mut(begin).unwrap_or(Err(ENOMEM)).map_or_else(|e| e, |()| 0); }
    if let Err(e) = mark(0, USER_SPACE_END, bits, true, begin) { return e; }
    fill(0, USER_SPACE_END, LockFill::All, true);
    0
}

pub fn sys_munlockall() -> isize {
    mark(0, USER_SPACE_END, 0, true, |a| { a.set_lock_future(0); Ok(()) }).map_or_else(|e| e, |()| 0)
}
