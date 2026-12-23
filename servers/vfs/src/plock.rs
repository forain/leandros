//! The table of file locks: flock(2), and the POSIX and OFD record locks of fcntl(2). Only the bookkeeping: what a file is,
//! who waits and who gets woken is up to `lib.rs`. No dependencies, so that servers/vfs-tests runs it on the host.
//!
//! The records of one owner on one file are disjoint, and two that touch have different types (as in Linux
//! `posix_lock_inode`): locking or unlocking part of a range splits the record that covers it, and neighbours of the
//! same type become one.

use alloc::vec::Vec;

/// A database or a build holding one lock per open file hit ENOLCK at 64 locks system-wide.
pub const MAX_LOCKS: usize = if cfg!(test) { 1 << 8 } else { 1 << 16 };

/// The file a lock is on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LockKey {
    /// tmpfs: the pool slot that owns the data (not that of a hard link to it).
    Tmp(usize),
    /// Mounted volume: port and open-file slot, when it does not tell the inode.
    Mount(u32, u32),
    /// Mounted volume: port and inode.
    Ino(u32, u64),
    /// Anything else: a class and what is unique within it.
    Other(u8, u64),
}

/// Who holds or asks for a lock on `key`. `ofd` != 0: an open file description (flock, OFD locks), else the descriptor
/// table `files`, which is a process's own unless it was made with CLONE_FILES (Linux: `current->files`).
/// `flock`: the lock is of flock(2), which has no conflict with the fcntl ones. `pid` is only what F_GETLK reports.
/// `payer`: the user that new records count for.
#[derive(Clone, Copy, Debug)]
pub struct Owner { pub key: LockKey, pub flock: bool, pub pid: u32, pub files: u64, pub ofd: u32, pub payer: u32 }

/// `[start, end)`; an `end` of `u64::MAX` is the end of the file, however long it gets.
#[derive(Clone, Copy, Debug)]
pub struct Lock { pub by: Owner, pub start: u64, pub end: u64, pub exclusive: bool }

impl Lock {
    fn of(&self, o: &Owner) -> bool {
        self.by.key == o.key && self.by.flock == o.flock
            && if o.ofd != 0 { self.by.ofd == o.ofd } else { self.by.ofd == 0 && self.by.files == o.files }
    }
}

/// A request that waits for a POSIX lock: what it asks for, and the thread.
#[derive(Clone, Copy, Debug)]
struct Wait { want: Lock, tid: u32 }

/// Linux `MAX_DEADLK_ITERATIONS`.
const MAX_CHAIN: usize = 10;

pub struct Table { v: Vec<Lock>, waits: Vec<Wait> }

impl Table {
    pub const fn new() -> Self { Table { v: Vec::new(), waits: Vec::new() } }
    pub fn iter(&self) -> impl Iterator<Item = &Lock> { self.v.iter() }
    /// Locks and waiting requests.
    pub fn len(&self) -> usize { self.v.len() + self.waits.len() }

    /// `want` must wait for `blocker`. True: it would wait for ever, because the owner of `blocker` waits, directly or
    /// through others, for a lock of the one who asks (EDEADLK). Else thread `tid` is noted as waiting until `wait_over`.
    /// As on Linux only between POSIX locks, and a longer chain is not followed to its end.
    pub fn wait(&mut self, want: Lock, blocker: Lock, tid: u32) -> bool {
        let mut b = blocker;
        for _ in 0..MAX_CHAIN {
            if b.by.ofd != 0 { break; }
            let Some(w) = self.waits.iter().find(|w| w.want.by.files == b.by.files).map(|w| w.want) else { break };
            let Some(next) = self.conflict(&w.by, w.start, w.end, w.exclusive) else { break };
            if next.by.ofd == 0 && next.by.files == want.by.files { return true; }
            b = next;
        }
        // Without memory the wait is only not seen by others.
        if !self.waits.iter().any(|w| w.tid == tid) && self.waits.try_reserve(1).is_ok() { self.waits.push(Wait { want, tid }); }
        false
    }
    pub fn wait_over(&mut self, tid: u32) { self.waits.retain(|w| w.tid != tid); }
    /// The threads of a process with descriptor table `files` are gone, whatever they waited for.
    pub fn waits_gone(&mut self, files: u64) { self.waits.retain(|w| w.want.by.files != files); }

    /// The first lock of `o` itself in the range.
    pub fn own(&self, o: &Owner, start: u64, end: u64) -> Option<Lock> {
        self.v.iter().filter(|l| l.of(o) && l.start < end && start < l.end).min_by_key(|l| l.start).copied()
    }

    /// The first lock (by offset) of somebody else that `o` would have to wait for. Shared locks do not conflict.
    pub fn conflict(&self, o: &Owner, start: u64, end: u64, exclusive: bool) -> Option<Lock> {
        self.v.iter()
            .filter(|l| l.by.key == o.key && l.by.flock == o.flock && !l.of(o) && l.start < end && start < l.end && (exclusive || l.exclusive))
            .min_by_key(|l| l.start).copied()
    }

    /// Make `[start, end)` of `o`'s locks exclusive, shared or (None) unlocked. The caller has looked for conflicts.
    /// `room(user, mine, used)`: may `user`, who has `mine` of `used` records, have one more? It is asked about what there will
    /// be, and only when that is more than now. The two halves of a split record count for the user the record counted for.
    /// True: somebody may get a lock now that he did not get before. Err: no room, and nothing has changed.
    pub fn set(&mut self, o: &Owner, start: u64, end: u64, exclusive: Option<bool>, room: impl Fn(u32, usize, usize) -> bool) -> Result<bool, ()> {
        let (mut after, mut had, mut has, mut split) = (0, 0, 0, None);
        for l in &self.v {
            let mut stays = true;
            if l.of(o) {
                if Some(l.exclusive) == exclusive {
                    if l.start <= start && end <= l.end { return Ok(false); }
                    stays = end < l.start || l.end < start; // else it becomes part of the new one
                } else if l.start < start && end < l.end { split = Some(l.by.payer); } // at most one is that long
                else { stays = l.start < start || end < l.end; }
            }
            let mine = l.by.payer == o.payer;
            after += stays as usize;
            had += mine as usize;
            has += (mine && stays) as usize;
        }
        let new = exclusive.is_some();
        let own = new as usize + (split == Some(o.payer)) as usize;
        has += own;
        after += new as usize + split.is_some() as usize;
        let more = after.saturating_sub(self.v.len());
        if more > 0 && after > MAX_LOCKS { return Err(()); }
        if own > 0 && (more > 0 || has > had) && !room(o.payer, has - 1, after - 1) { return Err(()); }
        if let Some(p) = split.filter(|p| *p != o.payer) {
            if !room(p, self.v.iter().filter(|l| l.by.payer == p).count(), after - 1) { return Err(()); }
        }
        if more > 0 && self.v.try_reserve(more).is_err() { return Err(()); }
        let (mut from, mut to, mut tail, mut freed) = (start, end, None, false);
        let mut i = 0;
        while i < self.v.len() {
            let l = self.v[i];
            if l.of(o) {
                if Some(l.exclusive) == exclusive {
                    if l.start <= end && start <= l.end {
                        (from, to) = (from.min(l.start), to.max(l.end));
                        self.v.swap_remove(i);
                        continue;
                    }
                } else if l.start < end && start < l.end {
                    freed = true;
                    match (l.start < start, end < l.end) {
                        (false, false) => { self.v.swap_remove(i); continue; }
                        (false, true) => self.v[i].start = end,
                        (true, right) => {
                            self.v[i].end = start;
                            if right { tail = Some(Lock { start: end, ..l }); }
                        }
                    }
                }
            }
            i += 1;
        }
        if let Some(l) = tail { self.v.push(l); }
        if let Some(exclusive) = exclusive { self.v.push(Lock { by: *o, start: from, end: to, exclusive }); }
        Ok(freed)
    }

    /// Drop all of `o`'s locks. True: there were some.
    pub fn drop_owner(&mut self, o: &Owner) -> bool {
        let n = self.v.len();
        self.v.retain(|l| !l.of(o));
        self.v.len() != n
    }

    /// Drop the locks of description `ofd` on one file, and say which; None when it has none left.
    pub fn drop_ofd(&mut self, ofd: u32) -> Option<LockKey> {
        let key = self.v.iter().find(|l| l.by.ofd == ofd)?.by.key;
        self.v.retain(|l| l.by.ofd != ofd || l.by.key != key);
        Some(key)
    }

    /// Does descriptor table `files` hold any POSIX lock?
    pub fn has_posix(&self, files: u64) -> bool { self.v.iter().any(|l| l.by.ofd == 0 && l.by.files == files) }

    /// A POSIX lock of descriptor table `files` on any file, dropped with all it has on that file.
    pub fn drop_files(&mut self, files: u64) -> Option<LockKey> {
        let by = self.v.iter().find(|l| l.by.ofd == 0 && l.by.files == files)?.by;
        self.drop_owner(&by);
        Some(by.key)
    }
}

/// The range of a `struct flock` as `[start, end)`, `base` being the offset that its `l_whence` stands for. Err: errno.
pub fn range(base: i64, l_start: i64, l_len: i64) -> Result<(u64, u64), i32> {
    const EINVAL: i32 = -22;
    const EOVERFLOW: i32 = -75;
    let start = base.checked_add(l_start).ok_or(if l_start > 0 { EOVERFLOW } else { EINVAL })?;
    if start < 0 { return Err(EINVAL); }
    if l_len < 0 {
        let from = start.checked_add(l_len).filter(|f| *f >= 0).ok_or(EINVAL)?;
        return Ok((from as u64, start as u64));
    }
    if l_len == 0 { return Ok((start as u64, u64::MAX)); }
    let last = start.checked_add(l_len - 1).ok_or(EOVERFLOW)?;
    // Up to the largest offset there is: the same as up to the end of the file.
    Ok((start as u64, if last == i64::MAX { u64::MAX } else { last as u64 + 1 }))
}
