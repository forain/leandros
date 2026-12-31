//! `fscore::serve`: the generic request handler of a mounted filesystem (fscommon.md sec. 4,
//! lane fswalk). One [`Serve`] per mount wraps an `Arc<dyn Fs>` and answers the VFS path/fd
//! messages itself: path walk, dcache, icache, open files, stat, getdents, readlink, statfs,
//! access, xattr/ACL gates and handle resolution. A filesystem implements the traits and never
//! sees a path, a user pointer or a permission question.
//!
//! * **Walk**: per component ENOTDIR, MAY_EXEC (ACL aware), ENAMETOOLONG, lookup; relative
//!   symlinks are followed inside the volume (40 hops, ELOOP); an absolute symlink target or a
//!   `..` above the volume root is an *Escape*: the walked path and the continuation are parked
//!   with [`Host::redirect`] and the reply is `LINK_REDIRECT_ERR`; the VFS re-dispatches once
//!   on the continuation. Linux error order: search permission of every directory is checked
//!   before the component's existence (EACCES before ENOENT), a non-directory in the middle is
//!   ENOTDIR before any permission question about it.
//! * **dcache**: `(parent ino, name) -> {ino, gen, negative}` in 1024 hashed buckets of 8 ways,
//!   one lock per bucket, no filesystem call and no filesystem lock on a hit. Entries carry the
//!   `Entry` TTL (`TTL_FOREVER` for local filesystems) and the *epoch* they were made in. The
//!   epoch is the per-mount `Serve::ns_gen`: a legacy namespace-mutating message
//!   ([`Serve::bump_ns_gen`], before and after the call) advances it, so every
//!   older dentry and inode miss at once. [`Serve::inval_entry`] / [`Serve::inval_inode`] are the
//!   remote-invalidation hooks (FUSE notify). An insert is dropped when an invalidation ran
//!   while the filesystem call was in flight (`inval_seq`).
//! * **icache**: `ino -> {Attr, gen, ACL, TTL, name hint}`; the ACL (Linux xattr wire form) is
//!   decoded once per inode by the filesystem's codec and shared as an `Arc`.
//! * **Open files**: one table per mount, `fid -> {ino, dir, pos, path, flags}`.
#![allow(clippy::too_many_arguments)]
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::{Relaxed, SeqCst}};
use ipc::Message;
use spin::Mutex;

use crate::errno::*;
use crate::proto::*;
use crate::traits::Fs;
#[cfg(feature = "kstore")]
use crate::traits::AddressSpaceOps;
use crate::types::*;

mod mutate;
mod sync;
pub use sync::DRAIN_LIMIT_NS;

/// `sched::LINK_REDIRECT_ERR` as a wire reply.
pub const LINK_REDIRECT_ERR: i64 = -4101;
const MAX_LINKS: u32 = 40;

const O_ACCMODE: u64 = 3;
/// Is a file opened with `flags` open for writing?
#[inline]
fn can_write(flags: u64) -> bool { matches!(flags & O_ACCMODE, 1 | 2) }
const O_CREAT: u64 = 0o100;
const O_EXCL: u64 = 0o200;
const O_TRUNC: u64 = 0o1000;
const O_NOFOLLOW: u64 = 0o400000;
const O_DIRECTORY: u64 = 0o200000;
const O_PATH: u64 = 0o10000000;
const O_NOATIME: u64 = 0o1000000;

/// Everything the generic handler needs from the VFS side: user memory, stat layout, clock,
/// credentials, redirect parking. Implemented once by the vfs crate.
pub trait Host: Sync {
    fn cred(&self, pid: u32) -> xattr::Cred;
    /// The real ids (access(2) without AT_EACCESS). Default: the effective credentials.
    fn real_cred(&self, pid: u32) -> xattr::Cred { self.cred(pid) }
    /// The task's real, effective and saved uids and gids; `None`: it acts with other credentials now (an overlay's).
    fn res_ids(&self, _pid: u32) -> Option<([u32; 3], [u32; 3])> { None }
    fn cstr<'a>(&self, p: u64) -> &'a [u8];
    fn put(&self, dst: u64, src: &[u8]) -> bool;
    fn write_stat(&self, ptr: u64, ino: u64, a: &Attr);
    fn write_statfs(&self, ptr: u64, s: &StatFs);
    fn now_ns(&self) -> u64;
    /// mntiso-strict: a symlink met in a namespace-resolved call is answered `VFS_ELINKRACE`.
    fn strict_links(&self) -> bool;
    /// Has task `pid` the capability `cap` in the user namespace `userns`?
    fn capable_in(&self, _pid: u32, _userns: u32, _cap: u32) -> bool { false }
    /// Park (walked path, continuation) for the VFS to re-dispatch on.
    fn redirect(&self, walked: &[u8], to: &[u8]);
    /// [`Host::redirect`] of a walk that has followed `links` links, those of [`Host::links_used`] included.
    fn redirect_after(&self, walked: &[u8], to: &[u8], _links: u32) { self.redirect(walked, to) }
    /// The links that the call followed before this walk of `full`: it goes on after a redirect. A call with two paths has one count
    /// for each, told apart by where `full` lies in memory (as [`Host::cstr`] gave it).
    fn links_used(&self, _full: &[u8]) -> u32 { 0 }
    /// The walk of `full` stands in the directory `dir` (host paths, `dir` without links) and goes on to `name`, or up by `..`. Where
    /// something else is mounted, by another way than the text of `full` says: the path there, for a redirect.
    fn step_leads(&self, _full: &[u8], _dir: &[u8], _name: &[u8]) -> Option<Vec<u8>> { None }
    /// Are the caller's walks looked at ([`Host::walked`])? Then none of them is answered from a cache of whole paths.
    fn watched(&self) -> bool { false }
    /// A walk of the caller found the inodes `chain`, from the root of the volume at `port` to the object. `acts`: the call goes on
    /// from there to open, create, remove, rename or link; the numbers of the inodes it then works on are these. False: they are not
    /// what the caller was allowed, and nothing may be done (`VFS_ELINKRACE`).
    fn walked(&self, _port: u32, _chain: &[u64], _acts: bool) -> bool { true }
    /// The same for the two files that a rename has found under its names: inode and type (S_IFMT).
    fn renames(&self, _src: (u64, u32), _dst: Option<(u64, u32)>) -> bool { true }
    /// Can `step_leads` have an answer for `name` in some directory? Cheap: it is asked for every name behind a link.
    fn may_lead(&self, _name: &[u8]) -> bool { false }
    /// Does some mount refuse to follow links (nosymfollow)? Then a call that did not come through the VFS's own look at the path
    /// (`open_direct`, `stat_direct`) must not follow one, wherever it is: it may lead to that mount.
    fn links_checked(&self) -> bool { false }
    /// Is something mounted on the name `path` (a host path without links)? Then it cannot be removed or renamed.
    fn mounted_on(&self, _path: &[u8]) -> bool { false }
    /// The caller's chroot root as a host path (empty or "/" = not chrooted).
    fn jail_root(&self) -> Vec<u8> { Vec::new() }
    /// The caller is chrooted (`jail_root` longer than "/"), without building the path.
    fn jailed(&self) -> bool { self.jail_root().len() > 1 }
    /// The directory the way to the file `path` led through when the file is a mount of its own (a bind of one file): the
    /// one that holds the mount point. None: the one the file is in.
    fn file_mount_dir(&self, _path: &[u8]) -> Option<xattr::FileMeta> { None }
    /// The calling thread is inside the kernel's own exec open (Linux `open_exec`/FMODE_EXEC): the open of a regular
    /// file needs MAY_EXEC on the inode, not read. Set only by the kernel, never by an open flag.
    fn exec_open(&self) -> bool { false }
    /// The exec open found the file unreadable for the caller (Linux `would_dump`: the image is not dumpable).
    fn exec_unreadable(&self) {}
    fn log(&self, _s: &str) {}
    /// The locks (start, end, exclusive) that programs have on file `ino` of the mount at `port`, those of fcntl(2) (`posix`) and of
    /// flock(2) (`flock`), added to `out`. False: no memory.
    fn file_locks(&self, _port: u32, _ino: u64, _posix: bool, _flock: bool, _out: &mut Vec<(u64, u64, bool)>) -> bool { true }
    /// A named-FIFO pipe ring keyed `(port, payload)` (the open reply's `gen24 << 32 | ino32`) is still in use (open end or
    /// buffered data). Default: always, so nothing is ever pruned.
    fn fifo_busy(&self, _port: u32, _payload: u64) -> bool { true }
    /// `old` was renamed to `new` in the mount at `port` (`exchange`: and `new` to `old`): `inos` (0: none) are what moved, a device
    /// or a directory at least.
    fn dev_renamed(&self, _port: u32, _inos: [u64; 2], _old: &[u8], _new: &[u8], _exchange: bool) {}
    /// The calling task (thread), and whether a task still runs (a zombie does not): what an exited one left is dropped, a pending
    /// FIFO id or a hold on the names of a sticky directory.
    fn cur_tid(&self) -> u32 { 0 }
    fn task_alive(&self, _tid: u32) -> bool { true }
    /// When the task `tid` started; None: none runs. Tells a task from a later one with the same number.
    fn task_start(&self, tid: u32) -> Option<u64> { self.task_alive(tid).then_some(0) }
    /// Copy `n` bytes of user memory at `src`.
    fn get(&self, _src: u64, _n: usize) -> Option<Vec<u8>> { None }
    /// `get` telling a refused allocation (ENOMEM) from a faulting source (EFAULT).
    fn get_errno(&self, src: u64, n: usize) -> Result<Vec<u8>, Errno> { self.get(src, n).ok_or(EFAULT) }
    /// May the caller open the file whose real name is `path` ([`OPEN_ASK`])? Called where Linux has `fsnotify_open_perm`: its rights
    /// are checked, and nothing is opened or changed yet. May sleep. 0, or `-errno`.
    fn may_open(&self, _path: &[u8], _isdir: bool) -> i64 { 0 }
}
/// The fourth argument of `VFS_OPEN`: ask [`Host::may_open`]. The open file gets its real name, without links.
pub const OPEN_ASK: u64 = 1;
/// In the fourth word of the reply to `VFS_OPEN`: the open has made the file.
pub const OPEN_CREATED: u64 = 1;

/// May `caller` use a mount that belongs to `uid`/`gid` alone (FUSE without `allow_other`)? Linux
/// `fuse_permissible_uidgid`: the real, effective and saved ids must all be the owner's, so the daemon can neither watch
/// nor stall a set-id program that the owner starts.
pub fn owner_ok(host: &dyn Host, caller: u32, c: &xattr::Cred, uid: u32, gid: u32) -> bool {
    c.euid == uid && c.egid == gid && host.res_ids(caller).map_or(true, |(u, g)| u == [uid; 3] && g == [gid; 3])
}

/// Total live `FifoIds` entries over every mount (`/proc/kobjcount` `fifoids`).
pub static FIFO_IDS_TOTAL: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
const FIFO_ID_BASE: u32 = 0x8000_0000;
const FIFO_SWEEP_MIN: usize = 64;
/// Compact ring ids for FIFO inodes with big node ids, with an explicit life cycle:
/// * `id` hands an id out PENDING: it records the opening task (`pend`), one record per open in flight.
/// * The open path ends with `ack` (its ring is registered, or the open failed, or the reply was discarded and the open
///   redone): that record goes and, with none left, the entry is ACTIVE.
/// * A sweep never frees an entry with a PENDING record whose task is still alive (a record of a dead task is orphaned
///   by that task's exit and dropped), and frees an ACTIVE one only when the VFS reports its ring idle (`fifo_busy`).
///
/// An id therefore never names two FIFOs while an open of either is in flight or a pipe on it is open. An idle FIFO simply
/// gets an id again on its next open.
#[derive(Default)]
struct FifoIds { map: alloc::collections::BTreeMap<(u64, u64), (u32, Vec<u32>)>, by_id: alloc::collections::BTreeMap<u32, (u64, u64)>, free: Vec<u32>, next: u32 }
impl Drop for FifoIds { fn drop(&mut self) { FIFO_IDS_TOTAL.fetch_sub(self.map.len(), Relaxed); } }
/// What `FifoIds` needs from the host (a trait so a host unit test can stub it).
trait FifoEnv {
    fn cur_tid(&self) -> u32;
    fn task_alive(&self, tid: u32) -> bool;
    fn fifo_busy(&self, port: u32, payload: u64) -> bool;
}
impl<T: Host + ?Sized> FifoEnv for T {
    fn cur_tid(&self) -> u32 { Host::cur_tid(self) }
    fn task_alive(&self, tid: u32) -> bool { Host::task_alive(self, tid) }
    fn fifo_busy(&self, port: u32, payload: u64) -> bool { Host::fifo_busy(self, port, payload) }
}
impl FifoIds {
    fn id<H: FifoEnv + ?Sized>(&mut self, host: &H, port: u32, ino: u64, gen: u64) -> Option<u32> {
        let tid = host.cur_tid();
        if let Some(e) = self.map.get_mut(&(ino, gen)) { e.1.push(tid); return Some(e.0); }
        if self.map.len() >= FIFO_SWEEP_MIN {
            let dead: Vec<(u64, u64)> = self.map.iter_mut().filter_map(|(k, e)| {
                e.1.retain(|t| host.task_alive(*t));
                if e.1.is_empty() && !host.fifo_busy(port, ((k.1 & 0xff_ffff) << 32) | e.0 as u64) { Some(*k) } else { None }
            }).collect();
            for k in dead { if let Some(e) = self.map.remove(&k) { self.by_id.remove(&e.0); self.free.push(e.0); FIFO_IDS_TOTAL.fetch_sub(1, Relaxed); } }
        }
        let id = match self.free.pop() {
            Some(i) => i,
            None => { let n = FIFO_ID_BASE.checked_add(self.next)?; self.next += 1; n }
        };
        self.map.insert((ino, gen), (id, alloc::vec![tid]));
        self.by_id.insert(id, (ino, gen));
        FIFO_IDS_TOTAL.fetch_add(1, Relaxed);
        Some(id)
    }
    /// The open that was handed `id` is over (see the type docs).
    fn ack<H: FifoEnv + ?Sized>(&mut self, host: &H, id: u32) {
        let Some(k) = self.by_id.get(&id) else { return };
        let Some(e) = self.map.get_mut(k) else { return };
        let tid = host.cur_tid();
        match e.1.iter().position(|t| *t == tid) { Some(i) => { e.1.swap_remove(i); } None => {} }
    }
}

/// `root` (a host path) lies within the volume mounted at `prefix`: its volume-relative form.
fn jail_in_volume<'a>(prefix: &str, root: &'a [u8]) -> Option<&'a [u8]> {
    let pb = prefix.as_bytes();
    if pb == b"/" { return Some(root); }
    if root == pb { return Some(b""); }
    if root.starts_with(pb) && root.get(pb.len()) == Some(&b'/') { return Some(&root[pb.len()..]); }
    None
}


// ── caches ──────────────────────────────────────────────────────────────────────────────────

const DBUCKETS: usize = 1024;
const GSH: usize = 1024;
#[inline] fn gi_ino(ino: u64) -> usize { (ino.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize }

const LC_CPUS: usize = 16;
const LC_N: usize = 32;
const LC_NAME: usize = 31; // 63 grew the per-CPU entry: vp4b perfab stat_hot_t1 vfs.fast=0 +3..16% (keep 31)
#[derive(Clone, Copy)]
struct LcEnt { cg: u64, ng: u64, ig: u64, epoch: u64, dir: u64, nlen: u8, name: [u8; LC_NAME], ino: u64, attr: Attr }
#[repr(align(128))]
struct LcPart { busy: core::sync::atomic::AtomicBool, e: core::cell::UnsafeCell<[Option<LcEnt>; LC_PN]> }
unsafe impl Sync for LcPart {}
/// The entries of a CPU are in `LC_PARTS` blocks of `LC_PN`.
const LC_PARTS: usize = 2;
const LC_PN: usize = LC_N / LC_PARTS;
type LcTab = Split<LcPart, { LC_CPUS * LC_PARTS }, 1>;
type DTab = Split<Mutex<Bucket<DEnt>>, { DBUCKETS / 64 }, 64>;
type ITab = Split<Mutex<Bucket<IEnt>>, { IBUCKETS / 64 }, 64>;
/// Kinds for the lock checker. Nobody holds two locks of one of them.
static DC: spin::held::LockKey = spin::held::LockKey("dentry cache bucket");
static IC: spin::held::LockKey = spin::held::LockKey("inode cache bucket");
static NC: spin::held::LockKey = spin::held::LockKey("no-capability cache shard");
static FT: spin::held::LockKey = spin::held::LockKey("open file table shard");
type Gens = Split<AtomicU64, { GSH / 512 }, 512>;
const IBUCKETS: usize = 512;
const WAYS: usize = 8;

/// `gen`: the generation of `ino` when the name was found. The name may be gone by now and the number another file's.
/// `seen`: a negative entry that has answered a lookup before (the next one keeps it per CPU, see `lookup_child`).
struct DEnt { parent: u64, name: Box<[u8]>, ino: u64, gen: u32, neg: bool, seen: bool, expires: u64, epoch: u64 }
struct IEnt {
    ino: u64, attr: Attr, acl: Option<Arc<Vec<u8>>>, expires: u64, epoch: u64,
    parent: u64, name: Box<[u8]>,
}
/// `N` values in one block of at most a page: for more pages in a row the heap gives up after a few rounds when memory is
/// fragmented. `None` when it has none.
fn block<T, const N: usize>(f: &impl Fn() -> T) -> Option<Box<[T; N]>> {
    const { assert!(N * core::mem::size_of::<T>() <= crate::room::BLOCK) };
    let mut v = Vec::new();
    v.try_reserve_exact(N).ok()?;
    v.extend((0..N).map(|_| f()));
    v.into_boxed_slice().try_into().ok()
}
/// A table of `P * N` entries in `P` blocks: every mount makes these.
struct Split<T, const P: usize, const N: usize>([Box<[T; N]>; P]);
impl<T, const P: usize, const N: usize> Split<T, P, N> {
    fn new(f: impl Fn() -> T) -> Option<Self> {
        let mut v = Vec::new();
        v.try_reserve_exact(P).ok()?;
        for _ in 0..P { v.push(block(&f)?); }
        v.try_into().ok().map(Split)
    }
    fn iter(&self) -> impl Iterator<Item = &T> { self.0.iter().flat_map(|b| b.iter()) }
}
impl<T, const P: usize, const N: usize> core::ops::Index<usize> for Split<T, P, N> {
    type Output = T;
    #[inline]
    fn index(&self, i: usize) -> &T { &self.0[i / N][i % N] }
}

struct Bucket<T> { v: Vec<T>, hand: usize }
impl<T> Bucket<T> {
    const fn new() -> Self { Bucket { v: Vec::new(), hand: 0 } }
    /// Runs under the bucket's spin lock, where the heap cannot wait: without memory a new entry is not kept.
    fn put(&mut self, e: T, same: impl Fn(&T) -> bool) {
        if let Some(i) = self.v.iter().position(|x| same(x)) { self.v[i] = e; return; }
        if self.v.len() < WAYS { let _ = crate::room::push(&mut self.v, e); return; }
        self.hand = (self.hand + 1) % WAYS;
        self.v[self.hand] = e;
    }
}

/// Regular files that were seen without file capabilities (see `Serve::drop_caps`): per shard a count of the changes, so that an
/// answer from before one is not kept, and the last few inode numbers. A number that is given to a new file stays right: a new
/// file has none.
struct NoCap(Split<Mutex<(u64, [Option<u64>; 4], usize)>, 2, 32>);
impl NoCap {
    fn new() -> Option<NoCap> { Some(NoCap(Split::new(|| Mutex::new((0, [None; 4], 0)))?)) }
    fn sh(&self, ino: u64) -> &Mutex<(u64, [Option<u64>; 4], usize)> { &self.0[fnv(ino, b"") % 64] }
    fn has(&self, ino: u64) -> bool { self.sh(ino).lock_keyed(&NC).1.contains(&Some(ino)) }
    fn gen(&self, ino: u64) -> u64 { self.sh(ino).lock_keyed(&NC).0 }
    /// `gen`: what `gen` said before the filesystem was asked.
    fn put(&self, ino: u64, gen: u64) {
        let mut s = self.sh(ino).lock_keyed(&NC);
        if s.0 != gen || s.1.contains(&Some(ino)) { return; }
        let at = s.2 % 4;
        s.1[at] = Some(ino);
        s.2 = at + 1;
    }
    fn forget(&self, ino: u64) {
        let mut s = self.sh(ino).lock_keyed(&NC);
        s.0 += 1;
        for e in s.1.iter_mut() { if *e == Some(ino) { *e = None; } }
    }
}

fn fnv(parent: u64, name: &[u8]) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ parent.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // Eight bytes at a time: every name on a path is hashed at least once per call. The length goes in, so that a name and the
    // same name with zero bytes behind it differ.
    let mut it = name.chunks_exact(8);
    let mut mix = |w: u64| { h = (h ^ w).wrapping_mul(0xff51_afd7_ed55_8ccd); h ^= h >> 32; };
    for c in &mut it { mix(u64::from_le_bytes(c.try_into().unwrap())); }
    let r = it.remainder();
    let mut w = [0u8; 8];
    w[..r.len()].copy_from_slice(r);
    mix(u64::from_le_bytes(w) ^ (name.len() as u64) << 56);
    h as usize
}

/// What the icache hands out.
#[derive(Clone)]
pub struct IView { pub attr: Attr, pub gen: u32, pub acl: Option<Arc<Vec<u8>>> }
#[derive(Clone)]
pub struct Node { pub ino: u64, pub v: IView }
/// The tries of one call by path that met ESTALE ([`Serve::retry`]); `at`: the epoch before this try, for a remote file system.
struct Again { left: Cell<u32>, free: Cell<u32>, at: Cell<Option<u64>> }

/// A directory or a regular file of a canonical-path mount that `pid` opened as `rel`, for its next open (`Serve::open_dir_memo`): good while the file
/// system's `dir_key` is `key`, which covers the caller, the walk and the directory.
pub struct DirMemo { key: (u64, u64), pid: u32, follow: bool, rel: Vec<u8>, ino: u64, dir: bool, path: Vec<u8>, cx: Cx }
impl DirMemo {
    /// The host path of what was opened, without links.
    pub fn name(&self) -> &[u8] { &self.path }
}
const DIR_MEMOS: usize = 16;
/// The length of `p` after its first name, with the slash. None: it has one name.
fn below(p: &[u8]) -> Option<usize> { let p = p.strip_prefix(b"/").unwrap_or(p); Some(p.len() - p.iter().position(|&c| c == b'/')?) }
/// Does `p` begin with a number, a process of /proc?
fn by_number(p: &[u8]) -> bool { p.strip_prefix(b"/").unwrap_or(p).first().is_some_and(|c| c.is_ascii_digit()) }

/// One remembered walk (see `Serve::walk_memo_ns`): the key is the path, the caller (pid and every credential field the permission
/// checks read) and the walk flags; the value is the result with its canonical path.
struct WMemo {
    rel: Vec<u8>, pid: u32, follow: bool, strict: bool,
    euid: u32, egid: u32, ngroups: u8, groups: [u32; xattr::NGROUPS_MAX], caps: u64, host_root: bool, vns: u16,
    cgen: u64, epoch: u64, expires: u64, node: Node, canon: Vec<u8>,
    /// `dir_key` before the walk, until `open_direct_canon` takes it.
    key: Option<(u64, u64)>,
}
const WMEMO_MAX: usize = 4;

pub enum Wr { E(Errno), Redirect }
impl From<Errno> for Wr { fn from(e: Errno) -> Wr { Wr::E(e) } }

/// `oflags`: the `OpenFlags` the file system answered at open.
/// The open-file table: slots in blocks of one page, the free ones in a list through the slots (open/close are O(1), not a scan of
/// every open file, and a close allocates nothing).
#[derive(Default)]
struct FileTab { v: Vec<FChunk>, /** first free slot + 1, 0: none */ free: u32 }
/// Slots of one block.
const FCHUNK: usize = 32;
type FChunk = Box<[Slot; FCHUNK]>;
/// `next`: the free slot after this one + 1, while this one is free.
struct Slot { f: Option<OFile>, next: u32 }
/// Slots of one shard (a file id has 16 bits for them).
const FMAX: usize = 1 << 16;
impl FileTab {
    /// Slot index of `fid` (the low 16 bits; the bits above name the shard, see `Files`).
    fn get(&self, fid: usize) -> Option<&Option<OFile>> { let i = fid & 0xffff; self.v.get(i / FCHUNK).map(|c| &c[i % FCHUNK].f) }
    fn get_mut(&mut self, fid: usize) -> Option<&mut Option<OFile>> { let i = fid & 0xffff; self.v.get_mut(i / FCHUNK).map(|c| &mut c[i % FCHUNK].f) }
    fn iter(&self) -> impl Iterator<Item = &Option<OFile>> { self.v.iter().flat_map(|c| c.iter().map(|s| &s.f)) }
    fn iter_mut(&mut self) -> impl Iterator<Item = &mut Option<OFile>> { self.v.iter_mut().flat_map(|c| c.iter_mut().map(|s| &mut s.f)) }
    fn len(&self) -> usize { self.v.len() * FCHUNK }
    /// Put `f` into a free slot; it stays in `f` when there is none.
    fn insert(&mut self, f: &mut Option<OFile>) -> Option<usize> {
        let i = self.free.checked_sub(1)? as usize;
        let s = &mut self.v[i / FCHUNK][i % FCHUNK];
        s.f = Some(f.take()?);
        self.free = s.next;
        Some(i)
    }
    /// Another block of free slots. The caller made room for it in `v`.
    fn add(&mut self, mut c: FChunk) {
        let first = self.len();
        for (k, s) in c.iter_mut().enumerate() { s.next = if k + 1 < FCHUNK { (first + k + 2) as u32 } else { self.free }; }
        self.free = first as u32 + 1;
        self.v.push(c);
    }
    fn remove(&mut self, fid: u64) -> Option<OFile> {
        let i = (fid & 0xffff) as usize;
        let s = &mut self.v.get_mut(i / FCHUNK)?[i % FCHUNK];
        let f = s.f.take()?;
        s.next = self.free;
        self.free = i as u32 + 1;
        Some(f)
    }
}

/// The open-file table in `FSHARDS` shards (lane vp5): a file id is `shard << 16 | slot`, so open/close on different CPUs
/// take different locks. An open picks the shard of its CPU; every later access finds it again from the id.
const FSHARDS: usize = 8;
/// Answer of an open that came when the mount was just ending ([`Serve::shut_unless`]), never seen by user space: the VFS
/// translates the path again and no longer comes to this mount.
pub const VFS_ESHUT: i32 = -4102;
/// What the handler of a port answers once its mount has no `Serve` any more: an open looks its path up again, the rest is EIO.
pub fn ended_reply(msg: &Message) -> Message { reply(if msg.tag == VFS_OPEN { VFS_ESHUT as i64 } else { -5 }) }
#[repr(align(64))]
struct FShard(Mutex<FileTab>);
/// Why [`Serve::end_when_flushed`] did not end the mount.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EndErr { Used, Flush }
struct Files([FShard; FSHARDS + 1], /** How many open files have a path of this class (`npath`): an unlink of a file nobody has open looks at none. */ Box<[AtomicU32; NPATHS]>,
    /** `TAKES`, `ENDING`, `GONE` or `SHUT`: read with a shard locked before a file goes in. Who changes it looks at the shards
    afterwards: either that one sees the file, or the opener the change. */ AtomicU32,
    /** The opens that wait and have no file yet (`Pin`). */ Arc<Pins>);
/// The count of the [`Pin`]s of a mount, which may outlive its `Serve`. `turn` is held to add one, and to change the state from `TAKES`:
/// of an open and an unmount that come together exactly one is told to give way.
#[derive(Default)]
struct Pins { n: AtomicUsize, turn: Mutex<()>, /** For the release hook; 0: not mounted yet. */ port: AtomicU32 }
/// An open in progress ([`Serve::hold_open`]) or an open FIFO, which the mount has no file of: the mount is in use, as with a file open. Dropped under any lock, by any task.
pub struct Pin(Arc<Pins>);
impl Clone for Pin {
    /// One more of a mount that this one keeps in use: allowed whatever becomes of the mount.
    fn clone(&self) -> Pin { self.0.n.fetch_add(1, SeqCst); Pin(self.0.clone()) }
}
impl Drop for Pin {
    /// The last one tells the release hook, as the close of a file does: the call that ends finishes a detached mount.
    fn drop(&mut self) {
        // (Read before: the mount may end with the count.)
        let port = self.0.port.load(Relaxed);
        if self.0.n.fetch_sub(1, SeqCst) == 1 { if port != 0 { release_hook(port); } else { crate::detach::kick(); } }
    }
}
const TAKES: u32 = 0;
/// The mount is being unmounted (`Serve::end_opens`): a new open waits for how that ends.
const ENDING: u32 = 1;
const GONE: u32 = 2;
/// The mount ends and has left the path tree, or is about to (`Serve::shut_unless`): a new open is `VFS_ESHUT`.
const SHUT: u32 = 3;
/// `SHUT`, and the file system is being ended or has ended (`Serve::shutdown`): what it answers from now on means nothing.
const DOWN: u32 = 4;
const NPATHS: usize = 256;
/// The class of an open file's path: its length and its last eight bytes.
fn npath(p: &[u8]) -> usize {
    let t = &p[p.len().saturating_sub(8)..];
    let mut w = [0u8; 8];
    w[..t.len()].copy_from_slice(t);
    ((u64::from_le_bytes(w) ^ p.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize
}
impl FShard {
    /// Memory for more slots is taken without the lock, under which the heap could not wait for it. EAGAIN: `state` is not `TAKES`.
    fn insert(&self, f: &mut Option<OFile>, state: &AtomicU32) -> Result<usize, Errno> {
        let (mut chunk, mut spare) = (None, Vec::new());
        loop {
            let mut g = self.0.lock_keyed(&FT);
            if state.load(SeqCst) != TAKES { return Err(EAGAIN); }
            if let Some(i) = g.insert(f) { return Ok(i); }
            if g.len() >= FMAX { return Err(Errno(24)); }
            let n = g.v.len() + 1;
            if chunk.is_some() && crate::room::fits(&mut g.v, &mut spare, 1) {
                if let Some(c) = chunk.take() { g.add(c); }
                return g.insert(f).ok_or(ENOMEM);
            }
            let full = g.v.capacity() < n;
            drop(g);
            if full { spare = crate::room::grown(n).map_err(|_| ENOMEM)?; }
            if chunk.is_none() { chunk = Some(block(&|| Slot { f: None, next: 0 }).ok_or(ENOMEM)?); }
        }
    }
}
impl Files {
    fn new(paths: Box<[AtomicU32; NPATHS]>, pins: Arc<Pins>) -> Self { Files(core::array::from_fn(|_| FShard(Mutex::new(FileTab::default()))), paths, AtomicU32::new(TAKES), pins) }
    #[inline]
    fn lock(&self, fid: u64) -> spin::MutexGuard<'_, FileTab> {
        // A fid naming no shard hits the extra shard, which never holds a file: EBADF, not an alias of a real shard.
        let s = (fid >> 16) as usize;
        self.0[if s < FSHARDS { s } else { FSHARDS }].0.lock_keyed(&FT)
    }
    /// The id of `f` in the table. ENOMEM: no memory for more slots; EMFILE: every shard is full; ENOENT: the mount is gone (it
    /// was there when the name was looked up; now the name leads nowhere); `VFS_ESHUT`: look the name up again; EINTR: killed while it waited for an unmount to end.
    fn insert(&self, f: OFile) -> Result<usize, Errno> {
        let s0 = crate::registry::rd_cpu() % FSHARDS;
        // Counted before it can be found, and until it no longer can.
        let class = &self.1[npath(&f.path)];
        class.fetch_add(1, SeqCst);
        let (mut f, mut err) = (Some(f), Errno(24));
        let mut k = 0;
        while k < FSHARDS {
            let s = (s0 + k) % FSHARDS;
            match self.0[s].insert(&mut f, &self.2) {
                Ok(i) => return Ok(s << 16 | i),
                Err(e) if e == EAGAIN => {
                    match self.2.load(SeqCst) { GONE => { err = ENOENT; break; } SHUT | DOWN => { err = Errno(-VFS_ESHUT); break; } _ => {} }
                    if !moment() { err = Errno(4); break; }
                    continue;
                }
                Err(e) => if err != ENOMEM { err = e }
            }
            k += 1;
        }
        class.fetch_sub(1, SeqCst);
        Err(err)
    }
    fn remove(&self, fid: u64) -> Option<OFile> {
        let f = self.lock(fid).remove(fid)?;
        self.1[npath(&f.path)].fetch_sub(1, SeqCst);
        Some(f)
    }
    /// May a file be open by exactly this path?
    fn named(&self, p: &[u8]) -> bool { self.1[npath(p)].load(SeqCst) != 0 }
    /// `f` may change the path.
    fn each_mut(&self, mut f: impl FnMut(&mut OFile)) {
        for s in &self.0[..FSHARDS] {
            for o in s.0.lock_keyed(&FT).iter_mut().flatten() {
                let was = npath(&o.path);
                f(o);
                let is = npath(&o.path);
                if is != was { self.1[is].fetch_add(1, SeqCst); self.1[was].fetch_sub(1, SeqCst); }
            }
        }
    }
    fn any(&self, f: impl Fn(&OFile) -> bool) -> bool { self.0[..FSHARDS].iter().any(|s| s.0.lock_keyed(&FT).iter().flatten().any(|o| f(o))) }
    /// No file goes in any more, if none is in.
    fn end(&self) -> bool {
        if self.leave(ENDING).is_err() { return false; }
        // An insert that saw `TAKES` had its shard locked: its file is seen here.
        // The pins last: one may be made while a file that is closed then keeps the mount (`pin_used`).
        let none = !self.any(|_| true) && self.3.n.load(SeqCst) == 0;
        if !none { self.take_again(); }
        none
    }
    /// The state from `TAKES` to `to`. Err: the state it has. Who has a pin by then is in the count.
    fn leave(&self, to: u32) -> Result<u32, u32> {
        let _t = self.3.turn.lock();
        self.2.compare_exchange(TAKES, to, SeqCst, SeqCst)
    }
    /// EAGAIN: an unmount is being tried.
    fn pin(&self) -> Result<Option<Pin>, Errno> {
        let _t = self.3.turn.lock();
        match self.2.load(SeqCst) {
            TAKES => { self.3.n.fetch_add(1, SeqCst); Ok(Some(Pin(self.3.clone()))) }
            GONE => Ok(None),
            SHUT | DOWN => Err(Errno(-VFS_ESHUT)),
            _ => Err(EAGAIN),
        }
    }
    /// While the caller has a file of the mount open: no unmount that is being tried can succeed. None: it was ended by force.
    fn pin_used(&self) -> Option<Pin> {
        let _t = self.3.turn.lock();
        if matches!(self.2.load(SeqCst), GONE | DOWN) { return None; }
        self.3.n.fetch_add(1, SeqCst);
        Some(Pin(self.3.clone()))
    }
    fn take_again(&self) { let _ = self.2.compare_exchange(ENDING, TAKES, SeqCst, SeqCst); }
    fn clear(&self) {
        let _ = self.2.compare_exchange(ENDING, GONE, SeqCst, SeqCst);
        let _ = self.2.compare_exchange(SHUT, DOWN, SeqCst, SeqCst);
        for s in &self.0[..FSHARDS] {
            let mut g = s.0.lock_keyed(&FT);
            for f in g.iter().flatten() { self.1[npath(&f.path)].fetch_sub(1, SeqCst); }
            g.v.clear();
            g.free = 0;
        }
    }
    fn sum(&self, f: impl Fn(&FileTab) -> usize) -> usize { self.0[..FSHARDS].iter().map(|s| f(&s.0.lock_keyed(&FT))).sum() }
}

/// Locks for the names of sticky directories, by inode number.
const NAME_LOCKS: usize = 16;
/// A lock that is held across calls of the filesystem: it sleeps.
struct NameLock {
    #[cfg(feature = "kstore")] l: sched::ksync::KRawMutex,
    #[cfg(not(feature = "kstore"))] l: core::sync::atomic::AtomicBool,
}
#[cfg(feature = "kstore")]
impl NameLock {
    const fn new() -> NameLock { NameLock { l: sched::ksync::KRawMutex::new() } }
    /// False: the caller was killed while it waited.
    fn lock(&self) -> bool { self.l.lock_killable() }
    fn unlock(&self) { self.l.unlock() }
}
/// Host tests and builds without the scheduler.
#[cfg(not(feature = "kstore"))]
impl NameLock {
    const fn new() -> NameLock { NameLock { l: core::sync::atomic::AtomicBool::new(false) } }
    fn lock(&self) -> bool { while self.l.swap(true, SeqCst) { core::hint::spin_loop(); } true }
    fn unlock(&self) { self.l.store(false, SeqCst) }
}
/// On a REMOTE mount: (directory, thread, start of that thread). A thread that waits for its server can be killed at any time and
/// gives nothing back then, so an entry counts only while its thread runs; the number alone may be another thread's by now.
type FarNames = Mutex<Vec<(u64, u32, u64)>>;
/// Wait a moment for another thread; false: the caller was killed.
#[cfg(feature = "kstore")]
pub fn moment() -> bool {
    if sched::signal::fatal_signal_pending() { return false; }
    sched::kthread::msleep(1);
    true
}
#[cfg(not(feature = "kstore"))]
pub fn moment() -> bool { core::hint::spin_loop(); true }
/// The locks of up to two directories, see [`Serve::hold_names`].
struct NameHold<'a> { near: [Option<&'a NameLock>; 2], far: Option<(&'a FarNames, u32)> }
impl Drop for NameHold<'_> {
    fn drop(&mut self) {
        for l in self.near.iter().rev().flatten() { l.unlock(); }
        if let Some((t, me)) = self.far { t.lock().retain(|e| e.1 != me); }
    }
}

struct OFile { ino: u64, dir: bool, pos: u64, path: Vec<u8>, fh: Fh, flags: u64, oflags: u32, sbseq: u32, /** sample of the inode's write-back error sequence (`Serve::fsync_with`) */ wbseq: u32,
    by: By,
    /// How many open files have the handle `fh`, once another one was made with it (`Serve::dup_file`).
    share: Option<Arc<AtomicU32>>,
    /// A directory: it was listed from the start before, and the listing it gives again while that holds (`DirSink::keep`).
    listed: bool, held: Option<Arc<crate::synth::Held>> }

/// Who opened a file (Linux `f_cred`): fsuid, fsgid and the user namespace, whose id is not given out again while the file is open.
struct By { uid: u32, gid: u32, ns: u32,
    #[cfg(feature = "kstore")] held: bool }
impl By {
    #[cfg(not(feature = "kstore"))]
    fn new(cx: &Cx) -> By { By { uid: cx.fsuid, gid: cx.fsgid, ns: cx.userns } }
    #[cfg(feature = "kstore")]
    fn new(cx: &Cx) -> By {
        let held = cx.userns != 0 && sched::ns::hold_checked(0, cx.userns as sched::ns::NsId);
        // (One that is gone already: only the host's capabilities count.)
        By { uid: cx.fsuid, gid: cx.fsgid, ns: if held { cx.userns } else { 0 }, held }
    }
}
#[cfg(feature = "kstore")]
impl Drop for By { fn drop(&mut self) { if self.held { sched::ns::put_raw(self.ns as sched::ns::NsId); } } }

/// The owner of the inode, or CAP_FOWNER over it: who may read without a trace (O_NOATIME, Linux `inode_owner_or_capable`).
fn owns(c: &xattr::Cred, v: &IView) -> bool { c.euid == v.attr.uid || c.cap_inode(xattr::CAP_FOWNER, v.attr.uid, v.attr.gid) }

/// Is `path` what `open_tmpfile` put down for the unnamed inode `ino`, `<dir>/#tmpfile:<ino>` (with an "x" after it: never to be named)?
fn unnamed_path(ino: u64, path: &[u8]) -> bool {
    path.rsplit(|&b| b == b'/').next().and_then(|n| n.strip_prefix(b"#tmpfile:".as_slice()))
        .map(|n| n.strip_suffix(mutate::TMPFILE_EXCL).unwrap_or(n))
        .and_then(|n| core::str::from_utf8(n).ok()).and_then(|n| n.parse::<u64>().ok()) == Some(ino)
}

/// Cache statistics (`/proc`-style counters for the perf notes): one cache line per CPU. Counters shared by all CPUs were a line
/// bouncing between them (cross-L3 it cost more than the lookup itself).
#[derive(Default)]
pub struct Stats([StatCell; 16]);
#[repr(align(64))]
#[derive(Default)]
struct StatCell([AtomicU64; 5]);
#[derive(Clone, Copy)]
pub enum Stat { DHit, DMiss, DNeg, IHit, IMiss }
impl Stats {
    #[inline]
    fn bump(&self, s: Stat) { self.0[crate::registry::rd_cpu() % self.0.len()].0[s as usize].fetch_add(1, Relaxed); }
    pub fn get(&self, s: Stat) -> u64 { self.0.iter().map(|c| c.0[s as usize].load(Relaxed)).sum() }
}

/// A value with cache lines of its own. Every change of names writes these fields of [`Serve`]; every walk reads its neighbours,
/// which would leave the reader's cache with each write. (128: x86 fetches lines in pairs.)
#[repr(align(128))]
struct Apart<T>(T);
impl<T> core::ops::Deref for Apart<T> { type Target = T; #[inline(always)] fn deref(&self) -> &T { &self.0 } }

pub struct Serve {
    /// Different for every `Serve` since boot (a port is used again after an unmount).
    id: u64,
    pub fs: Arc<dyn Fs>,
    /// Points at a leaked `&'static str` cell (replaced, never freed, by a pivot_root): read lock-free on every call.
    prefix: core::sync::atomic::AtomicPtr<&'static str>,
    /// A second prefix paths may still arrive with (null: none): the old one after [`Serve::move_prefix`] (an op routed
    /// before the move), or the coming one while a move is under way ([`Serve::expect_prefix`]). Leaked like `prefix`.
    alt_prefix: core::sync::atomic::AtomicPtr<&'static str>,
    /// What the doors of the volume begin with (`Registry::add_door`; null: it never had one), up to the number that tells them apart.
    /// An open file keeps the door it was opened by in its path, so that names relative to it stay on its mount.
    door: core::sync::atomic::AtomicPtr<&'static str>,
    pub info: FsInfo,
    /// Read-only now (starts as `info`'s RDONLY; a remount flips it, see `set_ro`).
    ro: core::sync::atomic::AtomicBool,
    root: u64,
    noperm: bool,
    /// `nodev` of the volume's first mount: device nodes cannot be opened (EACCES). The VFS, which opens the device, asks
    /// for it: a further mount or a bind mount of the volume has its own answer.
    pub nodev: core::sync::atomic::AtomicBool,
    /// MS_NOSUID | MS_NODEV | MS_NOEXEC of the mount. Here and not only in the mount table, for files open past an unmount.
    pub mnt_flags: core::sync::atomic::AtomicU8,
    /// Set up in a user namespace other than the initial one: nodev through every mount of the volume, for as long as it is there.
    pub untrusted: core::sync::atomic::AtomicBool,
    /// FIFO inodes whose node id is >= 2^31 (a FUSE daemon picks any 64-bit id): (ino, gen) -> compact ring id >= 2^31,
    /// so the open reply's `gen24 << 32 | ino32` key stays unique. An id is recycled only once its ring is idle (see `FifoIds`).
    fifo_ids: Mutex<FifoIds>,
    /// Record the symlink-resolved path in open files (`/proc/self/fd` shows where a link led, as Linux d_path).
    pub canon: core::sync::atomic::AtomicBool,
    /// Under strict links, still follow a symlink whose target is one plain name of its own directory (`/proc/self` -> `<tgid>`):
    /// it cannot leave the directory, so there is no resolution race for the namespace walker to redo.
    pub strict_samedir: core::sync::atomic::AtomicBool,
    /// Lifetime (ns) of a remembered canonical walk (0: off): a hot open of the same path by the same caller skips the walk while
    /// no cache changed (`cgen`), the namespace is the same and the lifetime holds. Only for mounts whose dentries expire (/proc).
    pub walk_memo_ns: AtomicU64,
    /// Reads of this mount need the reader's pid only: `VFS_READ` gets a `Cx` without credentials.
    pub lean_read: core::sync::atomic::AtomicBool,
    walk_memo: Mutex<Vec<WMemo>>,
    /// Remembered directory opens, by a hash of the caller and the path.
    dir_memo: [Mutex<Option<Arc<DirMemo>>>; DIR_MEMOS],
    /// See [`Serve::hold_names`].
    names: Apart<[NameLock; NAME_LOCKS]>,
    far_names: FarNames,
    ns_gen: AtomicU64,
    /// Extra epoch source (a `fn() -> u64` as usize, 0 = none): folded into every cache epoch, so a mount whose attributes follow
    /// outside state (/proc owners follow task credentials) drops its cached entries when that state moves.
    ext_epoch: Option<fn() -> u64>,
    /// See [`set_own_names`](Self::set_own_names).
    own_names: Option<fn() -> bool>,
    inval_seq: Apart<AtomicU64>,
    /// Bumped by every change of the dentry/inode caches (invalidations, fills): validates `lc`.
    cgen: Apart<AtomicU64>,
    /// Per-CPU lookup caches: the whole result of a hot `lookup_child` without touching the shared bucket locks.
    lc: LcTab,
    /// Sharded validity of the component entries of `lc` (lane cu4): `ngen[h(dir,name)]` moves when that dentry is
    /// invalidated, `igen[h(ino)]` when that inode's cached attributes are. A create/unlink then kills only its own
    /// entries instead of every per-CPU entry (`cgen`, which still validates the whole-path entries).
    ngen: Gens,
    igen: Gens,
    /// `pgen[h(dir,name)]` moves when a name of that shard comes into being (a positive dentry is put): validates the negative
    /// component entries of `lc` together with `ngen`. A create cannot move `ngen` itself, its own seed is guarded by it.
    pgen: Gens,
    /// Per shard of `ngen`: how many names a create, link or mknod brought to the dentry cache. They leave `ngen` alone.
    made: Gens,
    nocap: NoCap,
    dc: DTab,
    ic: ITab,
    files: Files,
    pub stats: Stats,
    /// `FsFeatures::PCREAD`: reads of regular files take the generic page-cache path.
    pcread: bool,
    /// Inodes a stacking fs redirected a shared mapping of (their mapped stores live under the REAL key): reads of them
    /// skip this mount's own page cache (`any` is the one relaxed load every other read pays).
    nocache: Mutex<alloc::collections::BTreeSet<u64>>,
    nocache_any: core::sync::atomic::AtomicBool,
    /// The mount's port (set by `register`) and its superblock id once bound (`u32::MAX`: not yet);
    /// the page-cache key needs both.
    port: core::sync::atomic::AtomicU32,
    sb: core::sync::atomic::AtomicU32,
    /// `set_owner_only`: when set, only callers with exactly these effective ids reach the filesystem
    /// (FUSE without `allow_other`). Packed `1 << 63 | uid << 32 | gid`; 0 = open to everyone.
    owner_gate: core::sync::atomic::AtomicU64,
    /// The mount's port handler is plain `Serve::handle`: the VFS may call `open_direct` / `close_direct` instead of a message.
    direct: core::sync::atomic::AtomicBool,
    /// ServeFast may write (`pwrite_fid`) and fstat (`fstat_fid`) without the message round trip (knob `serve.fastw`).
    fastw: core::sync::atomic::AtomicBool,
    /// Only `open_direct` / `close_direct` may bypass the message (a mount whose handler wraps `Serve::handle` for the other
    /// operations, e.g. to map error codes of replies).
    direct_open: core::sync::atomic::AtomicBool,
    /// Some open directory held its listing once (`DirSink::keep`): the others need not look for one.
    lists_held: core::sync::atomic::AtomicBool,
    /// The filesystem has nodes numbered from `INO_ALIAS` on (one was shown).
    aliases: core::sync::atomic::AtomicBool,
    /// Per-inode error state of the generic page-cache path.
    maps: crate::filemap::Mappings,
    /// Whole-mount syncs running now; the top bit: the mount is being torn down, no new one starts (`serve/sync.rs`).
    syncs: core::sync::atomic::AtomicU32,
    /// The mount writes a local medium (`set_local_rw`): `changes` counts the operations changing it now (`changing`).
    local_rw: core::sync::atomic::AtomicBool,
    changes: Apart<core::sync::atomic::AtomicU32>,
}

/// The permission bits (`r`=4, `w`=2, `x`=1) that owner, group and other ALL grant. A request inside this set
/// passes `access_check` for any credential when no ACL applies: owner, group and other each grant it, the x-on-file
/// rule of root is satisfied by any x bit, and CAP_DAC_OVERRIDE only adds. (Exhaustively tested against `access_check`.)
#[inline(always)]
pub fn perm_all(mode: u32) -> u8 { ((mode >> 6) & (mode >> 3) & mode & 7) as u8 }

/// Credentials of the caller, built on first use: a walk and open that every caller may do never needs them.
pub struct LazyCred<'a> {
    host: &'a dyn Host,
    pid: u32,
    bc: Option<&'a xattr::Cred>,
    bx: Option<&'a Cx>,
    c: core::cell::OnceCell<xattr::Cred>,
    x: core::cell::OnceCell<Cx>,
    /// The device node an open answered with its number (`-DEVNODE_BASE` codes).
    node: core::cell::Cell<DevNode>,
    /// The short walk followed a link.
    linked: core::cell::Cell<bool>,
    /// The open asks [`Host::may_open`].
    ask: core::cell::Cell<bool>,
    /// The short walk went through a gate: its result is for this moment.
    gated: core::cell::Cell<bool>,
}
/// Which inode of a mount a device was opened through. `ino` 0: not known.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct DevNode { pub ino: u64, pub gen: u32 }
impl DevNode {
    /// From the reply of a `VFS_OPEN` message (behind the result code).
    pub fn of_reply(m: &Message) -> DevNode {
        let mut i = [0u8; 8];
        let mut g = [0u8; 4];
        i.copy_from_slice(&m.data[8..16]);
        g.copy_from_slice(&m.data[16..20]);
        DevNode { ino: u64::from_le_bytes(i), gen: u32::from_le_bytes(g) }
    }
    fn put(self, m: &mut Message) {
        m.data[8..16].copy_from_slice(&self.ino.to_le_bytes());
        m.data[16..20].copy_from_slice(&self.gen.to_le_bytes());
    }
}
impl<'a> LazyCred<'a> {
    pub fn new(host: &'a dyn Host, pid: u32) -> Self {
        LazyCred { host, pid, bc: None, bx: None, c: core::cell::OnceCell::new(), x: core::cell::OnceCell::new(), node: Default::default(), linked: Default::default(), ask: Default::default(), gated: Default::default() }
    }
    fn built(host: &'a dyn Host, pid: u32, c: &'a xattr::Cred, cx: &'a Cx) -> Self {
        LazyCred { host, pid, bc: Some(c), bx: Some(cx), c: core::cell::OnceCell::new(), x: core::cell::OnceCell::new(), node: Default::default(), linked: Default::default(), ask: Default::default(), gated: Default::default() }
    }
    /// The credential was materialised (so a walk cannot be cred-independent).
    fn is_built(&self) -> bool { self.bc.is_some() || self.c.get().is_some() }
    pub fn cred(&self) -> &xattr::Cred {
        match self.bc { Some(c) => c, None => self.c.get_or_init(|| self.host.cred(self.pid)) }
    }
    pub fn cx(&self) -> &Cx {
        match self.bx { Some(x) => x, None => self.x.get_or_init(|| mkcx(self.pid, self.cred())) }
    }
}

const ROOT_KEY: u64 = u64::MAX;
const PC_KEY: u64 = u64::MAX - 1;
/// `ino` of a negative path-cache entry (a walk that ended in ENOENT).
const PC_NEG: u64 = u64::MAX - 2;
/// Called after every open file is released (close, close_flush, close_direct), possibly under the SERVES read guard:
/// the hook may only note the mount's port and wake a waiter (used to reap lazily unmounted mounts).
static RELEASE_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub fn set_release_hook(f: fn(u32)) { RELEASE_HOOK.store(f as usize, SeqCst); }
fn release_hook(port: u32) {
    let p = RELEASE_HOOK.load(SeqCst);
    if p != 0 { let f: fn(u32) = unsafe { core::mem::transmute(p) }; f(port); }
}
/// `fscore.pcache=`: 0 off, 1 on (default), 2 verify (every hit is re-walked and compared; mismatches counted, the fresh result used).
static PCACHE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(1);
static PC_MISMATCH: AtomicU64 = AtomicU64::new(0);
static PC_VERIFIED: AtomicU64 = AtomicU64::new(0);
pub fn set_pcache_mode(m: u8) { PCACHE.store(m, Relaxed); }
/// `fscore.pattr=`: 0 off (drop the parent's cached attributes and re-fetch), 1 on (default: replace them in place with
/// the attributes the filesystem computed inside the mutation's own lock hold), 2 verify (replace, then `getattr` and
/// compare; mismatches counted and logged, the fresh attributes used).
static PATTR: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(1);
static PA_VERIFIED: AtomicU64 = AtomicU64::new(0);
static PA_MISMATCH: AtomicU64 = AtomicU64::new(0);
static PA_PUBLISHED: AtomicU64 = AtomicU64::new(0);
static PA_RACED: AtomicU64 = AtomicU64::new(0);
static PA_SKIPPED: AtomicU64 = AtomicU64::new(0);
/// Verify-mode compares skipped because `inval_seq` moved (another mutation raced the compare).
pub fn pattr_skipped() -> u64 { PA_SKIPPED.load(Relaxed) }
pub fn set_pattr_mode(m: u8) { PATTR.store(m, Relaxed); }
/// `fscore.fillg=`: 1 (default) fill and mutator-seed guards are the per-shard generations (`ngen[h(dir,name)]` for a
/// dentry, `igen[h(ino)]` for attributes), so a mutation of an unrelated name or inode cannot cancel them; 0 restores the
/// mount-wide `inval_seq` guard. READDIRPLUS-style `seed_fill` (remote filesystems) always uses `inval_seq`.
static FILLG: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(1);
/// Attribute guard of a seed: `Auto` reads the shard now, `Pre(g)` is the shard generation read before the call,
/// `Seq(q)` seeds only while `inval_seq == q` (creates).
#[derive(Clone, Copy)] pub(crate) enum Ia { Auto, Pre(u64), Seq(u64) }
/// Answers to a lookup that a change of the mount overtook, so that their attributes were not kept (`Serve::iview_found`).
static ATTR_OVERTAKEN: AtomicU64 = AtomicU64::new(0);
pub fn attr_overtaken() -> u64 { ATTR_OVERTAKEN.load(Relaxed) }
pub fn set_fillg_mode(m: u8) { FILLG.store(m, Relaxed); }
#[inline] fn fillg() -> bool { FILLG.load(Relaxed) != 0 }
/// (attribute sets published in place, dropped instead because the inode's generation moved, compared in verify mode, mismatches).
pub fn pattr_stats() -> (u64, u64, u64, u64) { (PA_PUBLISHED.load(Relaxed), PA_RACED.load(Relaxed), PA_VERIFIED.load(Relaxed), PA_MISMATCH.load(Relaxed)) }
/// (hits compared in verify mode, mismatches found).
pub fn pcache_verify_stats() -> (u64, u64) { (PC_VERIFIED.load(Relaxed), PC_MISMATCH.load(Relaxed)) }

fn mkcx(pid: u32, c: &xattr::Cred) -> Cx {
    let mut cx = Cx { pid, fsuid: c.euid, fsgid: c.egid, caps: c.caps, userns: c.view.ns as u32, ..Cx::default() };
    cx.set_groups(c.groups());
    cx
}

/// `path` under `old` (not "/") spelled under `new`; None when it does not lie under `old`.
fn rebase_path(path: &[u8], old: &str, new: &str) -> Option<Vec<u8>> {
    let ob = old.as_bytes();
    if ob == b"/" || !path.starts_with(ob) || !(path.len() == ob.len() || path[ob.len()] == b'/') { return None; }
    let rest = &path[ob.len()..];
    let mut p = Vec::with_capacity(new.len() + rest.len());
    if new != "/" { p.extend_from_slice(new.as_bytes()); }
    p.extend_from_slice(rest);
    if p.is_empty() { p.push(b'/'); }
    Some(p)
}

fn rel<'a>(prefix: &str, path: &'a [u8]) -> &'a [u8] {
    let pb = prefix.as_bytes();
    if path.starts_with(pb) && (path.len() == pb.len() || path.get(pb.len()) == Some(&b'/') || pb == b"/") {
        &path[pb.len()..]
    } else { path }
}

fn normalize(p: &[u8]) -> Vec<u8> {
    let mut st: Vec<&[u8]> = Vec::new();
    for c in p.split(|&b| b == b'/') {
        match c { b"" | b"." => {} b".." => { st.pop(); } _ => st.push(c) }
    }
    let mut o = Vec::new();
    for c in &st { o.push(b'/'); o.extend_from_slice(c); }
    if o.is_empty() { o.push(b'/'); }
    o
}

fn dirname(p: &str) -> &[u8] {
    let b = p.as_bytes();
    match b.iter().rposition(|&c| c == b'/') { Some(0) | None => b"/", Some(i) => &b[..i] }
}

fn arg(m: &Message, n: usize) -> u64 { u64::from_le_bytes(m.data[n * 8..n * 8 + 8].try_into().unwrap()) }
/// The argument words with which a caller inside the kernel (an overlay over a path) says for what owner, group and mode it
/// checked the rights: a change by path (chmod, chown, utimens, xattr) is made only while they are the same, else EAGAIN.
const SEEN: usize = 6;
pub fn put_seen(m: &mut Message, s: &SetAttr) {
    if s.mask & sa::IF_SAME == 0 { return; }
    m.data[SEEN * 8..SEEN * 8 + 8].copy_from_slice(&s.size.to_le_bytes());
    m.data[SEEN * 8 + 8..SEEN * 8 + 16].copy_from_slice(&s.ctime_ns.to_le_bytes());
}
/// What [`put_seen`] left in `m`. The mode holds the file type, so it is 0 only when nothing is to be compared.
pub fn seen(m: &Message) -> SetAttr {
    let mode = arg(m, SEEN + 1);
    if mode == 0 { return SetAttr::default(); }
    SetAttr { mask: sa::IF_SAME, size: arg(m, SEEN), ctime_ns: mode as i64, ..SetAttr::default() }
}
#[inline(always)]
fn reply(v: i64) -> Message {
    let mut m = Message::empty();
    m.data[0..8].copy_from_slice(&(v as u64).to_le_bytes());
    m
}
#[inline(always)]
fn erv(e: Errno) -> i64 { e.neg() }
#[inline(always)]
fn rv(v: i64) -> i64 { v }
#[inline(always)]
fn er(e: Errno) -> Message { reply(e.neg()) }
fn is_stale(m: &Message) -> bool { m.data[..8] == ESTALE.neg().to_le_bytes() }

/// Requests that change the namespace or data of a filesystem.
pub fn is_mutating(tag: u64) -> bool {
    matches!(tag,
        VFS_WRITE | VFS_PWRITE | VFS_MKDIR | VFS_MKNOD | VFS_UNLINK | VFS_RMDIR | VFS_RENAME | VFS_FTRUNCATE
        | VFS_FALLOCATE | VFS_SYMLINK | VFS_LINK | VFS_CHMOD | VFS_LCHMOD | VFS_FCHMOD
        | VFS_CHOWN | VFS_LCHOWN | VFS_FCHOWN | VFS_SETXATTR | VFS_LSETXATTR
        | VFS_FSETXATTR | VFS_REMOVEXATTR | VFS_LREMOVEXATTR | VFS_FREMOVEXATTR
        | VFS_UTIMENS | VFS_LUTIMENS | VFS_FUTIMENS | VFS_COPY_RANGE | VFS_TRUNCATE)
}

/// The changes by path whose lookup has an answer of its own before "read-only" ([`Serve::handle`]).
fn looks_up_first(tag: u64) -> bool {
    matches!(tag, VFS_MKDIR | VFS_MKNOD | VFS_SYMLINK | VFS_LINK | VFS_CHMOD | VFS_LCHMOD | VFS_CHOWN | VFS_LCHOWN | VFS_SETXATTR
        | VFS_LSETXATTR | VFS_REMOVEXATTR | VFS_LREMOVEXATTR | VFS_UTIMENS | VFS_LUTIMENS | VFS_TRUNCATE)
}

/// The memory of a [`Serve`], its caches included. A mount takes it before it makes anything: later nothing is refused.
pub struct Room {
    me: Arc<core::mem::MaybeUninit<Serve>>,
    ngen: Gens,
    igen: Gens,
    pgen: Gens,
    made: Gens,
    paths: Box<[AtomicU32; NPATHS]>,
    pins: Arc<Pins>,
    nocap: NoCap,
    lc: LcTab,
    dc: DTab,
    ic: ITab,
}
// Here so that a check without code generation sees it, with every feature. 16: the counts of the Arc.
const _: () = assert!(core::mem::size_of::<Serve>() + 16 <= crate::room::BLOCK && core::mem::size_of::<[Slot; FCHUNK]>() <= crate::room::BLOCK);
impl Room {
    /// -ENOMEM when memory is too fragmented (or gone).
    pub fn take() -> Result<Room, i32> { Self::get().ok_or(-12) }
    fn get() -> Option<Room> {
        Some(Room {
            me: Arc::try_new_uninit().ok()?,
            ngen: Split::new(|| AtomicU64::new(1))?,
            igen: Split::new(|| AtomicU64::new(1))?,
            pgen: Split::new(|| AtomicU64::new(1))?,
            made: Split::new(|| AtomicU64::new(0))?,
            paths: block(&|| AtomicU32::new(0))?,
            pins: crate::room::arc(Pins::default()).ok()?,
            nocap: NoCap::new()?,
            lc: Split::new(|| LcPart { busy: core::sync::atomic::AtomicBool::new(false), e: core::cell::UnsafeCell::new([None; LC_PN]) })?,
            dc: Split::new(|| Mutex::new(Bucket::new()))?,
            ic: Split::new(|| Mutex::new(Bucket::new()))?,
        })
    }
}

impl Serve {
    /// [`Serve::in_room`] for the tests, where memory does not run out.
    pub fn new(fs: Arc<dyn Fs>, prefix: &'static str) -> Arc<Serve> {
        match Room::take() { Ok(r) => Self::in_room(r, fs, prefix), Err(_) => panic!("no memory for a Serve") }
    }
    /// The `Serve` of a mount of `fs` at `prefix`.
    pub fn in_room(room: Room, fs: Arc<dyn Fs>, prefix: &'static str) -> Arc<Serve> {
        let Room { mut me, ngen, igen, pgen, made, paths, pins, nocap, lc, dc, ic } = room;
        let info = fs.info();
        let root = fs.root().0;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let sv = Serve {
            id: NEXT.fetch_add(1, Relaxed),
            noperm: info.features.has(FsFeatures::NOPERM), ro: core::sync::atomic::AtomicBool::new(info.features.has(FsFeatures::RDONLY)), nodev: core::sync::atomic::AtomicBool::new(false), mnt_flags: core::sync::atomic::AtomicU8::new(0), untrusted: core::sync::atomic::AtomicBool::new(false), fifo_ids: Mutex::new(FifoIds::default()), canon: core::sync::atomic::AtomicBool::new(false), strict_samedir: core::sync::atomic::AtomicBool::new(false), fs, prefix: core::sync::atomic::AtomicPtr::new(alloc::boxed::Box::into_raw(alloc::boxed::Box::new(prefix))), info, root,
            alt_prefix: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
            door: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
            walk_memo_ns: AtomicU64::new(0), lists_held: core::sync::atomic::AtomicBool::new(false), lean_read: core::sync::atomic::AtomicBool::new(false), walk_memo: Mutex::new(Vec::new()), dir_memo: [const { Mutex::new(None) }; DIR_MEMOS], far_names: Mutex::new(Vec::new()), names: Apart([const { NameLock::new() }; NAME_LOCKS]), ns_gen: AtomicU64::new(1), ext_epoch: None, own_names: None, inval_seq: Apart(AtomicU64::new(0)), cgen: Apart(AtomicU64::new(1)),
            ngen, igen, pgen, made, nocap, lc, dc, ic,
            files: Files::new(paths, pins), stats: Stats::default(),
            pcread: info.features.has(FsFeatures::PCREAD), nocache: Mutex::new(alloc::collections::BTreeSet::new()), nocache_any: core::sync::atomic::AtomicBool::new(false),
            port: core::sync::atomic::AtomicU32::new(0), sb: core::sync::atomic::AtomicU32::new(u32::MAX),
            owner_gate: core::sync::atomic::AtomicU64::new(0), direct: core::sync::atomic::AtomicBool::new(false), fastw: core::sync::atomic::AtomicBool::new(false), direct_open: core::sync::atomic::AtomicBool::new(false), aliases: core::sync::atomic::AtomicBool::new(false),
            maps: crate::filemap::Mappings::counted(), syncs: core::sync::atomic::AtomicU32::new(0), local_rw: core::sync::atomic::AtomicBool::new(false), changes: Apart(core::sync::atomic::AtomicU32::new(0)),
        };
        let Some(p) = Arc::get_mut(&mut me) else { unreachable!() }; // nobody else has it yet
        p.write(sv);
        // SAFETY: written just now.
        unsafe { me.assume_init() }
    }

    #[inline] pub fn is_ro(&self) -> bool { self.ro.load(Relaxed) }
    /// remount ro<->rw: cached attributes and entries are dropped with the flip.
    pub fn set_ro(&self, ro: bool) { self.ro.store(ro, SeqCst); crate::vfast::bump(); self.bump_ns_gen(); self.inval_seq.fetch_add(1, SeqCst); self.cgen.fetch_add(1, SeqCst); }
    /// The mount prefix paths are sent with (rewritten to "/" by pivot_root of the root volume).
    #[inline] pub fn pfx(&self) -> &'static str { unsafe { *self.prefix.load(core::sync::atomic::Ordering::Acquire) } }
    /// The volume-relative part of the host path `full`: the current prefix stripped, else the alternate one
    /// (a path translated before a [`Serve::move_prefix`] completed names the same file).
    #[inline] fn rl<'a>(&self, full: &'a [u8]) -> &'a [u8] {
        if let Some(r) = self.by_door(full) { return r; }
        let r = rel(self.pfx(), full);
        if r.len() != full.len() { return r; }
        let q = self.alt_prefix.load(core::sync::atomic::Ordering::Acquire);
        if q.is_null() { return r; }
        let q: &'static str = unsafe { *q };
        if q == "/" { return r; }
        rel(q, full)
    }
    /// `full` came in by a door of the volume: what follows the door.
    #[inline] fn by_door<'a>(&self, full: &'a [u8]) -> Option<&'a [u8]> {
        let d = self.door.load(core::sync::atomic::Ordering::Acquire);
        if d.is_null() { return None; }
        let r = full.strip_prefix(unsafe { *d }.as_bytes())?;
        Some(&r[r.iter().position(|&c| c == b'/').unwrap_or(r.len())..])
    }
    /// The prefix `full` came in by: a door, or the volume's own.
    fn prefix_of<'a>(&self, full: &'a [u8]) -> &'a [u8] {
        match self.by_door(full) { Some(r) => &full[..full.len() - r.len()], None => self.pfx().as_bytes() }
    }
    /// The same, to put a name of the volume after it: empty for "/".
    fn above(&self, full: &[u8]) -> Vec<u8> { match self.prefix_of(full) { b"/" => Vec::new(), p => p.to_vec() } } // bounded: PATH_MAX
    /// The name of `full` in the volume, without a slash in front: equal for equal names, by whichever prefix they came in.
    fn name_in<'a>(&self, full: &'a [u8]) -> &'a [u8] {
        let r = self.rl(full);
        &r[r.iter().take_while(|&&c| c == b'/').count()..]
    }
    /// `path` names what `from` does or something below it, by whichever prefix: the same with `to` in place of `from`.
    fn renamed(&self, path: &[u8], from: &[u8], to: &[u8]) -> Option<Vec<u8>> {
        let (p, f, t) = (self.name_in(path), self.name_in(from), self.name_in(to));
        let (at, rest) = (path.len() - p.len(), p.strip_prefix(f)?);
        if !rest.is_empty() && rest[0] != b'/' { return None; }
        let mut v = Vec::with_capacity(at + t.len() + rest.len()); // bounded: PATH_MAX
        v.extend_from_slice(&path[..at]); v.extend_from_slice(t); v.extend_from_slice(rest);
        Some(v)
    }
    /// Paths may come in by doors that begin with `stem` from now on.
    pub fn expect_doors(&self, stem: &str) {
        if self.door.load(core::sync::atomic::Ordering::Acquire).is_null() {
            let stem: &'static str = alloc::boxed::Box::leak(alloc::string::String::from(stem).into_boxed_str());
            self.door.store(alloc::boxed::Box::into_raw(alloc::boxed::Box::new(stem)), core::sync::atomic::Ordering::Release);
        }
    }
    /// May a file be open by a name of `p`? (With a door, by another spelling of it than the one that is counted.)
    fn may_be_open(&self, p: &[u8]) -> bool { !self.door.load(core::sync::atomic::Ordering::Acquire).is_null() || self.files.named(p) }
    /// Is a file or directory open that lies at or below `full`, by whichever way it was opened?
    pub fn open_below(&self, full: &[u8]) -> bool {
        let at = self.name_in(full);
        self.files.any(|f| self.name_in(&f.path).strip_prefix(at).is_some_and(|r| r.is_empty() || r[0] == b'/' || at.is_empty()))
    }
    /// The path `full` of this volume, by `door` instead of the prefix it has.
    pub fn by_way(&self, door: &[u8], full: &[u8]) -> Vec<u8> {
        let n = self.name_in(full);
        let mut v = door.to_vec(); // bounded: PATH_MAX
        if !n.is_empty() { v.push(b'/'); v.extend_from_slice(n); }
        v
    }
    /// The mount behind `door` is gone: files opened by it go by `own` from now on.
    pub fn door_closed(&self, door: &str, own: &str) {
        self.files.each_mut(|f| { if let Some(p) = rebase_path(&f.path, door, own) { f.path = p; } });
    }
    /// A move of the volume to `new` is about to be published to the router: paths may arrive with it already.
    pub fn expect_prefix(&self, new: &'static str) {
        self.alt_prefix.store(alloc::boxed::Box::into_raw(alloc::boxed::Box::new(new)), core::sync::atomic::Ordering::Release);
    }
    /// The volume now lives at `new` (a further mount of it took over after its own mount point was unmounted): the
    /// old prefix stays accepted for ops in flight, and every open file's recorded path is rebased, so a descriptor
    /// opened before the move still names (readlink, `*at` base, fchdir) the volume and not the old mount point.
    pub fn move_prefix(&self, new: &'static str) {
        let old = self.pfx();
        self.alt_prefix.store(self.prefix.load(core::sync::atomic::Ordering::Acquire), core::sync::atomic::Ordering::Release);
        self.set_prefix(new);
        self.files.each_mut(|f| { if let Some(p) = rebase_path(&f.path, old, new) { f.path = p; } });
    }
    /// `path` recorded under the alternate (old) prefix, rebased to the current one (an open that raced the move).
    fn fix_path(&self, path: &mut Vec<u8>) {
        let q = self.alt_prefix.load(core::sync::atomic::Ordering::Acquire);
        if q.is_null() { return; }
        let (q, cur): (&'static str, &'static str) = (unsafe { *q }, self.pfx());
        if rel(cur, path).len() != path.len() { return; }
        if let Some(p) = rebase_path(path, q, cur) { *path = p; }
    }
    /// The volume's prefix changed (pivot_root): cached entries are volume facts, but walks differ.
    pub fn set_prefix(&self, p: &'static str) { self.prefix.store(alloc::boxed::Box::into_raw(alloc::boxed::Box::new(p)), core::sync::atomic::Ordering::Release); self.bump_ns_gen(); crate::vfast::bump(); }
    #[inline] fn epoch(&self) -> u64 {
        let ext = match self.ext_epoch { Some(f) => f(), None => 0 };
        // Before anything the caller reads next: the epoch is the "before" of what it caches.
        self.ns_gen.load(core::sync::atomic::Ordering::Acquire).wrapping_add(ext)
    }
    /// Is the calling task one for which names of the root that can expire may be other objects than for the rest (a pid namespace
    /// of its own in /proc)? Set once before `register()`.
    pub fn set_own_names(&mut self, f: fn() -> bool) { self.own_names = Some(f); }
    /// Set once before `register()`.
    pub fn set_ext_epoch(&mut self, f: fn() -> u64) { self.ext_epoch = Some(f); }

    /// A legacy (not yet migrated) message may have changed the namespace: all entries miss.
    pub fn bump_ns_gen(&self) { self.ns_gen.fetch_add(1, SeqCst); self.inval_seq.fetch_add(1, SeqCst); self.cgen.fetch_add(1, SeqCst); }

    /// Drop the dentry `(parent, name)` WITHOUT moving `inval_seq`: a mutator whose seed lost the race retires what
    /// the name held. Racing fills already see the mutator's own `drop_inode` bump, and not bumping the global counter
    /// keeps parallel creates from making each other's seeds (and fills) fail in a cascade.
    fn retire_entry(&self, parent: u64, name: &[u8]) {
        self.cgen.fetch_add(1, SeqCst);
        let g = &self.ngen[fnv(parent, name) % GSH];
        g.fetch_add(1, SeqCst);
        self.dc[fnv(parent, name) % DBUCKETS].lock_keyed(&DC).v.retain(|e| !(e.parent == parent && &*e.name == name));
        g.fetch_add(1, SeqCst);
        self.cgen.fetch_add(1, SeqCst);
    }
    /// Remote invalidation: drop the dentry `(parent, name)`.
    pub fn inval_entry(&self, parent: u64, name: &[u8]) {
        self.cgen.fetch_add(1, SeqCst);
        self.inval_entry_in(parent, name);
        self.cgen.fetch_add(1, SeqCst);
    }
    /// `inval_entry` inside the caller's own pair of `cgen` bumps: one before the first cache change, one after the last. The
    /// last one ends every whole-path entry filled in between, so one pair serves all cache changes of a mutation (each bump
    /// is a write to a line every walk of the mount reads).
    fn inval_entry_in(&self, parent: u64, name: &[u8]) {
        self.inval_seq.fetch_add(1, SeqCst);
        let g = &self.ngen[fnv(parent, name) % GSH];
        g.fetch_add(1, SeqCst);
        let mut b = self.dc[fnv(parent, name) % DBUCKETS].lock_keyed(&DC);
        b.v.retain(|e| !(e.parent == parent && &*e.name == name));
        drop(b);
        g.fetch_add(1, SeqCst);
    }
    /// Run `f`, which changes the caches through the `_in` / `_nc` forms, inside one pair of `cgen` bumps.
    fn names_change(&self, f: impl FnOnce()) {
        self.cgen.fetch_add(1, SeqCst);
        f();
        self.cgen.fetch_add(1, SeqCst);
    }
    /// Remote invalidation: drop the cached attributes/ACL of `ino` and tell the filesystem.
    pub fn inval_inode(&self, ino: u64, off: u64, len: u64) { self.inval_inode_cb(ino, off, len, true); }
    /// `inval_inode` for a caller that already dropped the filesystem's own cache (a module's `KINV_NOCB`): the generic
    /// caches and generations move as usual, `FsOps::invalidate` is not called back.
    pub fn inval_inode_nocb(&self, ino: u64, off: u64, len: u64) { self.inval_inode_cb(ino, off, len, false); }
    fn inval_inode_cb(&self, ino: u64, off: u64, len: u64, cb: bool) {
        self.inval_seq.fetch_add(1, SeqCst); self.cgen.fetch_add(1, SeqCst);
        self.nocap.forget(ino);
        let g = &self.igen[gi_ino(ino)];
        g.fetch_add(1, SeqCst);
        self.ic[fnv(ino, b"") % IBUCKETS].lock_keyed(&IC).v.retain(|e| e.ino != ino);
        if cb { self.fs.invalidate(Ino(ino), off, len); }
        g.fetch_add(1, SeqCst);
        self.cgen.fetch_add(1, SeqCst);
    }
    /// A stacking mount (overlay) is made of this one: it names the files by their numbers without a handle or a cached name that
    /// would show it (Linux: it holds the dentries), so a file system that can forget a number must not do so now.
    pub fn stacked(&self) -> bool { self.layer_root(0).is_some() }
    /// The first directory from number `from` on that a layer of such a mount is rooted at: without it the layer is gone.
    pub fn layer_root(&self, from: u64) -> Option<u64> { crate::stack::layer_root(self.port.load(Relaxed), from) }
    /// drop_caches(2): forget all dentries and inodes.
    pub fn drop_caches(&self) { self.bump_ns_gen(); self.fs.drop_caches(2); }
    /// drop_caches(2), dentry/inode half (lane colddrop): stale every cached entry (epoch bump) and free the dcache,
    /// icache and walk-memo memory. The cached `IEnt` is a plain copy of the filesystem's attributes (the fs is
    /// write-through: setattr/atime reach it first, `inode_changed` only refreshes the copy), so nothing unwritten
    /// lives there. The FileTab (open fds) and the inotify watches are not touched. Returns entries freed.
    pub fn shrink_names(&self) -> usize {
        self.bump_ns_gen();
        let mut n = 0usize;
        for b in self.dc.iter() { let mut g = b.lock_keyed(&DC); n += g.v.len(); g.v.clear(); g.v.shrink_to_fit(); g.hand = 0; }
        for b in self.ic.iter() { let mut g = b.lock_keyed(&IC); n += g.v.len(); g.v.clear(); g.v.shrink_to_fit(); g.hand = 0; }
        { let mut m = self.walk_memo.lock(); n += m.len(); m.clear(); m.shrink_to_fit(); }
        for s in self.dir_memo.iter() { let old = s.lock().take(); n += old.is_some() as usize; }
        n
    }
    /// [`shrink_names`](Self::shrink_names) for a drop_caches(2) of the user. Of files in memory the names stay, as on Linux, where
    /// tmpfs holds every dentry and inode it has: there is nothing to read again. A shortage of memory frees them.
    pub fn drop_names(&self) -> usize { if self.info.wpolicy == WritePolicy::Memory { 0 } else { self.shrink_names() } }
    /// drop_caches(2), filesystem half: the fs forgets its generic and private block caches. (dropped, kept).
    pub fn shrink_fs(&self) -> (usize, usize) {
        self.fs.drop_caches(2);
        self.fs.drop_block_caches_counted()
    }
    /// Only callers whose uids and gids are `uid`/`gid` reach the filesystem (EACCES otherwise; root is no exception).
    pub fn set_owner_only(&self, uid: u32, gid: u32) { self.owner_gate.store(1 << 63 | (uid as u64) << 32 | gid as u64, SeqCst); crate::vfast::bump(); }
    /// May `caller`, with the ids `c`, use this mount at all ([`set_owner_only`](Self::set_owner_only))?
    fn lets_in(&self, host: &dyn Host, caller: u32, c: &xattr::Cred) -> bool {
        let gate = self.owner_gate.load(SeqCst);
        gate == 0 || owner_ok(host, caller, c, ((gate >> 32) & 0x7fff_ffff) as u32, gate as u32)
    }
    /// The superblock id of the mount (None until the fast table attached a backend).
    pub fn sb_id(&self) -> Option<u32> {
        let sb = self.sb.load(Relaxed);
        if sb != u32::MAX { return Some(sb); }
        let s = crate::fast::sb_bound(self.port.load(Relaxed))?;
        self.sb.store(s.0, Relaxed);
        Some(s.0)
    }
    /// For the unmount: true when no file is open; from then on every open waits, until `opens_again` (the unmount did not
    /// happen) or `shutdown` (ENOENT). Between a look at `open_files` and the unmount a file could be opened that nothing served.
    pub fn end_opens(&self) -> bool { self.files.end() }
    pub fn opens_again(&self) { self.files.take_again() }
    /// [`Self::end_opens`] and what comes before an unmount: one look for users, at one moment, then `flush` while nobody can come
    /// any more. A file that is opened and closed again and again would else have to be closed at each of several looks. `used`:
    /// a mapping whose file is closed. `dirty`: the write of a file that was closed meanwhile came behind the flush. On an
    /// error the mount goes on as before.
    pub fn end_when_flushed(&self, used: impl Fn() -> bool, mut flush: impl FnMut() -> bool, dirty: impl Fn() -> bool) -> Result<(), EndErr> {
        if !self.end_opens() { return Err(EndErr::Used); }
        let r = if used() { Err(EndErr::Used) } else {
            let mut n = 0;
            loop {
                if !flush() { break Err(EndErr::Flush); }
                if !dirty() { break Ok(()); }
                n += 1;
                if n == 4 { break Err(EndErr::Used); }
            }
        };
        if r.is_err() { self.opens_again(); }
        r
    }
    /// Before the `shutdown` of a mount that goes with files open: every open is ENOENT from now on.
    pub fn no_more_opens(&self) { self.files.2.store(GONE, SeqCst); }
    pub fn shutdown(&self) { self.bump_ns_gen(); self.files.clear(); self.fs.shutdown(); }

    /// How long the generic layer may remember a name it removed. A file system that ignores case never lets it: another spelling
    /// of the name can create the file again, and the miss under this one would stay.
    fn neg_ttl(&self) -> u64 { if self.info.features.has(FsFeatures::CASEFOLD) { 0 } else if self.info.features.has(FsFeatures::REMOTE) { 1_000_000_000 } else { TTL_FOREVER } }
    fn exp(host: &dyn Host, ttl: u64) -> u64 { if ttl == TTL_FOREVER { TTL_FOREVER } else { host.now_ns().saturating_add(ttl) } }

    // ── dcache ──────────────────────────────────────────────────────────────────────────────
    /// The block of this CPU that has the set of hash `h`, and the first of the set's two entries in it.
    #[inline]
    fn lc_set(&self, h: usize) -> (&LcPart, usize) {
        let i = h % (LC_N / 2) * 2;
        (&self.lc[crate::registry::rd_cpu() % LC_CPUS * LC_PARTS + i / LC_PN], i % LC_PN)
    }
    /// This CPU's cached `lookup_child` result for `(dir, name)`, if still valid.
    fn lc_get(&self, dir: u64, name: &[u8]) -> Option<Node> {
        let h = fnv(dir, name);
        let (c, base) = self.lc_set(h);
        if c.busy.compare_exchange(false, true, core::sync::atomic::Ordering::Acquire, Relaxed).is_err() { return None; }
        // Compared in place: copying the whole slot (name + Attr, ~200 bytes) out first was a memcpy per component.
        // Two ways per set: a pair of keys that hash alike (a path and one of its own components) no longer evict each other.
        // Whole-path and root entries are valid by `cgen`; component entries by their dentry/inode shard generations.
        let special = dir == PC_KEY || dir == ROOT_KEY;
        let ep = self.epoch();
        let cg = if special { self.cgen.load(core::sync::atomic::Ordering::Acquire) } else { 0 };
        let ng = if special { 0 } else { self.ngen[h % GSH].load(core::sync::atomic::Ordering::Acquire) };
        let tab = unsafe { &*c.e.get() };
        let mut hit = None;
        for w in 0..2 {
            if let Some(e) = &tab[base + w] {
                if e.dir == dir && &e.name[..e.nlen as usize] == name && e.epoch == ep
                    && (if special { e.cg == cg } else { e.ng == ng && e.ig == self.lc_ig(e.ino, h).load(core::sync::atomic::Ordering::Acquire) }) {
                    hit = Some(Node { ino: e.ino, v: IView { attr: e.attr, gen: e.attr.gen, acl: None } });
                    break;
                }
            }
        }
        c.busy.store(false, core::sync::atomic::Ordering::Release);
        hit
    }
    /// The second generation a component entry is valid by: the inode's `igen`, for a negative entry (`PC_NEG`) the `pgen` of the
    /// name (`h`: its hash).
    #[inline(always)]
    fn lc_ig(&self, ino: u64, h: usize) -> &AtomicU64 { if ino == PC_NEG { &self.pgen[h % GSH] } else { &self.igen[gi_ino(ino)] } }
    /// `gens`: the `(ngen, igen)` read before the entry's data was (components; `(ngen, pgen)` of a negative one); ignored for
    /// whole-path/root entries (`cg`).
    fn lc_put(&self, dir: u64, name: &[u8], n: &Node, cg: u64, epoch: u64, gens: (u64, u64)) {
        if name.len() > LC_NAME || n.v.acl.is_some() { return; }
        let (c, base) = self.lc_set(fnv(dir, name));
        if c.busy.compare_exchange(false, true, core::sync::atomic::Ordering::Acquire, Relaxed).is_err() { return; }
        let mut nm = [0u8; LC_NAME];
        nm[..name.len()].copy_from_slice(name);
        let tab = unsafe { &mut *c.e.get() };
        // Same key, else an empty or stale way, else the older fill.
        let cur = self.cgen.load(core::sync::atomic::Ordering::Relaxed);
        let way = {
            let same = |e: &Option<LcEnt>| matches!(e, Some(x) if x.dir == dir && &x.name[..x.nlen as usize] == name);
            let dead = |e: &Option<LcEnt>| match e {
                None => true,
                Some(x) if x.dir == PC_KEY || x.dir == ROOT_KEY => x.cg != cur,
                Some(x) => {
                    let h = fnv(x.dir, &x.name[..x.nlen as usize]);
                    x.ng != self.ngen[h % GSH].load(core::sync::atomic::Ordering::Relaxed)
                        || x.ig != self.lc_ig(x.ino, h).load(core::sync::atomic::Ordering::Relaxed)
                }
            };
            if same(&tab[base]) { 0 } else if same(&tab[base + 1]) { 1 }
            else if dead(&tab[base]) { 0 } else if dead(&tab[base + 1]) { 1 }
            else { 0 }
        };
        tab[base + way] = Some(LcEnt { cg, ng: gens.0, ig: gens.1, epoch, dir, nlen: name.len() as u8, name: nm, ino: n.ino, attr: n.v.attr });
        c.busy.store(false, core::sync::atomic::Ordering::Release);
    }

    /// `(inode, generation, negative, keep)`; `keep`: a negative entry without expiry that is asked for at least the second time.
    fn dget(&self, host: &dyn Host, parent: u64, name: &[u8]) -> Option<(u64, u32, bool, bool)> {
        let ep = self.epoch();
        let mut b = self.dc[fnv(parent, name) % DBUCKETS].lock_keyed(&DC);
        let i = b.v.iter().position(|e| e.parent == parent && &*e.name == name)?;
        let e = &mut b.v[i];
        if e.epoch != ep || (e.expires != TTL_FOREVER && host.now_ns() >= e.expires) { b.v.swap_remove(i); return None; }
        let keep = e.neg && e.seen && e.expires == TTL_FOREVER;
        e.seen = true;
        Some((e.ino, e.gen, e.neg, keep))
    }
    /// Is `(parent, name)` cached as missing? Does not count as a lookup of the name (`seen`).
    fn known_missing(&self, host: &dyn Host, parent: u64, name: &[u8]) -> bool {
        let b = self.dc[fnv(parent, name) % DBUCKETS].lock_keyed(&DC);
        b.v.iter().find(|e| e.parent == parent && &*e.name == name)
            .map_or(false, |e| e.neg && e.epoch == self.epoch() && (e.expires == TTL_FOREVER || host.now_ns() < e.expires))
    }
    /// Drop the dentry `(parent, name)` if it still is the one of this inode.
    fn dforget(&self, parent: u64, name: &[u8], ino: u64, gen: u32) {
        self.dc[fnv(parent, name) % DBUCKETS].lock_keyed(&DC).v.retain(|e| !(e.parent == parent && &*e.name == name && e.ino == ino && e.gen == gen));
    }
    /// The dentry `(parent, name)` is cached with no expiry.
    fn dexp_forever(&self, parent: u64, name: &[u8]) -> bool {
        let b = self.dc[fnv(parent, name) % DBUCKETS].lock_keyed(&DC);
        b.v.iter().any(|e| e.parent == parent && &*e.name == name && e.expires == TTL_FOREVER)
    }
    /// The guard an unlink reads BEFORE its filesystem call, for `dput_gone`.
    fn gone_tk(&self, parent: u64, name: &[u8]) -> (u64, u64) {
        (self.seed_tk(parent, name), self.made[fnv(parent, name) % GSH].load(SeqCst))
    }
    /// After an unlink or rmdir of `(parent, name)` and its three invalidations: a negative dentry, unless the name was
    /// invalidated or created again since `tk`. A create whose filesystem call and seed came between the filesystem's unlink
    /// and our `inval_entry` moved no generation and has lost its dentry: only `made` tells. Inside the caller's own pair of
    /// `cgen` bumps (`names_change`).
    fn dput_gone(&self, host: &dyn Host, parent: u64, name: &[u8], (tk, made): (u64, u64), expires: u64, epoch: u64) {
        self.dput_in(parent, name, (0, 0), true, expires, epoch, Some((self.seed_exp(tk, 3, 2), host.now_ns(), true, fillg())), Some(made));
    }
    /// Insert a dentry, optionally conditional on `inval_seq` still being `seq`, checked UNDER the bucket lock.
    /// Invariant: `inval_entry` bumps `inval_seq` before it takes the bucket lock to drop the dentry, so a
    /// fill whose check passes under the lock is either before the bump (and the invalidation then removes
    /// what we inserted, after we release the lock) or after it (and the check fails). A check made outside
    /// the lock left a window in which a stale negative dentry was inserted after a create had invalidated it.
    /// A conditional (fill) insert also never overwrites a live entry for the key: whatever is there was put
    /// by a mutator (create, unlink, invalidation + seed) or a newer fill, and is at least as fresh as ours.
    fn dput_if(&self, parent: u64, name: &[u8], (ino, gen): (u64, u32), neg: bool, expires: u64, epoch: u64, seq: Option<(u64, u64, bool, bool)>) {
        self.dput_x(parent, name, (ino, gen), neg, expires, epoch, seq, None)
    }
    /// `made`: nothing is inserted when that count of the name's shard has moved, checked under the bucket lock too.
    fn dput_x(&self, parent: u64, name: &[u8], (ino, gen): (u64, u32), neg: bool, expires: u64, epoch: u64, seq: Option<(u64, u64, bool, bool)>, made: Option<u64>) {
        self.cgen.fetch_add(1, SeqCst);
        self.dput_in(parent, name, (ino, gen), neg, expires, epoch, seq, made);
        // And after: a path-cache fill that read the generation between the bump above and the insert saw the old
        // dentry (e.g. a negative one a create just replaced) and must not survive it.
        self.cgen.fetch_add(1, SeqCst);
    }
    /// `dput_x` inside the caller's own pair of `cgen` bumps (see `inval_entry_in`).
    fn dput_in(&self, parent: u64, name: &[u8], (ino, gen): (u64, u32), neg: bool, expires: u64, epoch: u64, seq: Option<(u64, u64, bool, bool)>, made: Option<u64>) {
        // The name exists: negative per-CPU entries end, before and after for the same reason as `cgen`.
        let pg = if neg { None } else { Some(&self.pgen[fnv(parent, name) % GSH]) };
        if let Some(g) = pg { g.fetch_add(1, SeqCst); }
        self.dput_locked(parent, name, (ino, gen), neg, expires, epoch, seq, made);
        if let Some(g) = pg { g.fetch_add(1, SeqCst); }
    }
    fn dput_locked(&self, parent: u64, name: &[u8], (ino, gen): (u64, u32), neg: bool, expires: u64, epoch: u64, seq: Option<(u64, u64, bool, bool)>, made: Option<u64>) {
        let e = DEnt { parent, name: name.into(), ino, gen, neg, seen: false, expires, epoch };
        {
            let mut b = self.dc[fnv(parent, name) % DBUCKETS].lock_keyed(&DC);
            let count = &self.made[fnv(parent, name) % GSH];
            if made.is_some_and(|m| count.load(SeqCst) != m) { return; }
            if let Some((q, now, keep, sh)) = seq {
                // Also when the seed is refused below: the file is there, and no invalidation follows.
                if !keep && !neg { count.fetch_add(1, SeqCst); }
                if (if sh { self.ngen[fnv(parent, name) % GSH].load(SeqCst) } else { self.inval_seq.load(SeqCst) }) != q {
                    // A mutator's seed that lost the race must still retire whatever the name held (a negative
                    // dentry from before the create): dropping the seed alone would leave it stale forever.
                    if !keep { b.v.retain(|x| !(x.parent == parent && &*x.name == name)); }
                    return;
                }
                if keep && b.v.iter().any(|x| x.parent == parent && &*x.name == name && x.epoch == epoch && (x.expires == TTL_FOREVER || now < x.expires)) { return; }
            }
            b.put(e, |x| x.parent == parent && &*x.name == name);
        }
    }

    // ── icache ──────────────────────────────────────────────────────────────────────────────
    /// Insert an inode's attributes; with `fill = Some((seq, now))` the insert is dropped when `inval_seq` moved or a live entry exists
    /// (both checked under the bucket lock, like `dput_if`).
    fn iput_if(&self, ino: u64, attr: Attr, acl: Option<Arc<Vec<u8>>>, expires: u64, epoch: u64, hint: Option<(u64, &[u8])>, fill: Option<(u64, u64, bool, bool)>) {
        self.cgen.fetch_add(1, SeqCst);
        self.iput_in(ino, attr, acl, expires, epoch, hint, fill);
        self.cgen.fetch_add(1, SeqCst);
    }
    /// `iput_if` inside the caller's own pair of `cgen` bumps (see `inval_entry_in`).
    fn iput_in(&self, ino: u64, attr: Attr, acl: Option<Arc<Vec<u8>>>, expires: u64, epoch: u64, hint: Option<(u64, &[u8])>, fill: Option<(u64, u64, bool, bool)>) {
        // The name before the lock. Without memory for it nothing is kept, and an older entry goes.
        let hint = hint.map(|(p, n)| crate::room::boxed(n).map(|n| (p, n)));
        let mut b = self.ic[fnv(ino, b"") % IBUCKETS].lock_keyed(&IC);
        if let Some((q, now, keep, sh)) = fill {
            if (if sh { self.igen[gi_ino(ino)].load(SeqCst) } else { self.inval_seq.load(SeqCst) }) != q { return; }
            if keep && b.v.iter().any(|e| e.ino == ino && e.epoch == epoch && (e.expires == TTL_FOREVER || now < e.expires)) { return; }
        }
        let (parent, name): (u64, Box<[u8]>) = match hint {
            Some(Ok(h)) => h,
            Some(Err(_)) => { b.v.retain(|e| e.ino != ino); return; }
            None => match b.v.iter_mut().find(|e| e.ino == ino) { Some(o) => (o.parent, core::mem::take(&mut o.name)), None => (0, Box::default()) },
        };
        b.put(IEnt { ino, attr, acl, expires, epoch, parent, name }, |x| x.ino == ino);
    }

    /// The access ACL of `ino`. No ACL (ENODATA / unsupported / empty) is `None` and the mode bits
    /// decide; an ACL that exists but cannot be read or decoded fails the call, with EIO, rather
    /// than silently falling back to (more permissive) mode bits.
    fn load_acl(&self, ino: u64, attr: &Attr) -> R<Option<Arc<Vec<u8>>>> {
        if !self.info.features.has(FsFeatures::ACL) || attr.kind() == S_IFLNK || attr.attributes & ATTR_NO_ACL != 0 { return Ok(None); }
        let mut out = Vec::new();
        match self.fs.xattr_get(Ino(ino), XattrNs::System, b"posix_acl_access", &mut out) {
            Ok(_) if !out.is_empty() => Ok(Some(Arc::new(out))),
            Ok(_) => Ok(None),
            Err(e) if e == ENODATA || e == EOPNOTSUPP => Ok(None),
            // A path that leads through more overlays than may follow each other: the file system has no fault. ESTALE: the
            // file is gone since its attributes were read, and the name is looked up again.
            Err(e) if e == ELOOP || e == ESTALE => Err(e),
            Err(_) => Err(EIO),
        }
    }

    /// Keep the names in the sticky ones of directories `a` and `b` on their inodes until the guard goes, from the lookup that
    /// the sticky rule is asked for to the removal, which goes by name. A name gets another inode only after it was removed or
    /// replaced, so unlink, rmdir and rename take this and a create need not. Two locks are taken in the order of the array.
    /// On a REMOTE mount the wait for the server may never end, and the holder of a sleeping lock cannot be killed: there the
    /// thread is put down in `far_names`, both directories at once.
    fn hold_names(&self, host: &dyn Host, a: &Node, b: &Node) -> Result<NameHold<'_>, Wr> {
        let mut h = NameHold { near: [None, None], far: None };
        if self.info.features.has(FsFeatures::REMOTE) {
            let sticky = |n: &Node| (n.v.attr.mode & 0o1000 != 0).then_some(n.ino);
            let (x, y) = (sticky(a), sticky(b).filter(|i| sticky(a) != Some(*i)));
            if x.is_none() && y.is_none() { return Ok(h); }
            let me = host.cur_tid();
            let born = host.task_start(me).unwrap_or(0);
            loop {
                let other = {
                    let mut t = self.far_names.lock();
                    // (nobody takes two holds: one under our number is what a killed thread left)
                    t.retain(|e| e.1 != me);
                    let other = t.iter().find(|e| Some(e.0) == x || Some(e.0) == y).map(|e| (e.1, e.2));
                    if other.is_none() {
                        t.try_reserve(2).map_err(|_| Wr::E(ENOMEM))?;
                        t.extend(x.into_iter().chain(y).map(|i| (i, me, born)));
                        h.far = Some((&self.far_names, me));
                        return Ok(h);
                    }
                    other
                };
                // Asked without the lock: it takes the scheduler's.
                match other {
                    Some(o) if host.task_start(o.0) != Some(o.1) => self.far_names.lock().retain(|e| (e.1, e.2) != o),
                    _ => if !moment() { return Err(Wr::E(Errno(4))); }, // EINTR
                }
            }
        }
        let at = |n: &Node| (n.v.attr.mode & 0o1000 != 0).then_some(n.ino as usize % NAME_LOCKS);
        let (x, y) = (at(a), at(b));
        let (first, second) = if x <= y { (x, y) } else { (y, x) };
        for (i, k) in [first, second.filter(|_| x != y)].into_iter().enumerate() {
            let Some(k) = k else { continue };
            if !self.names[k].lock() { return Err(Wr::E(Errno(4))); } // EINTR; `h` gives back the first
            h.near[i] = Some(&self.names[k]);
        }
        Ok(h)
    }

    /// Cached attributes + ACL of `ino` (`seed`: attributes the filesystem just returned).
    pub fn iview(&self, host: &dyn Host, ino: u64) -> R<IView> {
        self.iview_x(host, ino, None, &mut 0, None)
    }
    /// `iview` of what `lookup2` answered. `at`: (`epoch`, `inval_seq`) from before that call. When either has moved, the attributes may be
    /// older than a change that has already told the cache (a chmod; for /proc, the credentials of a process): they are the answer to this
    /// caller and are not kept.
    fn iview_found(&self, host: &dyn Host, ent: &Entry, hint: (u64, &[u8]), at: (u64, u64)) -> R<IView> {
        let ino = ent.ino.0;
        // The shard first: every change moves `inval_seq` before it, so one that comes after the check below ends the insert.
        let sh = fillg();
        let seq = if sh { self.igen[gi_ino(ino)].load(SeqCst) } else { at.1 };
        if (self.epoch(), self.inval_seq.load(SeqCst)) != at {
            ATTR_OVERTAKEN.fetch_add(1, Relaxed);
            return Ok(IView { attr: ent.attr, gen: ent.attr.gen, acl: self.load_acl(ino, &ent.attr)? });
        }
        self.stats.bump(Stat::IMiss);
        let acl = self.load_acl(ino, &ent.attr)?;
        self.iput_if(ino, ent.attr, acl.clone(), Self::exp(host, ent.attr_ttl_ns), at.0, Some(hint), Some((seq, host.now_ns(), true, sh)));
        Ok(IView { attr: ent.attr, gen: ent.attr.gen, acl })
    }
    /// `iview` for fstat through open handle `fh`.
    pub fn iview_fh(&self, host: &dyn Host, ino: u64, fh: Fh) -> R<IView> {
        self.iview_x(host, ino, None, &mut 0, Some(fh))
    }
    /// `iview`, also reporting the expiry of the cache entry it answered from (0: it did not come from the cache).
    fn iview_x(&self, host: &dyn Host, ino: u64, hint: Option<(u64, &[u8])>, exp_out: &mut u64, fh: Option<Fh>) -> R<IView> {
        let ep = self.epoch();
        {
            let b = self.ic[fnv(ino, b"") % IBUCKETS].lock_keyed(&IC);
            if let Some(e) = b.v.iter().find(|e| e.ino == ino) {
                if e.epoch == ep && (e.expires == TTL_FOREVER || host.now_ns() < e.expires) {
                    self.stats.bump(Stat::IHit);
                    *exp_out = e.expires;
                    return Ok(IView { attr: e.attr, gen: e.attr.gen, acl: e.acl.clone() });
                }
            }
        }
        self.stats.bump(Stat::IMiss);
        let sh = fillg();
        let seq = if sh { self.igen[gi_ino(ino)].load(SeqCst) } else { self.inval_seq.load(SeqCst) };
        let both = if self.info.features.has(FsFeatures::ACL) { self.fs.getattr_acl(Ino(ino)) } else { None };
        let (attr, ttl, acl) = match both {
            Some(r) => { let (a, t, acl) = r?; let acl = if a.kind() == S_IFLNK { None } else { acl.filter(|v| !v.is_empty()).map(Arc::new) }; (a, t, acl) }
            None => {
                let (attr, ttl) = match fh { Some(h) => self.fs.getattr_fh(Ino(ino), h)?, None => self.fs.getattr_ttl(Ino(ino))? };
                let acl = self.load_acl(ino, &attr)?;
                (attr, ttl, acl)
            }
        };
        self.iput_if(ino, attr, acl.clone(), Self::exp(host, ttl), ep, hint, Some((seq, host.now_ns(), true, sh)));
        Ok(IView { attr, gen: attr.gen, acl })
    }

    /// The cached attributes of `ino` when their TTL is forever (and the namespace epoch is current).
    #[cfg(feature = "kstore")]
    fn iview_forever(&self, ino: u64) -> Option<Attr> {
        let ep = self.epoch();
        let b = self.ic[fnv(ino, b"") % IBUCKETS].lock_keyed(&IC);
        b.v.iter().find(|e| e.ino == ino && e.epoch == ep && e.expires == TTL_FOREVER).map(|e| e.attr)
    }

    /// The cached attributes of `ino` if still valid; never asks the filesystem.
    pub fn iview_peek(&self, host: &dyn Host, ino: u64) -> Option<Attr> {
        let ep = self.epoch();
        let b = self.ic[fnv(ino, b"") % IBUCKETS].lock_keyed(&IC);
        b.v.iter().find(|e| e.ino == ino && e.epoch == ep && (e.expires == TTL_FOREVER || host.now_ns() < e.expires)).map(|e| e.attr)
    }

    /// Test hook: the current `inval_seq` and a lookup-style negative fill of `(dir, name)` against a given `seq`
    /// (what `lookup_child` does after its filesystem call returned Neg).
    #[doc(hidden)] pub fn __test_inval_seq(&self) -> u64 { self.inval_seq.load(SeqCst) }
    /// Test hook: the generation of the whole-path entries.
    #[doc(hidden)] pub fn __test_cgen(&self) -> u64 { self.cgen.load(SeqCst) }
    #[doc(hidden)] pub fn __test_fill_neg(&self, host: &dyn Host, dir: u64, name: &[u8], seq: u64) {
        self.dput_if(dir, name, (0, 0), true, TTL_FOREVER, self.epoch(), Some((seq, host.now_ns(), true, fillg())));
    }
    /// Test hooks: the guard token a fill/seed of `(dir, name)` reads before its filesystem call, and the value a
    /// mutator that made `glob` mount-wide bumps (or `shard` bumps of the name's shard) expects at its seed.
    #[doc(hidden)] pub fn __test_tk(&self, dir: u64, name: &[u8]) -> u64 { self.seed_tk(dir, name) }
    #[doc(hidden)] pub fn __test_exp(&self, tk: u64, glob: u64, shard: u64) -> u64 { self.seed_exp(tk, glob, shard) }
    #[doc(hidden)] pub fn __test_fillg() -> bool { fillg() }

    /// Test hook: unlink's trailing negative dentry insert (`seq0 + 3`, checked under the bucket lock).
    #[doc(hidden)] pub fn __test_unlink_neg(&self, host: &dyn Host, dir: u64, name: &[u8], seq0: u64) {
        self.names_change(|| self.dput_gone(host, dir, name, (seq0, self.made[fnv(dir, name) % GSH].load(SeqCst)), TTL_FOREVER, self.epoch()));
    }

    /// Test hooks: the last step of a create's seed (after its first check), and unlink's negative dentry with what `gone_tk` read
    /// before the filesystem call.
    #[doc(hidden)] pub fn __test_seed_last(&self, dir: u64, name: &[u8], ent: &Entry, expected: u64) {
        self.dput_if(dir, name, (ent.ino.0, ent.attr.gen), false, TTL_FOREVER, self.epoch(), Some((expected, 0, false, fillg())));
    }
    #[doc(hidden)] pub fn __test_gone_tk(&self, dir: u64, name: &[u8]) -> (u64, u64) { self.gone_tk(dir, name) }
    #[doc(hidden)] pub fn __test_unlink_neg_at(&self, host: &dyn Host, dir: u64, name: &[u8], was: (u64, u64)) {
        self.names_change(|| self.dput_gone(host, dir, name, was, TTL_FOREVER, self.epoch()));
    }

    /// What this CPU's cache says about `(dir, name)`: a node, ENOENT, or nothing.
    #[inline]
    fn lc_child(&self, dir: u64, name: &[u8]) -> Option<R<Node>> {
        let n = self.lc_get(dir, name)?;
        if n.ino == PC_NEG { self.stats.bump(Stat::DNeg); return Some(Err(ENOENT)); }
        self.stats.bump(Stat::DHit);
        Some(Ok(n))
    }
    /// Test hook: this CPU keeps `(dir, name)` as missing.
    #[doc(hidden)] pub fn __test_lc_neg(&self, dir: u64, name: &[u8]) -> bool { self.lc_get(dir, name).map_or(false, |n| n.ino == PC_NEG) }

    fn lookup_child(&self, host: &dyn Host, dir: u64, name: &[u8], cx: &Cx) -> R<Node> {
        // A name of the root that is another object for this caller than for most: neither read from the cache nor put there.
        let own = || dir == self.root && self.own_names.map_or(false, |f| f());
        // (That most have no such name says nothing about this caller's.)
        if let Some(r) = self.lc_child(dir, name).filter(|r| r.is_ok() || !own()) { return r; }
        if own() && !self.dexp_forever(dir, name) {
            let at = (self.epoch(), self.inval_seq.load(SeqCst));
            return match self.fs.lookup2(Ino(dir), name, cx).map_err(|e| self.gone(dir, e))? {
                Lookup::Pos(ent) => Ok(Node { ino: ent.ino.0, v: self.iview_found(host, &ent, (dir, name), at)? }),
                Lookup::Neg(_) => Err(ENOENT),
            };
        }
        let ep0 = self.epoch();
        let h = fnv(dir, name);
        let (ng0, pg0) = (self.ngen[h % GSH].load(SeqCst), self.pgen[h % GSH].load(SeqCst));
        if let Some((ino, gen, neg, keep)) = self.dget(host, dir, name) {
            if neg {
                self.stats.bump(Stat::DNeg);
                // A name asked for again and again although it is missing (a search path, a stat loop) is kept per CPU. Not at the
                // first hit: the name an unlink left behind is asked for once, by the create that ends it.
                if keep { self.lc_put(dir, name, &Node { ino: PC_NEG, v: IView { attr: Attr::default(), gen: 0, acl: None } }, 0, ep0, (ng0, pg0)); }
                return Err(ENOENT);
            }
            let mut iexp = 0u64;
            let ig0 = self.igen[gi_ino(ino)].load(SeqCst);
            // Attributes are cached by number: those of another generation are of a file that got the number after this name was
            // removed, and the answer is what the name is now.
            let v = self.iview_x(host, ino, Some((dir, name)), &mut iexp, None);
            if !matches!(&v, Ok(v) if v.gen == gen) { self.dforget(dir, name, ino, gen); }
            else if let Ok(v) = v {
                self.stats.bump(Stat::DHit);
                let n = Node { ino, v };
                // Only entries that can never expire (local filesystems) are kept per CPU.
                if iexp == TTL_FOREVER && self.dexp_forever(dir, name) { self.lc_put(dir, name, &n, 0, ep0, (ng0, ig0)); }
                return Ok(n);
            }
        }
        self.stats.bump(Stat::DMiss);
        let (seq, sh) = (self.seed_tk(dir, name), fillg());
        let (ep, iv, made) = (self.epoch(), self.inval_seq.load(SeqCst), self.made_tk(dir, name));
        match self.fs.lookup2(Ino(dir), name, cx) {
            Ok(Lookup::Pos(ent)) => {
                let v = self.iview_found(host, &ent, (dir, name), (ep, iv))?;
                self.dput_if(dir, name, (ent.ino.0, ent.attr.gen), false, Self::exp(host, ent.entry_ttl_ns), ep, Some((seq, host.now_ns(), true, sh)));
                Ok(Node { ino: ent.ino.0, v })
            }
            Ok(Lookup::Neg(t)) => {
                self.dput_x(dir, name, (0, 0), true, Self::exp(host, t.unwrap_or_else(|| self.neg_ttl())), ep, Some((seq, host.now_ns(), true, sh)), Some(made));
                Err(ENOENT)
            }
            Err(e) => Err(self.gone(dir, e)),
        }
    }

    // ── permissions ─────────────────────────────────────────────────────────────────────────
    fn mayf(&self, c: &xattr::Cred, v: &IView, want: u8) -> bool { self.noperm || Self::may(c, v, want) }
    /// `mayf` for a lazily built credential: a grant every caller holds (no ACL) never builds it.
    #[inline]
    fn mayl(&self, lc: &LazyCred, v: &IView, want: u8) -> bool {
        if self.noperm || (v.acl.is_none() && want & 7 & !perm_all(v.attr.mode) == 0) { return true; }
        Self::may(lc.cred(), v, want)
    }
    fn may(c: &xattr::Cred, v: &IView, want: u8) -> bool {
        if v.acl.is_none() && want & 7 & !perm_all(v.attr.mode) == 0 { return true; }
        let m = xattr::FileMeta { mode: v.attr.mode as u16, uid: v.attr.uid, gid: v.attr.gid };
        xattr::may_access(&m, c, v.acl.as_ref().map(|a| &a[..]), want)
    }

    // ── walk ────────────────────────────────────────────────────────────────────────────────
    /// Resolve volume-relative `rel`. `full` is the mount-prefixed path as the caller sent it
    /// (the redirect key). `follow`: follow a final symlink. A trailing slash follows and needs a
    /// directory.
    pub fn walk(&self, host: &dyn Host, rel: &[u8], full: &[u8], follow: bool, c: &xattr::Cred, cx: &Cx) -> Result<Node, Wr> {
        self.walk_ch(host, rel, full, follow, c, cx, None)
    }

    /// `walk`; `chain` receives the inode chain from the volume root to the result (inclusive).
    pub fn walk_ch(&self, host: &dyn Host, rel: &[u8], full: &[u8], follow: bool, c: &xattr::Cred, cx: &Cx, chain: Option<&mut Vec<u64>>) -> Result<Node, Wr> {
        self.walk_inner(host, rel, full, follow, c, cx, chain, None)
    }

    /// The common walk without allocation: plain components, no ".." / trailing slash / jail / symlink.
    /// `None`: the case needs the general walk (nothing observable happened except cache fills).
    fn memo_get(&self, host: &dyn Host, rel: &[u8], follow: bool, c: &xattr::Cred, pid: u32, canon: &mut Vec<u8>, key: Option<&mut Option<(u64, u64)>>) -> Option<Node> {
        let mut m = self.walk_memo.lock();
        let e = m.iter_mut().find(|e| e.pid == pid && e.follow == follow && e.rel == rel && e.euid == c.euid && e.egid == c.egid
            && e.ngroups == c.ngroups && e.groups[..c.ngroups as usize] == c.groups[..c.ngroups as usize] && e.caps == c.caps
            && e.host_root == c.host_root && e.vns == c.view.ns)?;
        if e.cgen != self.cgen.load(SeqCst) || e.epoch != self.epoch() || e.strict != host.strict_links() || host.jailed() { return None; }
        if host.now_ns() >= e.expires { return None; }
        if let Some(k) = key { *k = e.key.take(); }
        canon.clear(); canon.extend_from_slice(&e.canon);
        Some(e.node.clone())
    }
    fn memo_put(&self, host: &dyn Host, rel: &[u8], follow: bool, c: &xattr::Cred, pid: u32, node: &Node, canon: &[u8], (cgen0, ep0): (u64, u64), key: Option<(u64, u64)>) {
        let ttl = self.walk_memo_ns.load(Relaxed);
        // A walk that filled a cache moved `cgen`: the next one (all hits) is remembered instead.
        if ttl == 0 || self.cgen.load(SeqCst) != cgen0 { return; }
        let mut g = [0u32; xattr::NGROUPS_MAX];
        g[..c.ngroups as usize].copy_from_slice(&c.groups[..c.ngroups as usize]);
        let e = WMemo { rel: rel.to_vec(), pid, follow, strict: host.strict_links(), euid: c.euid, egid: c.egid, ngroups: c.ngroups, groups: g, caps: c.caps,
            host_root: c.host_root, vns: c.view.ns, cgen: cgen0, epoch: ep0, expires: host.now_ns().saturating_add(ttl), node: node.clone(), canon: canon.to_vec(),
            key };
        let mut m = self.walk_memo.lock();
        if let Some(i) = m.iter().position(|x| x.pid == pid && x.follow == follow && x.rel == rel) { m[i] = e; }
        else { if m.len() >= WMEMO_MAX { m.remove(0); } m.push(e); }
    }
    fn walk_fast(&self, host: &dyn Host, rel: &[u8], follow: bool, lc: &LazyCred, mut canon: Option<&mut Vec<u8>>) -> Option<Result<Node, Wr>> {
        if let Some(cn) = canon.as_mut() { cn.clear(); }
        if rel.len() > 1 && rel.last() == Some(&b'/') { return None; }
       
        if host.jailed() { return None; }
        let mode = PCACHE.load(Relaxed);
        if canon.is_some() || mode == 0 || rel.is_empty() || rel.len() > LC_NAME { return self.walk_fast_x(host, rel, follow, lc, canon, None); }
        // The per-CPU path cache (`pc` entries live in the `lc` table under `PC_KEY`): valid while `cgen` and the epoch
        // are those of the fill, which any attribute, namespace or data change moves. Filled only by a walk that needed
        // no credential (every directory searchable by all, no ACL), so a hit holds for every caller.
        if let Some(n) = self.lc_get(PC_KEY, rel) {
            let neg = n.ino == PC_NEG;
            if mode == 1 { return Some(if neg { Err(Wr::E(ENOENT)) } else { Ok(n) }); }
            let r = self.walk_fast_x(host, rel, follow, lc, None, None);
            let same = if neg { matches!(&r, Some(Err(Wr::E(e))) if *e == ENOENT) } else { matches!(&r, Some(Ok(m)) if m.ino == n.ino && m.v.attr.mode == n.v.attr.mode && m.v.attr.uid == n.v.attr.uid
                && m.v.attr.gid == n.v.attr.gid && m.v.attr.rdev == n.v.attr.rdev) };
            if !same && !matches!(&r, None) {
                PC_MISMATCH.fetch_add(1, Relaxed);
                host.log("[pcache] MISMATCH: cached path result differs from a fresh walk\n");
            }
            if PC_VERIFIED.fetch_add(1, Relaxed) == 0 { host.log("[pcache] verify mode: first cached path hit compared\n"); }
            return r;
        }
        let fill = (self.cgen.load(SeqCst), self.epoch());
        self.walk_fast_x(host, rel, follow, lc, None, Some(fill))
    }

    fn walk_fast_x(&self, host: &dyn Host, rel: &[u8], follow: bool, lc: &LazyCred, mut canon: Option<&mut Vec<u8>>, fill: Option<(u64, u64)>) -> Option<Result<Node, Wr>> {
        let name_max = if self.info.name_max == 0 { 255 } else { self.info.name_max as usize };
        let mut clean = fill.is_some();
        let mut cur = match self.root_node(host, &mut clean) { Ok(n) => n, Err(e) => return Some(Err(Wr::E(e))) };
        let mut it = rel.split(|&b| b == b'/').filter(|s| !s.is_empty() && *s != b".");
        let mut next = it.next();
        // Behind a link something may be mounted that the text of the path does not show: the general walk asks for it.
        let (asks, mut moved) = (!self.canon.load(Relaxed), false);
        while let Some(cp) = next {
            if cp == b".." || moved && asks && host.may_lead(cp) { return None; }
            next = it.next();
            if !cur.v.attr.is_dir() { return Some(Err(Wr::E(ENOTDIR))); }
           
            let gated = cur.v.attr.attributes & (ATTR_GATE_ALL | ATTR_GATED) != 0;
            // The gate of a remote file system is a request to the server: it is asked in the general walk, and once.
            if gated && (self.noperm || crate::fast::remote(self.port.load(Relaxed))) { return None; }
            if cur.v.attr.attributes & ATTR_GATE_ALL == 0 && !self.mayl(lc, &cur.v, xattr::MAY_EXEC) { return Some(Err(Wr::E(EACCES))); }
            if cp.len() > name_max { return Some(Err(Wr::E(ENAMETOOLONG))); }
            // The gate's answer is for this caller and this moment: nothing found behind it is kept.
            if cur.v.attr.attributes & ATTR_GATED != 0 {
                clean = false;
                lc.gated.set(true);
                match self.fs.gate(Ino(cur.ino), Access::Search, lc.cx()) {
                    Ok(_) => {}
                    Err(e) if e == ESTALE => return None,
                    Err(e) => return Some(Err(Wr::E(e))),
                }
            }
           
            let was_clean = clean;
            // `lookup_child_l` builds the credential for the filesystem call even when a cached dentry answers; what
            // matters for a negative fill is whether the directory permission checks above needed it.
            // (Only with vfs.fast on: the default keeps the old rule, which never filled a negative.)
            let built0 = lc.is_built() || crate::vfast::mode() == 0;
            let mut node = match self.lookup_child_l(host, cur.ino, cp, lc, &mut clean) {
                Ok(n) => n,
                Err(e) => {
                    // A path that ends in a never-expiring negative dentry below directories every caller may search:
                    // kept in the per-CPU path cache (stat of a missing name, create probes).
                    if e == ENOENT && next.is_none() && was_clean && !built0 && !self.noperm {
                        if let Some((cg, ep)) = fill {
                            if self.dexp_forever(cur.ino, cp) {
                                let z = Node { ino: PC_NEG, v: IView { attr: cur.v.attr, gen: cur.v.attr.gen, acl: None } };
                                self.lc_put(PC_KEY, rel, &z, cg, ep, (0, 0));
                            }
                        }
                    }
                    // The directory is gone (or a remote file system has forgotten its number): the general walk's callers look again.
                    if e == ESTALE { return None; }
                    return Some(Err(Wr::E(e)));
                }
            };
            // A symlink whose target is one plain name of the same directory (`/proc/self` -> `<tgid>`) is followed here;
            // anything else (a path, `..`, a gated link, strict links) takes the general walk.
            if node.v.attr.kind() == S_IFLNK {
                clean = false;
                if (next.is_some() || follow) && host.links_checked() { return None; }
            }
            let mut hops = 0;
            let mut resolved: Option<Vec<u8>> = None;
            while node.v.attr.kind() == S_IFLNK {
                if next.is_none() && !follow {
                    if let Some(cn) = canon.as_mut() { cn.push(b'/'); cn.extend_from_slice(cp); }
                    return Some(Ok(node));
                }
                // `link/.`: the way leads through the link, it isn't the last component. (The general walk tells them apart.)
                if next.is_none() && rel.ends_with(b"/.") { return None; }
                if next.is_none() && Self::follow_denied(&cur.v, &node.v, || lc.cred()) { return Some(Err(Wr::E(EACCES))); }
                if hops >= 4 || host.links_used(rel) != 0 || host.strict_links() || node.v.attr.attributes & ATTR_GATED != 0 { return None; }

                let mut t = Vec::new();
                if self.fs.readlink_gen(Ino(node.ino), node.v.gen, &mut t).is_err() { return None; }
                if t.is_empty() || t == b"." || t == b".." || t.contains(&b'/') { return None; }
                if asks && host.may_lead(&t) { return None; }
                moved = true;
                lc.linked.set(true);
                node = match self.lookup_child(host, cur.ino, &t, lc.cx()) { Ok(n) => n, Err(_) => return None };
                resolved = Some(t);
                hops += 1;
            }
            if let Some(cn) = canon.as_mut() { cn.push(b'/'); cn.extend_from_slice(resolved.as_deref().unwrap_or(cp)); }
            if next.is_none() { return self.walk_done(rel, lc, fill, clean, node); }
            if !node.v.attr.is_dir() { return Some(Err(Wr::E(ENOTDIR))); }
            cur = node;
        }
        if let Some(cn) = canon.as_mut() { if cn.is_empty() { cn.push(b'/'); } }
        self.walk_done(rel, lc, fill, clean, cur)
    }

    fn walk_done(&self, rel: &[u8], lc: &LazyCred, fill: Option<(u64, u64)>, clean: bool, n: Node) -> Option<Result<Node, Wr>> {
        if let Some((cg, ep)) = fill { if clean && !lc.is_built() && !self.noperm { self.lc_put(PC_KEY, rel, &n, cg, ep, (0, 0)); } }
        Some(Ok(n))
    }

    /// The volume root: from the per-CPU cache when its attributes never expire (no shared bucket lock).
    fn root_node(&self, host: &dyn Host, clean: &mut bool) -> R<Node> {
        if let Some(n) = self.lc_get(ROOT_KEY, b"") { return Ok(n); }
        *clean = false;
        let (cg0, ep0) = (self.cgen.load(SeqCst), self.epoch());
        let mut iexp = 0u64;
        let v = self.iview_x(host, self.root, None, &mut iexp, None)?;
        let n = Node { ino: self.root, v };
        if iexp == TTL_FOREVER { self.lc_put(ROOT_KEY, b"", &n, cg0, ep0, (0, 0)); }
        Ok(n)
    }

    fn lookup_child_l(&self, host: &dyn Host, dir: u64, name: &[u8], lc: &LazyCred, clean: &mut bool) -> R<Node> {
        if let Some(r) = self.lc_child(dir, name).filter(|r| r.is_ok() || self.own_names.is_none()) { return r; }
        *clean = false;
        self.lookup_child(host, dir, name, lc.cx())
    }

    /// `walk_ch`; `canon` receives the volume-relative path of the result with every symlink resolved.
    pub fn walk_inner(&self, host: &dyn Host, rel: &[u8], full: &[u8], follow: bool, c: &xattr::Cred, cx: &Cx, chain: Option<&mut Vec<u64>>,
                      canon: Option<&mut Vec<u8>>) -> Result<Node, Wr> {
        self.walk_for(host, rel, full, follow, c, cx, chain, canon, false)
    }
    /// [`Serve::walk_inner`]; `acts`: what it finds is opened or changed next (see [`Host::walked`]).
    fn walk_for(&self, host: &dyn Host, rel: &[u8], full: &[u8], follow: bool, c: &xattr::Cred, cx: &Cx, chain: Option<&mut Vec<u64>>,
                mut canon: Option<&mut Vec<u8>>, acts: bool) -> Result<Node, Wr> {
        let watched = host.watched();
        let mut own = Vec::new();
        let mut chain = match chain { None if watched => Some(&mut own), c => c };
        let again = self.again(0);
        loop {
            match self.walk_once(host, rel, full, follow, c, cx, chain.as_deref_mut(), canon.as_deref_mut()) {
                Err(Wr::E(e)) if e == ESTALE && self.retry(&again) => {}
                Ok(_) if watched && !host.walked(self.port.load(Relaxed), chain.as_deref().map_or(&[][..], |c| &c[..]), acts) => return Err(Wr::E(Errno(4100))),
                r => return r,
            }
        }
    }
    /// How often a name is looked up again when its inode was gone at the next step: another file has got the name meanwhile, which
    /// may happen again and again. (On Linux the walk holds the inode.) A remote file system means something else by ESTALE.
    fn stale_tries(&self) -> u32 { if crate::fast::remote(self.port.load(Relaxed)) { 0 } else { 100 } }
    /// The tries of one call, taken BEFORE its first walk. `free`: how many a remote file system gets whatever the reason.
    fn again(&self, free: u32) -> Again {
        Again { left: Cell::new(100), free: Cell::new(free), at: Cell::new((self.stale_tries() == 0).then(|| self.epoch())) }
    }
    /// After ESTALE: is the name looked up again? Of a remote file system only when this side has forgotten inodes since the try
    /// began (drop_caches, too many of them): it then no longer knows a number that the walk has just got, which the server never
    /// said was gone. Such a file system moves the epoch before anybody can miss the number.
    fn retry(&self, a: &Again) -> bool {
        if a.left.get() == 0 { return false; }
        if let Some(was) = a.at.get() {
            let now = self.epoch();
            a.at.set(Some(now));
            if now == was {
                if a.free.get() == 0 { return false; }
                a.free.set(a.free.get() - 1);
                return true;
            }
        }
        a.left.set(a.left.get() - 1);
        true
    }
    /// The error `e` of a call on `ino`, which a name has just led to. When the inode is gone, its attributes are dropped, so that
    /// the next try asks the file system for the name. Without that, all tries find the same cached name while a rename or unlink
    /// that has changed the file system already is held up before it tells the caches.
    fn gone(&self, ino: u64, e: Errno) -> Errno {
        if e == ESTALE && self.stale_tries() > 0 { self.drop_inode(ino); }
        e
    }
    /// The target of `l`, which the walk has just found to be a link. ESTALE when it is not that link any more: the number went to
    /// another file meanwhile, so the name is looked up again as for any inode that is gone.
    fn link_target(&self, l: &Node, t: &mut Vec<u8>) -> R<()> {
        let ino = l.ino;
        match self.fs.readlink_gen(Ino(ino), l.v.gen, t) {
            Err(e) if e == EINVAL && self.stale_tries() > 0 && self.fs.getattr(Ino(ino)).map_or(true, |a| a.kind() != S_IFLNK) => {
                self.drop_inode(ino);
                Err(ESTALE)
            }
            r => r.map_err(|e| self.gone(ino, e)),
        }
    }

    fn walk_once(&self, host: &dyn Host, rel: &[u8], full: &[u8], follow: bool, c: &xattr::Cred, cx: &Cx, chain: Option<&mut Vec<u64>>,
                 mut canon: Option<&mut Vec<u8>>) -> Result<Node, Wr> {
        if chain.is_none() {
            let memo = canon.is_some() && self.walk_memo_ns.load(Relaxed) != 0;
            if memo { if let Some(n) = self.memo_get(host, rel, follow, c, cx.pid, canon.as_deref_mut().unwrap(), None) { return Ok(n); } }
            let at0 = (self.cgen.load(SeqCst), self.epoch());
            let key = if memo { self.fs.dir_key() } else { None };
            let lc = LazyCred::built(host, cx.pid, c, cx);
            if let Some(r) = self.walk_fast(host, rel, follow, &lc, canon.as_deref_mut()) {
                // A gate may answer the same caller differently the next time, and nothing here would show it.
                if memo && !lc.gated.get() { if let Ok(n) = &r { self.memo_put(host, rel, follow, c, cx.pid, n, canon.as_deref().unwrap(), at0, key); } }
                return r;
            }
        }
        self.walk_links(host, rel, full, follow, c, cx, chain, canon, &mut host.links_used(full))
    }

    /// The general walk; `links` counts what it follows.
    fn walk_links(&self, host: &dyn Host, rel: &[u8], full: &[u8], follow: bool, c: &xattr::Cred, cx: &Cx, mut chain: Option<&mut Vec<u64>>,
                  mut canon: Option<&mut Vec<u8>>, links: &mut u32) -> Result<Node, Wr> {
        let mut names: Vec<Vec<u8>> = Vec::new();
        let rootn = Node { ino: self.root, v: self.iview(host, self.root)? };
        let mut stack: Vec<Node> = alloc::vec![rootn];
        let mut comps: VecDeque<Vec<u8>> = rel.split(|&b| b == b'/').map(|s| s.to_vec()).collect();
        let trailing = rel.len() > 1 && rel.last() == Some(&b'/');
        let follow = follow || trailing;
        // Jail floor: the caller's chroot root. In this volume it is a path of `jcomps` components
        // that `..` never climbs above and absolute symlinks re-anchor at; above the volume it
        // prefixes redirected absolute targets.
        let jroot = host.jail_root();
        let jailed = jroot.len() > 1;
        let jrel: Option<Vec<Vec<u8>>> = if jailed {
            self.by_door(&jroot).or_else(|| jail_in_volume(self.pfx(), &jroot)).map(|r| r.split(|&b| b == b'/').filter(|x| !x.is_empty()).map(|x| x.to_vec()).collect()) // bounded: PATH_MAX
        } else { None };
        let jdepth = jrel.as_ref().map_or(0, |j| j.len());
        let name_max = if self.info.name_max == 0 { 255 } else { self.info.name_max as usize };
        let tail = |comps: &VecDeque<Vec<u8>>| -> Vec<u8> {
            let mut t = Vec::new();
            for x in comps.iter().filter(|x| !x.is_empty() && x[..] != b"."[..]) { t.push(b'/'); t.extend_from_slice(x); }
            t
        };
        // Where the walk stands is not what `full` says any more, once a link was followed or `..` taken.
        let (asks, mut moved) = (!self.canon.load(Relaxed), false);
        let crosses = |names: &[Vec<u8>], cp: &[u8], comps: &VecDeque<Vec<u8>>, links: u32| -> bool {
            if !host.may_lead(cp) { return false; }
            let mut dir = self.above(full);
            for n in names { dir.push(b'/'); dir.extend_from_slice(n); }
            if dir.is_empty() { dir.push(b'/'); }
            let Some(mut to) = host.step_leads(full, &dir, cp) else { return false };
            if to == b"/" { to.clear(); }
            to.extend_from_slice(&tail(comps));
            if to.is_empty() { to.push(b'/'); }
            host.redirect_after(&normalize(full), &to, links);
            true
        };
        while let Some(cp) = comps.pop_front() {
            if cp.is_empty() || cp == b"." { continue; }
            if cp == b".." {
                // Leaving a directory needs search permission on it.
                if let Some(d) = stack.last() { self.may_search(c, d, cx)?; }
                if asks && crosses(&names, &cp, &comps, *links) { return Err(Wr::Redirect); }
                moved = true;
                if jrel.is_some() {
                    // Jailed in this volume: never above the jail root (stays there like Linux).
                    if stack.len() > 1 + jdepth { stack.pop(); names.pop(); }
                    continue;
                }
                if stack.len() > 1 { stack.pop(); names.pop(); continue; }
                if let Some(r) = self.by_door(full) {
                    // Where the mount behind the door stands is the VFS's to say.
                    let mut to = full[..full.len() - r.len()].to_vec(); // bounded: PATH_MAX
                    to.extend_from_slice(b"/..");
                    to.extend_from_slice(&tail(&comps));
                    host.redirect(&normalize(full), &to);
                    return Err(Wr::Redirect);
                }
                if self.pfx() == "/" { continue; }
                // `..` above the volume root: the VFS continues in the parent mount.
                let mut to = dirname(self.pfx()).to_vec();
                if to == b"/" { to.clear(); }
                let t = tail(&comps);
                to.extend_from_slice(&t);
                if to.is_empty() { to.push(b'/'); }
                host.redirect_after(&normalize(full), &to, *links);
                return Err(Wr::Redirect);
            }
            let last = comps.iter().all(|x| x.is_empty() || x == b".");
            let dir = stack.last().unwrap();
            if !dir.v.attr.is_dir() { return Err(Wr::E(ENOTDIR)); }
            if dir.v.attr.attributes & ATTR_GATE_ALL == 0 && !self.mayf(c, &dir.v, xattr::MAY_EXEC) { return Err(Wr::E(EACCES)); }
            if cp.len() > name_max { return Err(Wr::E(ENAMETOOLONG)); }
            if dir.v.attr.attributes & ATTR_GATED != 0 { self.fs.gate(Ino(dir.ino), Access::Search, cx)?; }
            if moved && asks && crosses(&names, &cp, &comps, *links) { return Err(Wr::Redirect); }
            let node = self.lookup_child(host, dir.ino, &cp, cx)?;
            if node.v.attr.kind() == S_IFLNK && (!last || follow) {
                if comps.iter().all(|x| x.is_empty()) && Self::follow_denied(&dir.v, &node.v, || c) { return Err(Wr::E(EACCES)); }
                if host.strict_links() {
                    let mut t = Vec::new();
                    let same = self.strict_samedir.load(core::sync::atomic::Ordering::Relaxed) && self.fs.readlink_gen(Ino(node.ino), node.v.gen, &mut t).is_ok()
                        && !t.is_empty() && t != b"." && t != b".." && (!t.contains(&b'/') || strict_own_link(&t));
                    if !same { return Err(Wr::E(Errno(4100))); }
                }
                if node.v.attr.attributes & ATTR_GATED != 0 { self.fs.gate(Ino(node.ino), Access::Follow, cx)?; }
                *links += 1;
                if *links > MAX_LINKS { return Err(Wr::E(ELOOP)); }
                let mut t = Vec::new();
                self.link_target(&node, &mut t)?;
                if t.is_empty() { return Err(Wr::E(ENOENT)); }
                moved = true;
                if t[0] == b'/' {
                    if let Some(j) = &jrel {
                        // Re-anchor at the jail root, inside this volume: no redirect.
                        stack.truncate(1);
                        names.clear();
                        for s in t.split(|&b| b == b'/').rev() { comps.push_front(s.to_vec()); }
                        for s in j.iter().rev() { comps.push_front(s.clone()); }
                        continue;
                    }
                    let mut to = if jailed { jroot.clone() } else { Vec::new() };
                    to.extend_from_slice(&t);
                    let tl = tail(&comps);
                    to.extend_from_slice(&tl);
                    host.redirect_after(&normalize(full), &to, *links);
                    return Err(Wr::Redirect);
                }
                for s in t.split(|&b| b == b'/').rev() { comps.push_front(s.to_vec()); }
                continue;
            }
            if last {
                if trailing && !node.v.attr.is_dir() { return Err(Wr::E(ENOTDIR)); }
                if let Some(ch) = chain.as_mut() { ch.clear(); ch.extend(stack.iter().map(|n| n.ino)); ch.push(node.ino); }
                if let Some(cn) = canon.as_mut() { cn.clear(); for n in names.iter().chain(core::iter::once(&cp)) { cn.push(b'/'); cn.extend_from_slice(n); } }
                return Ok(node);
            }
            if !node.v.attr.is_dir() { return Err(Wr::E(ENOTDIR)); }
            stack.push(node);
            names.push(cp);
        }
        if let Some(cn) = canon.as_mut() { cn.clear(); for n in names.iter() { cn.push(b'/'); cn.extend_from_slice(n); } if cn.is_empty() { cn.push(b'/'); } }
        if let Some(ch) = chain.as_mut() { ch.clear(); ch.extend(stack.iter().map(|n| n.ino)); }
        Ok(stack.pop().unwrap())
    }

    fn meta(v: &IView) -> xattr::FileMeta { xattr::FileMeta { mode: v.attr.mode as u16, uid: v.attr.uid, gid: v.attr.gid } }
    /// fs.protected_symlinks for the link `l`, last component of a path, in directory `d`.
    fn follow_denied<'a>(d: &IView, l: &IView, cred: impl FnOnce() -> &'a xattr::Cred) -> bool {
        xattr::follow_guarded(d.attr.mode as u16) && xattr::follow_denied(&Self::meta(d), l.attr.uid, cred())
    }

    /// The walk of an `open(2)` with `flags`. With O_CREAT and without O_EXCL it also asks fs.protected_regular and
    /// fs.protected_fifos, for a file that exists and is not the caller's: by a second walk, which keeps the directory the
    /// file was found in, and whose file is the one opened.
    pub fn walk_open(&self, host: &dyn Host, full: &[u8], follow: bool, flags: u64, c: &xattr::Cred, cx: &Cx, mut canon: Option<&mut Vec<u8>>) -> Result<Node, Wr> {
        let n = self.walk_for(host, self.rl(full), full, follow, c, cx, None, canon.as_deref_mut(), true)?;
        if flags & (O_CREAT | O_EXCL) != O_CREAT || n.v.attr.uid == c.euid || n.v.attr.is_dir() { return Ok(n); }
        let (mut chain, again) = (Vec::new(), self.again(0));
        let (n, d) = loop {
            let n = self.walk_for(host, self.rl(full), full, follow, c, cx, Some(&mut chain), canon.as_deref_mut(), true)?;
            break (n, match host.file_mount_dir(full) {
                None if chain.len() >= 2 => {
                    let dir = chain[chain.len() - 2];
                    match self.iview(host, dir).map_err(|e| self.gone(dir, e)) {
                        Err(e) if e == ESTALE && self.retry(&again) => continue,
                        v => Some(Self::meta(&v?)),
                    }
                }
                d => d,
            });
        };
        if let Some(d) = d {
            if xattr::create_open_denied(&d, &Self::meta(&n.v), c) { return Err(Wr::E(EACCES)); }
        }
        Ok(n)
    }
    /// The path without links of the directory that the host path `full` leads to for the caller `pid`, who may leave it by `..`.
    /// Err(None): the walk goes on elsewhere, the redirect is set. With the links followed so far (as [`Host::redirect_after`]).
    pub fn resolve_dir(&self, host: &dyn Host, full: &[u8], pid: u32) -> Result<(Vec<u8>, u32), Option<Errno>> {
        let lc = LazyCred::new(host, pid);
        let mut at: Vec<u8> = Vec::new();
        let (mut links, again) = (host.links_used(full), self.again(0));
        let r = loop {
            match self.walk_links(host, self.rl(full), full, true, lc.cred(), lc.cx(), None, Some(&mut at), &mut links) {
                Err(Wr::E(e)) if e == ESTALE && self.retry(&again) => links = host.links_used(full),
                r => break r,
            }
        };
        let n = r.map_err(|e| match e { Wr::E(e) => Some(e), Wr::Redirect => None })?;
        if !n.v.attr.is_dir() { return Err(Some(ENOTDIR)); }
        if n.v.attr.attributes & ATTR_GATE_ALL == 0 && !self.mayf(lc.cred(), &n.v, xattr::MAY_EXEC) { return Err(Some(EACCES)); }
        if n.v.attr.attributes & ATTR_GATED != 0 { self.fs.gate(Ino(n.ino), Access::Search, lc.cx()).map_err(Some)?; }
        let mut p = self.above(full);
        if at != b"/" { p.extend_from_slice(&at); }
        if p.is_empty() { p.push(b'/'); }
        Ok((p, links))
    }

    fn wr(&self, host: &dyn Host, r: Wr) -> Message {
        let _ = host;
        match r { Wr::E(e) => er(e), Wr::Redirect => reply(LINK_REDIRECT_ERR) }
    }

    // ── open-file table ─────────────────────────────────────────────────────────────────────
    /// (inode, is_dir) behind open file `fid`.
    pub fn file(&self, fid: u64) -> Option<(u64, bool)> {
        self.files.lock(fid).get(fid as usize).and_then(|f| f.as_ref()).map(|f| (f.ino, f.dir))
    }
    /// A second open of the inode behind regular open file `fid` with access mode `flags & 3` (the exe pin of an
    /// anonymous file re-opens through it); no path or permission check, the caller holds the descriptor.
    ///
    /// On a REMOTE file system a second open with the same access is the same open there, as for a mapping on Linux: the server is
    /// not asked, and hears of the end when the last of them is closed.
    pub fn dup_file(&self, fid: u64, flags: u32, cx: &Cx) -> Option<u64> {
        if self.info.features.has(FsFeatures::REMOTE) {
            let new = Arc::new(AtomicU32::new(1));
            let f = {
                let mut g = self.files.lock(fid);
                let f = g.get_mut(fid as usize)?.as_mut()?;
                if f.dir { return None; }
                (f.flags & O_ACCMODE == flags as u64 & O_ACCMODE).then(|| {
                    let s = f.share.get_or_insert(new);
                    s.fetch_add(1, SeqCst);
                    (f.ino, f.path.clone(), f.fh, f.oflags, s.clone())
                })
            };
            if let Some((ino, path, fh, oflags, share)) = f {
                let f = OFile { ino, dir: false, pos: 0, path, fh, flags: flags as u64 & O_ACCMODE, oflags, sbseq: self.maps.sb.sample(), wbseq: self.wb_sample(ino), by: By::new(cx), share: Some(share.clone()), listed: false, held: None };
                return match self.add_file(f) {
                    Ok(slot) => Some(slot as u64),
                    Err(_) => { self.end_file(ino, fh, Some(&share)); None }
                };
            }
        }
        let (ino, path) = { let g = self.files.lock(fid); let f = g.get(fid as usize)?.as_ref()?; if f.dir { return None; } (f.ino, f.path.clone()) };
        let of = (flags & 3) as u64;
        let (fh, ofl) = self.fs.open(Ino(ino), of as u32, cx).ok()?;
        match self.add_file(OFile { ino, dir: false, pos: 0, path, fh, flags: of, oflags: ofl.0, sbseq: self.maps.sb.sample(), wbseq: self.wb_sample(ino), by: By::new(cx), share: None, listed: false, held: None }) {
            Ok(slot) => Some(slot as u64),
            Err(_) => { self.fs.release(Ino(ino), fh); None }
        }
    }
    /// Open-by-handle (`open("/proc/self/fd/N")`): a fresh open of the inode behind open file `fid`, even when its last name
    /// is gone. As on Linux the permission check is the inode's, for the new access mode and the caller `pid`
    /// (not the original descriptor's mode); EROFS, O_TRUNC and the set-id kill follow `open_finish_v`. `None`: no
    /// open file of this mount. `Some(v)`: the new open file, or `-errno`.
    pub fn reopen_fid(&self, host: &dyn Host, fid: u64, flags: u64, pid: u32) -> Option<i64> {
        let (ino, path) = { let g = self.files.lock(fid); let f = g.get(fid as usize)?.as_ref()?; (f.ino, f.path.clone()) };
        let lc = LazyCred::new(host, pid);
        // (O_PATH only names the file, which the caller's link does already: Linux asks for no right to it. Every use is checked.)
        if flags & O_PATH == 0 && !self.lets_in(host, pid, lc.cred()) { return Some(erv(EACCES)); }
        let v = match self.iview(host, ino) { Ok(v) => v, Err(e) => return Some(e.neg()) };
        // The caller truncates (`truncate_fid`) once it knows the file is still the one it meant; the right is asked here.
        // (A gate that decides write opens itself does that in `open_finish_v`, and has to see the flag.)
        let gated = v.attr.attributes & ATTR_GATE_WR != 0;
        if flags & (O_TRUNC | O_PATH) == O_TRUNC && !gated && !self.mayl(&lc, &v, xattr::MAY_WRITE) { return Some(EACCES.neg()); }
        let flags = flags & !(O_CREAT | O_EXCL | if gated { 0 } else { O_TRUNC });
        Some(self.open_finish_v(host, Node { ino, v }, &path, flags, &lc, false, &[]))
    }
    /// May `c` search the directory `d`, which it is about to leave by `..`?
    fn may_search(&self, c: &xattr::Cred, d: &Node, cx: &Cx) -> R<()> {
        if d.v.attr.attributes & ATTR_GATE_ALL != 0 { return self.fs.gate(Ino(d.ino), Access::Search, cx); }
        if self.mayf(c, &d.v, xattr::MAY_EXEC) { Ok(()) } else { Err(EACCES) }
    }
    /// access(2) of a file the walk or a descriptor led to.
    fn access_node(&self, n: &Node, want: u32, c: &xattr::Cred, cx: &Cx) -> R<()> {
        let k = n.v.attr.kind();
        if want & 2 != 0 && self.is_ro() && matches!(k, S_IFREG | S_IFDIR | S_IFLNK) { return Err(EROFS); }
        // X_OK on a non-directory needs at least one x bit whoever asks and whatever
        // does the permission checking (Linux generic_permission / path_noexec).
        if want & 1 != 0 && k != S_IFDIR && n.v.attr.mode & 0o111 == 0 { return Err(EACCES); }
        if want != 0 && !self.mayf(c, &n.v, want as u8) {
            // (A gate that lets in more than the mode does so for reading and searching.)
            if want & 2 != 0 || n.v.attr.attributes & ATTR_GATE_ALL == 0 { return Err(EACCES); }
            // Reading a directory is listing it, which the gate may refuse to somebody who may search it.
            self.fs.gate(Ino(n.ino), if want & 4 != 0 { Access::Open(0) } else { Access::Search }, cx)?;
        }
        // The filesystem decides alone (no default_permissions): ask it (FUSE_ACCESS).
        if want != 0 && self.noperm { self.fs.remote_access(Ino(n.ino), want, cx)?; }
        Ok(())
    }
    /// access(2) of open file `fid` for `pid`, with its real or effective (`eaccess`) ids: 0 or -errno.
    pub fn access_fid(&self, host: &dyn Host, fid: u64, want: u32, eaccess: bool, pid: u32) -> i64 {
        let Some((ino, ..)) = self.file_info(fid) else { return erv(EBADF) };
        if !self.lets_in(host, pid, &host.cred(pid)) { return erv(EACCES); }
        let c = if eaccess { host.cred(pid) } else { host.real_cred(pid) };
        let v = match self.iview(host, ino) { Ok(v) => v, Err(e) => return e.neg() };
        match self.access_node(&Node { ino, v }, want & 7, &c, &mkcx(pid, &c)) { Ok(()) => 0, Err(e) => erv(e) }
    }
    /// `O_TMPFILE` in the directory behind open file `fid`: the new open file or -errno.
    pub fn tmpfile_fid(&self, host: &dyn Host, fid: u64, flags: u64, mode: u32, pid: u32) -> i64 {
        let Some((ino, mut path)) = self.files.lock(fid).get(fid as usize).and_then(|f| f.as_ref()).map(|f| (f.ino, f.path.clone())) else { return erv(EBADF) };
        self.fix_path(&mut path);
        let c = host.cred(pid);
        if !self.lets_in(host, pid, &c) { return erv(EACCES); }
        let v = match self.iview(host, ino) { Ok(v) => v, Err(e) => return e.neg() };
        match self.tmpfile_in(|| Ok(Node { ino, v }), path, flags, mode, &c, &mkcx(pid, &c)) {
            Ok(v) => v,
            Err(Wr::E(e)) => erv(e),
            Err(_) => erv(ENOENT),
        }
    }
    /// Is open file `fid` an O_TMPFILE file that has no name yet? Its path only shows what it is: no call finds the file by it.
    pub fn is_unnamed(&self, fid: u64) -> bool {
        self.files.lock(fid).get(fid as usize).and_then(|f| f.as_ref()).is_some_and(|f| unnamed_path(f.ino, &f.path))
    }
    /// `O_TRUNC` of regular open file `fid` (set-id bits dropped first), for a reopen by handle that checked its target first.
    pub fn truncate_fid(&self, host: &dyn Host, fid: u64, pid: u32) -> i64 {
        let Some((ino, dir, ..)) = self.file_info(fid) else { return erv(EBADF) };
        if dir || !self.fs.trait_mutations() { return 0; }
        let Some(_ch) = self.changing() else { return erv(EROFS) };
        let lc = LazyCred::new(host, pid);
        if let Err(e) = self.kill_priv(host, ino, lc.cred(), lc.cx()) { return erv(e); }
        let r = self.fs.setattr(Ino(ino), &SetAttr { mask: sa::SIZE, size: 0, ..SetAttr::default() }, lc.cx());
        self.drop_inode(ino);
        match r { Ok(_) => 0, Err(e) => erv(e) }
    }
    /// A stacking fs: the real file a mapping of open file `fid` must map (see `FileOps::map_target`). A redirected
    /// shared mapping puts the inode in `nocache` and drops its pages from this mount's own cache, so read(2) keeps
    /// seeing the mapped stores (they live under the real key).
    pub fn map_target(&self, fid: u64, shared: bool) -> R<Option<crate::stack::RealTarget>> {
        let (ino, dir, fh, ..) = self.file_info(fid).ok_or(EBADF)?;
        if dir { return Err(EBADF); }
        let t = self.fs.map_target(Ino(ino), fh, shared)?;
        if shared && t.is_some() { self.uncache(ino); }
        Ok(t)
    }
    /// The bytes of `ino` change without this mount: from now on it keeps none of its pages.
    fn uncache(&self, ino: u64) {
        self.nocache.lock().insert(ino);
        self.nocache_any.store(true, SeqCst);
        // The overlay-key pages must go for `=y` and `=m` alike (the module adapter has no `invalidate` slot), so drop
        // them here; the type's own bookkeeping (`=y` OvlFs) still runs.
        #[cfg(feature = "kstore")]
        if let Some(sb) = self.sb_id() {
            if let Some(k) = crate::fast::key_of(SbId(sb), ino) { mm::pagecache::invalidate_range(k, 0, u64::MAX >> 12); }
        }
        self.fs.invalidate(Ino(ino), 0, 1 << 50);
    }
    /// A mapping of open file `fid` is about to map the object behind it (`backing_fd`) that no `map_target` can name. False: it need
    /// not, as it is private and nobody has mapped the file shared so far: then the pages of this mount are right.
    pub fn map_behind(&self, fid: u64, shared: bool) -> bool {
        let Some((ino, dir, ..)) = self.file_info(fid) else { return false };
        if dir { return false; }
        if shared { self.uncache(ino); return true; }
        self.nocache_any.load(Relaxed) && self.nocache.lock().contains(&ino)
    }
    /// The `OpenFlags` (DIRECT_IO, KEEP_CACHE, ...) the file system answered when open file `fid` was opened.
    pub fn file_oflags(&self, fid: u64) -> u32 {
        self.files.lock(fid).get(fid as usize).and_then(|f| f.as_ref()).map_or(0, |f| f.oflags)
    }
    /// Everything about open file `fid`: (ino, dir, fh, pos, open flags).
    pub fn file_info(&self, fid: u64) -> Option<(u64, bool, Fh, u64, u64)> {
        self.files.lock(fid).get(fid as usize).and_then(|f| f.as_ref()).map(|f| (f.ino, f.dir, f.fh, f.pos, f.flags))
    }
    /// `O_APPEND` write through open file `fid` (the filesystem's own `write_append`, else size + write).
    pub fn append_write(&self, ino: u64, fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        match self.fs.write_append(Ino(ino), fh, src, len, cx) {
            Err(e) if e == EOPNOTSUPP => {
                let pos = self.fs.getattr_ttl(Ino(ino))?.0.size;
                self.fs.write_file(Ino(ino), fh, pos, src, len, cx).map(|n| (n, pos))
            }
            r => r,
        }
    }
    pub fn set_pos(&self, fid: u64, pos: u64) { if let Some(Some(f)) = self.files.lock(fid).get_mut(fid as usize) { f.pos = pos; } }
    /// The end of the path inode `ino` was opened by (any of its open files), into `out`: its length, 0 when none is open.
    pub fn open_path_tail(&self, ino: u64, out: &mut [u8]) -> usize {
        self.files.0[..FSHARDS].iter().find_map(|s| s.0.lock_keyed(&FT).iter().flatten().find(|f| f.ino == ino && !f.path.is_empty()).map(|f| {
            let n = f.path.len().min(out.len());
            out[..n].copy_from_slice(&f.path[f.path.len() - n..]);
            n
        })).unwrap_or(0)
    }
    /// Number of open files of this mount.
    /// Open regular-file descriptors with write access (remount-ro refuses while any exist).
    pub fn open_writers(&self) -> usize {
        self.files.sum(|t| t.iter().flatten().filter(|f| !f.dir && f.flags & 3 != 0).count())
    }
    /// Is the file open as `fid` also open for writing, through any descriptor?
    pub fn open_for_write(&self, fid: u64) -> bool {
        let Some((ino, ..)) = self.file_info(fid) else { return false };
        self.files.any(|f| f.ino == ino && !f.dir && f.flags & 3 != 0)
    }
    /// The file open as `fid` as a running program (`textbusy`).
    pub fn text_key(&self, host: &dyn Host, fid: u64) -> R<crate::textbusy::Key> {
        let (ino, ..) = self.file_info(fid).ok_or(EBADF)?;
        Ok(self.text_key_of(ino, self.iview(host, ino)?.attr.gen))
    }
    /// The file of another file system behind the one open as `fid` (`FileOps::backing_fd`).
    pub fn backing_fd(&self, fid: u64) -> Option<(u32, usize)> {
        let (_, _, fh, ..) = self.file_info(fid)?;
        self.fs.backing_fd(fh)
    }
    fn text_key_of(&self, ino: u64, gen: u32) -> crate::textbusy::Key {
        crate::textbusy::Key { fs: self.id, ino, gen: gen as u64 }
    }
    /// The open files, and the opens in progress and open FIFOs, which have a [`Pin`].
    pub fn open_files(&self) -> usize {
        // The pins last, as in `Files::end`.
        let files = self.files.sum(|t| t.iter().filter(|f| f.is_some()).count());
        files + self.files.3.n.load(SeqCst)
    }
    /// For an open that is going to wait for somebody's answer: until this is dropped the mount is busy, and one that is detached
    /// lives on. None: it goes with files open, no use to hold it. `VFS_ESHUT`: it ends, look the path up again. EINTR: killed
    /// while it waited for an unmount to end. No lock may be held.
    pub fn hold_open(&self) -> Result<Option<Pin>, i32> {
        loop {
            match self.hold_open_now() { Err(e) if e == -EAGAIN.0 => if !moment() { return Err(-4); }, r => return r }
        }
    }
    /// [`Serve::hold_open`] that never waits, for a caller with a lock: -EAGAIN while an unmount is being tried ([`moment`], then again).
    pub fn hold_open_now(&self) -> Result<Option<Pin>, i32> { self.files.pin().map_err(|e| -e.0) }
    /// [`Serve::hold_open_now`] for a caller that has a file of this mount open until it returns: also while an unmount is being tried,
    /// which that file makes fail. None: the mount was ended by force, no use to hold it.
    pub fn hold_used(&self) -> Option<Pin> { self.files.pin_used() }
    /// The unmount is about to end the mount for good: no file is opened from here on. False, and nothing has changed: a file is
    /// open, or `used` finds another user.
    #[must_use]
    pub fn shut_unless(&self, used: impl FnOnce() -> bool) -> bool {
        if self.files.leave(SHUT) == Err(ENDING) { return false; }
        let free = self.open_files() == 0 && !used();
        if !free { let _ = self.files.2.compare_exchange(SHUT, TAKES, SeqCst, SeqCst); }
        free
    }
    /// Inode and path (cut to 128 bytes) of one open file, for reports.
    pub fn an_open_file(&self) -> Option<(u64, [u8; 128], usize)> {
        self.files.0[..FSHARDS].iter().find_map(|s| s.0.lock_keyed(&FT).iter().flatten().next().map(|f| {
            let mut p = [0u8; 128];
            let n = f.path.len().min(p.len());
            p[..n].copy_from_slice(&f.path[..n]);
            (f.ino, p, n)
        }))
    }
    /// Forget the cached attributes of `ino` (it changed through us): no filesystem callback, and an
    /// insert racing this is dropped.
    /// The VFS finished (or abandoned) the FIFO open that `open_finish_v` answered with `payload` (`gen24 << 32 | id`).
    pub fn fifo_ack(&self, host: &dyn Host, payload: u64) {
        let id = payload as u32;
        if id >= FIFO_ID_BASE { self.fifo_ids.lock().ack(host, id); }
    }
    /// The FIFO inode that an open answered with `payload` belongs to, while it has a name.
    /// Ok(None): it is gone. Any other error of the file system says nothing about that.
    fn fifo_node(&self, host: &dyn Host, payload: u64) -> R<Option<Node>> {
        let id = payload as u32;
        let ino = if id >= FIFO_ID_BASE { match self.fifo_ids.lock().by_id.get(&id) { Some(e) => e.0, None => return Ok(None) } } else { id as u64 };
        let v = match self.iview(host, ino) { Err(e) if e == ENOENT || e == ESTALE => return Ok(None), v => v? };
        Ok((v.attr.kind() == S_IFIFO && v.attr.nlink != 0 && v.attr.gen as u64 & 0xff_ffff == payload >> 32 & 0xff_ffff).then_some(Node { ino, v }))
    }
    /// Mode, owner and group of that FIFO.
    pub fn fifo_meta(&self, host: &dyn Host, payload: u64) -> Option<xattr::FileMeta> { self.fifo_node(host, payload).ok()?.map(|n| mutate::fm(&n.v)) }
    /// May `pid` open that FIFO with the rights `want`? None: the inode is gone. Not when it cannot be read.
    pub fn fifo_may(&self, host: &dyn Host, payload: u64, want: u8, pid: u32) -> Option<bool> {
        let n = match self.fifo_node(host, payload) { Ok(n) => n?, Err(_) => return Some(false) };
        Some(self.mayf(&host.cred(pid), &n.v, want))
    }
    pub fn drop_inode(&self, ino: u64) {
        self.drop_inode_in(ino);
        // Last: a whole-path fill that read this generation while the old attributes were still to be found ends here.
        self.cgen.fetch_add(1, SeqCst);
    }
    /// `drop_inode` inside the caller's own pair of `cgen` bumps (see `inval_entry_in`).
    fn drop_inode_in(&self, ino: u64) {
        self.inval_seq.fetch_add(1, SeqCst);
        // The shard moves before and after the removal: a component fill that read the old attributes before it
        // carries the old generation, and one that saw the gap between the two still dies at the second bump.
        let g = &self.igen[gi_ino(ino)];
        g.fetch_add(1, SeqCst);
        self.ic[fnv(ino, b"") % IBUCKETS].lock_keyed(&IC).v.retain(|e| e.ino != ino);
        g.fetch_add(1, SeqCst);
    }
    /// The generation of `ino`'s attribute shard: read it BEFORE the filesystem call whose `PostAttrs` `post_inode_nc` publishes.
    #[inline] pub(crate) fn ig_now(&self, ino: u64) -> u64 { self.igen[gi_ino(ino)].load(SeqCst) }
    /// After a successful mutation of (or in) `ino`: with `fscore.pattr` on and the filesystem's post-op attributes `at`,
    /// replace the cached copy in place; otherwise (and whenever the shard generation moved since `g0`, i.e. another
    /// mutation of a colliding inode finished meanwhile and ours may be the older answer) `drop_inode`. `ep`: the epoch from
    /// before the call; a copy of another epoch is dropped. Counts the
    /// same `inval_seq` bump as `drop_inode`, so callers' seed arithmetic is unchanged. Inside the caller's own pair of `cgen`
    /// bumps (`names_change`).
    pub(crate) fn post_inode_nc(&self, host: &dyn Host, ino: u64, g0: u64, ep: u64, at: Option<Attr>) {
        let mode = PATTR.load(Relaxed);
        match at.filter(|_| mode != 0) { Some(at) => self.post_inode_in(host, ino, g0, ep, at, mode), None => self.drop_inode_in(ino) }
    }
    fn post_inode_in(&self, host: &dyn Host, ino: u64, g0: u64, ep: u64, at: Attr, mode: u8) {
        self.inval_seq.fetch_add(1, SeqCst);
        let g = &self.igen[gi_ino(ino)];
        let mut b = self.ic[fnv(ino, b"") % IBUCKETS].lock_keyed(&IC);
        if g.load(SeqCst) != g0 {
            // Someone else bumped the shard: drop (always safe), exactly as drop_inode does.
            g.fetch_add(1, SeqCst);
            b.v.retain(|e| e.ino != ino);
            g.fetch_add(1, SeqCst);
            drop(b);
            PA_RACED.fetch_add(1, Relaxed);
            return;
        }
        g.fetch_add(1, SeqCst);
        let now = host.now_ns();
        match b.v.iter().position(|e| e.ino == ino) {
            Some(i) if b.v[i].epoch == ep && (b.v[i].expires == TTL_FOREVER || now < b.v[i].expires) => b.v[i].attr = at,
            Some(i) => { b.v.swap_remove(i); }
            None => {}
        }
        let g1 = g.fetch_add(1, SeqCst) + 1;
        drop(b);
        PA_PUBLISHED.fetch_add(1, Relaxed);
        if mode == 2 && g.load(SeqCst) == g1 {
            let s0 = self.inval_seq.load(SeqCst);
            let same = |f: &Attr| f.mode == at.mode && f.nlink == at.nlink && f.uid == at.uid && f.gid == at.gid && f.size == at.size
                && f.mtime_ns == at.mtime_ns && f.ctime_ns == at.ctime_ns;
            // A concurrent mutation changes the filesystem before it bumps `inval_seq`: a difference only counts when
            // it persists across a few reads with `inval_seq` unmoved (any bump means another mutation raced us: skipped).
            let mut verdict: Option<bool> = None; // Some(true) = match, Some(false) = mismatch
            for _ in 0..4 {
                let Ok(f) = self.fs.getattr(Ino(ino)) else { break };
                if self.inval_seq.load(SeqCst) != s0 { verdict = None; PA_SKIPPED.fetch_add(1, Relaxed); break; }
                if same(&f) { verdict = Some(true); break; }
                verdict = Some(false);
                for _ in 0..20_000 { core::hint::spin_loop(); }
            }
            if let Some(ok) = verdict {
                let n = PA_VERIFIED.fetch_add(1, Relaxed) + 1;
                if !ok {
                    PA_MISMATCH.fetch_add(1, Relaxed);
                    host.log("[pattr] MISMATCH: post-op attributes differ from getattr\n");
                    self.drop_inode(ino);
                }
                if n == 1 { host.log("[pattr] verify mode: first post-op attribute set compared\n"); }
                if n & 0x3ff == 0 { host.log(&alloc::format!("[pattr] verified={} mismatch={} skipped={}\n", n, PA_MISMATCH.load(Relaxed), PA_SKIPPED.load(Relaxed))); }
            }
        }
    }
    /// Seed the caches with an entry a mutator just created. `expected` is the `inval_seq` the mutator read before
    /// its filesystem call plus the bumps its own invalidations made: if the counter moved further, another
    /// mutation (an unlink of the new name, a rename) ran in between and may already have retired the entry, so
    /// nothing is cached. The check is made under the bucket lock; a mutator's seed overwrites what is there.
    /// The guard token a mutator reads BEFORE its filesystem call: `ngen` of the name's shard (`fscore.fillg=1`) or `inval_seq`.
    #[inline] pub fn seed_tk(&self, dir: u64, name: &[u8]) -> u64 {
        if fillg() { self.ngen[fnv(dir, name) % GSH].load(SeqCst) } else { self.inval_seq.load(SeqCst) }
    }
    /// What `made` of the name reads: for the negative dentry of a thread that asks the filesystem next.
    #[inline] pub(crate) fn made_tk(&self, dir: u64, name: &[u8]) -> u64 { self.made[fnv(dir, name) % GSH].load(SeqCst) }
    /// What the token must read at the mutator's seed: `glob` is the number of mount-wide bumps its own invalidations
    /// make (create 1: the parent's `drop_inode`; unlink 3), `shard` the bumps of the name's own shard (only
    /// `inval_entry`/`retire_entry` move it: unlink 2).
    #[inline] pub fn seed_exp(&self, tk: u64, glob: u64, shard: u64) -> u64 { if fillg() { tk + shard } else { tk + glob } }
    /// Test hook (the epoch is read now): a mutator uses `seed_x`, a reply `seed_fill_ep`.
    #[doc(hidden)] pub fn seed_at(&self, host: &dyn Host, dir: u64, name: &[u8], ent: &Entry, expected: u64) {
        self.seed_gated(host, dir, name, ent, expected, false, self.epoch(), Ia::Auto, false);
    }
    /// What a creating mutator reads BEFORE its filesystem call: the name's guard token, `inval_seq` (for the attribute
    /// guard of `Ia::Seq`) and the namespace epoch (`bump_ns_gen` moves neither `ngen` nor `igen`).
    #[inline] pub(crate) fn seed_pre(&self, dir: u64, name: &[u8]) -> (u64, u64, u64) {
        (self.seed_tk(dir, name), self.inval_seq.load(SeqCst), self.epoch())
    }
    /// `seed_at` with the epoch read before the filesystem call and the attribute guard `ia`, inside the caller's own pair of
    /// `cgen` bumps (`names_change`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn seed_nc(&self, host: &dyn Host, dir: u64, name: &[u8], ent: &Entry, expected: u64, ep: u64, ia: Ia) {
        self.seed_gated(host, dir, name, ent, expected, false, ep, ia, true);
    }
    /// After a filesystem call that was to make `(dir, name)`: the directory's attributes `at` (guard `g0`), and the new entry if
    /// there is one (`None`: the call failed), in one pair of `cgen` bumps. `pre`: `seed_pre` from before the call.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn name_made(&self, host: &dyn Host, dir: u64, name: &[u8], g0: u64, pre: (u64, u64, u64), at: Option<Attr>, ent: Option<&Entry>) {
        let (sq, iq, ep) = pre;
        self.names_change(|| {
            self.post_inode_nc(host, dir, g0, ep, at);
            if let Some(e) = ent { self.seed_nc(host, dir, name, e, self.seed_exp(sq, 1, 0), ep, Ia::Seq(iq + 1)); }
        });
    }
    /// The attribute shard generation a LINK's seed expects: the pre-call `gs` plus `post_inode_nc(src)`'s two bumps
    /// (four when the parent's `post_inode_nc` hit the same shard first).
    #[inline] pub(crate) fn link_ig(&self, gs: u64, parent: u64, src: u64) -> u64 { gs + if gi_ino(parent) == gi_ino(src) { 4 } else { 2 } }
    /// Current `inval_seq`: read it BEFORE asking the filesystem for entries that `seed_fill` will cache.
    pub fn fill_seq(&self) -> u64 { self.inval_seq.load(SeqCst) }
    /// Seed from a filesystem reply that was read-only (READDIRPLUS): a FILL, not a mutation. `seq` is `fill_seq()`
    /// from before the request; the insert is dropped when any invalidation ran since (checked under the bucket
    /// lock) and never replaces a live entry, so a stale listing cannot resurrect a name that was just unlinked.
    pub fn seed_fill(&self, host: &dyn Host, dir: u64, name: &[u8], ent: &Entry, seq: u64) {
        self.seed_gated(host, dir, name, ent, seq, true, self.epoch(), Ia::Auto, false);
    }
    /// The namespace epoch to read, with `fill_seq()`, BEFORE the request whose reply `seed_fill_ep` caches.
    pub fn fill_epoch(&self) -> u64 { self.epoch() }
    /// `seed_fill` with the epoch captured before the request (`fill_epoch()`).
    pub fn seed_fill_ep(&self, host: &dyn Host, dir: u64, name: &[u8], ent: &Entry, seq: u64, ep: u64) {
        self.seed_gated(host, dir, name, ent, seq, true, ep, Ia::Auto, false);
    }
    /// `nc`: inside the caller's own pair of `cgen` bumps.
    #[allow(clippy::too_many_arguments)]
    fn seed_gated(&self, host: &dyn Host, dir: u64, name: &[u8], ent: &Entry, expected: u64, keep: bool, ep: u64, ia: Ia, nc: bool) {
        // A FILL (`keep`, READDIRPLUS) is guarded by the mount-wide counter; a mutator's seed by the name's shard.
        let sh = fillg() && !keep;
        if (if sh { self.ngen[fnv(dir, name) % GSH].load(SeqCst) } else { self.inval_seq.load(SeqCst) }) != expected {
            if !keep { self.retire_entry(dir, name); }
            return;
        }
        // The new inode's attribute shard, read now: bumps from here on (a link, an unlink, a write through the new
        // name) kill the attribute insert; one in the instant between the filesystem call and this read is covered by
        // the name shard only (the name is not yet known to anyone who could link it).
        let ig = if !sh { expected } else if let Ia::Pre(g) = ia { g } else { self.igen[gi_ino(ent.ino.0)].load(SeqCst) };
        // A create cannot know the new inode before the call, so its attribute guard is `inval_seq`: read AFTER `ig`
        // above, moved only by the create's own bumps or the attribute is not seeded (a concurrent setattr/drop_inode
        // of the new name bumps `inval_seq` before its `igen`).
        let attr_ok = match ia { Ia::Seq(q) if sh => self.inval_seq.load(SeqCst) == q, _ => true };
        let now = if keep { host.now_ns() } else { 0 };
        if !nc { self.cgen.fetch_add(1, SeqCst); }
        // On an ACL-capable filesystem the entry carries no ACL: do not cache the inode view as
        // "no ACL" (the next iview loads it).
        if attr_ok && (!self.info.features.has(FsFeatures::ACL) || ent.attr.kind() == S_IFLNK || ent.attr.attributes & ATTR_NO_ACL != 0) {
            self.iput_in(ent.ino.0, ent.attr, None, Self::exp(host, ent.attr_ttl_ns), ep, Some((dir, name)), Some((ig, now, keep, sh)));
        }
        self.dput_in(dir, name, (ent.ino.0, ent.attr.gen), false, Self::exp(host, ent.entry_ttl_ns), ep, Some((expected, now, keep, sh)), None);
        if !nc { self.cgen.fetch_add(1, SeqCst); }
    }
    /// An open file left the table: its handle goes, unless another one has it too (`dup_file`).
    fn end_file(&self, ino: u64, fh: Fh, share: Option<&AtomicU32>) {
        if share.map_or(true, |s| s.fetch_sub(1, SeqCst) == 1) { self.fs.release(Ino(ino), fh); }
    }
    pub fn close(&self, fid: u64) {
        let f = self.files.remove(fid);
        if let Some(f) = f { self.end_file(f.ino, f.fh, f.share.as_deref()); }
        release_hook(self.port.load(Relaxed));
    }
    /// close(2): flush (its error is the close's), then release.
    pub fn close_flush(&self, fid: u64) -> R<()> {
        let f = self.files.remove(fid);
        let Some(f) = f else { return Ok(()) };
        let r = if f.dir { Ok(()) } else { self.fs.flush(Ino(f.ino), f.fh) };
        self.end_file(f.ino, f.fh, f.share.as_deref());
        release_hook(self.port.load(Relaxed));
        r
    }
    /// `read_at` for open file `fid`: an O_DIRECT descriptor (x86_64 value 0o40000, the syscall layer
    /// normalises aarch64) gets the direct-I/O alignment rule (EINVAL, `crate::dio`).
    pub fn read_fid(&self, fid: u64, ino: u64, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> isize {
        // A HANDLE_READ filesystem (synth trees) reads through the open handle: what `open` decided (a gate token) and its
        // snapshot reach every read of the descriptor.
        if self.info.features.has(FsFeatures::HANDLE_READ) {
            let fh = self.files.lock(fid).get(fid as usize).and_then(|f| f.as_ref()).map(|f| (f.fh, f.flags & 0o40000 != 0));
            if let Some((fh, direct)) = fh {
                let r = if direct { self.fs.read_file_odirect(Ino(ino), fh, off, dst, len, cx) } else { self.fs.read_file(Ino(ino), fh, off, dst, len, cx) };
                return match r { Ok(n) => n as isize, Err(e) => e.neg() as isize };
            }
        }
        let direct = self.files.lock(fid).get(fid as usize).and_then(|f| f.as_ref()).map_or(false, |f| f.flags & 0o40000 != 0);
        if direct && crate::dio::is_user(dst as usize) { if let Err(e) = crate::dio::check_align(off, len as u64, dst as u64) { return e.neg() as isize; } }
        #[cfg(feature = "kstore")]
        if direct && crate::dio::is_user(dst as usize) && self.pcread && len > 0
            && !(self.nocache_any.load(Relaxed) && self.nocache.lock().contains(&ino)) {
            return self.pc_read_direct(ino, off, dst, len);
        }
        self.read_at(ino, off, dst, len)
    }
    /// Positional read of `len` bytes of inode `ino` into `dst` (no descriptor involved).
    pub fn read_at(&self, ino: u64, off: u64, dst: *mut u8, len: usize) -> isize {
        #[cfg(feature = "kstore")]
        if self.pcread && !(self.nocache_any.load(Relaxed) && self.nocache.lock().contains(&ino)) { return self.pc_read(ino, off, dst, len); }
        match self.fs.read_user(Ino(ino), off, dst, len) { Ok(n) => n as isize, Err(e) => e.neg() as isize }
    }

    /// A write of a `Back` file system that serialises its writers itself: the bytes go into the page cache of this mount
    /// (`filemap::write`). Returns bytes or a negative errno.
    #[cfg(feature = "kstore")]
    pub fn write_cached(&self, ino: u64, cx: &Cx, old_size: u64, pos: u64, src: *const u8, len: usize) -> isize {
        match self.fm_with(&crate::kstore::KSTORE) {
            Some(fm) => crate::filemap::write(&fm, Ino(ino), cx, old_size, pos, src, len),
            None => EIO.neg() as isize,
        }
    }
    /// The file system changed the size of `ino` from `old` to `new`: bring the cached pages in line.
    #[cfg(feature = "kstore")]
    pub fn resize_cached(&self, ino: u64, old: u64, new: u64) {
        use crate::filemap::PageStore;
        let st = &crate::kstore::KSTORE;
        let Some(key) = self.sb_id().and_then(|sb| crate::fast::key_of(SbId(sb), ino)) else { return };
        if new < old { st.truncate(key, new); } else if new > old { st.extend(key, old, new); st.note_size(key, new); }
    }

    /// Write back the dirty pages of one file (mapped ones too). For a file system that runs out of space for new data while old
    /// data waits. It calls `writepages`, so no lock that takes may be held.
    #[cfg(feature = "kstore")]
    pub fn write_back_file(&self, ino: u64) -> R<()> {
        let fm = self.fm_with(&crate::kstore::KSTORE).ok_or(EIO)?;
        let key = fm.key(Ino(ino)).ok_or(EIO)?;
        crate::syncer::write_back(&fm, key, key, true)
    }
    /// The blocks of pages `first..=last` of `ino` are gone (a hole was punched): the cached pages go too, dirty ones included.
    #[cfg(feature = "kstore")]
    pub fn drop_cached(&self, ino: u64, first: u64, last: u64) {
        use crate::filemap::PageStore;
        if let Some(key) = self.sb_id().and_then(|sb| crate::fast::key_of(SbId(sb), ino)) { crate::kstore::KSTORE.invalidate_range(key, first, last); }
    }

    /// The generic page-cache read (`PCREAD` filesystems): `fscore::filemap` over the kernel page cache,
    /// fills straight from the filesystem's `AddressSpaceOps::read_run` (hit path, readahead window, uncached
    /// fallback for non-regular inodes, short-read semantics). A hit never reaches the filesystem's code.
    #[cfg(feature = "kstore")]
    fn pc_read(&self, ino: u64, pos: u64, dst: *mut u8, len: usize) -> isize {
        if len == 0 { return 0; }
        // Size and type: the cached attributes when they never expire (a local file system), else the filesystem.
        let a = match self.iview_forever(ino) {
            Some(a) => a,
            None => match self.fs.getattr(Ino(ino)) { Ok(a) => a, Err(e) => return e.neg() as isize },
        };
        if pos >= a.size { return 0; }
        let size = (a.size, a.mode & S_IFMT == S_IFREG);
        // An unbound mount id makes the key unrepresentable: the read goes uncached.
        let mut sb = self.sb.load(Relaxed);
        if sb == u32::MAX {
            if let Some(s) = crate::fast::sb_bound(self.port.load(Relaxed)) { sb = s.0; self.sb.store(sb, Relaxed); }
        }
        let aops: &dyn AddressSpaceOps = &*self.fs;
        let fm = crate::filemap::Fm { store: &crate::kstore::KSTORE, aops, maps: &self.maps, sb: SbId(sb), policy: WritePolicy::Through };
        if !size.1 { return crate::filemap::read_uncached_pub(&fm, Ino(ino), size.0, pos, dst, len); }
        crate::filemap::read(&fm, Ino(ino), size.0, pos, dst, len)
    }

    #[cfg(feature = "kstore")]
    fn read_at_direct(&self, ino: u64, pos: u64, dst: *mut u8, len: usize) -> isize {
        if self.nocache_any.load(Relaxed) && self.nocache.lock().contains(&ino) { return self.read_at(ino, pos, dst, len); }
        self.pc_read_direct(ino, pos, dst, len)
    }
    #[cfg(not(feature = "kstore"))]
    fn read_at_direct(&self, ino: u64, pos: u64, dst: *mut u8, len: usize) -> isize { self.read_at(ino, pos, dst, len) }
    /// O_DIRECT read of a `PCREAD` filesystem: dirty cached pages of the file are written back first
    /// (Linux `filemap_write_and_wait_range`), then the data comes straight from the filesystem, neither
    /// hitting nor populating the page cache.
    #[cfg(feature = "kstore")]
    fn pc_read_direct(&self, ino: u64, pos: u64, dst: *mut u8, len: usize) -> isize {
        let a = match self.iview_forever(ino) {
            Some(a) => a,
            None => match self.fs.getattr(Ino(ino)) { Ok(a) => a, Err(e) => return e.neg() as isize },
        };
        if pos >= a.size { return 0; }
        if a.mode & S_IFMT != S_IFREG { return self.pc_read(ino, pos, dst, len); }
        let mut sb = self.sb.load(Relaxed);
        if sb == u32::MAX {
            if let Some(s) = crate::fast::sb_bound(self.port.load(Relaxed)) { sb = s.0; self.sb.store(sb, Relaxed); }
        }
        if sb == u32::MAX { return self.pc_read(ino, pos, dst, len); }
        let aops: &dyn AddressSpaceOps = &*self.fs;
        let fm = crate::filemap::Fm { store: &crate::kstore::KSTORE, aops, maps: &self.maps, sb: SbId(sb), policy: self.info.wpolicy };
        if let Some(key) = fm.key(Ino(ino)) { let _ = crate::filemap::writeback(&fm, key, key, usize::MAX, true, true); }
        crate::filemap::read_uncached_pub(&fm, Ino(ino), a.size, pos, dst, len)
    }

    /// The calling task is being killed: a long transfer ends.
    fn stopped(&self) -> bool {
        #[cfg(feature = "kstore")]
        { use crate::filemap::PageStore; return crate::kstore::KSTORE.fatal(); }
        #[cfg(not(feature = "kstore"))]
        false
    }

    // ── handlers ────────────────────────────────────────────────────────────────────────────
    /// Write `len` bytes at `pos`, or at the end of the file: the file system is given a piece at a time, the writer gets all of
    /// it written. Short only where the file system stops, or for a killed process. How much, and the position after it; an
    /// error only when nothing was written. `direct`: opened with O_DIRECT.
    fn write_pieces(&self, ino: u64, fh: Fh, src: *const u8, len: usize, pos: u64, append: bool, direct: bool, cx: &Cx) -> R<(usize, u64)> {
        const PIECE: usize = 1 << 24;
        let (mut done, mut end) = (0, pos);
        loop {
            let (from, want) = (src.wrapping_add(done), (len - done).min(PIECE));
            let r = if append { self.append_write(ino, fh, from, want, cx) }
                else if direct { self.fs.write_file_odirect(Ino(ino), fh, end, from, want, cx).map(|n| (n, end)) }
                else { self.fs.write_file(Ino(ino), fh, end, from, want, cx).map(|n| (n, end)) };
            let (n, at) = match r { Err(e) if done == 0 => return Err(e), Err(_) => break, Ok(x) => x };
            done += n;
            end = at + n as u64;
            if n < want || done == len || self.stopped() { break; }
        }
        Ok((done, end))
    }
    /// Answer one VFS message. `caller` is the calling pid.
    /// `VFS_READ`: a read through the open descriptor at its position.
    fn read_arm(&self, msg: &Message, cx: &Cx) -> Message {
        // The file system is asked for a piece at a time, the reader gets all of it: read(2) is short only at the end of a file.
        const PIECE: usize = 1 << 24;
        let (slot, buf, all) = (arg(msg, 0) as usize, arg(msg, 1), arg(msg, 2) as usize);
        let (ino, dir, start, fh, direct) = match self.files.lock(slot as u64).get(slot).and_then(|f| f.as_ref()) {
            Some(f) => (f.ino, f.dir, f.pos, f.fh, f.flags & 0o40000 != 0), None => return er(EBADF),
        };
        if dir { return er(EISDIR); }
        if direct && crate::dio::is_user(buf as usize) { if let Err(e) = crate::dio::check_align(start, all as u64, buf as u64) { return er(e); } }
        let piece = |pos: u64, buf: u64, count: usize| if self.pcread && direct && cfg!(feature = "kstore") && crate::dio::is_user(buf as usize) && count > 0 { self.read_at_direct(ino, pos, buf as *mut u8, count) } else if self.pcread { self.read_at(ino, pos, buf as *mut u8, count) } else { match if direct { self.fs.read_file_odirect(Ino(ino), fh, pos, buf as *mut u8, count, cx) } else { self.fs.read_file(Ino(ino), fh, pos, buf as *mut u8, count, cx) } { Ok(n) => n as isize, Err(e) => e.neg() as isize } };
        let mut r = piece(start, buf, all.min(PIECE));
        if r < 0 { return reply(r as i64); }
        let mut last = r as usize;
        while last == PIECE && (r as usize) < all && !self.stopped() {
            let n = piece(start + r as u64, buf + r as u64, (all - r as usize).min(PIECE));
            if n <= 0 { break; } // what was read counts
            last = n as usize;
            r += n;
        }
        if let Some(Some(f)) = self.files.lock(slot as u64).get_mut(slot) { f.pos = start + r as u64; }
        reply(r as i64)
    }

    pub fn handle(&self, host: &dyn Host, msg: &Message, caller: u32) -> Message {
        let ch = if is_mutating(msg.tag) { self.changing() } else { None };
        let refused = ch.is_none() && is_mutating(msg.tag);
        if refused && !looks_up_first(msg.tag) { return er(EROFS); }
        // A close needs no credentials: it is not subject to the owner gate and no `mutate` arm takes it.
        if msg.tag == VFS_CLOSE {
            if self.file(arg(msg, 0)).is_none() { return er(EBADF); }
            return match self.close_flush(arg(msg, 0)) { Ok(()) => reply(0), Err(e) => er(e) };
        }
        // fsync of a file in memory: there is nothing to write, so no question of rights and no credentials either.
        if msg.tag == VFS_FSYNC && matches!(arg(msg, 1), FSYNC_KIND_FILE | FSYNC_KIND_DATA)
            && self.info.wpolicy == WritePolicy::Memory && !self.info.features.has(FsFeatures::REMOTE) && self.fs.trait_mutations()
        {
            return match self.fsync_msg(arg(msg, 0), arg(msg, 1) == FSYNC_KIND_DATA) { Ok(()) => reply(0), Err(e) => er(e) };
        }
        // A mount whose reads look at the reader's pid only (/proc) skips building the credentials.
        if msg.tag == VFS_READ && self.lean_read.load(Relaxed) && self.owner_gate.load(Relaxed) == 0 {
            return self.read_arm(msg, &Cx { pid: caller, ..Cx::default() });
        }
        // stat/lstat: the walk takes credentials only when a directory or ACL needs them, so a path that every
        // caller may search is answered from the per-CPU path cache without building them.
        if (msg.tag == VFS_STAT || msg.tag == VFS_LSTAT) && self.owner_gate.load(SeqCst) == 0 && !host.watched() {
            let full = host.cstr(arg(msg, 0));
            let lc = LazyCred::new(host, caller);
            if let Some(r) = self.walk_fast(host, self.rl(full), msg.tag == VFS_STAT, &lc, None) {
                return match r {
                    Ok(n) => { host.write_stat(arg(msg, 1), self.shown(n.ino), &n.v.attr); reply(0) }
                    Err(r) => self.wr(host, r),
                };
            }
        }
        let c = host.cred(caller);
        if !crate::proto::open_file_io(msg.tag) && !self.lets_in(host, caller, &c) { return er(EACCES); }
        let cx = mkcx(caller, &c);
        if refused { return self.refused_ro(host, msg, &c, &cx); }
        let a = |n| arg(msg, n);
        if self.fs.trait_mutations() {
            if let Some(m) = self.mutate(host, msg, &c, &cx) { return m; }
        }
        match msg.tag {
            VFS_SETDIRECT => {
                match self.files.lock(a(0)).get_mut(a(0) as usize).and_then(|f| f.as_mut()) {
                    Some(f) => { if a(1) != 0 { f.flags |= 0o40000 } else { f.flags &= !0o40000 }; reply(0) }
                    None => er(EBADF),
                }
            }
            VFS_POLL => {
                // The VFS asks a remote filesystem (FUSE) for the readiness of open file a(0): (revents, edge seq).
                let Some((ino, _dir, fh, ..)) = self.file_info(a(0)) else { return er(EBADF) };
                let seq = self.fs.poll_seq(); // before the probe: a notify in between must read as newer than this answer
                // a(2): the events the caller waits for (Linux `poll_requested_events`); 0 = not known, all of them.
                let ev = match a(2) as u32 & 0x27c7 { 0 => 0x1 | 0x4 | 0x2 | 0x40 | 0x100, e => e } | 0x8 | 0x10;
                match self.fs.poll(Ino(ino), fh, ev) {
                    Ok(ev) => { let mut m = reply(ev as i64); m.data[8..16].copy_from_slice(&seq.to_le_bytes()); m }
                    Err(e) => er(e),
                }
            }
            VFS_IOCTL if self.fs.has_ioctl() => {
                let Some((ino, _dir, fh, ..)) = self.file_info(a(0)) else { return er(EBADF) };
                let mut arg = IoctlArg { data: Vec::new(), user: a(2), pid: caller };
                let r = self.fs.ioctl(Ino(ino), fh, a(1) as u32, &mut arg);
                self.drop_inode(ino);
                match r { Ok(r) => reply(r), Err(e) => er(e) }
            }
            VFS_STAT | VFS_LSTAT => {
                let full = host.cstr(a(0));
                match self.walk(host, self.rl(full), full, msg.tag == VFS_STAT, &c, &cx) {
                    Ok(n) => { host.write_stat(a(1), self.shown(n.ino), &n.v.attr); reply(0) }
                    Err(r) => self.wr(host, r),
                }
            }
            VFS_FSTAT => {
                let Some((ino, _, fh, ..)) = self.file_info(a(0)) else { return er(EBADF) };
                match self.iview_fh(host, ino, fh) {
                    Ok(v) => { host.write_stat(a(1), self.shown(ino), &v.attr); reply(0) }
                    Err(e) => er(e),
                }
            }
            VFS_OPEN => self.open(host, msg, &c, &cx),
            VFS_CLOSE => {
                let had = self.file(a(0)).is_some();
                if !had { return er(EBADF); }
                match self.close_flush(a(0)) { Ok(()) => reply(0), Err(e) => er(e) }
            }
            VFS_READ => self.read_arm(msg, &cx),
            VFS_LSEEK => {
                let slot = a(0) as usize;
                let (ino, dir, pos, fh) = match self.files.lock(slot as u64).get(slot).and_then(|f| f.as_ref()) {
                    Some(f) => (f.ino, f.dir, f.pos, f.fh), None => return er(EBADF),
                };
                let off = a(1);
                let np = match a(2) {
                    w @ (3 | 4) if !dir => {
                        let size = match self.iview(host, ino) { Ok(v) => v.attr.size, Err(e) => return er(e) };
                        if (off as i64) < 0 { return er(ENXIO); }
                        match self.fs.seek_data_hole(Ino(ino), fh, off, w as u32, size, &cx) { Ok(p) => p, Err(e) => return er(e) }
                    }
                    0 => off,
                    1 => pos.wrapping_add(off),
                    2 if !dir => match self.iview(host, ino) { Ok(v) => v.attr.size.wrapping_add(off), Err(e) => return er(e) },
                    _ => return er(EINVAL),
                };
                if (np as i64) < 0 { return er(EINVAL); } // before the start, or past the largest offset
                if let Some(Some(f)) = self.files.lock(slot as u64).get_mut(slot) { f.pos = np; }
                reply(np as i64)
            }
            VFS_GETDENTS64 => self.getdents(host, a(0) as usize, a(1), a(2) as usize),
            VFS_FSYNC => reply(0),
            VFS_READLINK => {
                let full = host.cstr(a(0));
                let again = self.again(0);
                loop {
                    let n = match self.walk(host, self.rl(full), full, false, &c, &cx) { Ok(n) => n, Err(r) => return self.wr(host, r) };
                    if n.v.attr.kind() != S_IFLNK { return er(EINVAL); }
                    if n.v.attr.attributes & ATTR_GATED != 0 { if let Err(e) = self.fs.gate(Ino(n.ino), Access::Readlink, &cx) { return er(e); } }
                    let mut t = Vec::new();
                    match self.link_target(&n, &mut t) {
                        // Replaced since the walk: what has the name now is read.
                        Err(e) if e == ESTALE && self.retry(&again) => self.drop_inode(n.ino),
                        Err(e) => return er(e),
                        Ok(()) => {
                            let k = t.len().min(a(2) as usize);
                            if !host.put(a(1), &t[..k]) { return er(Errno(14)); }
                            return reply(k as i64);
                        }
                    }
                }
            }
            VFS_STATFS => match self.fs.statfs() {
                Ok(s) => { host.write_statfs(a(1), &s); reply(0) }
                Err(e) => er(e),
            },
            VFS_ACCESS => {
                let full = host.cstr(a(0));
                // access()/faccessat() without AT_EACCESS (arg 2 == 0) uses the REAL ids for the whole walk.
                let (c, cx) = if a(2) != 0 { (c, cx) } else { let rc = host.real_cred(caller); let rx = mkcx(caller, &rc); (rc, rx) };
                let again = self.again(0);
                loop {
                    return match self.walk(host, self.rl(full), full, true, &c, &cx) {
                        Ok(n) => match self.access_node(&n, a(1) as u32 & 7, &c, &cx) {
                            Err(e) if e == ESTALE && self.retry(&again) => continue,
                            Err(e) => er(e),
                            Ok(()) => reply(0),
                        },
                        Err(r) => self.wr(host, r),
                    };
                }
            }
            VFS_FD_PATH => {
                let (ino, mut path) = match self.files.lock(a(0)).get(a(0) as usize).and_then(|f| f.as_ref()) {
                    Some(f) => (f.ino, f.path.clone()), None => return er(EBADF),
                };
                self.fix_path(&mut path);
                if let Ok(v) = self.iview(host, ino) { if v.attr.nlink == 0 && !path.ends_with(b" (deleted)") { path.extend_from_slice(b" (deleted)"); } }
                let k = path.len().min(a(2) as usize);
                if !host.put(a(1), &path[..k]) { return er(Errno(14)); }
                reply(k as i64)
            }
            VFS_GETXATTR | VFS_LGETXATTR | VFS_FGETXATTR | VFS_LISTXATTR | VFS_LLISTXATTR | VFS_FLISTXATTR =>
                self.xattr_read(host, msg, &c, &cx),
            _ => {
                if !is_mutating(msg.tag) { return self.legacy(msg, &cx); }
                // Before (so a concurrent lookup cannot cache the old state) and after (so nothing
                // cached while the mutation ran survives it).
                self.bump_ns_gen();
                let r = self.legacy(msg, &cx);
                self.bump_ns_gen();
                r
            }
        }
    }

    pub fn set_direct(&self, v: bool) { self.direct.store(v, Relaxed); crate::vfast::bump(); }
    pub fn is_direct(&self) -> bool { self.direct.load(Relaxed) }
    pub fn set_fastw(&self, v: bool) { self.fastw.store(v, Relaxed); crate::vfast::bump(); }
    pub fn is_fastw(&self) -> bool { self.fastw.load(Relaxed) }

    /// `pwrite(2)` of open file `fid` without the message round trip: the sequence of `m_write` (chattr gate, set-id kill, `append_write` or
    /// `write_file`, `drop_inode`) with an explicit position. `None` means "take the message path" (nothing observable happened):
    /// no trait mutations, an owner-gated mount, O_DSYNC/O_SYNC (the VFS fsyncs after the write), or the knob is off.
    pub fn pwrite_fid(&self, pid: u32, c: &xattr::Cred, fid: u64, src: *const u8, len: usize, pos: u64, append: bool, now_ns: u64) -> Option<isize> {
        if !self.is_fastw() || !self.fs.trait_mutations() || self.owner_gate.load(Relaxed) != 0 { return None; }
        if len == 0 { return Some(0); }
        let Some(_ch) = self.changing() else { return Some(EROFS.neg() as isize) };
        let Some((ino, dir, fh, _, flags)) = self.file_info(fid) else { return Some(EBADF.neg() as isize) };
        if dir { return Some(EISDIR.neg() as isize); }
        if !can_write(flags) { return Some(EBADF.neg() as isize); }
        if flags & 0o10000 != 0 { return None; }
        let cx = mkcx(pid, c);
        // `append` is the caller's decision (O_APPEND at the time of the call, or RWF_APPEND/NOAPPEND); only the chattr +a gate also honours
        // the open-time O_APPEND, as `m_write` does.
        let gate_append = append || flags & 0o2000 != 0;
        if let Err(e) = self.kill_priv_at_w(ino, c, &cx, now_ns, gate_append, pos) { return Some(e.neg() as isize); }
        let r = self.write_pieces(ino, fh, src, len, pos, append, flags & 0o40000 != 0, &cx).map(|x| x.0);
        self.drop_inode(ino);
        Some(match r { Ok(n) => n as isize, Err(e) => e.neg() as isize })
    }

    /// SEEK_SET (`cur` false) or SEEK_CUR of open file `fid`: the new position. `None` = take the message path (an unknown
    /// slot, an owner-gated mount, a negative result).
    pub fn seek_fid(&self, fid: u64, off: u64, cur: bool) -> Option<u64> {
        if self.owner_gate.load(Relaxed) != 0 { return None; }
        let mut g = self.files.lock(fid);
        let f = g.get_mut(fid as usize)?.as_mut()?;
        let np = if cur { f.pos.wrapping_add(off) } else { off };
        if (np as i64) < 0 { return None; }
        f.pos = np;
        Some(np)
    }

    /// `st_ino` of node `ino` (`SuperOps::stat_ino`).
    #[inline]
    pub fn shown(&self, ino: u64) -> u64 { if ino < INO_ALIAS { return ino; } self.aliases.store(true, Relaxed); self.fs.stat_ino(Ino(ino)) }

    /// The node number of open file `fid`: what identifies the file as long as it is known, also where `st_ino` changes
    /// (`SuperOps::stat_ino`). Locks go by it.
    pub fn node_of_file(&self, fid: u64) -> Option<u64> { self.file_info(fid).map(|f| f.0) }
    /// The node number behind host path `full` (the last link not followed), of which `stat` said `shown`. A copy-up in between
    /// changes only that.
    pub fn node_of_path(&self, host: &dyn Host, full: &[u8], shown: u64) -> u64 {
        if !self.aliases.load(Relaxed) { return shown; }
        match self.walk(host, self.rl(full), full, false, &xattr::Cred::ROOT, &Cx::root()) { Ok(n) if n.ino >= INO_ALIAS => n.ino, _ => shown }
    }

    /// Inode and attributes of open file `fid` when the inode view cache has them (what `iview` would answer); memory only.
    fn fstat_hit(&self, host: &dyn Host, fid: u64) -> Option<(u64, Attr)> {
        if self.owner_gate.load(Relaxed) != 0 { return None; }
        let (ino, ..) = self.file_info(fid)?;
        let ep = self.epoch();
        let b = self.ic[fnv(ino, b"") % IBUCKETS].lock_keyed(&IC);
        let e = b.v.iter().find(|e| e.ino == ino)?;
        if e.epoch != ep || !(e.expires == TTL_FOREVER || host.now_ns() < e.expires) { return None; }
        self.stats.bump(Stat::IHit);
        Some((ino, e.attr))
    }
    /// `fstat(2)` of open file `fid` without the message round trip (`handle(VFS_FSTAT)`); `None` = take the message path.
    pub fn fstat_fid(&self, host: &dyn Host, fid: u64, out: u64) -> Option<i64> {
        if !self.is_fastw() || self.owner_gate.load(Relaxed) != 0 { return None; }
        let (ino, _, fh, ..) = self.file_info(fid)?;
        Some(match self.iview_fh(host, ino, fh) {
            Ok(v) => { host.write_stat(out, self.shown(ino), &v.attr); 0 }
            Err(e) => e.neg(),
        })
    }
    /// See `direct_open`. Set once, before the mount is served.
    pub fn set_direct_open(&self, v: bool) { self.direct_open.store(v, Relaxed); crate::vfast::bump(); }

    /// The answer `v` to an open that was on its way when the mount ended: an error is not about the file (the file system of a mount
    /// that is gone says EIO to everything), so the path is looked up again.
    fn open_answer(&self, v: i64) -> i64 {
        if (-4095..0).contains(&v) && self.files.2.load(SeqCst) == DOWN { VFS_ESHUT as i64 } else { v }
    }

    /// `open(2)` of `full` without the message round trip (`Serve::handle`'s prologue): the common case only. `None`
    /// means "take the message path" (create, O_TMPFILE, canon mounts, owner gate, symlinks, `..`, chroot): nothing
    /// observable happened. `Some(v)` is the value `handle(VFS_OPEN)` would put in the reply (fid, `-errno`, device/FIFO code).
    pub fn open_direct(&self, host: &dyn Host, full: &[u8], flags: u64, pid: u32) -> Option<i64> {
        self.open_direct_node(host, full, flags, pid, &mut DevNode::default())
    }
    /// [`Serve::open_direct`], and into `dev` the node when the answer is a device code.
    pub fn open_direct_node(&self, host: &dyn Host, full: &[u8], flags: u64, pid: u32, dev: &mut DevNode) -> Option<i64> {
        self.open_direct_x(host, full, flags, pid, dev, &mut false)
    }
    /// [`Serve::open_direct`], and in `linked` if a link was followed: the file has another name then ([`Serve::real_name`]).
    pub fn open_direct_linked(&self, host: &dyn Host, full: &[u8], flags: u64, pid: u32, linked: &mut bool) -> Option<i64> {
        self.open_direct_x(host, full, flags, pid, &mut DevNode::default(), linked)
    }
    /// The name without links of open file `fid`, which `full` was opened as: with the same prefix. None: `full` has no link in
    /// it, or it leads to another file by now.
    pub fn real_name(&self, host: &dyn Host, full: &[u8], follow: bool, pid: u32, fid: u64) -> Option<Vec<u8>> {
        let (ino, name) = self.name_at(host, full, follow, pid)?;
        if self.file_info(fid)?.0 != ino { return None; }
        Some(name)
    }
    /// The inode at `full` and its name without links, with the same prefix. None: there is none, or `full` has no link in it.
    pub fn name_at(&self, host: &dyn Host, full: &[u8], follow: bool, pid: u32) -> Option<(u64, Vec<u8>)> {
        let (rel, lc) = (self.rl(full), LazyCred::new(host, pid));
        let mut canon = Vec::new();
        let node = match self.walk_fast(host, rel, follow, &lc, None) {
            Some(r) => {
                r.ok()?;
                if !lc.linked.get() { return None; }
                self.walk_fast(host, rel, follow, &lc, Some(&mut canon))?.ok()?
            }
            // (A caller with a root of its own, or a name with "..".)
            None => self.walk_for(host, rel, full, follow, lc.cred(), lc.cx(), None, Some(&mut canon), false).ok()?,
        };
        Some((node.ino, self.real_path(full, &canon)))
    }
    fn open_direct_x(&self, host: &dyn Host, full: &[u8], flags: u64, pid: u32, dev: &mut DevNode, linked: &mut bool) -> Option<i64> {
        if flags & O_CREAT != 0 || flags & (O_DIRECTORY | 0o20000000) == (O_DIRECTORY | 0o20000000)
            || self.owner_gate.load(SeqCst) != 0 || host.watched() { return None; }
        if self.canon.load(Relaxed) { return self.open_direct_canon(host, full, flags, pid); }
        let lc = LazyCred::new(host, pid);
        let node = match self.walk_fast(host, self.rl(full), flags & O_NOFOLLOW == 0, &lc, None)? {
            Ok(n) => n,
            Err(Wr::E(e)) => return Some(self.open_answer(e.neg())),
            Err(Wr::Redirect) => return None,
        };
        let v = self.open_answer(self.open_finish_v(host, node, full, flags, &lc, false, &[]));
        *dev = lc.node.get();
        *linked = lc.linked.get();
        // Generation mismatch (inode number reused since the lookup): nothing observable happened; the message path retries.
        if v == ESTALE.neg() { return None; }
        Some(v)
    }
    /// An open of a character device that needs nothing but the per-CPU path cache: a device everybody may open this way
    /// (mode bits, no ACL), below directories everybody may search (else the path is not in that cache). The same answer
    /// [`Serve::open_direct_node`] gives; `None`: ask there. Runs with a per-CPU flag held: no lock, no file-system call.
    pub fn open_dev_peek(&self, host: &dyn Host, full: &[u8], flags: u64) -> Option<(i64, DevNode)> {
        if flags & (O_CREAT | O_PATH | O_DIRECTORY) != 0 || PCACHE.load(Relaxed) != 1 || self.owner_gate.load(SeqCst) != 0
            || !self.is_direct() || self.canon.load(Relaxed) || self.nodev.load(Relaxed) || host.jailed() || host.exec_open() || host.watched() { return None; }
        let rel = self.rl(full);
        if rel.is_empty() || rel.len() > LC_NAME || rel.last() == Some(&b'/') { return None; }
        let n = self.lc_get(PC_KEY, rel)?;
        let a = &n.v.attr;
        if n.ino == PC_NEG || a.kind() != S_IFCHR || a.rdev as u32 == 0 { return None; }
        let want = match flags & O_ACCMODE { 0 => xattr::MAY_READ, 1 => xattr::MAY_WRITE, 2 => xattr::MAY_READ | xattr::MAY_WRITE, _ => return None };
        if n.v.acl.is_some() || want & !perm_all(a.mode) != 0 { return None; }
        Some((-(DEVNODE_BASE + (a.rdev & 0xFFFF_FFFF) as i64), DevNode { ino: n.ino, gen: a.gen }))
    }
    /// The key an open for reading with `flags` is remembered under, taken before its walk. `None`: such an open is not remembered,
    /// or something looks at every walk of this caller.
    fn dir_memo_key(&self, host: &dyn Host, full: &[u8], flags: u64) -> Option<(u64, u64)> {
        // O_NONBLOCK, O_LARGEFILE (both numbers), O_CLOEXEC change nothing here.
        const PLAIN: u64 = O_DIRECTORY | O_NOFOLLOW | 0o4000 | 0o100000 | 0o400000 | 0o2000000;
        if flags & !PLAIN != 0 || !self.canon.load(Relaxed) || !self.direct_open.load(Relaxed) || self.walk_memo_ns.load(Relaxed) == 0
            || self.noperm || self.owner_gate.load(SeqCst) != 0 || host.watched() || host.jailed() || host.strict_links() || host.links_checked()
            || host.links_used(full) != 0 || host.exec_open() { return None; }
        self.fs.dir_key()
    }
    fn dir_slot(&self, pid: u32, rel: &[u8]) -> &Mutex<Option<Arc<DirMemo>>> { &self.dir_memo[fnv(pid as u64, rel) % DIR_MEMOS] }
    /// Remember that `pid` opened `ino`, a directory or a regular file, as `rel`, whose real name is `canon`.
    fn dir_memo_put(&self, key: (u64, u64), cx: &Cx, rel: &[u8], follow: bool, ino: u64, dir: bool, full: &[u8], canon: &[u8]) {
        // A link may only be the first name (`self`): then every directory of the walk is the root or above `ino`.
        let last = if rel == canon { rel } else {
            let (Some(a), Some(b)) = (below(rel), below(canon)) else { return };
            let last = &rel[rel.len() - a..];
            if last != &canon[canon.len() - b..] && (last[1..].contains(&b'/') || !canon.ends_with(last)) { return; }
            last
        };
        if last.windows(2).any(|w| w == b"//" || w == b"/.") || last.len() < 2 || last.ends_with(b"/") || !self.fs.dir_lasting(Ino(ino)) { return; }
        let copy = |s: &[u8]| -> Option<Vec<u8>> { let mut v = Vec::new(); v.try_reserve_exact(s.len()).ok()?; v.extend_from_slice(s); Some(v) };
        let Some(rel_) = copy(rel) else { return };
        let Ok(e) = crate::room::arc(DirMemo { key, pid: cx.pid, follow, rel: rel_, ino, dir, path: self.real_path(full, canon), cx: *cx }) else { return };
        let old = self.dir_slot(cx.pid, rel).lock().replace(e);
        drop(old);
    }
    /// Open the directory or file `full` again as before: no walk, its gate asked anew. `None`: nothing is remembered.
    /// What is remembered came to this mount by the same name, so while the routing is unchanged the caller need not ask for the mount.
    /// With the answer comes what was remembered: it has the name without links.
    pub fn open_dir_memo(&self, host: &dyn Host, full: &[u8], flags: u64, pid: u32) -> Option<(i64, Arc<DirMemo>)> {
        let rel = self.rl(full);
        let e = self.dir_slot(pid, rel).lock().as_ref().filter(|e| e.pid == pid && e.follow == (flags & O_NOFOLLOW == 0) && e.rel == rel)?.clone();
        if self.dir_memo_key(host, full, flags)? != e.key { return None; }
        if !e.dir && flags & O_DIRECTORY != 0 { return None; }
        let mut path = Vec::new();
        path.try_reserve_exact(e.path.len()).ok()?;
        path.extend_from_slice(&e.path);
        let opened = if e.dir { self.fs.open_dir_known(Ino(e.ino), e.key.0, flags as u32, &e.cx)?.map(|_| (Fh(0), OpenFlags::default())) }
            else { self.fs.open(Ino(e.ino), flags as u32, &e.cx) };
        let (fh, ofl) = match opened {
            Err(ESTALE) => return None,
            Err(x) => return Some((self.open_answer(erv(x)), e)),
            Ok(o) => o,
        };
        let f = OFile { ino: e.ino, dir: e.dir, pos: 0, path, fh, flags, oflags: ofl.0, sbseq: self.maps.sb.sample(), wbseq: self.wb_sample(e.ino), by: By::new(&e.cx), share: None, listed: false, held: None };
        Some((self.open_answer(match self.add_file(f) { Ok(slot) => rv(slot as i64), Err(x) => { if !e.dir { self.fs.release(Ino(e.ino), fh); } erv(x) } }), e))
    }
    /// `open_direct` on a canonical-path mount: only a hit of the remembered walk (`walk_memo`) is answered here, exactly as
    /// `open_x` would after it; a miss, a truncating open and an `ESTALE` (the caller maps it) take the message path, with
    /// nothing observable done.
    fn open_direct_canon(&self, host: &dyn Host, full: &[u8], flags: u64, pid: u32) -> Option<i64> {
        if !self.direct_open.load(Relaxed) || self.walk_memo_ns.load(Relaxed) == 0 || flags & O_TRUNC != 0 { return None; }
        if let Some((v, _)) = self.open_dir_memo(host, full, flags, pid) { return Some(v); }
        let rl = self.rl(full);
        let follow = flags & O_NOFOLLOW == 0;
        // A path that was never remembered for this caller (a symlink in it needs the general walk) pays no credential build.
        if !self.walk_memo.lock().iter().any(|e| e.pid == pid && e.follow == follow && e.rel == rl) { return None; }
        let lc = LazyCred::new(host, pid);
        let mut canon_path: Vec<u8> = Vec::new();
        let mut key = None;
        let node = self.memo_get(host, rl, follow, lc.cred(), pid, &mut canon_path, Some(&mut key))?;
        // Another name than the caller's: the remembered walk followed a link.
        if host.links_checked() && canon_path.strip_prefix(b"/").unwrap_or(&canon_path) != rl.strip_prefix(b"/").unwrap_or(rl) { return None; }
        // The second open of a process's directory or file by number soon after the first, and nothing changed since: the next ones need no walk memory.
        // Once for each walk, and not the first open, so a program that opens a path of every process once leaves the slots alone.
        let (ino, dir, file) = (node.ino, node.v.attr.is_dir(), node.v.attr.kind() == S_IFREG);
        let key = key.filter(|k| (dir || file) && by_number(rl) && canon_path == rl && self.dir_memo_key(host, full, flags) == Some(*k));
        let v = self.open_answer(self.open_finish_v(host, node, full, flags, &lc, true, &canon_path));
        if v == ESTALE.neg() { return None; }
        if let (Some(k), true) = (key, v >= 0) { self.dir_memo_put(k, lc.cx(), rl, follow, ino, dir, full, &canon_path); }
        Some(v)
    }
    /// `stat`/`lstat` of `full` (the host path) straight into the kernel buffer `out`, as `handle` would answer a
    /// `VFS_STAT`/`VFS_LSTAT` message from the per-CPU path cache: no `Message`, no path re-read. `None`: not
    /// answerable here (owner gate, cache miss, link redirect), the caller takes the message path.
    pub fn stat_direct(&self, host: &dyn Host, full: &[u8], follow: bool, caller: u32, out: u64) -> Option<i64> {
        if self.owner_gate.load(SeqCst) != 0 || host.watched() { return None; }
        let lc = LazyCred::new(host, caller);
        match self.walk_fast(host, self.rl(full), follow, &lc, None)? {
            Ok(n) => { host.write_stat(out, self.shown(n.ino), &n.v.attr); Some(0) }
            Err(Wr::E(e)) => Some(e.neg()),
            Err(Wr::Redirect) => None,
        }
    }
    /// `self.rl(full)`: the volume-relative part of the mount-prefixed host path `full`.
    pub fn rel_of<'a>(&self, full: &'a [u8]) -> &'a [u8] { self.rl(full) }
    /// What `stat_direct` answers from the per-CPU path cache alone (`vfast` hit): the cached node into `out`, a cached
    /// negative as `-ENOENT`, `None` on a miss or any condition `walk_fast` would not answer from the cache.
    pub fn stat_peek(&self, host: &dyn Host, rel: &[u8], out: u64) -> Option<i64> {
        if PCACHE.load(Relaxed) != 1 || self.owner_gate.load(SeqCst) != 0 || !self.is_direct() || host.jailed() || host.watched() { return None; }
        if rel.is_empty() || rel.len() > LC_NAME || (rel.len() > 1 && rel.last() == Some(&b'/')) { return None; }
        let Some(n) = self.lc_get(PC_KEY, rel) else { crate::vfast::PEEK_NOPC.fetch_add(1, Relaxed); return None; };
        if n.ino == PC_NEG { return Some(ENOENT.neg()); }
        host.write_stat(out, self.shown(n.ino), &n.v.attr);
        Some(0)
    }
    /// `close(2)` of open file `fid` (no credentials needed).
    pub fn close_direct(&self, fid: u64) -> i64 {
        // `close_flush` with its existence test in the same lock round (an unknown slot is EBADF here, Ok there).
        let Some(f) = self.files.remove(fid) else { return EBADF.neg() };
        let r = if f.dir { Ok(()) } else { self.fs.flush(Ino(f.ino), f.fh) };
        self.end_file(f.ino, f.fh, f.share.as_deref());
        release_hook(self.port.load(Relaxed));
        match r { Ok(()) => 0, Err(e) => e.neg() }
    }

    /// The flush of a close(2) that is not the last one of open file `fid`: 0 or a negative errno.
    pub fn flush_fid(&self, fid: u64) -> i64 {
        match self.file_info(fid) {
            Some((ino, false, fh, ..)) => match self.fs.flush(Ino(ino), fh) { Ok(()) => 0, Err(e) => e.neg() },
            _ => 0,
        }
    }

    fn legacy(&self, msg: &Message, cx: &Cx) -> Message {
        #[cfg(feature = "kernel")]
        if let Some(m) = self.fs.legacy(msg, cx) { return m; }
        let _ = (msg, cx);
        er(EINVAL)
    }

    fn open(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx) -> Message {
        let m = self.open_x(host, msg, host.cstr(arg(msg, 0)), c, cx, 8);
        let v = arg(&m, 0) as i64;
        let a = self.open_answer(v);
        if a == v { m } else { reply(a) }
    }

    /// `open(2)` of `full`. `budget`: dangling-symlink hops / EEXIST retries still allowed.
    fn open_x(&self, host: &dyn Host, msg: &Message, full: &[u8], c: &xattr::Cred, cx: &Cx, budget: u32) -> Message {
        let a = |n| arg(msg, n);
        let flags = a(1);
        // O_TMPFILE (__O_TMPFILE | O_DIRECTORY): an unnamed regular file in the directory `full`.
        if flags & (O_DIRECTORY | 0o20000000) == (O_DIRECTORY | 0o20000000) {
            if a(3) & OPEN_ASK != 0 {
                let mut canon = Vec::new();
                let d = match self.walk_for(host, self.rl(full), full, true, c, cx, None, Some(&mut canon), true) { Ok(d) => d, Err(w) => return self.wr(host, w) };
                if let Err(w) = self.tmpfile_may(&d, flags, c) { return self.wr(host, w); }
                let r = host.may_open(&self.real_path(full, &canon), true);
                if r != 0 { return reply(r); }
            }
            return self.open_tmpfile(host, msg, full, c, cx);
        }
        let ro = self.is_ro();
        // O_CREAT|O_EXCL never follows a final symlink (dangling or not): the name exists => EEXIST.
        let follow = flags & O_NOFOLLOW == 0 && flags & (O_CREAT | O_EXCL) != (O_CREAT | O_EXCL);
        let mut canon_path: Vec<u8> = Vec::new();
        let want_canon = a(3) != 0 || self.canon.load(core::sync::atomic::Ordering::Relaxed);
        let known = if a(3) & OPEN_ASK == 0 { self.dir_memo_key(host, full, flags) } else { None };
        let walked = self.walk_open(host, full, follow, flags, c, cx, want_canon.then_some(&mut canon_path));
        let node = match walked {
            Ok(n) => n,
            Err(Wr::E(e)) if e == ENOENT && flags & O_CREAT != 0 => {
                // A missing intermediate directory is ENOENT whatever the mount; only a missing
                // final name on a read-only volume is EROFS.
                if !ro && self.fs.trait_mutations() { return self.open_create(host, msg, full, c, cx, budget); }
                // O_CREAT through a dangling symlink creates its target.
                if follow && budget > 0 {
                    let again = self.again(0);
                    if let Ok(l) = self.walk(host, self.rl(full), full, false, c, cx) {
                        if l.v.attr.kind() == S_IFLNK {
                            let mut t = Vec::new();
                            // It appeared after the caller's links were resolved.
                            if host.strict_links() { return er(Errno(4100)); }
                            match self.link_target(&l, &mut t) {
                                Err(e) if e == ESTALE && self.retry(&again) => return self.open_x(host, msg, full, c, cx, budget - 1),
                                Err(e) => return er(e),
                                Ok(()) => {}
                            }
                            if t.first() == Some(&b'/') {
                                host.redirect_after(&normalize(full), &t, host.links_used(full) + 1);
                                return reply(LINK_REDIRECT_ERR);
                            }
                            let mut nf: Vec<u8> = match full.iter().rposition(|&x| x == b'/') { Some(i) => full[..i].to_vec(), None => Vec::new() };
                            nf.push(b'/');
                            nf.extend_from_slice(&t);
                            return self.open_x(host, msg, &nf, c, cx, budget - 1);
                        }
                    }
                }
                if ro {
                    let t: &[u8] = { let mut t = full; while t.len() > 1 && t.last() == Some(&b'/') { t = &t[..t.len() - 1]; } t };
                    let parent = match t.iter().rposition(|&x| x == b'/') { Some(0) | None => &t[..t.len().min(1)], Some(i) => &t[..i] };
                    return match self.walk(host, self.rl(parent), parent, true, c, cx) {
                        Ok(_) => er(EROFS),
                        Err(r) => self.wr(host, r),
                    };
                }
                return er(ENOENT);
            }
            Err(r) => return self.wr(host, r),
        };
        if flags & O_CREAT != 0 && flags & O_EXCL != 0 { return er(EEXIST); }
        let lc = LazyCred::built(host, cx.pid, c, cx);
        lc.ask.set(a(3) & OPEN_ASK != 0 && flags & O_PATH == 0);
        let (ino, dir, rel) = (node.ino, node.v.attr.is_dir(), self.rl(full));
        let known = known.filter(|_| dir || node.v.attr.kind() == S_IFREG);
        let m = self.open_finish(host, msg, node, full, flags, &lc, want_canon, &canon_path, budget);
        if let Some(key) = known { if arg(&m, 0) as i64 >= 0 && (canon_path != rel || dir && below(rel).is_some()) { self.dir_memo_put(key, cx, rel, follow, ino, dir, full, &canon_path); } }
        m
    }

    /// The device node an open of `full` finds: its reply code (`DEVNODE_BASE`), the host path it really has, all links
    /// resolved, and the inode, from one walk. None: something else is there, or the caller may not open it.
    pub fn device_at(&self, host: &dyn Host, full: &[u8], flags: u64, pid: u32) -> Option<(i64, Vec<u8>, DevNode)> {
        let lc = LazyCred::new(host, pid);
        let mut at: Vec<u8> = Vec::new();
        let node = self.walk_for(host, self.rl(full), full, flags & O_NOFOLLOW == 0, lc.cred(), lc.cx(), None, Some(&mut at), true).ok()?;
        if !matches!(node.v.attr.kind(), S_IFCHR | S_IFBLK) || flags & O_PATH != 0 { return None; }
        let code = self.open_finish_v(host, node, full, flags, &lc, false, &[]);
        if code > -DEVNODE_BASE { return None; }
        let pfx = self.prefix_of(full);
        let mut p = Vec::new();
        p.try_reserve_exact(pfx.len() + at.len()).ok()?;
        p.extend_from_slice(if pfx == b"/" { b"" } else { pfx });
        p.extend_from_slice(&at);
        Some((code, p, lc.node.get()))
    }

    /// The part of `open(2)` after the walk, shared by `open_x` and `open_direct`.
    fn open_finish(&self, host: &dyn Host, msg: &Message, node: Node, full: &[u8], flags: u64, lc: &LazyCred, want_canon: bool, canon_path: &[u8], budget: u32) -> Message {
        let mut ino = node.ino;
        let mut r = self.open_finish_v(host, node, full, flags, lc, want_canon, canon_path);
        let rep = |r: i64| { let mut m = reply(r); if r <= -DEVNODE_BASE && r > -FIFO_BASE { lc.node.get().put(&mut m); } m };
        // The inode number was freed and reused between the lookup and the open (generation mismatch): drop the
        // stale cached view and look the name up again (Linux LOOKUP_REVAL).
        // (One try is free: the walk before the first open is not covered by `again`.)
        let again = self.again(1);
        while r == ESTALE.neg() && self.retry(&again) {
            self.drop_inode(ino);
            let follow = flags & O_NOFOLLOW == 0 && flags & (O_CREAT | O_EXCL) != (O_CREAT | O_EXCL);
            let cred = lc.cred();
            let mut fresh: Vec<u8> = Vec::new();
            let walked = self.walk_open(host, full, follow, flags, cred, lc.cx(), want_canon.then_some(&mut fresh));
            match walked {
                Ok(n) => { ino = n.ino; r = self.open_finish_v(host, n, full, flags, lc, want_canon, &fresh); }
                // The name vanished with the old inode: an O_CREAT open creates it (Linux does).
                Err(Wr::E(e)) if e == ENOENT && flags & O_CREAT != 0 && !self.is_ro() && self.fs.trait_mutations() =>
                    return self.open_create(host, msg, full, cred, lc.cx(), budget),
                Err(r) => return self.wr(host, r),
            }
        }
        rep(r)
    }

    /// The host path of what `full` led to, which is `canon` in the volume (empty: not known, so `full`).
    fn real_path(&self, full: &[u8], canon: &[u8]) -> Vec<u8> {
        if canon.is_empty() { return full.to_vec(); } // bounded: PATH_MAX
        let mut p = self.above(full); // bounded: PATH_MAX
        if canon != b"/" || p.is_empty() { p.extend_from_slice(canon); }
        p
    }

    fn open_finish_v(&self, host: &dyn Host, node: Node, full: &[u8], flags: u64, lc: &LazyCred, want_canon: bool, canon_path: &[u8]) -> i64 {
        let acc = flags & O_ACCMODE;
        let kind = node.v.attr.kind();
        let dir = kind == S_IFDIR;
        let exec_open = host.exec_open();
        if exec_open && kind != S_IFREG { return erv(EACCES); }
        match kind {
            S_IFREG | S_IFDIR => {}
            // O_PATH names any kind (crun opens the device nodes it just made with it); no permission check.
            _ if flags & O_PATH != 0 => {}
            S_IFLNK => return erv(if flags & O_DIRECTORY != 0 { ENOTDIR } else { ELOOP }),
            // An O_PATH open is a path handle for any type (never an end of the FIFO / the device).
            S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK if flags & O_PATH != 0 => {}
            // Device nodes and FIFOs: the VFS owns the object (same reply encodings as f2fs). Without permission checks of ours
            // (FUSE without default_permissions) every caller gets it and the daemon is not asked, as on Linux; `nodev` is
            // what protects the devices (fusermount sets it on every user's mount).
            S_IFCHR | S_IFBLK | S_IFIFO if flags & O_PATH == 0 => {
                let mut want = 0u8;
                if acc != 1 { want |= xattr::MAY_READ; }
                if acc != 0 || flags & O_TRUNC != 0 { want |= xattr::MAY_WRITE; }
                if !self.mayl(lc, &node.v, want) { return erv(EACCES); }
                // The filesystem never sees this open, so one that checks permissions itself is asked here.
                if self.noperm && node.v.attr.attributes & ATTR_GATED != 0 {
                    if let Err(e) = self.fs.remote_access(Ino(node.ino), want as u32, lc.cx()) { return erv(e); }
                }
                if flags & O_NOATIME != 0 && !owns(lc.cred(), &node.v) { return erv(EPERM); }
                if lc.ask.get() { let r = host.may_open(&self.real_path(full, canon_path), false); if r != 0 { return r; } }
                if kind == S_IFIFO {
                    let id = if node.ino < 0x8000_0000 { node.ino as u32 } else {
                        let port = self.port.load(Relaxed);
                        match self.fifo_ids.lock().id(host, port, node.ino, node.v.attr.gen as u64) { Some(i) => i, None => return erv(ENXIO) }
                    };
                    return rv(-(FIFO_BASE + (((node.v.attr.gen & 0xff_ffff) as i64) << 32 | id as i64)));
                }
                let rd = node.v.attr.rdev;
                if kind == S_IFCHR && rd as u32 == 0 { return erv(ENXIO); } // whiteout
                lc.node.set(DevNode { ino: node.ino, gen: node.v.attr.gen });
                return rv(-(DEVNODE_BASE + (((kind == S_IFBLK) as i64) << 32 | (rd & 0xFFFF_FFFF) as i64)));
            }
            _ => return erv(ENXIO),
        }
        // Linux may_open: a directory opened for writing (O_TRUNC counts) or with O_CREAT is EISDIR.
        if dir && (acc != 0 || flags & (O_TRUNC | O_CREAT) != 0) { return erv(EISDIR); }
        if !dir && flags & O_DIRECTORY != 0 { return erv(ENOTDIR); }
        let mut _ch = if acc != 0 || flags & O_TRUNC != 0 { match self.changing() { Some(c) => Some(c), None => return erv(EROFS) } } else { None };
        // (Mode 3 needs both permissions, and allows neither read nor write: Linux `ACC_MODE`, `OPEN_FMODE`.)
        // O_TRUNC changes the file whatever the mode, so it needs write permission too; asked before the filesystem's open,
        // which may truncate or copy the file by itself.
        let mut want = 0u8;
        if acc != 1 { want |= xattr::MAY_READ; }
        if acc != 0 || flags & O_TRUNC != 0 { want |= xattr::MAY_WRITE; }
        if exec_open { want = if acc == 0 { xattr::MAY_EXEC } else { return erv(EACCES) }; }
        if flags & O_PATH != 0 && kind != S_IFREG && kind != S_IFDIR { want = 0; }
        // A gate that decides write opens itself (/proc/sys) replaces the owner/mode check of the write bit; it runs in `open` below.
        let chk = if node.v.attr.attributes & ATTR_GATE_WR != 0 { want & !xattr::MAY_WRITE } else { want };
        let chk = if node.v.attr.attributes & ATTR_GATE_ALL != 0 { chk & xattr::MAY_WRITE } else { chk };
        if !self.mayl(lc, &node.v, chk) { return erv(EACCES); }
        if flags & (O_NOATIME | O_PATH) == O_NOATIME && !owns(lc.cred(), &node.v) { return erv(EPERM); }
        if exec_open && !self.mayl(lc, &node.v, xattr::MAY_READ) { host.exec_unreadable(); }
        // A running program is not written to (Linux get_write_access), and not truncated: before the open does it.
        if !dir && (acc != 0 || flags & O_TRUNC != 0) && flags & O_PATH == 0
            && crate::textbusy::busy(self.text_key_of(node.ino, node.v.attr.gen)) { return erv(Errno(26)); }
        if lc.ask.get() {
            // The answer may take long: the change is not counted meanwhile.
            let counted = _ch.take().is_some();
            let r = host.may_open(&self.real_path(full, canon_path), dir);
            if r != 0 { return r; }
            if counted {
                _ch = self.changing();
                if _ch.is_none() { return erv(EROFS); }
                if !dir && crate::textbusy::busy(self.text_key_of(node.ino, node.v.attr.gen)) { return erv(Errno(26)); }
            }
            // The number may belong to another directory now. (The open of a file compares the generation itself.)
            if dir && !self.iview(host, node.ino).is_ok_and(|v| v.gen == node.v.attr.gen && v.attr.is_dir()) { return erv(ESTALE); }
        }
        let trunc = !dir && flags & O_TRUNC != 0 && self.fs.trait_mutations();
        self.fs.open_window();
        let fast = if dir { self.fs.open_dir_fast(Ino(node.ino)) } else {
            match self.fs.open_plain(Ino(node.ino), flags as u32, node.v.attr.gen) { Some(Ok(x)) => Some(x), Some(Err(e)) => return erv(e), None => None }
        };
        let (fh, ofl) = match fast {
            Some(x) => x,
            None => match self.fs.open_gen(Ino(node.ino), flags as u32, Some(node.v.attr.gen), lc.cx()) { Ok(x) => x, Err(e) => return erv(e) },
        };
        // The copy-up of a hard link made it another file, with a link count of its own.
        if node.ino >= INO_ALIAS && (acc != 0 || trunc) { self.drop_inode(node.ino); }
        // Truncating drops set-id bits (like any write) before the data goes. After the open: its generation check
        // (ESTALE) must come before anything touches the inode, or a reused nid's new owner would be modified.
        if trunc { if let Err(e) = self.kill_priv(host, node.ino, lc.cred(), lc.cx()) { self.fs.release(Ino(node.ino), fh); return erv(e); } }
        if trunc {
            if self.fs.atomic_trunc() { self.drop_inode(node.ino); }
            else {
                let sa = SetAttr { mask: sa::SIZE, size: 0, ..SetAttr::default() };
                let r = self.fs.setattr(Ino(node.ino), &sa, lc.cx());
                self.drop_inode(node.ino);
                if let Err(e) = r { self.fs.release(Ino(node.ino), fh); return erv(e); }
            }
        }
        let opath = if want_canon { self.real_path(full, canon_path) } else { full.to_vec() };
        let f = OFile { ino: node.ino, dir, pos: 0, path: opath, fh, flags, oflags: ofl.0, sbseq: self.maps.sb.sample(), wbseq: self.wb_sample(node.ino), by: By::new(lc.cx()), share: None, listed: false, held: None };
        match self.add_file(f) {
            Ok(slot) => rv(slot as i64),
            Err(e) => { self.fs.release(Ino(node.ino), fh); erv(e) }
        }
    }

    /// Enter `f` into the open-file table.
    fn add_file(&self, f: OFile) -> Result<usize, Errno> {
        self.files.insert(f)
    }

    fn getdents(&self, host: &dyn Host, slot: usize, buf: u64, count: usize) -> Message { reply(self.getdents_v(host, slot, buf, count)) }

    /// `getdents64` of open file `slot` without the message (`direct_open` mounts, the VFS calls it for a directory fd). `None`
    /// for `ESTALE`, which the mount's handler maps: nothing observable happened (the position moves only on success).
    pub fn getdents_direct(&self, host: &dyn Host, slot: usize, buf: u64, count: usize) -> Option<i64> {
        if !self.direct_open.load(Relaxed) || self.owner_gate.load(SeqCst) != 0 { return None; }
        let v = self.getdents_v(host, slot, buf, count);
        if v == ESTALE.neg() { None } else { Some(v) }
    }
    /// What an open directory says from the listing it holds; `None`: it has none that is good for this read. No file-system call, and
    /// no user memory: the entries are for [`Serve::give_held`]. The position is behind them already.
    fn held_peek(&self, slot: usize, count: usize) -> Option<Option<Arc<crate::synth::Held>>> {
        if !self.lists_held.load(Relaxed) { return None; }
        let mut g = self.files.lock(slot as u64);
        let f = g.get_mut(slot)?.as_mut()?;
        let h = f.held.as_ref().filter(|h| h.holds())?;
        let (recs, last) = h.recs();
        if f.pos == last { return Some(None); }
        if f.pos != 0 || recs.len() > count { return None; }
        f.pos = last;
        Some(Some(h.clone()))
    }
    /// Copies what [`Serve::held_peek`] found. `undo` is called when the reader has no memory there.
    fn give_held(host: &dyn Host, buf: u64, h: Option<Arc<crate::synth::Held>>, undo: impl FnOnce(&Arc<crate::synth::Held>)) -> i64 {
        let Some(h) = h else { return 0 };
        let recs = h.recs().0;
        if host.put(buf, recs) { return recs.len() as i64; }
        undo(&h);
        erv(Errno(14))
    }
    /// The entries of `h` did not reach the reader: back to the start, unless somebody moved the position or the slot is another file's.
    fn held_undo(&self, slot: usize, h: &Arc<crate::synth::Held>) {
        if let Some(Some(f)) = self.files.lock(slot as u64).get_mut(slot) {
            if f.pos == h.recs().1 && f.held.as_ref().map_or(false, |x| Arc::ptr_eq(x, h)) { f.pos = 0; }
        }
    }

    fn getdents_v(&self, host: &dyn Host, slot: usize, buf: u64, count: usize) -> i64 {
        if let Some(h) = self.held_peek(slot, count) { return Self::give_held(host, buf, h, |h| self.held_undo(slot, h)); }
        let mut over = None;
        let (ino, dir, pos, relist) = match self.files.lock(slot as u64).get_mut(slot).and_then(|f| f.as_mut()) {
            Some(f) => {
                if f.held.as_ref().map_or(false, |h| !h.holds()) { over = f.held.take(); }
                (f.ino, f.dir, f.pos, f.listed && f.pos == 0)
            }
            None => return erv(EBADF),
        };
        drop(over);
        if !dir { return erv(ENOTDIR); }
        // `out` goes to the reader at the end, behind the `done` bytes that are there already.
        struct Sink<'a> { host: &'a dyn Host, buf: u64, done: usize, out: Vec<u8>, cap: usize, next: u64, refused: bool, nomem: bool, bad: bool, fault: bool, relist: bool, held: Option<crate::synth::Held> }
        impl DirSink for Sink<'_> {
            fn relist(&self) -> bool { self.relist }
            fn keep(&mut self, h: crate::synth::Held) { if !self.fault && self.out.is_empty() && self.done == h.recs().0.len() { self.held = Some(h); } }
            // the smallest record (1-byte name) is 24 bytes
            fn room(&self) -> usize { self.cap.saturating_sub(self.done + self.out.len()) / 24 }
            // (ready records come from the kernel's own file systems, whose names need no check)
            fn blob(&mut self, recs: &[u8], last: u64) -> bool {
                if self.done + self.out.len() + recs.len() > self.cap { return false; }
                // With nothing before them they need no copy of their own. (The file systems call this without a lock.)
                if self.out.is_empty() {
                    if self.host.put(self.buf + self.done as u64, recs) { self.done += recs.len(); self.next = last; } else { self.fault = true; }
                    return true;
                }
                if self.out.try_reserve_exact(recs.len()).is_err() { self.nomem = true; return false; }
                self.out.extend_from_slice(recs); self.next = last; true
            }
            fn push(&mut self, name: &[u8], ino: Ino, kind: DirKind, next: u64, _p: Option<Entry>) -> bool {
                // Linux verify_dirent_name: what the medium calls a name is not one. The list ends before it.
                if name.is_empty() || name.contains(&b'/') { self.bad = true; return false; }
                let reclen = (19 + name.len() + 1 + 7) & !7;
                if self.done + self.out.len() + reclen > self.cap { self.refused = true; return false; }
                // The first page at once; past it the listing ends early without memory and the reader comes back for the rest.
                let more = if self.out.capacity() == 0 { self.cap.min(4096) } else { reclen };
                if self.out.try_reserve(more).is_err() { self.nomem = true; return false; }
                let s = self.out.len();
                self.out.resize(s + reclen, 0);
                self.out[s..s + 8].copy_from_slice(&ino.0.to_le_bytes());
                self.out[s + 8..s + 16].copy_from_slice(&next.to_le_bytes());
                self.out[s + 16..s + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
                self.out[s + 18] = kind as u8;
                self.out[s + 19..s + 19 + name.len()].copy_from_slice(name);
                self.next = next;
                true
            }
        }
        let mut sink = Sink { host, buf, done: 0, out: Vec::new(), cap: count, next: pos, refused: false, nomem: false, bad: false, fault: false, relist, held: None };
        if let Err(e) = self.fs.readdir(Ino(ino), pos, false, &mut sink) { return erv(e); }
        let len = sink.done + sink.out.len();
        if sink.fault { return erv(Errno(14)); }
        if len == 0 && sink.nomem { return erv(ENOMEM); }
        if len == 0 && sink.bad { return erv(EIO); }
        if len == 0 && sink.refused { return erv(EINVAL); }
        if !sink.out.is_empty() && !host.put(buf + sink.done as u64, &sink.out) { return erv(Errno(14)); }
        // Without memory to hold it there is only no shortcut.
        let mut held = sink.held.take().and_then(|h| crate::room::arc(h).ok());
        if let Some(Some(f)) = self.files.lock(slot as u64).get_mut(slot) {
            f.pos = sink.next;
            f.listed |= pos == 0;
            // (The slot may be another file's by now.)
            if held.is_some() && f.dir && f.ino == ino { core::mem::swap(&mut f.held, &mut held); self.lists_held.store(true, Relaxed); }
        }
        len as i64
    }

    fn xattr_read(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx) -> Message {
        let again = self.again(0);
        loop {
            let m = self.xattr_read_once(host, msg, c, cx);
            if !is_stale(&m) || matches!(msg.tag, VFS_FGETXATTR | VFS_FLISTXATTR) || !self.retry(&again) { return m; }
        }
    }
    fn xattr_read_once(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx) -> Message {
        let a = |n| arg(msg, n);
        let fform = matches!(msg.tag, VFS_FGETXATTR | VFS_FLISTXATTR);
        let follow = matches!(msg.tag, VFS_GETXATTR | VFS_LISTXATTR);
        let node = if fform {
            let Some((ino, _)) = self.file(a(0)) else { return er(EBADF) };
            match self.iview(host, ino) { Ok(v) => Node { ino, v }, Err(e) => return er(e) }
        } else {
            let full = host.cstr(a(0));
            match self.walk(host, self.rl(full), full, follow, c, cx) { Ok(n) => n, Err(r) => return self.wr(host, r) }
        };
        let meta = xattr::FileMeta { mode: node.v.attr.mode as u16, uid: node.v.attr.uid, gid: node.v.attr.gid };
        match msg.tag {
            VFS_GETXATTR | VFS_LGETXATTR | VFS_FGETXATTR => {
                let want = host.cstr(a(1));
                let size = a(3) as usize;
                if want.len() > xattr::XATTR_NAME_MAX { return er(ERANGE); }
                let Some((idx, suf)) = xattr::split_name(want) else { return er(EOPNOTSUPP) };
                if let Err(e) = xattr::may_read_xattr(idx, &meta, c, node.v.acl.as_ref().map(|x| &x[..])) { return er(Errno(e.abs())); }
                let (ns, name): (XattrNs, &[u8]) = match idx {
                    xattr::IDX_USER => (XattrNs::User, suf),
                    xattr::IDX_TRUSTED => (XattrNs::Trusted, suf),
                    xattr::IDX_SECURITY => (XattrNs::Security, suf),
                    xattr::IDX_ACL_ACCESS => (XattrNs::System, b"posix_acl_access"),
                    _ => (XattrNs::System, b"posix_acl_default"),
                };
                let mut v = Vec::new();
                if let Err(e) = self.fs.xattr_get(Ino(node.ino), ns, name, &mut v) {
                    return er(if e == EOPNOTSUPP && idx != xattr::IDX_USER { ENODATA } else { self.gone(node.ino, e) });
                }
                if matches!(idx, xattr::IDX_ACL_ACCESS | xattr::IDX_ACL_DEFAULT) && v.len() <= xattr::ACL_INHERIT_MAX {
                    let mut o = [0u8; xattr::ACL_INHERIT_MAX];
                    if let Ok(n) = xattr::acl_from_kernel(c.acl_view(), &v, &mut o) { v = o[..n].to_vec(); }
                }
                if size == 0 { return reply(v.len() as i64); }
                if v.len() > size { return er(ERANGE); }
                if !host.put(a(2), &v) { return er(Errno(14)); }
                reply(v.len() as i64)
            }
            _ => {
                let size = a(2) as usize;
                let mut raw = Vec::new();
                if let Err(e) = self.fs.xattr_list(Ino(node.ino), &mut raw) { return er(self.gone(node.ino, e)); }
                let mut list = Vec::new();
                for n in raw.split(|&b| b == 0).filter(|n| !n.is_empty()) {
                    if n.starts_with(b"trusted.") && !c.host_sysadmin() { continue; }
                    // user.* of anything but regular files and directories is invisible.
                    if n.starts_with(b"user.") && !matches!(node.v.attr.kind(), S_IFREG | S_IFDIR) { continue; }
                    list.extend_from_slice(n);
                    list.push(0);
                }
                if size == 0 { return reply(list.len() as i64); }
                if list.len() > size { return er(ERANGE); }
                if !host.put(a(1), &list) { return er(Errno(14)); }
                reply(list.len() as i64)
            }
        }
    }

    // ── handles ─────────────────────────────────────────────────────────────────────────────
    /// Generation of `ino` (the handle's second word).
    pub fn handle_gen(&self, host: &dyn Host, ino: u64) -> R<u32> { Ok(self.iview(host, ino)?.gen) }

    /// Volume-relative path (leading `/`, `""` for the root) of live inode `ino`, ESTALE when
    /// the inode is gone or its generation differs. Uses the name hints of the icache; falls back
    /// to a bounded breadth-first scan of the tree (a handle from before this boot).
    pub fn ino_path(&self, host: &dyn Host, ino: u64, gen: u32) -> R<Vec<u8>> {
        self.fs.iget(Ino(ino), Gen(gen))?;
        if ino == self.root { return Ok(Vec::new()); }
        let mut names: Vec<Box<[u8]>> = Vec::new();
        let mut cur = ino;
        let mut ok = false;
        for _ in 0..512 {
            if cur == self.root { ok = true; break; }
            let hint = {
                let b = self.ic[fnv(cur, b"") % IBUCKETS].lock_keyed(&IC);
                b.v.iter().find(|e| e.ino == cur && e.parent != 0).map(|e| (e.parent, e.name.clone()))
            };
            let Some((p, n)) = hint else { break };
            names.push(n);
            cur = p;
        }
        if ok {
            let mut o = Vec::new();
            for n in names.iter().rev() { o.push(b'/'); o.extend_from_slice(n); }
            // The hint chain must still name the inode (rename/unlink since it was cached).
            if self.verify_path(host, &o, ino) { return Ok(o); }
        }
        self.scan_for(host, ino)
    }

    fn verify_path(&self, host: &dyn Host, p: &[u8], ino: u64) -> bool {
        let c = xattr::Cred::ROOT;
        let cx = Cx::root();
        matches!(self.walk(host, p, p, false, &c, &cx), Ok(n) if n.ino == ino)
    }

    fn scan_for(&self, host: &dyn Host, want: u64) -> R<Vec<u8>> {
        struct Sink { ents: Vec<(Vec<u8>, u64, DirKind)>, next: u64 }
        impl DirSink for Sink {
            fn push(&mut self, name: &[u8], ino: Ino, kind: DirKind, next: u64, _p: Option<Entry>) -> bool {
                if !name.contains(&b'/') { self.ents.push((name.to_vec(), ino.0, kind)); } // bounded: a name in a directory
                self.next = next; true
            }
        }
        let mut q: VecDeque<(u64, Vec<u8>)> = VecDeque::new();
        q.push_back((self.root, Vec::new()));
        let mut seen = 0usize;
        while let Some((d, path)) = q.pop_front() {
            let mut sink = Sink { ents: Vec::new(), next: 0 };
            if self.fs.readdir(Ino(d), 0, false, &mut sink).is_err() { continue; }
            for (n, i, k) in sink.ents {
                if n == b"." || n == b".." { continue; }
                seen += 1;
                if seen > 200_000 { return Err(ESTALE); }
                let mut p = path.clone(); p.push(b'/'); p.extend_from_slice(&n);
                // A listing has the numbers `stat` shows, which may be those of several nodes.
                if i == want || (want >= INO_ALIAS && i == self.shown(want) && self.verify_path(host, &p, want)) { return Ok(p); }
                if k == DirKind::Dir { q.push_back((i, p)); }
            }
        }
        Err(ESTALE)
    }
}

// ── registry by port (the vfs asks for handle resolution) ─────────────────────────────────────
// No file-system call under this lock: a caller clones the Arc and drops the guard first (a file system may sleep).
static SERVES: spin::RwLock<crate::room::Table<Arc<Serve>>> = spin::RwLock::new(crate::room::Table::new());

pub fn register(port: u32, s: Arc<Serve>) {
    let mut g = SERVES.write();
    // The replaced entry leaves the registry first; its Arc lives until the memo is purged.
    s.port.store(port, Relaxed);
    s.files.3.port.store(port, Relaxed);
    let old = g.insert(port, s);
    drop(g);
    crate::vfast::bump();
    if old.is_some() { crate::vfast::purge_port(port); }
    drop(old);
}
/// Global drop_caches bit 2: every mounted filesystem forgets its private metadata caches.
pub fn drop_block_caches() {
    for s in all() { s.fs.drop_block_caches(); }
}
/// drop_caches bit 2, dentry/inode half over every mount: entries freed.
/// `short`: memory is short; else the user asked ([`Serve::drop_names`]).
pub fn shrink_names_all(short: bool) -> usize {
    all().map(|s| if short { s.shrink_names() } else { s.drop_names() }).sum()
}
/// drop_caches bit 2, filesystem metadata half over every mount: (dropped, kept) slots.
pub fn shrink_fs_all() -> (usize, usize) {
    all().fold((0, 0), |a, s| { let r = s.shrink_fs(); (a.0 + r.0, a.1 + r.1) })
}
pub fn unregister(port: u32) {
    // Out of the registry first (no new note can reach it), then the generation, then the memo purge waits out the
    // hits in flight; the last Arc drops only after that.
    let old = SERVES.write().remove(port);
    crate::vfast::bump();
    crate::vfast::purge_port(port);
    drop(old);
}
/// Every registered mount's `Serve` (periodic write-back walks them).
pub fn all() -> impl Iterator<Item = Arc<Serve>> {
    crate::room::gather(|| SERVES.read(), |g| g.len(), |g, l| for s in g.values() { l.push(s.clone()); }).into_iter()
}
/// True when `port` has a registered `Serve` (no Arc clone: read hot path).
pub fn has(port: u32) -> bool { SERVES.read().get(port).is_some() }
/// Run `f` on the direct-capable `Serve` of `port` (an `Arc` clone; the registry lock is not held during `f`).
/// `with_direct` for the open and close of a mount that only allows those (`Serve::set_direct_open`).
pub fn with_direct_open<R>(port: u32, f: impl FnOnce(&Serve) -> R) -> Option<R> {
    let sv = find_if(port, |sv| sv.is_direct() || sv.direct_open.load(Relaxed))?;
    Some(f(&sv))
}
/// The answer to a getdents that [`held_take`] found, for [`held_give`].
pub struct HeldRead { port: u32, slot: usize, what: Option<Arc<crate::synth::Held>> }
/// getdents of open file `slot` of `port` from the listing it holds; `None`: it holds none that is good for this read. It is found under
/// the registry guard, without a reference to the mount. It only reads memory and moves the position: the caller may hold a lock of its own.
pub fn held_take(port: u32, slot: usize, count: usize) -> Option<HeldRead> {
    let g = SERVES.read();
    let sv = g.get(port)?;
    if !sv.direct_open.load(Relaxed) || sv.owner_gate.load(SeqCst) != 0 { return None; }
    Some(HeldRead { port, slot, what: sv.held_peek(slot, count)? })
}
/// Writes `r` to the reader's memory `buf`, with no lock held; the position goes back when there is none.
pub fn held_give(host: &dyn Host, buf: u64, r: HeldRead) -> i64 {
    Serve::give_held(host, buf, r.what, |h| { with_direct_open(r.port, |sv| sv.held_undo(r.slot, h)); })
}
/// [`Serve::seek_fid`] of open file `fid` of `port`, for every mount whose files are opened without a message; under the registry guard,
/// without a reference to the mount. `None`: the message has to do it.
pub fn seek_direct(port: u32, fid: u64, off: u64, cur: bool) -> Option<u64> {
    let g = SERVES.read();
    let sv = g.get(port)?;
    if !sv.is_direct() && !sv.direct_open.load(Relaxed) { return None; }
    sv.seek_fid(fid, off, cur)
}
/// The `Serve` of `port` if `ok`. The Arc is cloned and the registry guard dropped before any file-system call: a file system may sleep
/// (XFS takes a sleeping mutex and waits for memory), which a spin::RwLock read guard forbids, and writers (register/unregister) must
/// not spin behind it.
#[inline]
fn find_if(port: u32, ok: impl FnOnce(&Serve) -> bool) -> Option<Arc<Serve>> {
    let g = SERVES.read();
    let sv = g.get(port)?;
    if ok(sv) { Some(sv.clone()) } else { None }
}
/// `fstat(2)` of open file `fid` without the message round trip; `None` = take the message path. A cached inode view is answered from
/// under the registry guard (no file-system call, no reference count); the buffer is written, and a miss is served, without it.
pub fn fstat_fast(port: u32, host: &dyn Host, fid: u64, out: u64) -> Option<i64> {
    let sv = {
        let g = SERVES.read();
        let sv = g.get(port)?;
        if !sv.is_fastw() { return None; }
        if let Some((ino, attr)) = sv.fstat_hit(host, fid) {
            let ino = sv.shown(ino);
            drop(g);
            host.write_stat(out, ino, &attr);
            return Some(0);
        }
        sv.clone()
    };
    sv.fstat_fid(host, fid, out)
}
/// `with_direct` that first asks `hit` under the registry guard: `hit` answers from memory only (`Serve::stat_peek`), it calls no file
/// system, takes no sleeping lock and touches no user memory. So the common case takes no reference; `f` runs without the guard.
pub fn with_direct_hit<R>(port: u32, hit: impl FnOnce(&Serve) -> Option<R>, f: impl FnOnce(&Serve) -> R) -> Option<R> {
    let sv = {
        let g = SERVES.read();
        let sv = g.get(port)?;
        if !sv.is_direct() { return None; }
        if let Some(r) = hit(sv) { return Some(r); }
        sv.clone()
    };
    Some(f(&sv))
}
/// [`with_direct`] that also leaves the mount with this CPU for [`crate::vfast::dev_open`].
#[cfg(feature = "kernel")]
pub fn with_direct_dev<R>(port: u32, f: impl FnOnce(&Serve) -> R) -> Option<R> {
    let g0 = crate::vfast::gen();
    let sv = find_if(port, |sv| sv.is_direct())?;
    crate::vfast::dev_note(g0, port, &*sv);
    Some(f(&sv))
}
pub fn with_direct<R>(port: u32, f: impl FnOnce(&Serve) -> R) -> Option<R> {
    let sv = find_if(port, |sv| sv.is_direct())?;
    Some(f(&sv))
}
/// The position of open file `fid` of the mount at `port`, from memory (`/proc/<pid>/fdinfo`).
pub fn pos_of(port: u32, fid: u64) -> Option<u64> {
    let g = SERVES.read();
    g.get(port)?.file_info(fid).map(|f| f.3)
}
/// The mounts whose files report readiness through `Serve::poll_file` (sysfs, procfs); 0 = none. Every other mounted file
/// stays "always ready" in the VFS poll probe, which only compares its port with these numbers.
static POLL_PORTS: [core::sync::atomic::AtomicU32; 2] = [const { core::sync::atomic::AtomicU32::new(0) }; 2];
/// Add `port` to them (each filesystem once, at its mount).
pub fn set_poll_port(port: u32) {
    let _ = POLL_PORTS.iter().any(|p| p.compare_exchange(0, port, Relaxed, Relaxed).is_ok());
}
#[inline] pub fn is_poll_port(port: u32) -> bool { port != 0 && POLL_PORTS.iter().any(|p| p.load(Relaxed) == port) }

impl Serve {
    /// Readiness of open file `fid` (revents, wake index, change seq); None when the filesystem has no poll source for it.
    pub fn poll_file(&self, fid: u64) -> Option<(u32, u32, u64)> {
        let (ino, dir, fh, ..) = self.file_info(fid)?;
        if dir { return None; }
        self.fs.poll_edge(Ino(ino), fh, crate::proto::POLLIN | crate::proto::POLLOUT)
    }
}

pub fn get(port: u32) -> Option<Arc<Serve>> { SERVES.read().get(port).cloned() }

/// The text of a link of /proc into its own tree: `net`'s `self/net`, or `thread-self`'s `<digits>/task/<digits>` (exactly that
/// grammar: no `.`/`..`, not absolute).
fn strict_own_link(t: &[u8]) -> bool {
    if t == b"self/net" { return true; }
    let mut it = t.split(|&b| b == b'/');
    let (Some(a), Some(m), Some(b), None) = (it.next(), it.next(), it.next(), it.next()) else { return false };
    let num = |x: &[u8]| !x.is_empty() && x.len() <= 10 && x.iter().all(|c| c.is_ascii_digit());
    num(a) && m == b"task" && num(b)
}

#[cfg(test)]
mod fifo_ids_tests {
    use super::*;
    use core::cell::{Cell, RefCell};
    struct Env { tid: Cell<u32>, dead: RefCell<Vec<u32>>, busy: Cell<bool> }
    impl Env { fn new() -> Self { Env { tid: Cell::new(1), dead: RefCell::new(Vec::new()), busy: Cell::new(false) } } }
    impl FifoEnv for Env {
        fn cur_tid(&self) -> u32 { self.tid.get() }
        fn task_alive(&self, t: u32) -> bool { !self.dead.borrow().contains(&t) }
        fn fifo_busy(&self, _p: u32, _pl: u64) -> bool { self.busy.get() }
    }
    /// 63 acked, busy filler entries (tid 99) so the next `id` for a new key sees 64 and sweeps.
    fn filled(env: &Env) -> FifoIds {
        let mut f = FifoIds::default();
        env.tid.set(99); env.busy.set(true);
        for i in 0..(FIFO_SWEEP_MIN as u64 - 1) { let id = f.id(env, 0, 1000 + i, 1).unwrap(); f.ack(env, id); }
        f
    }
    /// Entry (ino 1) for tid `t`, pending; leaves the map at exactly FIFO_SWEEP_MIN entries.
    fn open(f: &mut FifoIds, env: &Env, t: u32) -> u32 { env.tid.set(t); f.id(env, 0, 1, 1).unwrap() }
    /// Run a sweep (a new key's `id`), with the given busy flag; true when ino 1's entry survived.
    fn sweep(f: &mut FifoIds, env: &Env, busy: bool) -> bool {
        env.busy.set(busy); env.tid.set(50);
        // fillers are busy only while `busy`; with busy=false they go too, which is fine
        let n = env.tid.get(); env.tid.set(50); let _ = f.id(env, 0, 9000 + f.next as u64 + f.map.len() as u64, 1); let _ = n;
        f.map.contains_key(&(1, 1))
    }
    #[test] fn pending_survives_sweep() {
        let env = Env::new(); let mut f = filled(&env);
        open(&mut f, &env, 1);
        assert!(sweep(&mut f, &env, false));
    }
    #[test] fn active_freed_only_when_idle() {
        let env = Env::new(); let mut f = filled(&env);
        let id = open(&mut f, &env, 1);
        env.tid.set(1); f.ack(&env, id);
        assert!(sweep(&mut f, &env, true));
        assert!(!sweep(&mut f, &env, false));
        assert!(f.free.contains(&id) || f.by_id.get(&id) != Some(&(1, 1)));
        assert!(f.by_id.get(&id) != Some(&(1, 1)));
    }
    #[test] fn mismatched_ack_is_noop() {
        let env = Env::new(); let mut f = filled(&env);
        let id = open(&mut f, &env, 1);
        env.tid.set(2); f.ack(&env, id);
        assert_eq!(f.map[&(1, 1)].1, alloc::vec![1]);
        assert!(sweep(&mut f, &env, false));
    }
    #[test] fn orphan_pending_dropped() {
        let env = Env::new(); let mut f = filled(&env);
        open(&mut f, &env, 1);
        env.dead.borrow_mut().push(1);
        assert!(!sweep(&mut f, &env, false));
    }
    #[test] fn two_openers_one_ack_kept() {
        let env = Env::new(); let mut f = filled(&env);
        let id = open(&mut f, &env, 1);
        assert_eq!(open(&mut f, &env, 2), id);
        env.tid.set(1); f.ack(&env, id);
        assert_eq!(f.map[&(1, 1)].1, alloc::vec![2]);
        assert!(sweep(&mut f, &env, false));
    }
    #[test] fn id_reused_only_after_free() {
        let env = Env::new(); let mut f = filled(&env);
        let id = open(&mut f, &env, 1);
        // pending: a sweep never frees it, so a new key gets a different id
        env.busy.set(true);
        env.tid.set(50);
        let other = f.id(&env, 0, 7777, 1).unwrap();
        assert_ne!(other, id);
        // acked but busy: still not reusable
        env.tid.set(1); f.ack(&env, id);
        env.tid.set(50);
        let other2 = f.id(&env, 0, 7778, 1).unwrap();
        assert_ne!(other2, id);
        // idle: freed by the sweep, then handed out again
        env.busy.set(false);
        let reused = f.id(&env, 0, 7779, 1).unwrap();
        assert!(reused == id || f.free.contains(&id));
        assert!(!f.map.contains_key(&(1, 1)));
    }
    /// Creating FIFOs for ever does not use the range up: `next` is the most that were alive at once, and only a FIFO
    /// that nobody uses gives its id to another. (2^32 creations would take a guest days; the numbers are what counts.)
    #[test] fn churn_stays_in_the_first_ids() {
        let env = Env::new(); let mut f = FifoIds::default();
        env.tid.set(1);
        for i in 0..200_000u64 {
            let id = f.id(&env, 0, (1 << 32) - 100_000 + i, i).unwrap(); // the inode numbers pass 2^32 on the way
            assert!(id >= FIFO_ID_BASE);
            f.ack(&env, id);
        }
        assert!(f.next as usize <= FIFO_SWEEP_MIN + 1, "{}", f.next);
        assert_eq!(f.map.len() + f.free.len(), f.next as usize);
    }
    /// The last ids of the range, reached directly: they are handed out, the open after them fails instead of wrapping to
    /// an inode number below the range, and an id that comes free is used again.
    #[test] fn range_end_fails_and_recovers() {
        let env = Env::new(); let mut f = FifoIds::default();
        f.next = u32::MAX - FIFO_ID_BASE - 1;
        env.tid.set(1); env.busy.set(true);
        assert_eq!(f.id(&env, 0, 1, 1), Some(u32::MAX - 1));
        assert_eq!(f.id(&env, 0, 2, 1), Some(u32::MAX));
        for i in 0..FIFO_SWEEP_MIN as u64 { assert_eq!(f.id(&env, 0, 100 + i, 1), None); }
        assert_eq!(f.map.len(), 2);
        // An open that found no id leaves nothing behind; the live FIFOs keep theirs.
        assert_eq!(f.id(&env, 0, 1, 1), Some(u32::MAX - 1));
        // Fillers from below the end let the sweep run; ino 2 goes idle and its id is the one to be had.
        f.free.extend(FIFO_ID_BASE..FIFO_ID_BASE + FIFO_SWEEP_MIN as u32);
        for i in 0..FIFO_SWEEP_MIN as u64 { assert!(f.id(&env, 0, 200 + i, 1).is_some()); }
        assert_eq!(f.id(&env, 0, 300, 1), None);
        f.ack(&env, u32::MAX);
        env.busy.set(false);
        assert_eq!(f.id(&env, 0, 300, 1), Some(u32::MAX));
    }
}
