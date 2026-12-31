//! `fscore::synth`: a generic synthetic-tree filesystem (kernfs in Linux terms), the shared base of sysfs
//! and (lane procfs) procfs. See docs/design/fscore-synth.md.
//!
//! A [`Synth`] is one superblock whose inodes are `Dir`, `Attr` (show/store callbacks), `Link`
//! (static or computed target) and `Bin` (fixed bytes) nodes. Static nodes are added with
//! [`Synth::add`] / [`Synth::remove`] (hotplug) and keep their inode number for as long as they exist.
//! A directory may carry a [`DirProvider`] for children that are computed on demand (a device list owned
//! by a driver registry): names resolve through `lookup` (O(1) in the provider), enumeration is by
//! index, and every provider child gets a stable inode number from an interning table keyed by
//! `(dir, name)` (O(log n)). Nothing is regenerated per read: an attribute's `show` runs when a handle
//! reads at offset 0 (seq-file semantics: the window is cut from one snapshot, so concurrent changes
//! never tear a read) and `notify` bumps a version that `poll` reports as `POLLPRI|POLLERR` once the
//! handle has read an older one (sysfs_notify).
//!
//! Text that grows with the system (maps, smaps, argument lists) is a [`Kind::Seq`] instead: made one page at a time while
//! it is read, continuing at a record and not at a byte, like Linux's `seq_file`. A longer table that must come from one
//! moment (mounts) is a [`Kind::Pages`]: a snapshot in page-sized pieces ([`crate::text::Text`]). Neither needs two pages in
//! a row, and both answer ENOMEM when memory is short.
//!
//! Locking: one spin lock around the tables, never held across a callback. The heap cannot wait under it, so what is allocated
//! there may be refused: the maps have [`crate::stock`], the rest says ENOMEM or does without.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::Cell;

use spin::Mutex;

use crate::room;
use crate::stock::{claim, map, Map, Need};

use crate::errno::*;
use crate::text::Text;
use crate::traits::*;
use crate::types::*;

pub const SYNTH_MAGIC: u32 = 0x6265_6572; // "beer", sysfs' magic
const DYN_TTL_NS: u64 = 1_000_000_000;
const DYN_COOKIE: u64 = 1 << 40;

pub const POLLPRI: u32 = 0x0002;
pub const POLLERR: u32 = 0x0008;

/// Produces the full text of an attribute (called at offset 0 of a read, outside every lock).
pub type Show = Arc<dyn Fn(&mut Vec<u8>) + Send + Sync>;
/// Like [`Show`] with the caller (pid, credentials) of the read; the generic hook that lets /proc and /sys files differ per
/// reader (cmdline redaction, per-namespace views).
pub type ShowCx = Arc<dyn Fn(&mut Vec<u8>, &Cx) + Send + Sync>;
/// Consumes a write to an attribute; returns the bytes accepted or an errno.
pub type Store = Arc<dyn Fn(&[u8], &Cx) -> R<usize> + Send + Sync>;
/// Permission gate of a node (procfs: `ptrace_may_access`-style decisions). `Ok(tok)`: allowed; for `Access::Open` the token is
/// kept by the open handle and handed to every [`ShowTok`] / [`StoreTok`] of that handle, so what was decided at open reaches
/// every read (an fd passed to another process keeps working, as Linux). `Search`, `Readlink` and `Follow` ignore the token.
pub type Gate = Arc<dyn Fn(Access, &Cx) -> R<u64> + Send + Sync>;
/// [`ShowCx`] with the open-time gate token of the handle.
pub type ShowTok = Arc<dyn Fn(&mut Vec<u8>, &Cx, u64) -> Result<(), Errno> + Send + Sync>;
/// Where a reader of a [`Kind::Seq`] file stands. `pos` is the producer's own position (0 = the beginning), kept between reads;
/// `aux` is a cache of the producer: it stays with the handle until the end of the text, an error or a new pass, so the producer
/// must check it against the present before it uses it.
#[derive(Default)]
pub struct SeqCur { pub pos: u64, pub aux: Option<alloc::boxed::Box<dyn core::any::Any + Send>> }
/// Appends the next whole records from `SeqCur::pos` on (about a page; a single longer record is allowed) and moves the position.
/// `Ok(true)`: there may be more, `Ok(false)`: this was the end. Called with no lock held. On an error the reader drops the piece
/// and puts the position back to where it was before the call, so the next read makes the same records again.
pub type SeqNext = Arc<dyn Fn(&mut SeqCur, &mut Vec<u8>, &Cx, u64) -> R<bool> + Send + Sync>;
/// Appends the bytes of a [`Kind::Window`] file from the offset (first argument) on, at most a [`SEQ_PIECE`] and at most the length asked for;
/// nothing appended = the end. The length is what is left of the whole read, so the first call sees the size the reader gave. Called with no lock held.
pub type WinRead = Arc<dyn Fn(u64, usize, &mut Vec<u8>, &Cx, u64) -> R<()> + Send + Sync>;
/// [`ShowTok`] into page-sized pieces; a text with `oom()` set fails the read with ENOMEM.
pub type ShowPages = Arc<dyn Fn(&mut Text, &Cx, u64) -> R<()> + Send + Sync>;
/// [`Store`] with the open-time gate token of the handle.
pub type StoreTok = Arc<dyn Fn(&[u8], &Cx, u64) -> R<usize> + Send + Sync>;
/// What an open for writing leaves with the handle, for the stores that ask who opened the file (Linux `file->f_cred`). Runs outside
/// every lock after the gate; an error refuses the open. Dropped when the last descriptor is closed.
pub type OpenBy = Arc<dyn Fn(u32, &Cx) -> R<Arc<dyn core::any::Any + Send + Sync>> + Send + Sync>;
/// [`Store`] with what the [`OpenBy`] of the handle left.
pub type StoreBy = Arc<dyn Fn(&[u8], &Cx, &(dyn core::any::Any + Send + Sync)) -> R<usize> + Send + Sync>;
/// Fills the buffer from offset `off` of what the [`OpenBy`] of the handle found. Less than asked for ends the read.
pub type LiveRead = Arc<dyn Fn(&(dyn core::any::Any + Send + Sync), u64, &mut [u8]) -> R<usize> + Send + Sync>;
/// Stores the bytes at offset `off` of it. Less than given ends the write.
pub type LiveWrite = Arc<dyn Fn(&(dyn core::any::Any + Send + Sync), u64, &[u8]) -> R<usize> + Send + Sync>;
/// Computes a symlink target.
pub type LinkFn = Arc<dyn Fn(&mut Vec<u8>) + Send + Sync>;
/// Like [`LinkFn`] with the reader (pid, credentials): `/proc/self` differs per task.
pub type LinkFnCx = Arc<dyn Fn(&mut Vec<u8>, &Cx) + Send + Sync>;

/// [`LinkFnCx`] that may refuse the reader or find nothing to name (`/proc/<pid>/exe`): the error is that of the readlink.
pub type LinkTry = Arc<dyn Fn(&mut Vec<u8>, &Cx) -> R<()> + Send + Sync>;

#[derive(Clone)]
pub enum LinkTarget { Fixed(Arc<[u8]>), Dyn(LinkFn), DynCx(LinkFnCx), /** With the size that lstat reports. */ Try(LinkTry, u32) }

#[derive(Clone)]
pub enum Kind {
    /// Directory; with a provider its dynamic children follow the static ones.
    Dir(Option<Arc<dyn DirProvider>>),
    /// Attribute file: `show` (None = write-only), `store` (None = read-only).
    Attr { show: Option<Show>, store: Option<Store>, size: u64 },
    /// Attribute file whose `show` sees the caller (`store` already does).
    AttrCx { show: ShowCx, store: Option<Store>, size: u64 },
    /// Attribute file of a gated node: `show` / `store` get the token the gate returned at open.
    AttrTok { show: ShowTok, store: Option<StoreTok>, size: u64 },
    /// Attribute file whose `store` needs to know who opened it (see [`OpenBy`]).
    AttrBy { show: ShowCx, open: OpenBy, store: StoreBy },
    /// What `open` finds, read and written in place at any offset: no snapshot, and the node is not asked again.
    Live { open: OpenBy, read: LiveRead, write: LiveWrite },
    /// Read-only file made piece by piece while it is read (see [`SeqNext`]).
    Seq { next: SeqNext },
    /// Read-only binary file computed for the window that is read: no snapshot and no state between reads (`pagemap`).
    Window { read: WinRead },
    /// Read-only file whose snapshot is kept in page-sized pieces.
    Pages { show: ShowPages },
    Link(LinkTarget),
    /// Fixed bytes (PCI config space, ACPI tables).
    Bin(Arc<[u8]>),
}

/// What a node is plus its permission bits (`mode` is only the permission part) and owner.
#[derive(Clone)]
pub struct Spec { pub kind: Kind, pub mode: u32, pub uid: u32, pub gid: u32, pub gate: Option<Gate>, pub gate_wr: bool, /** See [`Spec::gate_decides`]. */ pub gate_all: bool, /** See [`Spec::gate_of_dir`]. */ pub gate_dir: bool, pub per_caller: bool, /** See [`Spec::mute`]. */ pub mute: i32 }

impl Spec {
    pub fn dir(mode: u32) -> Spec { Spec { kind: Kind::Dir(None), mode, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    pub fn dir_with(p: Arc<dyn DirProvider>) -> Spec { Spec { kind: Kind::Dir(Some(p)), mode: 0o755, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    pub fn link(target: &[u8]) -> Spec { Spec { kind: Kind::Link(LinkTarget::Fixed(Arc::from(target))), mode: 0o777, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    pub fn link_fn(f: LinkFn) -> Spec { Spec { kind: Kind::Link(LinkTarget::Dyn(f)), mode: 0o777, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    pub fn link_cx(f: LinkFnCx) -> Spec { Spec { kind: Kind::Link(LinkTarget::DynCx(f)), mode: 0o777, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    /// `size` is what lstat reports: the links of a process say 0, or 64 (`fd`), whatever they lead to.
    pub fn link_try(f: LinkTry, size: u32) -> Spec { let mut s = Spec::link(b""); s.kind = Kind::Link(LinkTarget::Try(f, size)); s }
    pub fn bin(data: &[u8], mode: u32) -> Spec { Spec { kind: Kind::Bin(data.into()), mode, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    /// Fixed text, read-only 0444.
    pub fn text(s: &str) -> Spec { Spec::bin(s.as_bytes(), 0o444) }
    pub fn attr(show: Show) -> Spec { Spec { kind: Kind::Attr { show: Some(show), store: None, size: 4096 }, mode: 0o444, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    pub fn attr_rw(show: Show, store: Store) -> Spec { Spec { kind: Kind::Attr { show: Some(show), store: Some(store), size: 4096 }, mode: 0o644, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    pub fn attr_cx(show: ShowCx) -> Spec { Spec { kind: Kind::AttrCx { show, store: None, size: 4096 }, mode: 0o444, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    pub fn attr_cx_rw(show: ShowCx, store: Store) -> Spec { Spec { kind: Kind::AttrCx { show, store: Some(store), size: 4096 }, mode: 0o644, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    /// Read-only attribute whose text depends on the caller and on the token of its gate (see [`Spec::gated`]).
    pub fn attr_tok(show: ShowTok) -> Spec { Spec { kind: Kind::AttrTok { show, store: None, size: 0 }, mode: 0o444, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    /// Writable [`Spec::attr_tok`]: show and store both get the open-time gate token of the handle.
    pub fn attr_tok_rw(show: ShowTok, store: StoreTok) -> Spec { Spec { kind: Kind::AttrTok { show, store: Some(store), size: 0 }, mode: 0o644, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    /// Text for the caller, written with the rights `open` looked at: it alone decides who may open for writing.
    pub fn attr_by(show: ShowCx, open: OpenBy, store: StoreBy) -> Spec {
        Spec { kind: Kind::AttrBy { show, open, store }, mode: 0o644, uid: 0, gid: 0, gate: Some(Arc::new(|_a, _cx: &Cx| Ok(0))), gate_wr: true, gate_all: false, gate_dir: false, per_caller: false, mute: 0 }
    }
    /// See [`Kind::Live`]. The owner and the mode decide who may open it, and then `open`, for reading too.
    pub fn live(open: OpenBy, read: LiveRead, write: LiveWrite) -> Spec {
        Spec { kind: Kind::Live { open, read, write }, mode: 0o600, uid: 0, gid: 0, gate: Some(Arc::new(|_a, _cx: &Cx| Ok(0))), gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 }
    }
    pub fn seq(next: SeqNext) -> Spec { Spec { kind: Kind::Seq { next }, mode: 0o444, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    pub fn window(read: WinRead) -> Spec { Spec { kind: Kind::Window { read }, mode: 0o444, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    pub fn pages(show: ShowPages) -> Spec { Spec { kind: Kind::Pages { show }, mode: 0o444, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 } }
    /// Attach a permission gate: asked at open (and, for directories and links, on every walk through the node).
    pub fn gated(mut self, g: Gate) -> Spec { self.gate = Some(g); self }
    /// With a gate: the gate alone decides write opens (the generic owner/mode check is skipped for them).
    pub fn gate_decides_write(mut self) -> Spec { self.gate_wr = true; self }
    /// With a gate on a directory: the gate alone decides who searches and opens it, the owner/mode check is skipped (a rule that lets in
    /// more than the reported mode does). access(2) for reading and searching asks both; writing stays with the mode.
    pub fn gate_decides(mut self) -> Spec { self.gate_all = true; self }
    /// On a file: its gate is the rule of the directory it is in, so whoever passes this one would have passed that one, and an open that
    /// asks this gate again needs no walk through the directory.
    pub fn gate_of_dir(mut self) -> Spec { self.gate_dir = true; self }
    /// The name exists for some callers only: nothing remembers that it was found (see [`DirProvider::per_caller`]).
    pub fn per_caller(mut self) -> Spec { self.per_caller = true; self }
    /// A file without a store can be opened for writing by those who have the right, and a write is the error `e` (procfs).
    /// Without this the open is EACCES, also for root (sysfs, /proc/sys).
    pub fn mute(mut self, e: Errno) -> Spec { self.mute = e.0; self }
    pub fn owned(mut self, uid: u32, gid: u32) -> Spec { self.uid = uid; self.gid = gid; self }
    pub fn with_mode(mut self, mode: u32) -> Spec { self.mode = mode; self }
}

/// One listed child of a provider directory (see [`DirProvider::dir_ents`]).
pub struct DirEnt {
    /// Cursor of the entry after this one.
    pub next: u64,
    pub name: alloc::borrow::Cow<'static, [u8]>,
    /// None: the child is already interned with this same `tok` and the provider says it is unchanged (no spec is built).
    pub spec: Option<Spec>,
    /// Identity token (see [`DirProvider::token`]).
    pub tok: u64,
    /// Wanted inode number (see [`DirProvider::ino_of`]); 0 when the child is already interned or the tree may allocate.
    pub ino: u64,
}

/// The action a write to a `uevent` file asks for (Linux `kobject_synth_uevent`) and the SYNTH_UUID of the event.
/// `<action> <uuid> [KEY=VALUE...]`: the further arguments are not passed on.
pub fn uevent_action(d: &[u8]) -> Option<(&str, &str)> {
    let mut w = core::str::from_utf8(d).ok()?.split_ascii_whitespace();
    let a = w.next()?;
    if !["add", "remove", "change", "move", "online", "offline", "bind", "unbind"].contains(&a) { return None; }
    let Some(u) = w.next() else { return Some((a, "0")) };
    let ok = u.len() == 36 && u.bytes().enumerate().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == b'-' } else { c.is_ascii_hexdigit() });
    ok.then_some((a, u))
}

/// See [`DirProvider::numbers`].
pub const NUMBERS_FULL: usize = 61;

/// `n` in decimal, written into `b`.
pub fn num_text(mut n: usize, b: &mut [u8; 20]) -> &[u8] {
    let mut i = b.len();
    loop { i -= 1; b[i] = b'0' + (n % 10) as u8; n /= 10; if n == 0 { return &b[i..]; } }
}

/// Children of a directory that a registry owns. Callbacks must not re-enter the `Synth`.
pub trait DirProvider: Send + Sync {
    /// The child called `name`, or None.
    fn lookup(&self, name: &[u8]) -> Option<Spec>;
    /// The `idx`-th child in a stable order, or None past the end.
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)>;
    /// Identity of the live child directory `name` (e.g. a bind sequence): a changed value means the object was
    /// removed and re-added, so it gets a new generation even when nobody looked while it was absent. 0 = none.
    fn token(&self, _name: &[u8]) -> u64 { 0 }
    /// Which names exist depends on the calling task (or changes without a notice): "no such name" is not remembered.
    /// For the names that are found, [`Spec::per_caller`] says the same.
    fn per_caller(&self) -> bool { false }
    /// The key the child `name` is kept under when the same name is another object for another caller (a network link of the
    /// caller's namespace): each object has its own node and inode number, an open one stays what it is whoever uses it, and
    /// [`DirProvider::lookup_key`] finds it again without the caller. None (default): the name is the key. `token`, `alive`, `ino_of`
    /// and `fresh` get the key, and like `lookup_key` they answer the same whoever asks.
    fn key(&self, _name: &[u8]) -> Option<Vec<u8>> { None }
    /// Do files of this directory that are open already go on when it is gone? They must need nothing of it: their text comes from the
    /// token the gate gave at the open.
    fn outlived(&self) -> bool { false }
    /// The child kept under `key`, or None when it is gone for everybody. Whoever asks: the answer never depends on the caller.
    fn lookup_key(&self, key: &[u8]) -> Option<Spec> { self.lookup(key) }
    /// Cheap liveness of child `name` for nodes whose spec does not depend on anything but existence (the owner may lag one
    /// cache lifetime): `Some(true)` lets a revalidation of a node with an unchanged token skip rebuilding its spec; `None`
    /// (the default) always runs `lookup`.
    fn alive(&self, _name: &[u8]) -> Option<bool> { None }
    /// Inode number the child `name` must report (0 = let the tree allocate): lets a registry keep numbers that are
    /// already visible elsewhere (stat on a path the tree does not own), so stat, fstat and `d_ino` agree.
    fn ino_of(&self, _name: &[u8]) -> u64 { 0 }
    /// Enumeration with an opaque cursor: the child at or after `cursor` and the cursor of the one after it. The default is
    /// the index order of [`DirProvider::entry`]; a registry whose members come and go (pids) overrides it with a key-based
    /// cursor, so a member exiting between two `getdents` calls neither repeats nor skips an entry.
    fn entry_from(&self, cursor: u64) -> Option<(u64, Vec<u8>, Spec)> { self.entry(cursor as usize).map(|(n, s)| (cursor + 1, n, s)) }
    /// Up to `max` consecutive [`DirProvider::entry_from`] results starting at `cursor`, appended to `out`. A registry that can
    /// fetch members in bulk (one scan of the process table) overrides it; the default loops over `entry_from`.
    fn entries_from(&self, mut cursor: u64, max: usize, out: &mut Vec<(u64, Vec<u8>, Spec)>) {
        while out.len() < max { match self.entry_from(cursor) { Some(e) => { cursor = e.0; out.push(e); } None => break } }
    }
    /// Liveness, token and owner of the child directory `name` in one call: true when the interned node (token `tok`, owner
    /// `uid:gid`) is exactly what `lookup` would build again, so a revalidation may skip `lookup`. None (default): unknown.
    fn fresh(&self, _name: &[u8], _tok: u64, _uid: u32, _gid: u32) -> Option<bool> { None }
    /// Do the children that are no directories go only with this directory, and have its owner as theirs? Then one that is known needs no
    /// check of its own while the directory is known to be current. Default: no.
    fn lasting(&self) -> bool { false }
    /// For a directory whose children are called by numbers (the descriptors of a process): the numbers from `cursor` on, ascending, and
    /// how many were written; fewer than [`NUMBERS_FULL`] = there are no more. The cursor after a child is its number plus one, as in
    /// [`DirProvider::dir_ents`], and [`DirProvider::key`] is not used. A listing without attributes asks this first: children the tree
    /// has need no more than their number. None (default): not such a directory.
    fn numbers(&self, _cursor: u64, _out: &mut [usize; 64]) -> Option<usize> { None }
    /// Tells later, without the provider, whether [`DirProvider::numbers`] would still say the same: an open directory that is listed again
    /// and again then gives the entries it holds. Taken before the numbers it is for. Only for a directory without static children.
    /// None (default): there is no such notice, and every listing asks.
    fn watch(&self) -> Option<Watch> { None }
    /// A key naming the state of the listing as seen by the current reader (the same key = the same names, order and cursors):
    /// a complete listing is cached with the node and replayed while the key is unchanged, without asking the provider again.
    /// None (default): never cached. The key must be read before the listing pass it guards.
    fn listing_key(&self) -> Option<u64> { None }
    /// What gives [`DirProvider::listing_key`] without the provider, from atomics alone: an open directory that is listed again and again
    /// then holds the listing while it says the same. None (default): there is no such function, and every listing asks.
    fn listing_now(&self) -> Option<fn() -> Option<u64>> { None }
    /// Does [`DirProvider::dir_ents`] fill a batch while there are entries? Then a batch that is not full is the last one, and the
    /// provider is not asked for an empty one.
    fn full_batches(&self) -> bool { false }
    /// Batched listing: up to `max` entries from `cursor` with their token and wanted inode number, so a registry computes
    /// per-member facts once per batch (one task-table snapshot) instead of once per entry. `known(name)` is the token of the
    /// live interned child `name` (None: not interned or retired): a provider may answer `spec: None` for a child whose token
    /// is unchanged, and has no need of `ino` for a known one. The default loops over [`DirProvider::entries_from`].
    fn dir_ents(&self, cursor: u64, max: usize, known: &dyn Fn(&[u8]) -> Option<u64>, out: &mut Vec<DirEnt>) {
        let mut batch: Vec<(u64, Vec<u8>, Spec)> = Vec::new();
        self.entries_from(cursor, max, &mut batch);
        for (next, name, spec) in batch {
            let k = known(&name);
            let key = self.key(&name);
            let key = key.as_deref().unwrap_or(&name);
            let ino = if k.is_some() { 0 } else { self.ino_of(key) };
            let tok = self.token(key);
            out.push(DirEnt { next, name: alloc::borrow::Cow::Owned(name), spec: Some(spec), tok, ino });
        }
    }
}

/// What [`Synth::list_numbers`] did: gave a batch and there may be more, gave the last one (or the reader is full), or nothing.
enum Listed { More, End, Unknown }

/// The last whole listing of a directory of numbers ([`DirProvider::numbers`]): the numbers, and their entries as `DirSink::blob` takes them.
struct NumList { nums: Vec<usize>, recs: Vec<u8> }

/// When a held listing is over: `gen`, if there is one, moves when an entry comes or goes ([`DirProvider::watch`]), and `key` says
/// something else than `at` when the directory may be gone or may show another set. `key` is called under a lock: it only reads atomics.
pub struct Watch { pub gen: Option<Arc<core::sync::atomic::AtomicU64>>, pub seen: u64, pub key: fn() -> Option<u64>, pub at: u64 }
impl Watch {
    fn holds(&self) -> bool {
        self.gen.as_ref().map_or(true, |g| g.load(core::sync::atomic::Ordering::Acquire) == self.seen) && (self.key)() == Some(self.at)
    }
}
/// The whole listing of a directory, held by an open file of it. It shares the entries kept with the directory: fewer than
/// [`NUMBERS_FULL`] numbers, or [`HELD_MAX`] bytes, so an open file holds 4 KiB at most.
pub struct Held { list: HeldList, last: u64, epoch: u64, watch: Watch }
enum HeldList { Nums(Arc<NumList>), Names(Arc<Listing>) }
/// A longer listing is not held: it would stay with an open file that nobody reads any more.
const HELD_MAX: usize = 4096;
impl Held {
    /// Would a new listing say the same?
    pub fn holds(&self) -> bool { RETIRE_EPOCH.load(core::sync::atomic::Ordering::Acquire) == self.epoch && self.watch.holds() }
    /// The entries, as `DirSink::blob` takes them, and the cookie of the last one.
    pub fn recs(&self) -> (&[u8], u64) {
        (match &self.list { HeldList::Nums(l) => &l.recs, HeldList::Names(l) => &l.2 }, self.last)
    }
}

/// A complete listing: the key it is for, its entries (name, inode, kind, cursor), and them as `DirSink::blob` takes them.
type Listing = (u64, Vec<(alloc::borrow::Cow<'static, [u8]>, u64, DirKind, u64)>, Vec<u8>);

struct Kids {
    by_name: Map<Vec<u8>, u64>,
    by_seq: Map<u64, u64>,
    next_seq: u64,
    ndirs: u32,
    dyn_ids: Map<Vec<u8>, u64>,
    /// Full listing of a provider with a static child set ([`DirProvider::static_listing`]), cached after one complete pass:
    /// (name, inode, kind) in cursor order. Dropped when the directory is renewed or retired.
    listing: Option<Arc<Listing>>,
    /// Given again while the provider names the same numbers. Dropped when one of the children is retired or becomes another kind of
    /// file, so what it says of them holds as long as it is here.
    nums: Option<Arc<NumList>>,
}
impl Kids {
    fn new() -> Kids { Kids { by_name: map(), by_seq: map(), next_seq: 1, ndirs: 0, dyn_ids: map(), listing: None, nums: None } }
}

struct Node {
    parent: u64,
    name: Vec<u8>,
    spec: Spec,
    gen: u32,
    /// Provider identity token of this node (see `DirProvider::token`).
    tok: u64,
    /// Retired (vanished from its provider) and not seen since: its generation is already bumped.
    dead: bool,
    /// Created by a provider: revalidated against it.
    dynamic: bool,
    kids: Option<Kids>,
    /// Bumped by `notify`.
    ver: u64,
    /// The node after this one in a list made with [`St::chain`].
    next: Cell<u64>,
    /// chmod/chown overrides.
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    /// Revalidation stamp of a provider directory (see [`Stamp`]); set once, then only reset to 0 when the node changes.
    stamp: Option<&'static Stamp>,
    /// Open handles on this node: a retired node with open handles stays until the last one is released.
    opens: u32,
    /// When the object now under this name was first looked at ([`Clock::now`]): Linux stamps a procfs or sysfs inode when it makes it.
    born: i64,
}

/// The wall clock of the times these files report (see [`set_clock`]).
pub struct Clock {
    /// Now, in ns since 1970.
    pub now: fn() -> i64,
    /// A stamp of `now` as it is to be shown: one taken before the clock was set is moved.
    pub shown: fn(i64) -> i64,
    /// Has the clock been set? Until then the times shown are not kept.
    pub set: fn() -> bool,
}
static CLOCK: spin::Once<&'static Clock> = spin::Once::new();
/// Give all trees a clock; without one (host tests) every time is 0. Set once, before the first tree is made.
pub fn set_clock(c: &'static Clock) { CLOCK.call_once(|| c); }
fn born_now() -> i64 { CLOCK.get().map_or(0, |c| (c.now)()) }

/// "This provider directory was found current" memo, read without any lock. `ino` never changes after the stamp is
/// published; `v` is the external key (`Synth::set_memo_key`) the node was last validated at, 0 = not valid.
/// Writers (publish and reset) hold the tree lock and store with Release; the hit path does one Acquire load of the table
/// slot and one of `v` and trusts nothing else, so there is no multi-word state to tear. A stamp is leaked (nodes are never
/// freed either), so a reader's pointer never dangles.
/// `g` is the same for a directory with a gate: it only says that the node is current, the gate is asked at every open and walk. One of
/// the two is 0 always.
struct Stamp { ino: core::sync::atomic::AtomicU64, v: core::sync::atomic::AtomicU64, g: core::sync::atomic::AtomicU64 }
impl Stamp {
    fn clear(&self) { self.v.store(0, core::sync::atomic::Ordering::Release); self.g.store(0, core::sync::atomic::Ordering::Release); }
    /// Current at key `k`, with a gate or without.
    fn at(&self, k: u64) -> bool { let o = core::sync::atomic::Ordering::Acquire; self.v.load(o) == k || self.g.load(o) == k }
}
const MEMO_SLOTS: usize = 64;
const RTOMBS_MAX: usize = 512;
/// Longest directory whose complete listing is remembered with its node (a longer one would need one large block of memory).
const LISTING_MAX: usize = 512;
struct MemoTab { slot: [core::sync::atomic::AtomicPtr<Stamp>; MEMO_SLOTS] }
#[inline] fn memo_idx(ino: u64) -> usize { ((ino ^ (ino >> 17) ^ (ino >> 31)) as usize) & (MEMO_SLOTS - 1) }
/// Bumped whenever a provider node is retired (any synth mount): a handle opened at the current value knows its node was not retired since.
static RETIRE_EPOCH: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
#[inline] fn stamp_reset(n: &Node) { if let Some(s) = n.stamp { s.clear(); } }

/// The shared empty snapshot of a handle that has not read yet (one allocation, ever).
fn empty_snap() -> Arc<Snap> {
    static E: spin::Once<Arc<Snap>> = spin::Once::new();
    E.call_once(|| Arc::new(Snap::Flat(Vec::new()))).clone()
}

/// What a handle read at offset 0.
enum Snap { Flat(Vec<u8>), Pages(Text), Bin(Arc<[u8]>) }
impl Snap {
    /// The bytes from `off` on that lie together; empty at the end.
    fn at(&self, off: usize) -> &[u8] {
        match self { Snap::Flat(v) => v.get(off..).unwrap_or(&[]), Snap::Pages(t) => t.at(off), Snap::Bin(b) => b.get(off..).unwrap_or(&[]) }
    }
}

const SEQ_PIECE: usize = 4096;
/// `Box::new` that answers None when memory is short.
pub fn try_box<T>(v: T) -> Option<alloc::boxed::Box<T>> {
    let l = core::alloc::Layout::new::<T>();
    assert!(l.size() != 0);
    // SAFETY: a non-zero layout; the block is written before it becomes a Box with the same layout.
    unsafe {
        let p = alloc::alloc::alloc(l) as *mut T;
        if p.is_null() { return None; }
        p.write(v);
        Some(alloc::boxed::Box::from_raw(p))
    }
}

/// Read state of a [`Kind::Seq`] handle (with its producer and the version of the node): `buf` is the text from file offset `base` on, `cur` stands behind it. Moved out of the
/// handle while a read runs, so no lock is held over the producer or the copy; a second reader of the same descriptor at that
/// moment starts from the beginning with a state of its own and goes forward to its offset.
struct SeqSt { next: SeqNext, ver: u64, cur: SeqCur, buf: Vec<u8>, base: u64, eof: bool }
impl SeqSt { fn new(next: SeqNext, ver: u64) -> SeqSt { SeqSt { next, ver, cur: SeqCur::default(), buf: Vec::new(), base: 0, eof: false } } }
/// How many read states of closed handles are kept, each with its buffer, for the next first reads (`St::seq_spare`).
const SEQ_SPARE: usize = 4;

struct Handle { by: Option<Arc<dyn core::any::Any + Send + Sync>>, seq: Option<alloc::boxed::Box<SeqSt>>, snap: Arc<Snap>, have: bool, seen: u64, wr: bool, tok: u64, ino: u64, gen: u32, parent: u64, epoch: u64 }

/// Open handles: a slab (no allocation per open once warm). A handle number is `generation << 32 | slot + 1`, so a stale number
/// never reaches a handle that reused its slot.
struct HTab { slots: Vec<(u32, Option<Handle>)>, free: Vec<u32> }
impl HTab {
    fn new() -> HTab { HTab { slots: Vec::new(), free: Vec::new() } }
    /// Room for one more [`insert`](Self::insert), and for every slot in the list of free ones.
    fn room(&mut self) -> R<()> {
        if !self.free.is_empty() { return Ok(()); }
        self.slots.try_reserve(1).map_err(|_| ENOMEM)?;
        self.free.try_reserve(self.slots.len() + 1).map_err(|_| ENOMEM)
    }
    fn insert(&mut self, h: Handle) -> u64 {
        match self.free.pop() {
            Some(i) => { let e = &mut self.slots[i as usize]; e.1 = Some(h); ((e.0 as u64) << 32) | (i as u64 + 1) }
            None => { self.slots.push((1, Some(h))); ((1u64) << 32) | self.slots.len() as u64 }
        }
    }
    fn slot(&self, fh: u64) -> Option<usize> {
        let i = (fh & 0xffff_ffff) as usize;
        if i == 0 || i > self.slots.len() || self.slots[i - 1].0 as u64 != fh >> 32 { return None; }
        Some(i - 1)
    }
    fn get(&self, fh: &u64) -> Option<&Handle> { let i = self.slot(*fh)?; self.slots[i].1.as_ref() }
    fn get_mut(&mut self, fh: &u64) -> Option<&mut Handle> { let i = self.slot(*fh)?; self.slots[i].1.as_mut() }
    fn take(&mut self, fh: &u64) -> Option<Handle> {
        let i = self.slot(*fh)?;
        let e = &mut self.slots[i];
        let h = e.1.take()?;
        e.0 = e.0.wrapping_add(1).max(1);
        self.free.push(i as u32);
        Some(h)
    }
}

struct St {
    nodes: Map<u64, Node>,
    next_ino: u64,
    handles: HTab,
    /// (parent, name) of removed nodes -> (inode number, generation): a re-added node keeps its number with a
    /// higher generation, so handles from before the removal stay ESTALE and a number is never given to another name.
    tombs: Map<(u64, Vec<u8>), (u64, u32)>,
    /// Highest generation of any reaped provider node: a node interned afterwards starts above it, so a number that comes back
    /// (a reused pid, an ino the provider wants again) never matches a handle or dentry of the reaped node.
    gen_floor: u32,
    /// Number and generation of recently reaped provider nodes by (parent, name): a name that comes back keeps its inode number
    /// (stable ids across a remove and re-add) with a higher generation. Bounded: cleared when it grows past `RTOMBS_MAX`.
    rtombs: Map<(u64, Vec<u8>), (u64, u32)>,
    /// Provider nodes interned since the last sweep for vanished ones.
    dyn_new: u32,
    /// Next node number the incremental sweep looks at (0 = from the start).
    sweep_cursor: u64,
    /// Stamps of reaped nodes, recycled for the next published one (see the hit path of `revalidate_ev`).
    stamp_pool: Vec<&'static Stamp>,
    /// Read states of closed handles, empty: a small file read once needs neither the state nor its buffer from the allocator.
    seq_spare: [Option<alloc::boxed::Box<SeqSt>>; SEQ_SPARE],
}

impl St {
    /// Put node `i` in front of the list that starts at node `head` (0: empty). A walk of the tree needs no memory this way.
    fn chain(&self, head: &mut u64, i: u64) {
        if let Some(n) = self.nodes.get(&i) { n.next.set(*head); *head = i; }
    }
}

pub struct Synth {
    name: &'static str,
    st: Mutex<St>,
    /// Copy into the caller's buffer (user or kernel memory); returns the bytes NOT copied.
    copy_out: fn(*mut u8, *const u8, usize) -> usize,
    /// Copy from the caller's buffer; returns the bytes NOT copied.
    copy_in: fn(*mut u8, *const u8, usize) -> usize,
    /// The calling task's context for reads that arrive without one (`read_user`); 0 = `Cx::root()`.
    caller: core::sync::atomic::AtomicUsize,
    caller_pid: core::sync::atomic::AtomicUsize,
    /// statfs/info magic (`SYNTH_MAGIC` unless a tree reports a Linux one, e.g. PROC_SUPER_MAGIC).
    magic: core::sync::atomic::AtomicU32,
    /// Version of what a [`Kind::Pages`] file with this open-time token shows (see [`Synth::set_page_events`]).
    page_ver: spin::Once<fn(u64) -> u64>,
    /// How often attributes were set (`FileOps::dir_key`).
    sets: core::sync::atomic::AtomicU64,
    /// Lock-free revalidation memo: the table of published stamps and the key function (see [`Synth::set_memo_key`]).
    memo: MemoTab,
    memo_key: spin::Once<fn() -> Option<u64>>,
    waker: spin::Once<fn(u64)>,
}

fn memcpy(dst: *mut u8, src: *const u8, len: usize) -> usize {
    // SAFETY: host tests and kernel buffers only; the kernel wiring replaces this with a faulting-safe copy.
    unsafe { core::ptr::copy_nonoverlapping(src, dst, len) };
    0
}

pub const ROOT: u64 = 1;

impl Synth {
    pub fn new(name: &'static str) -> Arc<Synth> { Synth::with_copy(name, memcpy, memcpy) }

    pub fn with_copy(name: &'static str, copy_out: fn(*mut u8, *const u8, usize) -> usize,
                     copy_in: fn(*mut u8, *const u8, usize) -> usize) -> Arc<Synth> {
        let mut nodes = map();
        nodes.insert(ROOT, Node { parent: ROOT, name: Vec::new(), spec: Spec::dir(0o755), gen: 1, tok: 0, dead: false, dynamic: false,
            kids: Some(Kids::new()), ver: 0, mode: None, uid: None, gid: None, stamp: None, opens: 0, born: born_now(), next: Cell::new(0) });
        Arc::new(Synth { name, st: Mutex::new(St { nodes, next_ino: 2, handles: HTab::new(), tombs: map(), gen_floor: 0, rtombs: map(), dyn_new: 0, sweep_cursor: 0, stamp_pool: Vec::new(), seq_spare: [const { None }; SEQ_SPARE] }), copy_out, copy_in, caller: core::sync::atomic::AtomicUsize::new(0), caller_pid: core::sync::atomic::AtomicUsize::new(0), magic: core::sync::atomic::AtomicU32::new(SYNTH_MAGIC), page_ver: spin::Once::new(), sets: core::sync::atomic::AtomicU64::new(0),
            memo: MemoTab { slot: [const { core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()) }; MEMO_SLOTS] }, memo_key: spin::Once::new(), waker: spin::Once::new() })
    }

    /// Supply the current task's context for readers that carry none (positional reads through `read_user`).
    /// Allow the revalidation of provider directories whose `DirProvider::fresh` answered `Some(true)` to be remembered:
    /// `f` returns one number that changes whenever anything `fresh` depends on outside the tree changes (and `None` when it
    /// cannot say). A directory found fresh at key K stays fresh while the key is K and the node itself is unchanged.
    /// Set once, before the tree is served.
    pub fn set_memo_key(&self, f: fn() -> Option<u64>) { self.memo_key.call_once(|| f); }
    pub fn set_magic(&self, m: u32) { self.magic.store(m, core::sync::atomic::Ordering::Relaxed); }
    /// Only [`Kind::Pages`] files have a poll source in this tree (procfs: mounts, mountinfo); a write to any other file is no event
    /// for its pollers. `ver` gives the version of the table that an open file with this gate token shows: each open file has an
    /// event exactly when its own table changed. It is called under the tree's lock and only reads memory.
    pub fn set_page_events(&self, ver: fn(u64) -> u64) { self.page_ver.call_once(|| ver); }
    fn ver_of(&self, n: &Node, tok: u64) -> u64 {
        match self.page_ver.get() { Some(f) if matches!(n.spec.kind, Kind::Pages { .. }) => f(tok), _ => n.ver }
    }
    /// The events of an open file and its version, which is read once: a version that moves in between would take the event of a
    /// `Kind::Pages` file with the number of the one before, and an EPOLLET poller would never hear of it.
    fn poll_locked(&self, st: &mut St, ino: Ino, fh: Fh, ev: u32) -> R<(u32, u64)> {
        let base = ev & (POLLIN | POLLOUT);
        let n = st.nodes.get(&ino.0).ok_or(ESTALE)?;
        let pages = matches!(n.spec.kind, Kind::Pages { .. });
        let Some(h) = st.handles.get_mut(&fh.0) else { return Ok((if pages { ev & POLLIN } else { base }, 0)) };
        let ver = self.ver_of(n, h.tok);
        if h.seen == ver { return Ok((if pages { ev & POLLIN } else { base }, ver)); }
        if !pages { return Ok((base | POLLPRI | POLLERR, ver)); }
        // mounts, mountinfo: a change is reported once per open file and the poll itself takes it (Linux `mounts_poll`);
        // GLib and udisks read the table through another open.
        h.seen = ver;
        Ok(((ev & POLLIN) | POLLPRI | POLLERR, ver))
    }
    pub fn set_caller(&self, f: fn() -> Cx) { self.caller.store(f as usize, core::sync::atomic::Ordering::Release); }
    /// Like [`Synth::set_caller`] but only `Cx::pid` has to be right: used for link targets, which never look at credentials.
    pub fn set_caller_pid(&self, f: fn() -> Cx) { self.caller_pid.store(f as usize, core::sync::atomic::Ordering::Release); }
    fn caller_pid_cx(&self) -> Cx {
        match self.caller_pid.load(core::sync::atomic::Ordering::Acquire) {
            0 => self.caller_cx(),
            // SAFETY: only `set_caller_pid` stores a nonzero value, and it is a `fn() -> Cx`.
            f => unsafe { core::mem::transmute::<usize, fn() -> Cx>(f)() },
        }
    }
    fn caller_cx(&self) -> Cx {
        match self.caller.load(core::sync::atomic::Ordering::Acquire) {
            0 => Cx::root(),
            // SAFETY: only `set_caller` stores a nonzero value, and it is a `fn() -> Cx`.
            f => unsafe { core::mem::transmute::<usize, fn() -> Cx>(f)() },
        }
    }

    // ── tree building ───────────────────────────────────────────────────────────────────────

    /// Inode number and generation for a new node, `key` = (directory, name): a removed name comes back with its old number and
    /// a bumped generation, a fresh name gets a fresh number. `want`: the wanted inode number (0 = any); a number
    /// already taken by another node is not honoured.
    fn alloc_ino(st: &mut St, key: &(u64, Vec<u8>), want: u64) -> (u64, u32) {
        if want != 0 {
            let gen = st.tombs.remove(key).map_or(1, |(_, g)| g + 1);
            if want >= 2 && !st.nodes.contains_key(&want) { return (want, gen); }
        }
        if let Some((ino, gen)) = st.tombs.remove(key) { return (ino, gen + 1); }
        if let Some((ino, gen)) = st.rtombs.remove(key) { if !st.nodes.contains_key(&ino) { return (ino, gen + 1); } }
        let ino = st.next_ino; st.next_ino += 1;
        (ino, 1)
    }
    /// The next insert into the node table.
    fn need(st: &St) -> Need { Need::default().insert::<u64, Node>(st.nodes.len()) }

    /// Add (or replace) the static child `name` of directory `dir`; returns its inode number.
    pub fn add(&self, dir: u64, name: &[u8], spec: Spec) -> R<u64> { self.add_ino(dir, name, spec, 0) }

    /// [`Synth::add`] reporting inode number `ino` for a new node (0 = allocate).
    pub fn add_ino(&self, dir: u64, name: &[u8], spec: Spec, want: u64) -> R<u64> {
        let mut st = self.st.lock();
        let is_dir = matches!(spec.kind, Kind::Dir(_));
        if !matches!(st.nodes.get(&dir).map(|n| &n.spec.kind), Some(Kind::Dir(_))) { return Err(ENOTDIR); }
        if let Some(old) = st.nodes.get(&dir).and_then(|n| n.kids.as_ref()).and_then(|k| k.by_name.get(name)).copied() {
            let was_dir = matches!(st.nodes[&old].spec.kind, Kind::Dir(_));
            if was_dir || is_dir { return Err(EEXIST); }
            let n = st.nodes.get_mut(&old).unwrap();
            n.spec = spec; n.ver += 1;
            return Ok(old);
        }
        let kn = st.nodes[&dir].kids.as_ref().ok_or(ENOTDIR)?.by_seq.len();
        let _c = claim(Self::need(&st).insert::<Vec<u8>, u64>(kn).insert::<u64, u64>(kn)).ok_or(ENOMEM)?;
        let (name, key) = (room::copy(name).map_err(|_| ENOMEM)?, (dir, room::copy(name).map_err(|_| ENOMEM)?));
        let (ino, gen) = Self::alloc_ino(&mut st, &key, want);
        let kids = if is_dir { Some(Kids::new()) } else { None };
        st.nodes.insert(ino, Node { parent: dir, name, spec, gen, tok: 0, dead: false, dynamic: false, kids, ver: 0, mode: None, uid: None, gid: None, stamp: None, opens: 0, born: born_now(), next: Cell::new(0) });
        let k = st.nodes.get_mut(&dir).unwrap().kids.as_mut().unwrap();
        let seq = k.next_seq; k.next_seq += 1;
        k.by_name.insert(key.1, ino);
        k.by_seq.insert(seq, ino);
        if is_dir { k.ndirs += 1; }
        Ok(ino)
    }

    /// `add` by slash path below the root; missing parents are created as 0755 directories.
    pub fn add_path(&self, path: &str, spec: Spec) -> R<u64> {
        let mut dir = ROOT;
        let mut it = path.split('/').filter(|s| !s.is_empty()).peekable();
        while let Some(c) = it.next() {
            if it.peek().is_none() { return self.add(dir, c.as_bytes(), spec); }
            dir = match self.child(dir, c.as_bytes()) {
                Some(i) => i,
                None => self.add(dir, c.as_bytes(), Spec::dir(0o755))?,
            };
        }
        Err(EINVAL)
    }

    /// Static child of `dir` called `name`.
    pub fn child(&self, dir: u64, name: &[u8]) -> Option<u64> {
        self.st.lock().nodes.get(&dir)?.kids.as_ref()?.by_name.get(name).copied()
    }

    /// Resolve a slash path of static nodes.
    pub fn resolve(&self, path: &str) -> Option<u64> {
        let mut cur = ROOT;
        for c in path.split('/').filter(|s| !s.is_empty()) { cur = self.child(cur, c.as_bytes())?; }
        Some(cur)
    }

    /// Remove a static node (and its subtree). Open handles see ESTALE afterwards.
    pub fn remove(&self, dir: u64, name: &[u8]) -> R<()> {
        let mut st = self.st.lock();
        let ino = st.nodes.get(&dir).and_then(|n| n.kids.as_ref()).and_then(|k| k.by_name.get(name)).copied().ok_or(ENOENT)?;
        let was_dir = matches!(st.nodes[&ino].spec.kind, Kind::Dir(_));
        let k = st.nodes.get_mut(&dir).unwrap().kids.as_mut().unwrap();
        k.by_name.remove(name);
        k.by_seq.retain(|_, v| *v != ino);
        if was_dir { k.ndirs -= 1; }
        let mut todo = 0;
        st.chain(&mut todo, ino);
        while todo != 0 {
            let i = todo;
            let Some(n) = st.nodes.remove(&i) else { break };
            todo = n.next.get();
            stamp_reset(&n);
            if let Some(k) = &n.kids { for &c in k.by_name.values().chain(k.dyn_ids.values()) { st.chain(&mut todo, c); } }
            // Without memory for the entry the name gets a new number when it comes back; the old one is never used again.
            if let Some(_c) = claim(Need::default().insert::<(u64, Vec<u8>), (u64, u32)>(st.tombs.len())) { st.tombs.insert((n.parent, n.name), (i, n.gen)); }
        }
        Ok(())
    }

    /// Give directory `ino` a provider for dynamic children (static children stay). ENOTDIR for a non-directory, EEXIST when it has
    /// a provider already: a second one would take the first one's children away.
    pub fn set_provider(&self, ino: u64, p: Arc<dyn DirProvider>) -> R<()> {
        let mut st = self.st.lock();
        match st.nodes.get_mut(&ino).map(|n| &mut n.spec.kind) {
            Some(Kind::Dir(Some(_))) => Err(EEXIST),
            Some(Kind::Dir(slot)) => { *slot = Some(p); Ok(()) }
            _ => Err(ENOTDIR),
        }
    }

    /// Remove a static node by path.
    pub fn remove_path(&self, path: &str) -> R<()> {
        let (dir, name) = match path.rsplit_once('/') { Some((d, n)) => (self.resolve(d).ok_or(ENOENT)?, n), None => (ROOT, path) };
        self.remove(dir, name.as_bytes())
    }

    /// An attribute changed: pollers that already read the old value get `POLLPRI|POLLERR`.
    pub fn notify(&self, ino: u64) {
        let hit = { let mut st = self.st.lock(); match st.nodes.get_mut(&ino) { Some(n) => { n.ver += 1; true } None => false } };
        // After the version moved and outside the lock: a poller that probed the old version is woken, one that probes now sees the new.
        if hit { if let Some(w) = self.waker.get() { w(ino); } }
    }

    /// A mount table changed (its version already moved): wake the pollers of every [`Kind::Pages`] file. Those whose own table is
    /// the same find no event and sleep on.
    pub fn notify_pages(&self) {
        let mut hit: Vec<u64> = Vec::new();
        {
            let st = self.st.lock();
            for (&ino, n) in st.nodes.iter() {
                if !matches!(n.spec.kind, Kind::Pages { .. }) { continue; }
                // Without memory for the list only the wake is lost: the next poll sees the new version.
                if hit.try_reserve(1).is_ok() { hit.push(ino); }
            }
        }
        if let Some(w) = self.waker.get() { for ino in hit { w(ino); } }
    }

    /// The function `notify` calls (after the bump) to wake pollers parked on the node; the kernel wiring supplies it.
    pub fn set_waker(&self, f: fn(u64)) { self.waker.call_once(|| f); }

    /// A registry behind `path`'s subtree changed (push, not poll): every provider-made node below it is revalidated
    /// (vanished ones are forgotten, so the next lookup answers ENOENT) and an attribute whose text changed is
    /// `notify`'d, so pollers get `POLLPRI|POLLERR`. Unknown path: no-op.
    pub fn refresh(&self, path: &str) {
        let Some(root) = self.resolve(path) else { return };
        let dynamic = room::gather(|| self.st.lock(), |st| st.nodes.len(), |st, dynamic| {
            let mut todo = 0;
            st.chain(&mut todo, root);
            while let Some(n) = st.nodes.get(&todo) {
                todo = n.next.get();
                if let Some(k) = &n.kids {
                    for &c in k.dyn_ids.values() { dynamic.push(c); st.chain(&mut todo, c); }
                    for &c in k.by_name.values() { st.chain(&mut todo, c); }
                }
            }
        });
        for ino in dynamic {
            if self.revalidate_ev(ino, true).is_err() { continue; }
            self.notify(ino);
        }
    }

    pub fn len(&self) -> usize { self.st.lock().nodes.len() }

    // ── internals ───────────────────────────────────────────────────────────────────────────

    fn attr_of(&self, st: &St, ino: u64) -> R<Attr> {
        let n = st.nodes.get(&ino).ok_or(ESTALE)?;
        let perm = n.mode.unwrap_or(n.spec.mode) & 0o7777;
        let (fmt, size, nlink) = match &n.spec.kind {
            Kind::Dir(_) => (S_IFDIR, 0, 2 + n.kids.as_ref().map_or(0, |k| k.ndirs)),
            Kind::Attr { size, .. } | Kind::AttrCx { size, .. } | Kind::AttrTok { size, .. } => (S_IFREG, *size, 1),
            Kind::AttrBy { .. } | Kind::Seq { .. } | Kind::Window { .. } | Kind::Pages { .. } => (S_IFREG, 0, 1),
            Kind::Live { .. } => (S_IFREG, 0, 1),
            Kind::Bin(b) => (S_IFREG, b.len() as u64, 1),
            Kind::Link(LinkTarget::Fixed(t)) => (S_IFLNK, t.len() as u64, 1),
            // The text is made at readlink, perhaps another one for each reader: Linux reports size 0 (/proc/self).
            Kind::Link(LinkTarget::Dyn(_) | LinkTarget::DynCx(_)) => (S_IFLNK, 0, 1),
            Kind::Link(LinkTarget::Try(_, size)) => (S_IFLNK, *size as u64, 1),
        };
        // Nobody changes the mode of a link; /proc/<pid>/fd says in it how the descriptor is open.
        let perm = if fmt == S_IFLNK { n.spec.mode & 0o777 } else { perm };
        let t = CLOCK.get().map_or(n.born, |c| (c.shown)(n.born));
        Ok(Attr { mode: fmt | perm, nlink, uid: n.uid.unwrap_or(n.spec.uid), gid: n.gid.unwrap_or(n.spec.gid), size, blksize: 4096,
            gen: n.gen, attributes: if n.spec.gate.is_some() { ATTR_GATED | if n.spec.gate_wr { ATTR_GATE_WR } else { 0 } | if n.spec.gate_all { ATTR_GATE_ALL } else { 0 } } else { 0 },
            atime_ns: t, mtime_ns: t, ctime_ns: t, btime_ns: t, ..Default::default() })
    }

    /// The directory-entry type of node `ino` without building its attributes (no link-target call, no caller lookup).
    /// The entries of a complete listing in the form `ReadDirSink::blob` takes. None: no memory.
    fn listing_blob(acc: &[(alloc::borrow::Cow<'static, [u8]>, u64, DirKind, u64)]) -> Option<Vec<u8>> {
        let mut blob = Vec::new();
        blob.try_reserve_exact(acc.iter().map(|e| Self::rec_len(&e.0)).sum()).ok()?;
        for (name, ino, kind, next) in acc { Self::rec_put(&mut blob, name, *ino, *kind, *next); }
        Some(blob)
    }
    fn rec_len(name: &[u8]) -> usize { (19 + name.len() + 1 + 7) & !7 }
    /// One entry at the end of `blob`, which has room for it.
    fn rec_put(blob: &mut Vec<u8>, name: &[u8], ino: u64, kind: DirKind, next: u64) {
        let (len, end) = (Self::rec_len(name), blob.len() + Self::rec_len(name));
        blob.extend_from_slice(&ino.to_le_bytes());
        blob.extend_from_slice(&(DYN_COOKIE + next).to_le_bytes());
        blob.extend_from_slice(&(len as u16).to_le_bytes());
        blob.push(kind as u8);
        blob.extend_from_slice(name);
        blob.resize(end, 0);
    }
    fn dirkind_of(st: &St, ino: u64) -> R<DirKind> {
        let n = st.nodes.get(&ino).ok_or(ESTALE)?;
        Ok(match &n.spec.kind {
            Kind::Dir(_) => DirKind::from_mode(S_IFDIR),
            Kind::Link(_) => DirKind::from_mode(S_IFLNK),
            _ => DirKind::from_mode(S_IFREG),
        })
    }

    /// How long the serve layer may answer for the node without asking again.
    fn ttl_of(n: &Node) -> u64 { if n.spec.per_caller { 0 } else if n.dynamic || CLOCK.get().is_some_and(|c| !(c.set)()) { DYN_TTL_NS } else { TTL_FOREVER } }

    fn entry_of(&self, st: &St, ino: u64) -> R<Entry> {
        let attr = self.attr_of(st, ino)?;
        let n = &st.nodes[&ino];
        let ttl = Self::ttl_of(n);
        Ok(Entry { ino: Ino(ino), gen: Gen(n.gen), attr, entry_ttl_ns: ttl, attr_ttl_ns: ttl })
    }

    fn provider(st: &St, dir: u64) -> Option<Arc<dyn DirProvider>> {
        match &st.nodes.get(&dir)?.spec.kind { Kind::Dir(Some(p)) => Some(p.clone()), _ => None }
    }

    /// Intern provider child `name` of `dir` with `spec`: stable inode number, spec refreshed.
    /// ESTALE when `dir` is gone: callers ask the provider without the tree lock, and the directory may be dropped meanwhile.
    fn intern(st: &mut St, dir: u64, name: &[u8], spec: Spec, tok: u64, want: u64) -> R<u64> {
        if st.nodes.get(&dir).map_or(true, |n| n.kids.is_none()) { return Err(ESTALE); }
        let is_dir = matches!(spec.kind, Kind::Dir(_));
        if let Some(ino) = st.nodes.get(&dir).and_then(|n| n.kids.as_ref()).and_then(|k| k.dyn_ids.get(name)).copied() {
            let renewed = is_dir && st.nodes.get(&ino).map_or(false, |n| n.tok != tok);
            if renewed {
                // A different object under the same name (a reused pid): it gets a node, and so an inode number, of its own. A directory
                // handle taken on the old one then names a retired node and never reaches the new object's files.
                Self::retire_dyn(st, ino);
                if let Some(k) = st.nodes.get_mut(&dir).and_then(|n| n.kids.as_mut()) { k.dyn_ids.remove(name); k.listing = None; }
                if !Self::reap_dead(st, ino, true) {
                    // Still held (open handles or a child that is): it leaves the name map; the sweep and the last release drop it.
                    if let Some(n) = st.nodes.get_mut(&ino) { n.name = Vec::new(); n.parent = dir; }
                }
                if !st.rtombs.is_empty() { st.rtombs.remove(&(dir, room::copy(name).map_err(|_| ENOMEM)?)); }
                return Self::intern(st, dir, name, spec, tok, 0);
            }
            if let Some(k) = st.nodes.get_mut(&ino).and_then(|n| n.kids.as_mut()) { if renewed || !is_dir { k.listing = None; } }
            if let Some(n) = st.nodes.get_mut(&ino) {
                let same = core::mem::discriminant(&n.spec.kind) == core::mem::discriminant(&spec.kind);
                // Every lookup interns again: the stamp only goes when what a revalidation looks at actually changes.
                if n.tok != tok || n.dead || !same || n.spec.uid != spec.uid || n.spec.gid != spec.gid || n.spec.gate.is_some() != spec.gate.is_some() { stamp_reset(n); }
                if n.tok != tok || n.dead || !same { n.born = born_now(); }
                n.tok = tok;
                n.dead = false;
                if !same { n.gen += 1; if is_dir && n.kids.is_none() { n.kids = Some(Kids::new()); } }
                n.spec = spec;
                if !same {
                    RETIRE_EPOCH.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
                    if let Some(k) = st.nodes.get_mut(&dir).and_then(|n| n.kids.as_mut()) { k.nums = None; }
                }
                return Ok(ino);
            }
        }
        let kn = st.nodes.get(&dir).and_then(|n| n.kids.as_ref()).map_or(0, |k| k.dyn_ids.len());
        let _c = claim(Self::need(st).insert::<Vec<u8>, u64>(kn)).ok_or(ENOMEM)?;
        let (name, key) = (room::copy(name).map_err(|_| ENOMEM)?, (dir, room::copy(name).map_err(|_| ENOMEM)?));
        let (ino, gen) = Self::alloc_ino(st, &key, want);
        let gen = gen.max(st.gen_floor.wrapping_add(1).max(1));
        st.dyn_new += 1;
        st.nodes.insert(ino, Node { parent: dir, name, spec, gen, tok, dead: false, dynamic: true,
            kids: if is_dir { Some(Kids::new()) } else { None }, ver: 0, mode: None, uid: None, gid: None, stamp: None, opens: 0, born: born_now(), next: Cell::new(0) });
        if let Some(k) = st.nodes.get_mut(&dir).and_then(|n| n.kids.as_mut()) { k.dyn_ids.insert(key.1, ino); }
        Ok(ino)
    }

    /// The next children of `dir` when they are called by numbers and the tree has them all: one lock for the batch, and nothing is built.
    /// `old` is the listing kept from before and the [`RETIRE_EPOCH`], both read under one lock: with the same numbers now and no node retired
    /// since, its entries are the ones that would be made here.
    #[inline(never)]
    fn list_numbers(&self, dir: u64, p: &dyn DirProvider, cur: &mut u64, old: &(Option<Arc<NumList>>, u64), sink: &mut dyn DirSink) -> R<Listed> {
        let mut nums = [0usize; 64];
        let watch = if *cur == 0 && sink.relist() { p.watch() } else { None };
        let Some(n) = p.numbers(*cur, &mut nums) else { return Ok(Listed::Unknown) };
        if n == 0 { return Ok(Listed::End); }
        let epoch = || RETIRE_EPOCH.load(core::sync::atomic::Ordering::Acquire);
        let whole = *cur == 0 && n < NUMBERS_FULL;
        let kept = whole && old.0.as_ref().map_or(false, |l| l.nums[..] == nums[..n]) && old.1 == epoch();
        if let (true, Some(l)) = (kept, &old.0) {
            let last = DYN_COOKIE + nums[n - 1] as u64 + 1;
            if sink.blob(&l.recs, last) {
                if let Some(watch) = watch { sink.keep(Held { list: HeldList::Nums(l.clone()), last, epoch: old.1, watch }); }
                return Ok(Listed::End);
            }
        }
        let seen;
        let mut kids = [(0u64, DirKind::Unknown); 64];
        {
            let st = self.st.lock();
            let k = st.nodes.get(&dir).ok_or(ESTALE)?.kids.as_ref().ok_or(ENOTDIR)?;
            for (&x, kid) in nums[..n].iter().zip(kids.iter_mut()) {
                let Some(&i) = k.dyn_ids.get(num_text(x, &mut [0u8; 20])) else { return Ok(Listed::Unknown) };
                if st.nodes.get(&i).map_or(true, |c| c.dead) { return Ok(Listed::Unknown); }
                *kid = (i, Self::dirkind_of(&st, i)?);
            }
            seen = epoch();
        }
        for (&x, &(i, kind)) in nums[..n].iter().zip(&kids) {
            *cur = x as u64 + 1;
            if !sink.push(num_text(x, &mut [0u8; 20]), Ino(i), kind, DYN_COOKIE + *cur, None) { return Ok(Listed::End); }
        }
        if whole && !kept { self.keep_numbers(dir, &nums[..n], &kids[..n], seen); }
        Ok(if n < NUMBERS_FULL { Listed::End } else { Listed::More })
    }

    /// Keeps the whole listing `nums` of `dir`, whose nodes `kids` were read at [`RETIRE_EPOCH`] `seen`, for the next reader. Only a shortcut:
    /// without memory, or when a node was retired meanwhile, there is none.
    fn keep_numbers(&self, dir: u64, nums: &[usize], kids: &[(u64, DirKind)], seen: u64) {
        let (mut l, mut b) = (NumList { nums: Vec::new(), recs: Vec::new() }, [0u8; 20]);
        let len = nums.iter().map(|&x| Self::rec_len(num_text(x, &mut b))).sum();
        if l.nums.try_reserve_exact(nums.len()).is_err() || l.recs.try_reserve_exact(len).is_err() { return; }
        l.nums.extend_from_slice(nums);
        for (&x, &(i, kind)) in nums.iter().zip(kids) { Self::rec_put(&mut l.recs, num_text(x, &mut b), i, kind, x as u64 + 1); }
        let Ok(mut l) = room::arc(l).map(Some) else { return };
        let mut st = self.st.lock();
        if RETIRE_EPOCH.load(core::sync::atomic::Ordering::Acquire) == seen {
            if let Some(k) = st.nodes.get_mut(&dir).and_then(|n| n.kids.as_mut()) { core::mem::swap(&mut k.nums, &mut l); }
        }
        // The one that was there goes after the lock.
        drop(st);
        drop(l);
    }

    /// Is `n`, a child of `dir` that is no directory, as current at key `k` as `dir` is? (Then `DirProvider::lasting` decides.)
    fn by_parent(dir: &Node, n: &Node, k: u64) -> bool {
        !dir.dead && dir.spec.uid == n.spec.uid && dir.spec.gid == n.spec.gid && dir.stamp.map_or(false, |s| s.at(k))
    }

    /// The answer for `ino` without any lock: Some when it is stamped current at key `k` (see [`Stamp`]), true when it has no gate.
    fn stamped(&self, ino: u64, k: u64) -> Option<bool> {
        let o = core::sync::atomic::Ordering::Acquire;
        let sp = self.memo.slot[memo_idx(ino)].load(o);
        if sp.is_null() { return None; }
        // SAFETY: a published stamp is leaked and immutable apart from its atomics.
        let s = unsafe { &*sp };
        // A reaped node's stamp is recycled (`St::stamp_pool`): `ino` is read again after `v` and `g`, so a stamp that changed owner in
        // between (its `ino` store happens before the new number) never answers for the old node.
        if s.ino.load(o) != ino { return None; }
        let (v, g) = (s.v.load(o), s.g.load(o));
        if (v == k || g == k) && s.ino.load(o) == ino { Some(v == k) } else { None }
    }

    /// Refresh a provider-made node from its provider (ESTALE when it vanished).
    fn revalidate(&self, ino: u64) -> R<()> { self.revalidate_ev(ino, false).map(|_| ()) }

    /// A vanished node is never dropped (inode numbers are never reused): it is retired with a generation bump.
    /// Ok(true): the node was found current without a rebuild and is a directory with no gate (an open of it needs nothing else).
    fn revalidate_ev(&self, ino: u64, _forget: bool) -> R<bool> { self.revalidate_to(ino, None) }

    /// [`Synth::revalidate_ev`]; a link that no provider made (`self`), which is always current, leaves its target in `link`: one lock for both.
    fn revalidate_to(&self, ino: u64, link: Option<&mut Option<LinkTarget>>) -> R<bool> {
        // Names are short: copied to the stack for the common cheap check, to the heap only when the spec must be rebuilt.
        // Hit without any lock: stamped current at the key now in force (see `Stamp`).
        let key = match self.memo_key.get() { Some(f) => f(), None => None };
        if let Some(k) = key { if let Some(open) = self.stamped(ino, k) { return Ok(open); } }
        let mut nb = [0u8; 32];
        let (parent, name, p, otok, plain, is_dir, ouid, ogid, gated, pgated) = {
            let st = self.st.lock();
            let n = st.nodes.get(&ino).ok_or(ESTALE)?;
            if !n.dynamic {
                if let (Some(l), Kind::Link(t)) = (link, &n.spec.kind) { *l = Some(t.clone()); }
                return Ok(false);
            }
            let plain = !n.dead && n.name.len() <= nb.len();
            let gated = n.spec.gate.is_some();
            let is_dir = matches!(n.spec.kind, Kind::Dir(_));
            // A file is as fresh as its directory: the directory's stamp (valid at the current key) says the task is alive and its
            // owner is what the directory shows, so a file owned by the same ids needs no task lookup of its own.
            let pfresh = match key { Some(k) if plain && !is_dir && !gated => st.nodes.get(&n.parent).map_or(false, |pn| !pn.dead && pn.spec.uid == n.spec.uid && pn.spec.gid == n.spec.gid
                && pn.stamp.map_or(false, |s| s.v.load(core::sync::atomic::Ordering::Acquire) == k)), _ => false };
            if pfresh { return Ok(false); }
            // The same below a directory with a gate, where the provider says so.
            let pgated = match key { Some(k) if plain && !is_dir && !gated && !n.spec.per_caller => st.nodes.get(&n.parent).map_or(false, |pn| Self::by_parent(pn, n, k)), _ => false };
            if plain { nb[..n.name.len()].copy_from_slice(&n.name); }
            (n.parent, if plain { Vec::new() } else { n.name.clone() }, Self::provider(&st, n.parent), n.tok, if plain { n.name.len() } else { 0 }, is_dir, n.spec.uid, n.spec.gid, gated, pgated)
        };
        let p = p.ok_or(ESTALE)?;
        if pgated && p.lasting() { return Ok(false); }
        let name = if plain != 0 {
            if is_dir { if p.fresh(&nb[..plain], otok, ouid, ogid) == Some(true) {
                // The key was read before the check: whatever changed after that moves the key and the stamp stops matching.
                if let Some(k) = key { self.publish_stamp(&mut self.st.lock(), ino, k, otok, ouid, ogid); }
                // `true` lets the open skip the gate: never for a gated directory.
                return Ok(!gated);
            } }
            else {
                match p.fresh(&nb[..plain], otok, ouid, ogid) {
                    Some(true) => return Ok(false),
                    Some(false) => {}
                    None => if !gated && p.alive(&nb[..plain]) == Some(true) && p.token(&nb[..plain]) == otok { return Ok(false); },
                }
            }
            nb[..plain].to_vec()
        } else { name };
        match p.lookup_key(&name) {
            Some(spec) => { let tok = p.token(&name); let want = 0; /* the node exists: its dyn_ids entry names it, the number is never recomputed */ let mut st = self.st.lock(); if st.nodes.contains_key(&ino) { Self::intern(&mut st, parent, &name, spec, tok, want)?; } Ok(false) }
            None => {
                let mut st = self.st.lock();
                Self::retire_dyn(&mut st, ino);
                Self::reap_dead(&mut st, ino, true);
                Err(ESTALE)
            }
        }
    }

    /// Stamp `ino` as fresh at key `k`, only if the node is still exactly what the check above looked at (the tree lock orders
    /// this against every writer of the node, which resets the stamp).
    fn publish_stamp(&self, st: &mut St, ino: u64, k: u64, tok: u64, uid: u32, gid: u32) {
        let same = |n: &Node| n.dynamic && !n.dead && n.tok == tok && n.spec.uid == uid && n.spec.gid == gid && matches!(n.spec.kind, Kind::Dir(_));
        if !st.nodes.get(&ino).map_or(false, same) { return; }
        let pool = if st.nodes.get(&ino).map_or(false, |n| n.stamp.is_none()) { st.stamp_pool.pop() } else { None };
        let Some(n) = st.nodes.get_mut(&ino) else { return };
        let s: &'static Stamp = match n.stamp { Some(s) => s, None => {
            let s: &'static Stamp = match pool {
                Some(s) => { s.clear(); s.ino.store(ino, core::sync::atomic::Ordering::Release); s }
                // Without a stamp the next check asks the provider again.
                None => match try_box(Stamp { ino: core::sync::atomic::AtomicU64::new(ino), v: core::sync::atomic::AtomicU64::new(0), g: core::sync::atomic::AtomicU64::new(0) }) { Some(b) => alloc::boxed::Box::leak(b), None => return },
            };
            n.stamp = Some(s); s } };
        // (`stamp_reset` ran when the node got its gate or lost it, so the other number is 0.)
        if n.spec.gate.is_some() { &s.g } else { &s.v }.store(k, core::sync::atomic::Ordering::Release);
        self.memo.slot[memo_idx(ino)].store(s as *const Stamp as *mut Stamp, core::sync::atomic::Ordering::Release);
    }

    /// A provider node vanished but stays interned (its inode number is never reused): bump the generation of it and
    /// of every provider child, so handles taken before the removal stay ESTALE after the node is re-added.
    fn retire_dyn(st: &mut St, ino: u64) {
        RETIRE_EPOCH.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        let parent = st.nodes.get(&ino).map_or(0, |n| n.parent);
        if let Some(k) = st.nodes.get_mut(&parent).and_then(|n| n.kids.as_mut()) { k.nums = None; }
        let mut todo = 0;
        st.chain(&mut todo, ino);
        while todo != 0 {
            let i = todo;
            if let Some(n) = st.nodes.get_mut(&i) {
                todo = n.next.get();
                stamp_reset(n);
                if !n.dead { n.gen += 1; n.dead = true; n.opens = st.handles.slots.iter().filter(|e| e.1.as_ref().map_or(false, |h| h.ino == i)).count() as u32; }
                if let Some(k) = n.kids.as_mut() { k.listing = None; k.nums = None; }
            }
            if let Some(k) = st.nodes.get(&i).and_then(|n| n.kids.as_ref()) { for &c in k.dyn_ids.values() { st.chain(&mut todo, c); } }
        }
    }

    /// Drop the retired nodes of the subtree at `ino` (itself too when `self_too`) that have no open handle. Inode numbers are
    /// never handed out twice (see `gen_floor`), so a handle or dentry that still names a dropped node gets ESTALE.
    /// Returns true when `ino` itself was dropped.
    fn reap_dead(st: &mut St, ino: u64, self_too: bool) -> bool {
        // The subtree, each node before the one above it: a node is on `todo` until it goes to `done`.
        let (mut todo, mut done) = (0, 0);
        st.chain(&mut todo, ino);
        while let Some(n) = st.nodes.get(&todo) {
            let i = todo;
            todo = n.next.get();
            st.chain(&mut done, i);
            if let Some(k) = &n.kids { for &c in k.dyn_ids.values() { st.chain(&mut todo, c); } }
        }
        while let Some(n) = st.nodes.get(&done) {
            let i = done;
            done = n.next.get();
            if i == ino && !self_too { return false; }
            let free = n.dead && n.opens == 0 && n.dynamic && n.kids.as_ref().map_or(true, |k| k.dyn_ids.is_empty() && k.by_name.is_empty());
            if free { Self::drop_dead(st, i); }
            if i == ino { return free; }
        }
        false
    }
    /// Take the retired node `ino` out of the tables.
    fn drop_dead(st: &mut St, ino: u64) {
        let Some(n) = st.nodes.remove(&ino) else { return };
        stamp_reset(&n);
        st.gen_floor = st.gen_floor.max(n.gen);
        if let Some(s) = n.stamp { let _ = room::push(&mut st.stamp_pool, s); }
        if let Some(k) = st.nodes.get_mut(&n.parent).and_then(|p| p.kids.as_mut()) { if k.dyn_ids.get(&n.name) == Some(&ino) { k.dyn_ids.remove(&n.name); } k.listing = None; }
        if st.rtombs.len() >= RTOMBS_MAX { st.rtombs.clear(); }
        // Without memory for the entry the name gets a new number when it comes back.
        if let Some(_c) = claim(Need::default().insert::<(u64, Vec<u8>), (u64, u32)>(st.rtombs.len())) { st.rtombs.insert((n.parent, n.name), (ino, n.gen)); }
    }

    /// Drop `ino` if it is a retired node nothing holds, then its parent while that one is retired and empty too (the last
    /// handle of a process that died long ago closes: its directory goes with it).
    fn reap_chain(st: &mut St, ino: u64) {
        let mut cur = ino;
        loop {
            let Some(parent) = st.nodes.get(&cur).map(|n| n.parent) else { return };
            if !Self::reap_dead(st, cur, true) || parent == cur { return; }
            cur = parent;
        }
    }

    /// One bounded step of the sweep for vanished provider nodes: looks at a few nodes after the cursor (two per node created since
    /// the last step), revalidates the live provider directories among them (a vanished one is retired and, with no open handle,
    /// dropped with its subtree) and drops retired nodes nothing holds. The cost stays O(1) per created node; the cursor wraps.
    fn sweep_step(&self) {
        // What finds no room in the lists is looked at again on the next round.
        let mut dirs: Vec<u64> = Vec::new();
        let mut dead: Vec<u64> = Vec::new();
        {
            let mut st = self.st.lock();
            let budget = (st.dyn_new as usize * 2).clamp(32, 256);
            st.dyn_new = 0;
            let (mut seen, mut last) = (0usize, st.sweep_cursor);
            for (i, n) in st.nodes.range(last + 1..) {
                seen += 1; last = *i;
                if n.dynamic {
                    if n.dead { if n.opens == 0 { let _ = room::push(&mut dead, *i); } }
                    else if matches!(n.spec.kind, Kind::Dir(_)) { let _ = room::push(&mut dirs, *i); }
                }
                if seen >= budget { break; }
            }
            st.sweep_cursor = if seen < budget { 0 } else { last };
        }
        if !dead.is_empty() { let mut st = self.st.lock(); for i in dead { Self::reap_chain(&mut st, i); } }
        for ino in dirs { let _ = self.revalidate_ev(ino, true); }
    }

    /// A handle names the node generation it was opened on: ESRCH once the object behind it was retired (the process exited and its
    /// pid may have come back as another one), never the new object's data. Only a handle's first read of a snapshot asks.
    fn handle_current(&self, ino: u64, hgen: u32, hpar: u64, hep: u64) -> R<()> {
        // Fast path, no lock: nothing was retired anywhere since the open, and the directory is still stamped current.
        let ep = core::sync::atomic::Ordering::Acquire;
        if RETIRE_EPOCH.load(ep) == hep && matches!(self.revalidate_ev(hpar, false), Ok(true)) && RETIRE_EPOCH.load(ep) == hep { return Ok(()); }
        let (parent, dynamic, gen) = { let st = self.st.lock(); let n = st.nodes.get(&ino).ok_or(ESTALE)?; (n.parent, n.dynamic, n.gen) };
        if gen != hgen { return Err(ESRCH); }
        if !dynamic { return Ok(()); }
        // The directory's own revalidation (token = start identity of the task) retires a replaced or vanished process's files.
        if matches!(self.revalidate_ev(parent, false), Ok(true)) { return Ok(()); }
        let st = self.st.lock();
        match st.nodes.get(&ino) { Some(n) if n.gen == hgen => Ok(()), Some(_) => Err(ESRCH), None => Err(ESTALE) }
    }

    fn kind_of(&self, ino: u64) -> R<(Kind, u64)> {
        let st = self.st.lock();
        let n = st.nodes.get(&ino).ok_or(ESTALE)?;
        Ok((n.spec.kind.clone(), n.ver))
    }

    fn snapshot(&self, kind: Kind, ver: u64, cx: &Cx, tok: u64) -> R<(Snap, u64)> {
        match kind {
            Kind::Attr { show: Some(f), .. } => { let mut v = Vec::new(); f(&mut v); Ok((Snap::Flat(v), ver)) }
            Kind::AttrCx { show: f, .. } | Kind::AttrBy { show: f, .. } => { let mut v = Vec::new(); f(&mut v, cx); Ok((Snap::Flat(v), ver)) }
            Kind::AttrTok { show: f, .. } => { let mut v = Vec::new(); f(&mut v, cx, tok)?; Ok((Snap::Flat(v), ver)) }
            Kind::Pages { show: f } => { let mut t = Text::new(); f(&mut t, cx, tok)?; if t.oom() { return Err(ENOMEM); } Ok((Snap::Pages(t), ver)) }
            Kind::Seq { .. } | Kind::Window { .. } => Err(EIO), // never read through a snapshot
            Kind::Live { .. } => Err(EIO), // nor this
            Kind::Attr { show: None, .. } => Err(EIO),
            Kind::Bin(b) => Ok((Snap::Bin(b), ver)),
            Kind::Dir(_) => Err(EISDIR),
            Kind::Link(_) => Err(EINVAL),
        }
    }

    fn read_window(&self, snap: &Snap, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let mut done = 0usize;
        while done < len {
            let part = snap.at((off as usize).saturating_add(done));
            let n = part.len().min(len - done);
            if n == 0 { break; }
            let left = (self.copy_out)(dst.wrapping_add(done), part.as_ptr(), n);
            done += n - left.min(n);
            if left != 0 { if done == 0 { return Err(EFAULT); } break; }
        }
        Ok(done)
    }

    /// `len` bytes at `off` through a buffer of one page; `step` moves a piece, `buf` and its place in the caller's memory, and
    /// says how much of it went. An error counts only when nothing was moved before.
    fn live_rw(off: u64, len: usize, mut step: impl FnMut(u64, &mut [u8], usize) -> R<usize>) -> R<usize> {
        const PIECE: usize = 4096;
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(len.min(PIECE)).map_err(|_| ENOMEM)?;
        buf.resize(len.min(PIECE), 0);
        let mut done = 0usize;
        while done < len {
            let Some(at) = off.checked_add(done as u64) else { break };
            // Pieces end where pages end: what is missing is missing by the page.
            let n = (PIECE - at as usize % PIECE).min(len - done);
            match step(at, &mut buf[..n], done) {
                Ok(k) => { done += k; if k < n { break; } }
                Err(e) => return if done == 0 { Err(e) } else { Ok(done) },
            }
        }
        Ok(done)
    }

    /// Read `len` bytes at `off` of a [`Kind::Window`] file, a piece at a time. Errors only when nothing was read.
    fn read_win(&self, read: &WinRead, cx: &Cx, tok: u64, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let mut buf = Vec::new();
        if buf.try_reserve_exact(len.min(SEQ_PIECE)).is_err() { return Err(ENOMEM); }
        let mut done = 0usize;
        while done < len {
            buf.clear();
            let Some(at) = off.checked_add(done as u64) else { break };
            match read(at, len - done, &mut buf, cx, tok) { Ok(()) => {} Err(e) if done == 0 => return Err(e), Err(_) => break }
            let n = buf.len().min(len - done);
            if n == 0 { break; }
            let left = (self.copy_out)(dst.wrapping_add(done), buf.as_ptr(), n);
            done += n - left.min(n);
            if left != 0 { if done == 0 { return Err(EFAULT); } break; }
        }
        Ok(done)
    }

    /// Read `len` bytes at `off` of a [`Kind::Seq`] file from the state `s`, which goes back to the beginning when it does not
    /// stand at `off` (offset 0 always does: a new pass sees the present). ENOMEM and other errors only when nothing was read.
    fn read_seq(&self, s: &mut SeqSt, cx: &Cx, tok: u64, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        if off == 0 || off < s.base { s.cur = SeqCur::default(); s.buf.clear(); s.base = 0; s.eof = false; }
        let (mut done, mut err) = (0usize, None);
        while done < len {
            let at = off + done as u64 - s.base;
            if at < s.buf.len() as u64 {
                let part = &s.buf[at as usize..];
                let n = part.len().min(len - done);
                let left = (self.copy_out)(dst.wrapping_add(done), part.as_ptr(), n);
                done += n - left.min(n);
                if left != 0 { err = Some(EFAULT); break; }
                continue;
            }
            if s.eof { break; }
            s.base += s.buf.len() as u64;
            s.buf.clear();
            if s.buf.capacity() > 2 * SEQ_PIECE { s.buf = Vec::new(); } // one long record does not keep its memory
            if s.buf.try_reserve_exact(SEQ_PIECE).is_err() { err = Some(ENOMEM); break; }
            let pos = s.cur.pos;
            match (s.next)(&mut s.cur, &mut s.buf, cx, tok) {
                Ok(more) => { s.eof = !more; if s.eof { s.cur.aux = None; } }
                Err(e) => { s.buf.clear(); s.cur = SeqCur { pos, aux: None }; err = Some(e); break; }
            }
        }
        match err { Some(e) if done == 0 => Err(e), _ => Ok(done) }
    }
}


/// The filesystem type: `get_tree` hands out a fresh empty tree populated by `populate`.
pub struct SynthType { pub name: &'static str, pub populate: fn(&Arc<Synth>) }
impl FsType for SynthType {
    fn name(&self) -> &'static str { self.name }
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(0) }
    fn params(&self) -> &'static [FsParam] { &[] }
    fn get_tree(&self, _ctx: &FsContext) -> R<Arc<dyn Fs>> {
        let s = Synth::new(self.name);
        (self.populate)(&s);
        Ok(s)
    }
}

impl SuperOps for Synth {
    fn info(&self) -> FsInfo {
        FsInfo { magic: self.magic.load(core::sync::atomic::Ordering::Relaxed), name: self.name, features: FsFeatures(FsFeatures::NO_CACHE | FsFeatures::HANDLE_READ), wpolicy: WritePolicy::Through,
            blksize: 4096, max_file: 1 << 31, time_gran_ns: 1, name_max: 255 }
    }
    fn root(&self) -> Ino { Ino(ROOT) }
    fn statfs(&self) -> R<StatFs> { Ok(StatFs { magic: self.magic.load(core::sync::atomic::Ordering::Relaxed), bsize: 4096, namelen: 255, frsize: 4096, ..Default::default() }) }
    fn sync_fs(&self, _wait: bool) -> R<()> { Ok(()) }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        self.revalidate(ino.0)?;
        let st = self.st.lock();
        let a = self.attr_of(&st, ino.0)?;
        if gen.0 != 0 && a.gen != gen.0 { return Err(ESTALE); }
        Ok(a)
    }
    fn trait_mutations(&self) -> bool { true }
}

impl InodeOps for Synth {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        // Read first: what is stamped with it was current then.
        let now = match self.memo_key.get() { Some(f) => f(), None => None };
        let (prov, quick) = {
            let st = self.st.lock();
            let d = st.nodes.get(&dir.0).ok_or(ESTALE)?;
            // A directory handle on a retired node (the process is gone, or its pid went to another one) finds nothing.
            if d.dead { return Err(ENOENT); }
            let k = d.kids.as_ref().ok_or(ENOTDIR)?;
            if let Some(&i) = k.by_name.get(name) { return self.entry_of(&st, i); }
            // A child known to be current at this key; `true`: only if the provider says that it lasts as long as the directory.
            let quick = now.and_then(|k| {
                let i = *d.kids.as_ref()?.dyn_ids.get(name)?;
                let n = st.nodes.get(&i).filter(|n| !n.dead)?;
                let own = n.stamp.map_or(false, |s| s.at(k));
                if !own && (matches!(n.spec.kind, Kind::Dir(_)) || n.spec.gate.is_some() || n.spec.per_caller || !Self::by_parent(d, n, k)) { return None; }
                Some((self.entry_of(&st, i).ok()?, !own))
            });
            (Self::provider(&st, dir.0), quick)
        };
        let p = prov.ok_or(ENOENT)?;
        let key = p.key(name);
        // (Found under its name, so not for a child that is kept under another key.)
        if let (Some((e, by_dir)), None) = (quick, &key) { if !by_dir || p.lasting() { return Ok(e); } }
        let key = key.as_deref().unwrap_or(name);
        // A child that is what the provider would build again is not built again.
        let have = |st: &St| -> Option<(u64, u64, u32, u32)> {
            let d = st.nodes.get(&dir.0).filter(|d| !d.dead)?;
            let i = *d.kids.as_ref()?.dyn_ids.get(key)?;
            let n = st.nodes.get(&i).filter(|n| !n.dead)?;
            Some((i, n.tok, n.spec.uid, n.spec.gid))
        };
        let seen = have(&self.st.lock());
        if let Some((i, tok, uid, gid)) = seen {
            if p.fresh(key, tok, uid, gid) == Some(true) {
                // Asked without the lock: the answer is for the node as it was.
                let mut st = self.st.lock();
                if have(&st) == seen {
                    if let Some(k) = now { self.publish_stamp(&mut st, i, k, tok, uid, gid); }
                    return self.entry_of(&st, i);
                }
            }
        }
        match p.lookup(name) {
            Some(spec) => { let (tok, want) = (p.token(key), p.ino_of(key)); let mut st = self.st.lock();
                // The provider was asked without the lock: the directory may have been retired since, and then it has no names.
                if st.nodes.get(&dir.0).map_or(true, |d| d.dead) { return Err(ENOENT); }
                let i = Self::intern(&mut st, dir.0, key, spec, tok, want)?; self.entry_of(&st, i) }
            None => Err(ENOENT),
        }
    }
    fn lookup2(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Lookup> {
        match self.lookup(dir, name, cx) {
            Ok(e) => Ok(Lookup::Pos(e)),
            Err(e) if e == ENOENT => {
                let p = Self::provider(&self.st.lock(), dir.0);
                Ok(Lookup::Neg(p.map(|p| if p.per_caller() { 0 } else { DYN_TTL_NS })))
            }
            Err(e) => Err(e),
        }
    }
    fn getattr(&self, ino: Ino) -> R<Attr> { self.getattr_ttl(ino).map(|a| a.0) }
    fn getattr_ttl(&self, ino: Ino) -> R<(Attr, u64)> {
        let there = self.revalidate(ino.0);
        let st = self.st.lock();
        // An open live file outlasts what it was opened by, and says itself what is left: its attributes are the last ones known.
        if let Err(e) = there {
            let open = st.nodes.get(&ino.0).is_some_and(|n| n.dead && n.opens > 0 && matches!(n.spec.kind, Kind::Live { .. }));
            return if open { Ok((self.attr_of(&st, ino.0)?, 0)) } else { Err(e) };
        }
        let a = self.attr_of(&st, ino.0)?;
        Ok((a, Self::ttl_of(&st.nodes[&ino.0])))
    }
    fn setattr(&self, ino: Ino, sa: &SetAttr, _cx: &Cx) -> R<Attr> {
        // sa::SIZE (O_TRUNC) is ignored like Linux kernfs: attributes have no stored length.
        let mut st = self.st.lock();
        let a = self.attr_of(&st, ino.0)?;
        if !sa.same(a.uid, a.gid, a.mode) { return Err(EAGAIN); }
        let n = st.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        if sa.mask & sa::MODE != 0 { n.mode = Some(sa.mode & 0o7777); }
        if sa.mask & sa::UID != 0 { n.uid = Some(sa.uid); }
        if sa.mask & sa::GID != 0 { n.gid = Some(sa.gid); }
        self.sets.fetch_add(1, core::sync::atomic::Ordering::Release);
        self.attr_of(&st, ino.0)
    }
    fn readdir(&self, dir: Ino, cookie: u64, plus: bool, sink: &mut dyn DirSink) -> R<()> {
        // A provider-made directory that vanished (or was replaced by another object under the same name) lists nothing.
        // One lock for the provider, the cached listing and whether the node has static children.
        let (prov, lst, nums, has_static) = {
            let st = self.st.lock();
            let n = st.nodes.get(&dir.0);
            let p = match n.map(|n| &n.spec.kind) { Some(Kind::Dir(Some(p))) => Some(p.clone()), _ => None };
            let k = n.and_then(|n| n.kids.as_ref());
            let nums = k.filter(|_| cookie <= DYN_COOKIE).and_then(|k| k.nums.clone());
            (p, k.and_then(|k| k.listing.clone()), (nums, RETIRE_EPOCH.load(core::sync::atomic::Ordering::Acquire)), k.map_or(false, |k| !k.by_seq.is_empty()))
        };
        let lkey = prov.as_ref().and_then(|p| p.listing_key());
        // A listing with attributes shows those of now, so it is not replayed where the provider gives them with the names.
        let lst = lst.filter(|l| Some(l.0) == lkey && !(plus && prov.as_ref().map_or(false, |p| p.full_batches())));
        // At the end of a cached complete listing (its key names the task table generation, so the directory is still alive and
        // the same object): nothing more to list, no revalidation needed.
        if cookie > DYN_COOKIE {
            if let Some(l) = &lst { if l.1.last().map_or(false, |e| e.3 <= cookie - DYN_COOKIE) { return Ok(()); } }
        }
        // A key-matching cached listing of a directory with no static children already proves the directory is alive and the same
        // object (the key moves with the task table generation), so the revalidation is skipped for the replay.
        if !(lst.is_some() && !has_static) { self.revalidate(dir.0)?; }
        // Static children, by creation order. The lock is dropped between entries only for providers.
        if cookie < DYN_COOKIE && (has_static || prov.is_none()) {
            let st = self.st.lock();
            let d = st.nodes.get(&dir.0).ok_or(ESTALE)?;
            let k = d.kids.as_ref().ok_or(ENOTDIR)?;
            for (&seq, &ino) in k.by_seq.range(cookie + 1..) {
                let n = &st.nodes[&ino];
                if plus {
                    let e = self.entry_of(&st, ino)?;
                    if !sink.push(&n.name, Ino(ino), DirKind::from_mode(e.attr.mode), seq, Some(e)) { return Ok(()); }
                } else if !sink.push(&n.name, Ino(ino), Self::dirkind_of(&st, ino)?, seq, None) { return Ok(()); }
            }
        }
        let p = match prov { Some(p) => p, None => return Ok(()) };
        let mut cur = cookie.saturating_sub(DYN_COOKIE);
        if let Some(l) = lst {
            // A complete listing cached with the node: replayed with no provider call (the revalidation above already proved
            // the directory is alive and the same object).
            let last = DYN_COOKIE + l.1.last().map_or(0, |e| e.3);
            if !plus && cur == 0 && sink.blob(&l.2, last) {
                if let Some(key) = p.listing_now().filter(|_| !has_static && l.2.len() <= HELD_MAX && sink.relist()) {
                    let watch = Watch { gen: None, seen: 0, key, at: l.0 };
                    sink.keep(Held { list: HeldList::Names(l), last, epoch: nums.1, watch });
                }
                return Ok(());
            }
            let st = self.st.lock();
            for (name, ino, kind, next) in l.1.iter().filter(|e| e.3 > cur) {
                let c = DYN_COOKIE + *next;
                if plus {
                    let e = self.entry_of(&st, *ino)?;
                    if !sink.push(name, Ino(*ino), DirKind::from_mode(e.attr.mode), c, Some(e)) { return Ok(()); }
                } else if !sink.push(name, Ino(*ino), *kind, c, None) { return Ok(()); }
            }
            return Ok(());
        }
        let mut acc: Vec<(alloc::borrow::Cow<'static, [u8]>, u64, DirKind, u64)> = Vec::new();
        let mut record = lkey.is_some() && cur == 0;
        const BATCH: usize = 64;
        let mut batch: Vec<DirEnt> = Vec::new();
        loop {
            // (A pass that is remembered for the next reader takes the way below.)
            if !plus && !record {
                match self.list_numbers(dir.0, &*p, &mut cur, &nums, sink)? { Listed::More => continue, Listed::End => return Ok(()), Listed::Unknown => {} }
            }
            batch.clear();
            {
                // The provider allocates, so the lock is taken for each name only.
                let known = |name: &[u8]| -> Option<u64> {
                    // A listing with attributes shows those of now.
                    if plus && p.full_batches() { return None; }
                    let key = p.key(name);
                    let st = self.st.lock();
                    let ino = *st.nodes.get(&dir.0)?.kids.as_ref()?.dyn_ids.get(key.as_deref().unwrap_or(name))?;
                    let n = st.nodes.get(&ino)?;
                    if n.dead { None } else { Some(n.tok) }
                };
                p.dir_ents(cur, BATCH, &known, &mut batch);
            }
            if batch.is_empty() { break; }
            let last = batch.len() < BATCH && p.full_batches();
            for DirEnt { next, name, spec, tok, ino: want } in batch.drain(..) {
                cur = next;
                let key = p.key(&name);
                let key = key.as_deref().unwrap_or(&name);
                let mut st = self.st.lock();
                if !st.nodes.contains_key(&dir.0) { return Err(ESTALE); }
                let ino = match spec {
                    Some(spec) => Self::intern(&mut st, dir.0, key, spec, tok, want)?,
                    None => match st.nodes.get(&dir.0).and_then(|n| n.kids.as_ref()).and_then(|k| k.dyn_ids.get(key)).copied() {
                        Some(i) => i,
                        // Dropped since the provider asked for it: looked up again, for the name may be there still.
                        None => {
                            drop(st);
                            record = false;
                            let Some(spec) = p.lookup_key(key) else { continue };
                            let (tok, want) = (p.token(key), p.ino_of(key));
                            st = self.st.lock();
                            if !st.nodes.contains_key(&dir.0) { return Err(ESTALE); }
                            Self::intern(&mut st, dir.0, key, spec, tok, want)?
                        }
                    },
                };
                let kind = Self::dirkind_of(&st, ino)?;
                let e = if plus { Some(self.entry_of(&st, ino)?) } else { None };
                drop(st);
                if !sink.push(&name, Ino(ino), e.as_ref().map_or(kind, |e| DirKind::from_mode(e.attr.mode)), DYN_COOKIE + cur, e) { return Ok(()); }
                if acc.len() >= LISTING_MAX { record = false; acc = Vec::new(); }
                if record { acc.push((name, ino, kind, cur)); }
            }
            if last { break; }
        }
        if record && !acc.is_empty() {
            // Only a shortcut for the next reader: without memory for it, there is none. Made without the lock.
            if let Some((key, l)) = lkey.and_then(|key| Some((key, Self::listing_blob(&acc)?))) {
                let new = crate::room::arc((key, acc, l)).ok();
                let mut st = self.st.lock();
                let old = match st.nodes.get_mut(&dir.0).and_then(|n| n.kids.as_mut()) { Some(k) if new.is_some() => core::mem::replace(&mut k.listing, new), _ => None };
                drop(st);
                drop(old);
            }
        }
        Ok(())
    }
    fn gate(&self, ino: Ino, a: Access, cx: &Cx) -> R<()> {
        let g = { let st = self.st.lock(); st.nodes.get(&ino.0).ok_or(ESTALE)?.spec.gate.clone() };
        match g { Some(g) => g(a, cx).map(|_| ()), None => Ok(()) }
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let mut link = None;
        self.revalidate_to(ino.0, Some(&mut link))?;
        let t = match link {
            Some(t) => t,
            None => { let st = self.st.lock(); match &st.nodes.get(&ino.0).ok_or(ESTALE)?.spec.kind { Kind::Link(t) => t.clone(), _ => return Err(EINVAL) } }
        };
        match t { LinkTarget::Fixed(v) => out.extend_from_slice(&v), LinkTarget::Dyn(f) => f(out), LinkTarget::DynCx(f) => f(out, &self.caller_pid_cx()),
            LinkTarget::Try(f, _) => return f(out, &self.caller_pid_cx()) }
        Ok(())
    }
    fn create(&self, _d: Ino, _n: &[u8], _nn: NewNode<'_>, _m: u32, _cx: &Cx) -> R<Entry> { Err(EPERM) }
    fn link(&self, _i: Ino, _d: Ino, _n: &[u8], _cx: &Cx) -> R<Entry> { Err(EPERM) }
    fn unlink(&self, _d: Ino, _n: &[u8], _rmdir: bool, _cx: &Cx) -> R<()> { Err(EPERM) }
    fn rename(&self, _od: Ino, _on: &[u8], _nd: Ino, _nn: &[u8], _f: RenameFlags, _cx: &Cx) -> R<()> { Err(EPERM) }
}

impl FileOps for Synth {
    fn open_dir_fast(&self, ino: Ino) -> Option<(Fh, OpenFlags)> {
        // Answered from the stamp or not at all: `open` does the rest, and would do it again.
        if self.stamped(ino.0, match self.memo_key.get() { Some(f) => f()?, None => return None })? { Some((Fh(0), OpenFlags::default())) } else { None }
    }
    fn dir_key(&self) -> Option<(u64, u64)> {
        let sets = self.sets.load(core::sync::atomic::Ordering::Acquire);
        Some((self.memo_key.get()?()?, sets))
    }
    fn dir_lasting(&self, ino: Ino) -> bool {
        let st = self.st.lock();
        let Ok(a) = self.attr_of(&st, ino.0) else { return false };
        if !a.is_dir() && a.kind() != S_IFREG || a.attributes & ATTR_GATE_ALL == 0 && a.mode & 0o444 != 0o444 { return false; }
        let mut at = ino.0;
        for _ in 0..16 {
            if at == ROOT { return true; }
            let Some(n) = st.nodes.get(&at).filter(|n| !n.dead) else { return false };
            at = n.parent;
            let own = n.spec.gate_dir && n.spec.gate.is_some();
            if !st.nodes.get(&at).is_some_and(|p| p.spec.gate.is_none() || own) || !self.attr_of(&st, at).is_ok_and(|a| a.mode & 0o111 == 0o111) { return false; }
        }
        false
    }
    fn open_dir_known(&self, ino: Ino, k: u64, flags: u32, cx: &Cx) -> Option<R<()>> {
        if self.stamped(ino.0, k)? { return Some(Ok(())); }
        let g = self.st.lock().nodes.get(&ino.0)?.spec.gate.clone()?;
        Some(g(Access::Open(flags), cx).map(|_| ()))
    }
    fn open(&self, ino: Ino, flags: u32, cx: &Cx) -> R<(Fh, OpenFlags)> {
        // A provider directory found current by the revalidation (no gate) needs nothing else: one lock fewer per directory open.
        if self.revalidate_ev(ino.0, false)? { return Ok((Fh(0), OpenFlags::default())); }
        // The gate runs outside the lock; its token lives in the handle.
        let mut st = self.st.lock();
        let mut tok = 0u64;
        let mut gated = false;
        let mut by = None;
        let fh = loop {
            let stm = &mut *st;
            let n = stm.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
            if !gated {
                if let Some(g) = n.spec.gate.clone() {
                    let dir = matches!(n.spec.kind, Kind::Dir(_));
                    // The gate runs outside the lock. (A directory has no handle to make after it.)
                    drop(st); tok = g(Access::Open(flags), cx)?;
                    if dir { return Ok((Fh(0), OpenFlags::default())); }
                    st = self.st.lock(); gated = true;
                    continue;
                }
            }
            if matches!(n.spec.kind, Kind::Dir(_)) { return Ok((Fh(0), OpenFlags::default())); }
        let wr = flags & 3 != 0;
        if let (true, None, Kind::AttrBy { open, .. }) = (wr, &by, &n.spec.kind) {
            let f = open.clone();
            drop(st); by = Some(f(flags, cx)?); st = self.st.lock();
            continue;
        }
        if let (None, Kind::Live { open, .. }) = (&by, &n.spec.kind) {
            let f = open.clone();
            drop(st); by = Some(f(flags, cx)?); st = self.st.lock();
            continue;
        }
        if wr && n.spec.mute != 0 {
        } else if let Kind::Attr { store, show, .. } = &n.spec.kind {
            if wr && store.is_none() { return Err(EACCES); }
            if !wr && show.is_none() { return Err(EACCES); }
        } else if let Kind::AttrCx { store, .. } = &n.spec.kind {
            if wr && store.is_none() { return Err(EACCES); }
        } else if let Kind::AttrTok { store, .. } = &n.spec.kind {
            if wr && store.is_none() { return Err(EACCES); }
        } else if wr && by.is_none() { return Err(EACCES); }
            stm.handles.room()?; // before `opens`: a failed open leaves the count alone
            // `opens` counts the handles of a retired node only (`retire_dyn` counts the ones open at that moment): a handle opened on a
            // live node whose epoch is still current at release needs no node lookup there. Epoch 0 = opened on a retired node (counted).
            let seen = self.ver_of(n, tok);
            let epoch = if n.dead { n.opens += 1; 0 } else { RETIRE_EPOCH.load(core::sync::atomic::Ordering::Acquire) };
            break stm.handles.insert(Handle { by: by.take(), seq: None, snap: empty_snap(), have: false, seen, wr, tok, ino: ino.0, gen: n.gen, parent: n.parent, epoch });
        };
        let due = st.dyn_new >= 16;
        drop(st);
        if due { self.sweep_step(); }
        Ok((Fh(fh), OpenFlags(OpenFlags::DIRECT_IO)))
    }
    fn release(&self, _ino: Ino, fh: Fh) {
        if fh.0 == 0 { return; }
        let (_h, epoch, ino); // the handle is dropped after the lock
        let mut st = self.st.lock();
        let Some(mut h) = st.handles.take(&fh.0) else { return };
        if h.seq.as_ref().is_some_and(|s| s.cur.aux.is_none() && s.buf.capacity() <= 2 * SEQ_PIECE) {
            if let Some(to) = st.seq_spare.iter_mut().find(|s| s.is_none()) {
                *to = h.seq.take();
                if let Some(s) = to { s.buf.clear(); s.cur.pos = 0; s.base = 0; s.eof = false; }
            }
        }
        (epoch, ino) = (h.epoch, h.ino);
        _h = h;
        if epoch == RETIRE_EPOCH.load(core::sync::atomic::Ordering::Acquire) { return; }
        let gone = match st.nodes.get_mut(&ino) { Some(n) if n.dead => { n.opens = n.opens.saturating_sub(1); n.opens == 0 } _ => false };
        if gone { Self::reap_chain(&mut st, ino); }
    }
    fn flush(&self, _ino: Ino, _fh: Fh) -> R<()> { Ok(()) }
    fn fsync(&self, _ino: Ino, _fh: Fh, _datasync: bool) -> R<()> { Ok(()) }
    fn poll_edge(&self, ino: Ino, fh: Fh, ev: u32) -> Option<(u32, u32, u64)> {
        let mut st = self.st.lock();
        let n = st.nodes.get(&ino.0)?;
        if !matches!(n.spec.kind, Kind::Attr { .. } | Kind::AttrCx { .. } | Kind::AttrTok { .. } | Kind::AttrBy { .. } | Kind::Seq { .. } | Kind::Window { .. } | Kind::Pages { .. } | Kind::Bin(_)) { return None; }
        if self.page_ver.get().is_some() && !matches!(n.spec.kind, Kind::Pages { .. }) { return None; }
        if st.handles.get(&fh.0).is_none() { return None; }
        let (ev, seq) = self.poll_locked(&mut st, ino, fh, ev).ok()?;
        Some((ev, ino.0 as u32, seq))
    }
    fn poll(&self, ino: Ino, fh: Fh, ev: u32) -> R<u32> { Ok(self.poll_locked(&mut self.st.lock(), ino, fh, ev)?.0) }
    fn read_file(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> {
        // One lock for the common case (snapshot already taken); the snapshot is shared, never cloned.
        let (tok, hgen, hpar, hep, mut seq);
        // The first read of a [`Kind::Seq`] file takes its producer in the same lock round. (A version read this early can only be too
        // old: one `poll` too many.)
        let mut first = None;
        let cached = { let mut guard = self.st.lock(); let st = &mut *guard; match st.handles.get_mut(&fh.0) {
            Some(Handle { by: Some(by), .. }) if matches!(st.nodes.get(&ino.0), Some(Node { spec: Spec { kind: Kind::Live { .. }, .. }, .. })) => {
                let by = by.clone();
                let Some(Node { spec: Spec { kind: Kind::Live { read, .. }, .. }, .. }) = st.nodes.get(&ino.0) else { return Err(ESTALE) };
                let read = read.clone();
                drop(guard);
                return Self::live_rw(off, len, |at, buf, done| {
                    let k = read(&*by, at, buf)?;
                    if (self.copy_out)(dst.wrapping_add(done), buf.as_ptr(), k) != 0 { Err(EFAULT) } else { Ok(k) }
                });
            }
            Some(h) => {
                tok = h.tok; hgen = h.gen; hpar = h.parent; hep = h.epoch; seq = h.seq.take();
                let have = h.have;
                let c = if off == 0 || !have { None } else { Some(h.snap.clone()) };
                if seq.is_none() && !have && off == 0 {
                    if let Some(Node { spec: Spec { kind: Kind::Seq { next }, .. }, ver, .. }) = st.nodes.get(&ino.0) {
                        first = Some((next.clone(), *ver, st.seq_spare.iter_mut().find_map(|s| s.take())));
                    }
                }
                c
            },
            None => { drop(guard); return self.read_user(ino, off, dst, len) } } };
        let snap = match cached {
            Some(s) => s,
            None => {
                // In sysfs what goes away is a device.
                let current = self.handle_current(ino.0, hgen, hpar, hep)
                    .or_else(|e| { let p = Self::provider(&self.st.lock(), hpar); if p.is_some_and(|p| p.outlived()) { Ok(()) } else { Err(e) } }).map_err(|e| if self.name == "sysfs" { ENODEV } else { e });
                // A handle that read before has its producer in the state; its version can only be old at offset 0.
                let kind = if seq.is_some() && off != 0 { None } else if let Some((next, ver, spare)) = first {
                    current?;
                    seq = Some(match spare { Some(mut s) => { s.next = next; s.ver = ver; s } None => try_box(SeqSt::new(next, ver)).ok_or(ENOMEM)? });
                    None
                } else { match self.kind_of(ino.0) {
                    Ok((Kind::Seq { next }, ver)) => {
                        match seq.as_mut() { Some(s) => s.ver = ver, None if current.is_ok() => seq = Some(try_box(SeqSt::new(next, ver)).ok_or(ENOMEM)?), None => {} }
                        if seq.is_none() && off != 0 { return Ok(0); }
                        None
                    }
                    k => Some(k),
                } };
                if let Some(mut s) = seq {
                    // The process went away in the middle of a pass: the text ends there.
                    if let Err(e) = current { return if off == 0 { Err(e) } else { Ok(0) }; }
                    let r = self.read_seq(&mut s, cx, tok, off, dst, len);
                    let mut st = self.st.lock();
                    if let Some(h) = st.handles.get_mut(&fh.0) { if off == 0 { h.seen = s.ver; } h.seq = Some(s); }
                    return r;
                }
                let gone = current.err();
                let (kind, ver) = match (kind.unwrap_or(Err(ESTALE)), gone) {
                    // As for the pieces above: the process went away in the middle of a pass.
                    (Ok((Kind::Window { .. }, _)), Some(_)) if off != 0 => return Ok(0),
                    (_, Some(e)) => return Err(e),
                    (k, None) => k?,
                };
                if let Kind::Window { read } = &kind { return self.read_win(read, cx, tok, off, dst, len); }
                let (snap, ver) = self.snapshot(kind, ver, cx, tok)?;
                let snap = Arc::new(snap);
                let mut st = self.st.lock();
                let h = st.handles.get_mut(&fh.0).ok_or(EBADF)?;
                h.snap = snap.clone(); h.have = true;
                // the event of a mount table is taken by poll alone
                if !matches!(*snap, Snap::Pages(_)) { h.seen = ver; }
                snap
            }
        };
        self.read_window(&snap, off, dst, len)
    }
    fn read_user(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        self.revalidate(ino.0)?;
        // No handle, no gate token: a gated node is never read this way (page faults, exec); procfs files are not mappable.
        if self.st.lock().nodes.get(&ino.0).map_or(false, |n| n.spec.gate.is_some()) { return Err(EACCES); }
        let cx = self.caller_cx();
        let (kind, ver) = self.kind_of(ino.0)?;
        if let Kind::Seq { next } = kind { return self.read_seq(&mut SeqSt::new(next, ver), &cx, 0, off, dst, len); }
        if let Kind::Window { read } = &kind { return self.read_win(read, &cx, 0, off, dst, len); }
        let (snap, _) = self.snapshot(kind, ver, &cx, 0)?;
        self.read_window(&snap, off, dst, len)
    }
    fn read_direct(&self, ino: Ino, fh: Fh, off: u64, dst: &mut [u8]) -> R<usize> {
        self.read_file(ino, fh, off, dst.as_mut_ptr(), dst.len(), &Cx::root())
    }
    fn write_file(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        let mut live = None;
        let mut bstore = None;
        let (store, tstore, tok) = {
            let st = self.st.lock();
            let (tok, by) = match st.handles.get(&fh.0) { Some(h) if h.wr => (h.tok, &h.by), _ => return Err(EBADF) };
            match &st.nodes.get(&ino.0).ok_or(ESTALE)?.spec.kind {
                Kind::Attr { store: Some(s), .. } | Kind::AttrCx { store: Some(s), .. } => (Some(s.clone()), None, tok),
                Kind::AttrTok { store: Some(s), .. } => (None, Some(s.clone()), tok),
                Kind::Live { write, .. } => { live = Some((write.clone(), by.clone().ok_or(EBADF)?)); (None, None, tok) }
                Kind::AttrBy { store: s, .. } => { bstore = Some((s.clone(), by.clone().ok_or(EBADF)?)); (None, None, tok) }
                _ => return Err(match st.nodes.get(&ino.0) { Some(n) if n.spec.mute != 0 => Errno(n.spec.mute), _ => EACCES }),
            }
        };
        if let Some((write, by)) = live {
            return Self::live_rw(off, len, |at, buf, done| {
                if (self.copy_in)(buf.as_mut_ptr(), src.wrapping_add(done), buf.len()) != 0 { return Err(EFAULT); }
                write(&*by, at, buf)
            });
        }
        let len = len.min(4096);
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| ENOMEM)?;
        buf.resize(len, 0);
        if (self.copy_in)(buf.as_mut_ptr(), src, len) != 0 { return Err(EFAULT); }
        let r = match (store, tstore) { _ if bstore.is_some() => { let (f, by) = bstore.as_ref().ok_or(EBADF)?; f(&buf, cx, &**by)? } (Some(f), _) => f(&buf, cx)?, (_, Some(f)) => f(&buf, cx, tok)?, _ => return Err(EACCES) };
        self.notify(ino.0);
        Ok(r)
    }
}


impl AddressSpaceOps for Synth {}

