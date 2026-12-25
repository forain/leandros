//! The tmpfs pool: up to `MAX_TMP_FILES` slots shared by every /tmp, /dev/shm,
//! /run/user name, memfd, dma-buf export and ephemeral /proc snapshot. The
//! per-slot arrays start empty and double on demand (lane tmpfsgrow); a slot
//! index is an inode's identity, so slots never move and the pool never shrinks.
//!
//! Lane tmpfast (2026-10-15). Growing the pool 512 -> 4096 (a9c4743d) made
//! every tmpfs lookup ~8x slower, because each one walked all 4096 slots of
//! ~2.5 KiB (a 2 KiB xattr arena sat inline in every entry), and a path walk
//! does one lookup per component. The pool therefore owns its bookkeeping:
//!
//! * a name index (open addressing, linear probing, backward-shift delete)
//!   from path to slot, holding exactly the *named* slots (`in_use &&
//!   !ephemeral`). `find` is O(1) whether or not the name exists;
//! * `phash[i]`, the hash of slot i's parent path (0 when unnamed), so
//!   getdents walks a dense `u32` array and only reads candidate entries;
//! * an in-use bitmap: free-slot search and whole-pool walks skip empty
//!   slots 64 at a time;
//! * `nalias[o]`, the number of in-use slots whose `link_to` names `o`
//!   (what `tmp_alias_count` used to count with a full scan on every stat);
//! * the xattr arenas, moved to a side table and allocated on first write
//!   (a fixed 2 KiB arena per slot was 8 MiB of BSS, almost all of it zero);
//! * a child index: every named slot is linked into its parent directory's
//!   child list (`parent`/`first`/`next`/`prev`), so "is this directory
//!   empty?" (rmdir, rename onto a directory) is O(1) and a directory
//!   rename visits exactly its subtree instead of the whole pool.
//!
//! Paths and symlink bodies are heap-allocated to their real length, so the
//! limits are Linux's (PATH_MAX, symlink bodies up to PATH_MAX - 1) rather
//! than what a fixed inline buffer per slot could afford.
//!
//! The fields those structures are derived from — `path`, `in_use`,
//! `ephemeral`, `snap`, `link_to` — are private to this module, and an entry cannot
//! be built outside it, so every change to them goes through a `TmpPool`
//! method and the index cannot drift. `TmpPool` derefs to the entry slice,
//! so all other fields are read and written as before.

use core::ops::{Deref, DerefMut};
use sched::share::{Limits, Payer, Refused, Shares};

/// Ceiling of the growable pool (was a fixed 4096; lane tmpfsgrow, L5.8).
/// Slot links are u16 (NIL = u16::MAX, the name index stores slot + 1) and a
/// VMO identity keeps the slot in its low 16 bits, so 32768 is the largest
/// power of two (the name index masks) that fits both.
pub(crate) const MAX_TMP_FILES: usize = 32768;
/// One user holds five eighths of the slots with files that have a name: a checkout or a build in /tmp takes many.
pub(crate) const NAMED_SHARE: usize = MAX_TMP_FILES / 8 * 5;
/// Another eighth is there for slots without a name (memfds, generated /proc files, unlinked files that are open), so a
/// user with a full /tmp can still open those. The last eighth of the pool is for privileged tasks.
pub(crate) const LIMITS: Limits = Limits { max: MAX_TMP_FILES, reserve: MAX_TMP_FILES / 8, share: NAMED_SHARE + MAX_TMP_FILES / 8 };
/// Slots a fresh pool grows to on its first claim; every growth doubles.
const FIRST_CAP: usize = 512;
/// A stored path is shorter than this (PATH_MAX, NUL included).
pub(crate) const MAX_TMP_PATH: usize = crate::PATH_MAX;
/// Longest symlink body: PATH_MAX - 1, as on Linux (`symlink(2)` takes a
/// NUL-terminated string of at most PATH_MAX bytes).
pub(crate) const TMP_LINK_MAX: usize = crate::PATH_MAX - 1;
/// "No slot" in the child index.
const NIL: u16 = u16::MAX;

/// The mount a file is on. It keeps it when it loses its name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TmpMnt {
    /// None: a memfd, a dma-buf, a /proc snapshot.
    Off,
    /// `TMPFS_ROOTS[i]`.
    Root(u8),
    /// The tmpfs instance with this superblock id.
    Inst(u32),
    /// An instance that is gone, with the flags it had.
    Gone(u8),
}

/// What the kernel made a slot for. Nothing a program does to a file, its name included, changes it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Snap {
    /// Not a snapshot: a file, directory, memfd, ...
    No,
    /// Text or directory of /proc; `System`: `PSYS_ORIGIN` has its path.
    Proc,
    System,
    /// Text of a cgroup file (`None`: one of no cgroup, below /sys/kernel/cgroup).
    Cgroup(Option<crate::cgroupfs::Ctl>),
    /// A file of /proc or of a cgroup opened for writing: what a write sets.
    Set(SnapSet),
}
/// With the file it is about. (What a process directory and /proc/sys have are nodes of the synth tree, not snapshots.)
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapSet {
    Cgroup(crate::cgroupfs::Ctl),
    Hvs, DrmHold, Timer, AsFree, KillUnwind, CallTrace,
}

type XattrArena = [u8; xattr::TMP_XATTR_ARENA];
/// What a slot without an arena reads as: no attributes.
static EMPTY_XATTR: XattrArena = [0u8; xattr::TMP_XATTR_ARENA];

const _: () = assert!(MAX_TMP_FILES.is_power_of_two() && FIRST_CAP.is_power_of_two());
const _: () = assert!(MAX_TMP_FILES < u16::MAX as usize);
const _: () = assert!(FIRST_CAP % 64 == 0 && FIRST_CAP <= MAX_TMP_FILES);

pub(crate) struct TmpFileEntry {
    path:     alloc::vec::Vec<u8>,
    in_use:   bool,
    /// Synthetic /proc snapshot parked in the pool under a fake "/tmp/.proc_N"
    /// path, or a nameless inode (unlinked while open or while aliases
    /// remain). Owned by the fd rather than by a name: invisible to lookup and
    /// to getdents64, and freed on close (see `tmp_release_ephemeral`).
    ephemeral: bool,
    snap:     Snap,
    /// Lost its name while still referenced (`make_nameless`): readlink of
    /// a descriptor reads `<path> (deleted)`, as Linux d_path.
    unlinked: bool,
    pub(crate) on: TmpMnt,
    /// Hard-link indirection, stored as owner + 1 so that 0 means "owns its
    /// own bytes" (see `tmp_owner`). Directories are never hard-linked.
    link_to:  usize,
    /// Symlink body (`is_link` only; `len` is its length). A regular file's
    /// bytes are never stored here — they live in `TMP_VMOS[owner]`.
    pub(crate) link:     alloc::vec::Vec<u8>,
    /// Logical size (EOF) of a regular file, or the symlink body length.
    /// Authoritative; mirrored into `TmpVmo.len` whenever a VMO exists.
    pub(crate) len:      usize,
    /// Set by `TmpPool::set_dir`, which counts it for its parent's `st_nlink`.
    pub(crate) is_dir:   bool,
    /// mknod(S_IFIFO) node — reported as S_IFIFO/DT_FIFO, no FIFO semantics.
    pub(crate) is_fifo:  bool,
    /// symlink(2) node; `link[..len]` is the target verbatim.
    pub(crate) is_link:  bool,
    /// AF_UNIX bound-socket node; `sock_id` names the net server's listener.
    pub(crate) is_sock:  bool,
    pub(crate) sock_id:  u64,
    /// mknod(S_IFCHR / S_IFBLK) node: 0 = not a device, 1 = char, 2 = block.
    /// `rdev` is the Linux `dev_t` (see `makedev`). Opening one is redirected
    /// to the driver that owns that number (`devnode_open`).
    pub(crate) devtype:  u8,
    pub(crate) rdev:     u32,
    pub(crate) mode:     u32, // permission bits (rwxrwxrwx), set at creation from umask
    pub(crate) uid:      u32, // owner, set at creation from the creating task's euid
    pub(crate) gid:      u32, // owner group, set at creation from the creating task's egid
    /// `(sec, nsec)` on this kernel's CLOCK_REALTIME. Belong to the
    /// data-owning slot.
    pub(crate) atime: (i64, i64),
    pub(crate) mtime: (i64, i64),
    pub(crate) ctime: (i64, i64),
    /// st_ino: allocated once at claim, never reused while the slot is
    /// recycled, kept across rename; hard links report their owner's.
    pub(crate) ino: u64,
    /// 64-bit object serial: unique over the whole uptime (never wraps, unlike `ino`), so it keys a named
    /// FIFO's ring: a recycled slot or a wrapped inode number never aliases a live ring.
    pub(crate) serial: u64,
    /// The user the slot counts for: who claimed it, whoever owns the file later.
    payer: Option<u32>,
}

impl TmpFileEntry {
    const fn empty() -> Self {
        Self { path: alloc::vec::Vec::new(), in_use: false, ephemeral: false, snap: Snap::No, unlinked: false, on: TmpMnt::Off,
               link_to: 0, link: alloc::vec::Vec::new(), len: 0,
               is_dir: false, is_fifo: false, is_link: false, is_sock: false, sock_id: 0, devtype: 0, rdev: 0,
               mode: 0, uid: 0, gid: 0,
               atime: (0, 0), mtime: (0, 0), ctime: (0, 0), ino: 0, serial: 0, payer: None }
    }
    #[inline] pub(crate) fn path(&self) -> &[u8] { &self.path }
    #[inline] pub(crate) fn in_use(&self) -> bool { self.in_use }
    #[inline] pub(crate) fn ephemeral(&self) -> bool { self.ephemeral }
    #[inline] pub(crate) fn snap(&self) -> Snap { self.snap }
    #[inline] pub(crate) fn unlinked(&self) -> bool { self.unlinked }
    /// Raw hard-link field: owner + 1, or 0 when this slot owns its bytes.
    #[inline] pub(crate) fn link_to(&self) -> usize { self.link_to }
    #[inline] fn named(&self) -> bool { self.in_use && !self.ephemeral }
}

/// FNV-1a, never 0 (0 marks "no parent hash" in `phash`).
fn hash(p: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in p { h = (h ^ b as u32).wrapping_mul(0x0100_0193); }
    if h == 0 { 1 } else { h }
}

/// Parent of a stored path ("/tmp/d/f" -> "/tmp/d"); same rule as `tmp_parent`
/// minus the tmpfs-root special case, which only matters for "/tmp" itself
/// (never a pool entry).
fn parent_of(p: &[u8]) -> &[u8] {
    match p.iter().rposition(|&b| b == b'/') {
        Some(0) => &p[..1],
        Some(i) => &p[..i],
        None => b"",
    }
}

/// The index of the tmpfs root `p`.
fn root_of(p: &[u8]) -> Option<usize> { crate::TMPFS_ROOTS.iter().position(|&r| r == p) }

pub(crate) struct TmpPool {
    e:      alloc::vec::Vec<TmpFileEntry>,
    /// Per-inode xattr arena (see the `xattr` crate), allocated on the first
    /// mutable access. Belongs to the data-owning slot: every xattr op maps
    /// through `tmp_owner()` first.
    xattr:  alloc::vec::Vec<Option<alloc::boxed::Box<XattrArena>>>,
    /// Child index of the named slots. `parent[i]`: the named directory slot
    /// whose path is `parent_of(path(i))`, NIL when that is no pool slot (a
    /// tmpfs root such as /tmp). `first[d]`: head of `d`'s child list;
    /// `next`/`prev`: siblings. Maintained with the name index.
    parent: alloc::vec::Vec<u16>,
    first:  alloc::vec::Vec<u16>,
    next:   alloc::vec::Vec<u16>,
    prev:   alloc::vec::Vec<u16>,
    /// Directories among `d`'s children, for `st_nlink`; `rootdirs` the same for the roots, which have no slot.
    subdirs: alloc::vec::Vec<u16>,
    rootdirs: [u16; crate::TMPFS_ROOTS.len()],
    /// `hash(path)` of a named slot (stale otherwise).
    hash:   alloc::vec::Vec<u32>,
    /// `hash(parent(path))` of a named slot, 0 otherwise.
    phash:  alloc::vec::Vec<u32>,
    /// In-use slots whose `link_to` is `i + 1`.
    nalias: alloc::vec::Vec<u16>,
    used:   alloc::vec::Vec<u64>,
    /// Name index: slot + 1, 0 = empty. `2 * capacity` entries (0 while the
    /// pool is still empty), rebuilt by `grow_to`.
    table:  alloc::vec::Vec<u16>,
    /// In-use slot count.
    count:  usize,
    /// Slots by the user who claimed them, and those of them that have a name.
    users:  Shares,
    named:  Shares,
    /// Last inode number handed out; every claim takes the next one.
    next_ino: u64,
    /// Last object serial handed out (see `TmpFileEntry::serial`).
    next_serial: u64,
}

impl Deref for TmpPool {
    type Target = [TmpFileEntry];
    #[inline] fn deref(&self) -> &[TmpFileEntry] { &self.e }
}
impl DerefMut for TmpPool {
    #[inline] fn deref_mut(&mut self) -> &mut [TmpFileEntry] { &mut self.e }
}

impl TmpPool {
    pub(crate) const fn new() -> Self {
        use alloc::vec::Vec;
        Self { e: Vec::new(), xattr: Vec::new(),
               parent: Vec::new(), first: Vec::new(), next: Vec::new(), prev: Vec::new(),
               subdirs: Vec::new(), rootdirs: [0; crate::TMPFS_ROOTS.len()],
               hash: Vec::new(), phash: Vec::new(), nalias: Vec::new(), used: Vec::new(),
               table: Vec::new(), count: 0, users: Shares::new(), named: Shares::new(), next_ino: 0, next_serial: 0 }
    }

    // ── growth ──────────────────────────────────────────────────────────────

    /// Capacity the next growth reaches; `None` at `MAX_TMP_FILES`.
    pub(crate) fn next_cap(&self) -> Option<usize> {
        let cap = self.e.len();
        if cap >= MAX_TMP_FILES { return None; }
        Some(if cap == 0 { FIRST_CAP } else { (cap * 2).min(MAX_TMP_FILES) })
    }

    /// Grow every per-slot array to `cap` slots (all new slots free) and
    /// rebuild the name index at `2 * cap`. Slot indices never move, so every
    /// `TmpFile { idx }`, inode number and VMO identity stays valid. Returns
    /// false, with the pool unchanged, when the heap cannot supply the memory.
    pub(crate) fn grow_to(&mut self, cap: usize) -> bool {
        let old = self.e.len();
        if cap <= old || cap > MAX_TMP_FILES || !cap.is_power_of_two() || cap % 64 != 0 {
            return false;
        }
        let add = cap - old;
        let mut table: alloc::vec::Vec<u16> = alloc::vec::Vec::new();
        if self.e.try_reserve_exact(add).is_err()
            || self.xattr.try_reserve_exact(add).is_err()
            || self.parent.try_reserve_exact(add).is_err()
            || self.first.try_reserve_exact(add).is_err()
            || self.next.try_reserve_exact(add).is_err()
            || self.prev.try_reserve_exact(add).is_err()
            || self.subdirs.try_reserve_exact(add).is_err()
            || self.hash.try_reserve_exact(add).is_err()
            || self.phash.try_reserve_exact(add).is_err()
            || self.nalias.try_reserve_exact(add).is_err()
            || self.used.try_reserve_exact(add / 64).is_err()
            || table.try_reserve_exact(cap * 2).is_err()
        {
            return false; // lengths untouched: the pool is exactly as before
        }
        self.e.resize_with(cap, TmpFileEntry::empty);
        self.xattr.resize_with(cap, || None);
        self.parent.resize(cap, NIL);
        self.first.resize(cap, NIL);
        self.next.resize(cap, NIL);
        self.prev.resize(cap, NIL);
        self.subdirs.resize(cap, 0);
        self.hash.resize(cap, 0);
        self.phash.resize(cap, 0);
        self.nalias.resize(cap, 0);
        self.used.resize(cap / 64, 0);
        table.resize(cap * 2, 0);
        self.table = table;
        // Re-home every named slot in the bigger index. `hash[i]` is current
        // for named slots; the child lists hold slot numbers and are untouched.
        for i in 0..old {
            if self.e[i].named() { self.table_put(i); }
        }
        self.fsck("grow");
        true
    }

    // ── name index ──────────────────────────────────────────────────────────

    fn index_insert(&mut self, idx: usize) {
        self.hash[idx] = hash(self.e[idx].path());
        self.phash[idx] = hash(parent_of(self.e[idx].path()));
        self.table_put(idx);
        self.link_child(idx);
    }

    /// Put named slot `idx` (its `hash` already set) into the name index.
    /// The index is non-empty: a slot exists only after `grow_to`.
    fn table_put(&mut self, idx: usize) {
        let mask = self.table.len() - 1;
        let mut s = self.hash[idx] as usize & mask;
        while self.table[s] != 0 { s = (s + 1) & mask; }
        self.table[s] = idx as u16 + 1;
    }

    /// Link named slot `idx` into its parent directory's child list.
    fn link_child(&mut self, idx: usize) {
        let p = match self.find(parent_of(self.e[idx].path())) {
            Some(p) if p != idx && self.e[p].is_dir => p,
            _ => { self.parent[idx] = NIL; self.count_dir(idx, true); return; }
        };
        self.parent[idx] = p as u16;
        self.count_dir(idx, true);
        let head = self.first[p];
        self.prev[idx] = NIL;
        self.next[idx] = head;
        if head != NIL { self.prev[head as usize] = idx as u16; }
        self.first[p] = idx as u16;
    }

    /// Named slot `idx`, if it is a directory, comes to (`add`) or leaves the directory it is linked into.
    fn count_dir(&mut self, idx: usize, add: bool) {
        if !self.e[idx].is_dir { return; }
        let p = self.parent[idx];
        let c = if p != NIL { &mut self.subdirs[p as usize] }
            else if let Some(r) = root_of(parent_of(self.e[idx].path())) { &mut self.rootdirs[r] }
            else { return };
        *c = if add { *c + 1 } else { c.saturating_sub(1) };
    }

    /// Slot `idx`, claimed just now, is a directory.
    pub(crate) fn set_dir(&mut self, idx: usize) {
        if self.e[idx].is_dir { return; }
        self.e[idx].is_dir = true;
        if self.e[idx].named() { self.count_dir(idx, true); }
        self.fsck("set_dir");
    }

    /// `st_nlink` of directory slot `idx`: its name, its `.` and the `..` of every directory in it; 0 once it is removed.
    pub(crate) fn dir_nlink(&self, idx: usize) -> u64 {
        if self.e[idx].unlinked { 0 } else { 2 + self.subdirs[idx] as u64 }
    }
    /// The same of the root `TMPFS_ROOTS[r]`; `/run/user`, a root itself, is a directory of `/run`.
    pub(crate) fn root_nlink(&self, r: usize) -> u64 {
        let nested = crate::TMPFS_ROOTS.iter().filter(|p| parent_of(p) == crate::TMPFS_ROOTS[r]).count();
        2 + self.rootdirs[r] as u64 + nested as u64
    }

    /// Undo `link_child`.
    fn unlink_child(&mut self, idx: usize) {
        self.count_dir(idx, false);
        let p = self.parent[idx];
        if p == NIL { return; }
        let (pr, nx) = (self.prev[idx], self.next[idx]);
        if pr != NIL { self.next[pr as usize] = nx; } else { self.first[p as usize] = nx; }
        if nx != NIL { self.prev[nx as usize] = pr; }
        self.parent[idx] = NIL;
        self.prev[idx] = NIL;
        self.next[idx] = NIL;
    }

    fn index_remove(&mut self, idx: usize) {
        self.unlink_child(idx);
        self.phash[idx] = 0;
        let mask = self.table.len() - 1;
        let mut s = self.hash[idx] as usize & mask;
        loop {
            match self.table[s] {
                0 => return, // not indexed (cannot happen for a named slot)
                v if v as usize == idx + 1 => break,
                _ => s = (s + 1) & mask,
            }
        }
        // Backward-shift deletion: pull later members of the probe run into
        // the hole whenever the hole lies on their path from home.
        let mut hole = s;
        let mut j = s;
        loop {
            j = (j + 1) & mask;
            let v = self.table[j];
            if v == 0 { break; }
            let home = self.hash[v as usize - 1] as usize & mask;
            // Can `v` (home `home`, now at `j`) move back to `hole`? Only if
            // `home` is not cyclically in (hole, j].
            let dist_home = j.wrapping_sub(home) & mask;
            let dist_hole = j.wrapping_sub(hole) & mask;
            if dist_home >= dist_hole {
                self.table[hole] = v;
                hole = j;
            }
        }
        self.table[hole] = 0;
    }

    /// The *named* slot with this exact path. Ephemeral /proc snapshots and
    /// nameless inodes are excluded: no user path can name them.
    pub(crate) fn find(&self, path: &[u8]) -> Option<usize> {
        if self.table.is_empty() { return None; } // pool not grown yet
        let mask = self.table.len() - 1;
        let h = hash(path);
        let mut s = h as usize & mask;
        loop {
            let v = self.table[s];
            if v == 0 { return None; }
            let i = v as usize - 1;
            if self.hash[i] == h && self.e[i].path() == path { return Some(i); }
            s = (s + 1) & mask;
        }
    }

    // ── slot lifecycle ──────────────────────────────────────────────────────

    /// Lowest free slot within the current capacity, if any. Callers go
    /// through `crate::tmp_free_slot`, which grows the pool when this is None.
    pub(crate) fn free_slot(&self) -> Option<usize> {
        self.used.iter().enumerate()
            .find(|(_, w)| **w != u64::MAX)
            .map(|(k, w)| k * 64 + (!*w).trailing_zeros() as usize)
    }

    /// May `p` claim one more slot, for a file with a name if `named`?
    pub(crate) fn may_claim(&self, p: Payer, named: bool) -> Result<(), Refused> {
        if named && !p.privileged && self.named.of(p.uid) >= NAMED_SHARE { return Err(Refused::Share); }
        LIMITS.check(p, self.users.of(p.uid), self.count)
    }

    /// In-use slot count.
    pub(crate) fn count(&self) -> usize { self.count }

    /// Reset slot `idx` to a fresh in-use entry with `path` (all other fields
    /// zero, no xattrs), which counts for the calling task's user. Callers have length-checked `path` against `MAX_TMP_PATH`.
    /// False: no memory for the name, and the slot is as it was.
    #[must_use]
    pub(crate) fn claim(&mut self, idx: usize, path: &[u8]) -> bool { self.claim_as(idx, path, Snap::No, false) }
    /// The same for a snapshot of the kernel: an fd-owned slot that no lookup finds. `path` is only what readlink of the fd shows.
    #[must_use]
    pub(crate) fn claim_snap(&mut self, idx: usize, path: &[u8], snap: Snap) -> bool { self.claim_as(idx, path, snap, true) }
    /// The same for a file that never has a name (a dma-buf): `path` is shown as that of a deleted file.
    #[must_use]
    pub(crate) fn claim_nameless(&mut self, idx: usize, path: &[u8]) -> bool {
        if !self.claim_as(idx, path, Snap::No, true) { return false; }
        self.e[idx].unlinked = true;
        true
    }
    fn claim_as(&mut self, idx: usize, path: &[u8], snap: Snap, ephemeral: bool) -> bool {
        // The pool's spin lock is held: the heap cannot wait for memory here.
        let Ok(name) = fscore::room::copy(&path[..path.len().min(MAX_TMP_PATH - 1)]) else { return false };
        self.release(idx);
        let uid = sched::cred::payer().uid;
        // No memory for a new user's count: this one goes uncounted.
        let payer = if !self.users.add(uid) { None }
            else if ephemeral || self.named.add(uid) { Some(uid) }
            else { self.users.sub(uid); None };
        let e = &mut self.e[idx];
        e.payer = payer;
        e.in_use = true;
        e.ephemeral = ephemeral;
        e.snap = snap;
        e.unlinked = false;
        self.next_ino = (self.next_ino + 1) % 0x1000_0000;
        e.ino = 0x2000_0000 + self.next_ino;
        self.next_serial += 1;
        e.serial = self.next_serial;
        e.path = name;
        if !ephemeral { e.on = crate::tmp_mnt_of(path); }
        self.used[idx / 64] |= 1u64 << (idx % 64);
        self.count += 1;
        if !ephemeral { self.index_insert(idx); }
        self.fsck("claim");
        true
    }

    /// Free slot `idx` (no-op when already free). The caller has released
    /// the slot's VMO.
    pub(crate) fn release(&mut self, idx: usize) {
        if !self.e[idx].in_use { return; }
        if self.e[idx].named() { self.unname(idx); }
        let to = self.e[idx].link_to;
        if to != 0 && to - 1 < self.e.len() {
            self.nalias[to - 1] = self.nalias[to - 1].saturating_sub(1);
        }
        self.used[idx / 64] &= !(1u64 << (idx % 64));
        self.count -= 1;
        if let Some(uid) = self.e[idx].payer { self.users.sub(uid); }
        self.e[idx] = TmpFileEntry::empty();
        self.xattr[idx] = None;
        // A directory is released only once empty (rmdir), so no child can
        // still point here; clear the head regardless.
        self.first[idx] = NIL;
        self.subdirs[idx] = 0;
        self.fsck("release");
    }

    /// New paths for named slots, all at once: one may get the path that another one has. A directory comes before what is in it,
    /// and all of that is there too. Callers have length-checked.
    pub(crate) fn set_paths(&mut self, moves: alloc::vec::Vec<(usize, alloc::vec::Vec<u8>)>) {
        for (i, _) in moves.iter().rev() { self.index_remove(*i); }
        for (i, path) in moves {
            self.e[i].on = crate::tmp_mnt_of(&path);
            self.e[i].path = path;
            self.index_insert(i);
        }
        self.fsck("set_paths");
    }

    /// Does named directory slot `dir` have any named child?
    #[inline] pub(crate) fn has_children(&self, dir: usize) -> bool { self.first[dir] != NIL }

    /// Every named slot below directory slot `dir`, parents before their children (a rename must re-path a directory before what it
    /// holds). It allocates nothing: the pool's lock is held.
    pub(crate) fn below(&self, dir: usize) -> impl Iterator<Item = usize> + '_ {
        let mut at = dir;
        core::iter::from_fn(move || {
            let mut to = self.first[at];
            while to == NIL {
                if at == dir { return None; }
                to = self.next[at];
                if to == NIL { at = self.parent[at] as usize; if at == dir { return None; } }
            }
            at = to as usize;
            Some(at)
        })
    }

    /// The first named slot below `dir`, or `dir` itself, that has nothing below it: taken out one after the other, that is all.
    pub(crate) fn leaf(&self, mut dir: usize) -> usize {
        while self.first[dir] != NIL { dir = self.first[dir] as usize; }
        dir
    }

    /// Named slot `idx` leaves the index and its user's count of names.
    fn unname(&mut self, idx: usize) {
        self.index_remove(idx);
        if let Some(uid) = self.e[idx].payer { self.named.sub(uid); }
    }

    /// Drop a slot's name but keep the inode (see `tmp_drop_name`).
    pub(crate) fn make_nameless(&mut self, idx: usize) {
        if self.e[idx].named() { self.unname(idx); }
        self.e[idx].ephemeral = true;
        self.e[idx].unlinked = true;
        self.fsck("make_nameless");
    }

    /// Make in-use slot `idx` a hard-link alias of data-owning slot `owner`.
    pub(crate) fn set_link_to(&mut self, idx: usize, owner: usize) {
        let old = self.e[idx].link_to;
        if old != 0 && old - 1 < self.e.len() {
            self.nalias[old - 1] = self.nalias[old - 1].saturating_sub(1);
        }
        self.e[idx].link_to = owner + 1;
        self.nalias[owner] += 1;
        self.fsck("set_link_to");
    }

    /// Number of in-use slots aliasing data-owning slot `owner`.
    #[inline] pub(crate) fn alias_count(&self, owner: usize) -> usize { self.nalias[owner] as usize }

    // ── walks ───────────────────────────────────────────────────────────────

    /// In-use slot indices from `start`, ascending, skipping free slots a
    /// bitmap word at a time.
    pub(crate) fn used_from(&self, start: usize) -> impl Iterator<Item = usize> + '_ {
        let mut i = start;
        core::iter::from_fn(move || {
            while i < self.e.len() {
                let w = self.used[i / 64] >> (i % 64);
                if w == 0 { i = (i / 64 + 1) * 64; continue; }
                let j = i + w.trailing_zeros() as usize;
                i = j + 1;
                return Some(j);
            }
            None
        })
    }

    /// Named slots from `start` whose parent path is `dir` — exactly, after
    /// the hash pre-filter. Ascending slot order (getdents' cursor).
    pub(crate) fn children_from<'a>(&'a self, dir: &'a [u8], start: usize)
        -> impl Iterator<Item = usize> + 'a
    {
        let ph = hash(dir);
        self.used_from(start)
            .filter(move |&i| self.phash[i] == ph && parent_of(self.e[i].path()) == dir
                    && self.e[i].named())
    }

    // ── xattrs ──────────────────────────────────────────────────────────────

    /// False: slot `idx` never had an extended attribute (true says nothing).
    #[inline] pub(crate) fn has_xattr(&self, idx: usize) -> bool { self.xattr[idx].is_some() }
    /// Slot `idx`'s xattr arena; all zero (no attributes) when it has none.
    #[inline] pub(crate) fn xattr(&self, idx: usize) -> &XattrArena {
        self.xattr[idx].as_deref().unwrap_or(&EMPTY_XATTR)
    }
    /// Slot `idx`'s xattr arena, allocated (empty) on first use.
    #[inline] pub(crate) fn xattr_mut(&mut self, idx: usize) -> &mut XattrArena {
        self.xattr[idx].get_or_insert_with(|| alloc::boxed::Box::new([0u8; xattr::TMP_XATTR_ARENA]))
    }
    /// Entry `idx` and its xattr arena, both mutable (allocating the arena). None: no memory for it.
    #[inline] pub(crate) fn entry_xattr_mut(&mut self, idx: usize)
        -> Option<(&mut TmpFileEntry, &mut XattrArena)>
    {
        if self.xattr[idx].is_none() { self.xattr[idx] = Some(fscore::synth::try_box([0u8; xattr::TMP_XATTR_ARENA])?); }
        Some((&mut self.e[idx], self.xattr[idx].as_deref_mut()?))
    }

    // ── self-check ──────────────────────────────────────────────────────────

    /// Test builds only: `LEANDROS_TMPFSCK=1 ./scripts/build-all.sh` runs
    /// `verify` after every mutation and reports drift on the serial log.
    /// Compiled out otherwise.
    #[inline]
    fn fsck(&self, what: &str) {
        if option_env!("LEANDROS_TMPFSCK").is_some() {
            let bad = self.verify();
            if bad != 0 {
                crate::dbg_str("[VFS] tmpfsck FAILED after ");
                crate::dbg_str(what);
                crate::dbg_str(": ");
                crate::dbg_dec(bad);
                crate::dbg_str("\n");
            }
        }
    }

    /// Recompute every derived structure from the entries and compare.
    /// Returns the number of inconsistencies (0 = healthy). O(N); used by the
    /// census dump and by `tmpfsck` in vfstest.
    pub(crate) fn verify(&self) -> usize {
        let mut bad = 0usize;
        let mut n = 0usize;
        let mut indexed = 0usize;
        let (mut links, mut total_alias) = (0usize, 0usize);
        let (mut dirs, mut rootdirs) = (0usize, [0u16; crate::TMPFS_ROOTS.len()]);
        for i in 0..self.e.len() {
            let e = &self.e[i];
            let bit = self.used[i / 64] >> (i % 64) & 1 == 1;
            if bit != e.in_use { bad += 1; }
            if e.in_use { n += 1; }
            if e.named() {
                indexed += 1;
                if self.find(e.path()).is_none() { bad += 1; }
                if self.phash[i] != hash(parent_of(e.path())) { bad += 1; }
                // Child index: linked under the directory its path names.
                let want = match self.find(parent_of(e.path())) {
                    Some(p) if p != i && self.e[p].is_dir => p as u16,
                    _ => NIL,
                };
                if self.parent[i] != want { bad += 1; }
                if e.is_dir {
                    if want != NIL { dirs += 1; }
                    else if let Some(r) = root_of(parent_of(e.path())) { rootdirs[r] += 1; }
                }
                if want != NIL {
                    let mut c = self.first[want as usize];
                    let mut seen = false;
                    let mut hops = 0;
                    while c != NIL && hops <= self.e.len() {
                        if c as usize == i { seen = true; break; }
                        c = self.next[c as usize];
                        hops += 1;
                    }
                    if !seen { bad += 1; }
                }
            } else if self.phash[i] != 0 || self.parent[i] != NIL { bad += 1; }
            if e.in_use && e.link_to != 0 {
                links += 1;
                if e.link_to - 1 >= self.e.len() || self.nalias[e.link_to - 1] == 0 { bad += 1; }
            }
            total_alias += self.nalias[i] as usize;
        }
        if links != total_alias { bad += 1; }
        if self.subdirs.iter().map(|&n| n as usize).sum::<usize>() != dirs || self.rootdirs != rootdirs { bad += 1; }
        if n != self.count { bad += 1; }
        if self.e.iter().filter(|e| e.payer.is_some()).count() != self.users.total() { bad += 1; }
        if self.e.iter().filter(|e| e.payer.is_some() && e.named()).count() != self.named.total() { bad += 1; }
        if self.table.iter().filter(|&&v| v != 0).count() != indexed { bad += 1; }
        let cap = self.e.len();
        for l in [self.xattr.len(), self.parent.len(), self.first.len(), self.next.len(),
                  self.prev.len(), self.subdirs.len(), self.hash.len(), self.phash.len(), self.nalias.len()] {
            if l != cap { bad += 1; }
        }
        if self.used.len() * 64 != cap { bad += 1; }
        if self.table.len() != if cap == 0 { 0 } else { cap * 2 } { bad += 1; }
        bad
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn pool(names: &[(&[u8], bool)]) -> TmpPool {
        let mut t = TmpPool::new();
        assert!(t.grow_to(FIRST_CAP));
        for (i, (path, dir)) in names.iter().enumerate() {
            (t.e[i].in_use, t.e[i].is_dir, t.e[i].path) = (true, *dir, path.to_vec());
            t.used[i / 64] |= 1 << (i % 64);
            t.count += 1;
            t.index_insert(i);
        }
        assert_eq!(t.verify(), 0);
        t
    }

    /// Two directories with the same names in them, one with a directory more, change places, and then with a file.
    #[test]
    fn exchange() {
        let mut t = pool(&[(b"/tmp/a", true), (b"/tmp/a/s", true), (b"/tmp/a/s/f", false), (b"/tmp/b", true), (b"/tmp/b/s", true),
                           (b"/tmp/b/s/f", false), (b"/tmp/b/s/d", true), (b"/tmp/q", true), (b"/tmp/q/x", false)]);
        let mut swap = |a: usize, b: usize| {
            let (pa, pb) = (t.e[a].path.clone(), t.e[b].path.clone());
            let mut m: Vec<(usize, Vec<u8>)> = Vec::new();
            for (top, from, to) in [(a, &pa, &pb), (b, &pb, &pa)] {
                for i in core::iter::once(top).chain(t.below(top)) { m.push((i, [&to[..], &t.e[i].path[from.len()..]].concat())); }
            }
            t.set_paths(m);
            assert_eq!(t.verify(), 0);
        };
        swap(0, 3);
        swap(0, 8);
        // 0 is /tmp/q/x now, 3 is /tmp/a, and the file 8 is /tmp/b.
        for (p, i) in [(&b"/tmp/q/x/s/f"[..], 2), (b"/tmp/a/s/f", 5), (b"/tmp/a/s/d", 6), (b"/tmp/b", 8), (b"/tmp/q/x", 0)] {
            assert_eq!(t.find(p), Some(i));
        }
        assert!(t.find(b"/tmp/b/s").is_none() && t.find(b"/tmp/q/x/s/d").is_none());
        assert_eq!((t.dir_nlink(7), t.dir_nlink(4), t.dir_nlink(1), t.root_nlink(0)), (3, 3, 2, 4));
    }

    /// The walk below a directory finds all of it, parents first, and nothing beside it; leaf by leaf it can be taken out.
    #[test]
    fn walk() {
        let mut t = pool(&[(b"/tmp/a", true), (b"/tmp/a/s", true), (b"/tmp/a/s/f", false), (b"/tmp/a/s/e", true), (b"/tmp/a/g", false),
                           (b"/tmp/b", true), (b"/tmp/b/x", false), (b"/tmp/a/s/e/z", false), (b"/tmp/a/t", true)]);
        for (dir, n) in [(0, 6), (1, 3), (3, 1), (5, 1), (8, 0)] {
            let got: Vec<usize> = t.below(dir).collect();
            let want: Vec<usize> = (0..9).filter(|&i| i != dir && crate::path_under(&t.e[i].path, &t.e[dir].path)).collect();
            let mut sorted = got.clone();
            sorted.sort();
            assert_eq!((sorted, got.len()), (want, n));
            for (k, &i) in got.iter().enumerate() { let p = t.parent[i] as usize; assert!(p == dir || got[..k].contains(&p)); }
        }
        let mut out = 0;
        loop { let l = t.leaf(0); t.index_remove(l); out += 1; if l == 0 { break; } }
        assert_eq!((out, t.find(b"/tmp/b/x"), t.find(b"/tmp/a/s")), (7, Some(6), None));
    }
}
