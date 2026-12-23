//! Shared memory segments. The memory of a segment is an `mm::shmem::ShmObj`, the object behind shared anonymous mappings,
//! so faults, fork, futexes and statistics work as for those.
//!
//! The table keeps the object alive until IPC_RMID. After that only the mappings do; the entry stays, without its key,
//! until the object has gone, which the next use of the table finds.

use super::*;
use alloc::sync::{Arc, Weak};
use core::fmt::Write;
use mm::shmem::{ShmMap, ShmObj};
use spin::MutexGuard;

/// Mode bits beside the permissions.
const DEST: u32 = 0o1000;
const LOCKED: u32 = 0o2000;
const HUGETLB: u32 = 0o4000;
const PAGE: u64 = mm::buddy::PAGE_SIZE as u64;

struct Seg {
    /// None once the segment is removed.
    keep: Option<Arc<ShmObj>>,
    mem: Weak<ShmObj>,
    size: u64,
    pages: u64,
    cpid: u32,
    ctime: i64,
}

struct Segs { t: Table<Seg>, pages: u64 }
impl Segs {
    fn new() -> Segs { Segs { t: Table::new(), pages: 0 } }
    fn drop_seg(&mut self, id: i32) -> Option<Box<Obj<Seg>>> {
        let o = self.t.remove(id)?;
        self.pages -= o.t.pages;
        Some(o)
    }
}

static SEGS: Mutex<PerNs<Segs>> = Mutex::new(PerNs::new());

fn lock() -> MutexGuard<'static, PerNs<Segs>> {
    let mut g = SEGS.lock();
    if mm::shmem::take_sysv_gone() {
        for (_, s) in g.v.iter_mut() {
            for i in 0..s.t.slots.len() {
                // A segment without memory: only its small entry is freed here.
                match s.t.at(i) { Some((id, o)) if o.t.keep.is_none() && o.t.mem.strong_count() == 0 => { s.drop_seg(id); } _ => {} }
            }
        }
    }
    g
}

pub(super) fn take_ns(ns: NsId) -> Option<impl Sized> { SEGS.lock().remove(ns) }

/// The object of a segment that still has any, for use after the lock (it may be the last reference).
fn memory(s: &Seg) -> Option<Arc<ShmObj>> { s.keep.clone().or_else(|| s.mem.upgrade()) }
/// Removed, and the last detach is done; `m` is only still there because somebody looks at it.
fn over(s: &Seg, m: &ShmObj) -> bool { s.keep.is_none() && m.sysv().map_or(true, |v| v.nattch() == 0) }

/// shmget(2).
pub fn get(c: &Caller, key: i32, size: u64, flags: u32) -> Result<i32, isize> {
    let existing = |s: &mut Segs| -> Option<Result<i32, isize>> {
        let id = s.t.find_key(key)?;
        let o = s.t.get(id)?;
        Some(if flags & (IPC_CREAT | IPC_EXCL) == IPC_CREAT | IPC_EXCL { Err(EEXIST) }
            else if size > o.t.size { Err(EINVAL) }
            else if !o.perm.allows(c, flags) { Err(EACCES) }
            else { Ok(id) })
    };
    if key != IPC_PRIVATE {
        if let Some(r) = lock().find(c.ns).and_then(existing) { return r; }
        if flags & IPC_CREAT == 0 { return Err(ENOENT); }
    }
    let l = ctl::limits(c.ns);
    if size < 1 || size > l.shmmax { return Err(EINVAL); }
    let pages = size.div_ceil(PAGE);
    let full = |s: &Segs| s.pages.checked_add(pages).map_or(true, |n| n > l.shmall);
    if pages > usize::MAX as u64 / PAGE || lock().find(c.ns).map_or(pages > l.shmall, |s| full(s)) { return Err(ENOSPC); }
    // There are no huge page pools, and more than the whole memory can never be filled.
    if flags & HUGETLB != 0 || pages > mm::buddy::total_pages() as u64 { return Err(ENOMEM); }
    let obj = ShmObj::try_new_sysv(key, pages as usize).ok_or(ENOMEM)?;
    let seg = Seg { mem: Arc::downgrade(&obj), keep: Some(obj.clone()), size, pages, cpid: c.tgid, ctime: now() };
    let o = fscore::synth::try_box(Obj { perm: Perm::new(c, key, flags), t: seg }).ok_or(ENOMEM)?;
    let mut g = lock();
    let r = (|| {
        let s = match g.make(c.ns, Segs::new) { Ok(s) => s, Err(e) => return (Err(e), Some(o)) };
        // Another thread may have made the key's segment meanwhile.
        if let Some(r) = existing(s) { return (r, Some(o)); }
        if full(s) { return (Err(ENOSPC), Some(o)); }
        match s.t.insert(o, l.shmmni as usize) {
            Ok(id) => {
                s.pages += pages;
                if let Some(v) = obj.sysv() { v.id.store(id, Ordering::Relaxed); }
                (Ok(id), None)
            }
            Err((e, o)) => (Err(e), Some(o)),
        }
    })();
    drop(g);
    r.0
}

/// The attach half of shmat(2) before the mapping: the counted hold on the segment, and its size in bytes.
pub fn attach(c: &Caller, id: i32, write: bool, exec: bool) -> Result<(ShmMap, usize), isize> {
    let mem;
    let g = &mut *lock();
    let o = g.find(c.ns).and_then(|s| s.t.get(id)).ok_or(EINVAL)?;
    if !o.perm.allows(c, READ | if write { WRITE } else { 0 } | if exec { 0o111 } else { 0 }) { return Err(EACCES); }
    mem = memory(&o.t).ok_or(EINVAL)?;
    if over(&o.t, &mem) { return Err(EINVAL); }
    Ok((ShmMap::new(mem), (o.t.pages * PAGE) as usize))
}

pub struct Stat {
    pub id: i32, pub perm: Perm, pub size: u64, pub atime: i64, pub dtime: i64, pub ctime: i64,
    pub cpid: u32, pub lpid: u32, pub nattch: u64, rss: u64,
}

fn stat_of(id: i32, o: &Obj<Seg>, m: &ShmObj) -> Option<Stat> {
    let v = m.sysv()?;
    Some(Stat { id, perm: o.perm, size: o.t.size, atime: v.atime(), dtime: v.dtime(), ctime: o.t.ctime, cpid: o.t.cpid,
                lpid: v.lpid(), nattch: v.nattch() as u64, rss: m.resident() as u64 })
}

/// IPC_STAT of identifier `id`; `index`: of the slot `id` names, with `any` without a look at the permissions.
pub fn stat(c: &Caller, id: i32, index: bool, any: bool) -> Result<Stat, isize> {
    let mem;
    let g = &mut *lock();
    let s = g.find(c.ns).ok_or(EINVAL)?;
    let (id, o) = if index { s.t.at(id as usize % IPCMNI) } else { s.t.get(id).map(|o| (id, o)) }.ok_or(EINVAL)?;
    if !any && !o.perm.allows(c, READ) { return Err(EACCES); }
    mem = memory(&o.t).ok_or(EINVAL)?;
    if over(&o.t, &mem) { return Err(EINVAL); }
    stat_of(id, o, &mem).ok_or(EINVAL)
}

pub fn set(c: &Caller, id: i32, n: &NewPerm) -> Result<(), isize> {
    let mut g = lock();
    let o = g.find(c.ns).and_then(|s| s.t.get(id)).ok_or(EINVAL)?;
    if !o.perm.owned(c) { return Err(EPERM); }
    o.perm.set(n);
    o.t.ctime = now();
    Ok(())
}

/// SHM_LOCK / SHM_UNLOCK: nothing is ever swapped out, so only the mode bit changes.
pub fn set_locked(c: &Caller, id: i32, on: bool) -> Result<(), isize> {
    let may_lock = c.capable(CAP_IPC_LOCK);
    let no_limit = may_lock || !on || sched::current_rlimit(sched::task::RLIMIT_MEMLOCK) != 0;
    let mut g = lock();
    let o = g.find(c.ns).and_then(|s| s.t.get(id)).ok_or(EINVAL)?;
    if !may_lock && c.cred.euid != o.perm.uid && c.cred.euid != o.perm.cuid || !no_limit { return Err(EPERM); }
    if on { o.perm.mode |= LOCKED } else { o.perm.mode &= !LOCKED }
    Ok(())
}

/// IPC_RMID: no new attach by key, and gone with the last detach.
pub fn remove(c: &Caller, id: i32) -> Result<(), isize> {
    let mut g = lock();
    let s = g.find(c.ns).ok_or(EINVAL)?;
    let o = s.t.get(id).ok_or(EINVAL)?;
    if !o.perm.owned(c) { return Err(EPERM); }
    let mem = memory(&o.t);
    let gone = if mem.as_ref().and_then(|m| m.sysv()).map_or(true, |v| v.nattch() == 0) { s.drop_seg(id) } else {
        o.perm.mode |= DEST;
        o.perm.key = IPC_PRIVATE;
        o.t.keep = None;
        None
    };
    drop(g);
    drop((gone, mem));
    Ok(())
}

/// What IPC_INFO and SHM_INFO return beside their structures.
pub fn max_index(c: &Caller) -> i32 { lock().find(c.ns).map_or(0, |s| s.t.max_index()) }

/// SHM_INFO: segments, their pages, and the pages that have memory.
pub fn usage(c: &Caller) -> Result<(usize, u64, u64), isize> {
    let v = rows(c.ns)?;
    Ok((v.len(), v.iter().map(|s| s.size.div_ceil(PAGE)).sum(), v.iter().map(|s| s.rss).sum()))
}

fn rows(ns: NsId) -> Result<Vec<Stat>, isize> {
    // The objects are looked at after the lock, so that a last reference is not dropped under it.
    let v = snapshot(|| lock().find(ns).map_or(0, |s| s.t.used), |v: &mut Vec<(Option<Arc<ShmObj>>, Stat)>| {
        let mut g = lock();
        let Some(s) = g.find(ns) else { return };
        for (id, o) in s.t.iter().take(v.capacity()) {
            v.push((memory(&o.t), Stat { id, perm: o.perm, size: o.t.size, atime: 0, dtime: 0, ctime: o.t.ctime, cpid: o.t.cpid, lpid: 0, nattch: 0, rss: 0 }));
        }
    })?;
    let mut out = Vec::new();
    out.try_reserve_exact(v.len()).map_err(|_| ENOMEM)?;
    for (m, s) in v {
        let Some(m) = m else { continue };
        let Some(y) = m.sysv() else { continue };
        out.push(Stat { atime: y.atime(), dtime: y.dtime(), lpid: y.lpid(), nattch: y.nattch() as u64, rss: m.resident() as u64, ..s });
    }
    Ok(out)
}

pub(super) fn proc_show(ns: NsId, u: &sched::ns::IdView, pns: NsId, w: &mut W) -> Result<(), isize> {
    let v = rows(ns)?;
    let _ = w.write_str("       key      shmid perms                  size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime                   rss                  swap\n");
    for s in &v {
        let p = &s.perm;
        let _ = write!(w, "{:10} {:10}  {:4o} {:21} {:5} {:5}  {:5} {:5} {:5} {:5} {:5} {:10} {:10} {:10} {:21} {:21}\n",
            p.key, s.id, p.mode, s.size, sched::pidns::to_v_live(pns, s.cpid), sched::pidns::to_v_live(pns, s.lpid), s.nattch,
            u.from_k_munged(0, p.uid), u.from_k_munged(1, p.gid), u.from_k_munged(0, p.cuid), u.from_k_munged(1, p.cgid),
            s.atime, s.dtime, s.ctime, s.rss * PAGE, 0);
    }
    Ok(())
}
