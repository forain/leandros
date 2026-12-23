//! Per-thread fd-table overrides (unshare(CLONE_FILES), CLOSE_RANGE_UNSHARE).
//!
//! A thread's descriptors normally live in its process's table, named by the
//! tgid. A thread that unshared its table gets a private id (`FD_KEY_PRIVATE
//! | n`), recorded here against its tid. Readers are lock-free (the VFS
//! resolves a table id on every fd operation); removal never moves entries.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

pub const FD_KEY_PRIVATE: u32 = 0x8000_0000;
pub(crate) const SLOTS: usize = 64;

/// `(tid << 32) | key`, 0 = free.
static TID_KEY: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// Owning tgid of the slot.
static TGID: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];
static HWM: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// Serialises writers only; a leaf lock.
static WRITE: spin::Mutex<()> = spin::Mutex::new(());
static NEXT: AtomicU32 = AtomicU32::new(1);

/// Does any thread have a private table?
#[inline]
pub fn any() -> bool { LIVE.load(Ordering::Acquire) != 0 }

pub fn alloc_key() -> u32 {
    FD_KEY_PRIVATE | (NEXT.fetch_add(1, Ordering::Relaxed) & 0x7fff_ffff).max(1)
}

/// The private table id of thread `tid`, if it has one (lock-free).
pub fn override_of(tid: u32) -> Option<u32> {
    let n = HWM.load(Ordering::Acquire);
    for s in TID_KEY[..n.min(SLOTS)].iter() {
        let v = s.load(Ordering::Acquire);
        if v != 0 && (v >> 32) as u32 == tid { return Some(v as u32); }
    }
    None
}

fn put(tid: u32, key: u32, tgid: u32) -> bool {
    let want = ((tid as u64) << 32) | key as u64;
    let mut free = None;
    for i in 0..SLOTS {
        let v = TID_KEY[i].load(Ordering::Relaxed);
        if v == 0 { if free.is_none() { free = Some(i); } }
        else if (v >> 32) as u32 == tid {
            TGID[i].store(tgid, Ordering::Relaxed);
            TID_KEY[i].store(want, Ordering::Release);
            return true;
        }
    }
    let Some(i) = free else { return false };
    TGID[i].store(tgid, Ordering::Relaxed);
    TID_KEY[i].store(want, Ordering::Release);
    if HWM.load(Ordering::Relaxed) <= i { HWM.store(i + 1, Ordering::Release); }
    LIVE.fetch_add(1, Ordering::AcqRel);
    true
}

/// Give `tid` the private table `key`. false: the registry is full.
pub fn set(tid: u32, key: u32, tgid: u32) -> bool {
    let _g = WRITE.lock();
    put(tid, key, tgid)
}

/// [`set`] for a thread that may have a table here already: that one's key (0: none) and whether nobody names it any more.
/// None: the registry is full.
pub fn replace(tid: u32, key: u32, tgid: u32) -> Option<(u32, bool)> {
    let _g = WRITE.lock();
    let named = |k: u32| TID_KEY.iter().any(|s| { let w = s.load(Ordering::Relaxed); w != 0 && w as u32 == k });
    let old = override_of(tid).unwrap_or(0);
    if !put(tid, key, tgid) { return None; }
    Some((old, old != 0 && !named(old)))
}

/// Forget `tid`'s private table. `Some((key, tgid, last))`: `last` = no other
/// thread still uses `key`.
pub fn drop(tid: u32) -> Option<(u32, u32, bool)> {
    let _g = WRITE.lock();
    for i in 0..SLOTS {
        let v = TID_KEY[i].load(Ordering::Relaxed);
        if v != 0 && (v >> 32) as u32 == tid {
            let key = v as u32;
            let tgid = TGID[i].load(Ordering::Relaxed);
            TID_KEY[i].store(0, Ordering::Release);
            LIVE.fetch_sub(1, Ordering::AcqRel);
            let last = !TID_KEY.iter().any(|s| { let w = s.load(Ordering::Relaxed); w != 0 && w as u32 == key });
            return Some((key, tgid, last));
        }
    }
    None
}

/// A thread of group `tgid` other than `except` that is still named here. After a group kill: one that ended without its
/// exit teardown, because a CPU removed it while it ran (`kill_next_group_member`, `Kicking`).
pub fn left_by(tgid: u32, except: u32) -> Option<u32> {
    if !any() { return None; }
    let _g = WRITE.lock();
    (0..SLOTS).find_map(|i| {
        let v = TID_KEY[i].load(Ordering::Relaxed);
        let tid = (v >> 32) as u32;
        (v != 0 && tid != except && TGID[i].load(Ordering::Relaxed) == tgid).then_some(tid)
    })
}

/// Threads `a` and `b` of one group exchange their pids (an execve by a thread that is not the leader): each task keeps
/// its table.
pub fn exchange(a: u32, b: u32) {
    if !any() { return; }
    let _g = WRITE.lock();
    for s in TID_KEY.iter() {
        let v = s.load(Ordering::Relaxed);
        if v == 0 { continue; }
        let to = match (v >> 32) as u32 { t if t == a => b, t if t == b => a, _ => continue };
        s.store((to as u64) << 32 | v as u32 as u64, Ordering::Release);
    }
}

/// A child thread (CLONE_THREAD|CLONE_FILES) joins its creator's private
/// table. No-op if the creator has none.
pub fn inherit(parent_tid: u32, child_tid: u32) -> bool {
    let _g = WRITE.lock();
    for i in 0..SLOTS {
        let v = TID_KEY[i].load(Ordering::Relaxed);
        if v != 0 && (v >> 32) as u32 == parent_tid {
            let tgid = TGID[i].load(Ordering::Relaxed);
            return put(child_tid, v as u32, tgid);
        }
    }
    false
}

/// Threads using table `key` of group `tgid`: a private key counts its slots;
/// the shared table (`key == tgid`) counts the group's threads that have not
/// unshared.
pub fn users(key: u32, tgid: u32) -> usize {
    let mut with_key = 0usize;
    let mut in_group = 0usize;
    let g = WRITE.lock(); // as `has_sharers`
    for i in 0..SLOTS {
        let v = TID_KEY[i].load(Ordering::Acquire);
        if v == 0 { continue; }
        if v as u32 == key { with_key += 1; }
        if TGID[i].load(Ordering::Relaxed) == tgid { in_group += 1; }
    }
    core::mem::drop(g);
    if key & FD_KEY_PRIVATE != 0 { with_key }
    else { crate::thread_count(tgid).saturating_sub(in_group) + with_key }
}

/// CLONE_FILES: the child task `child` (its own tgid) uses the table of thread `tid` of process `tgid`. That table's key is
/// read in the same hold that enters the child, so `rekey_shared` either comes first or finds the child.
/// false: the registry is full.
pub fn share_from(tid: u32, tgid: u32, child: u32) -> bool {
    let _g = WRITE.lock();
    put(child, override_of(tid).unwrap_or(tgid), child)
}

/// The owner of the plain process table `old` (a tgid) leaves it: every task
/// that shared it through `share` now names `new` (a private key) instead, so
/// the table lives until its last sharer goes. false: nobody shared it.
pub fn rekey_shared(old: u32, new: u32) -> bool {
    let _g = WRITE.lock();
    let mut any = false;
    for i in 0..SLOTS {
        let v = TID_KEY[i].load(Ordering::Relaxed);
        if v != 0 && v as u32 == old {
            TID_KEY[i].store((v & !0xffff_ffff) | new as u64, Ordering::Release);
            any = true;
        }
    }
    any
}

/// Does any task other than the owner use the plain process table `tgid`? Under the lock: a scan beside a clone and an exit
/// could miss both the new sharer and the old one.
pub fn has_sharers(tgid: u32) -> bool {
    let _g = WRITE.lock();
    TID_KEY.iter().any(|s| { let v = s.load(Ordering::Acquire); v != 0 && v as u32 == tgid })
}

/// Is `tgid` a single-threaded group?
pub fn thread_group_single(tgid: u32) -> bool { crate::thread_count(tgid) <= 1 }
