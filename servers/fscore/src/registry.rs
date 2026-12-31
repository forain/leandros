//! Mount registry (fscommon.md sec. 4): one `Mount` per mounted superblock, the single
//! source of `st_dev`, `fsid` and the mount id, plus a lock-free routing snapshot.
//!
//! * `st_dev` is the backing block device's dev_t, or an anonymous `0:N` minor handed
//!   out by one allocator (lowest free minor, reused after umount, like Linux `ida`).
//!   Minors below `ANON_FIRST` are reserved for fixed legacy numbers (0:1, tmpfs roots).
//! * Routing reads the current snapshot without taking any lock: readers register in one
//!   of two epoch counters, writers (mount/umount, rare) build a fresh immutable snapshot,
//!   swap the pointer, then wait for the readers of the old epoch to drain before freeing.
//!   A mount/umount therefore costs a copy of the table; a path lookup costs two atomic RMWs. The memory for the copy is taken
//!   before the writer lock and in pieces of one page at most, so an umount does not depend on a large block.
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering::SeqCst};
use spin::{Mutex, MutexGuard};

use crate::traits::Fs;
use crate::sbid::{self, Ids};
use crate::types::{FsInfo, SbId};

/// Placeholder for the per-mount dentry cache (lane 5).
pub struct DCache;
/// Placeholder for the per-mount inode cache (lane 5).
pub struct ICache;

/// First minor handed out by the anonymous allocator.
pub const ANON_FIRST: u32 = 64;
/// First mount id handed out (Linux numbers the initial mounts from the low twenties).
pub const MNT_ID_FIRST: u32 = 20;

/// Linux dev_t encoding (glibc `makedev`): major in bits 8..20 + 32.., minor split around bit 8.
pub const fn makedev(major: u32, minor: u32) -> u64 {
    let (major, minor) = (major as u64, minor as u64);
    ((major & 0xfff) << 8) | (minor & 0xff) | ((minor & !0xff) << 12) | ((major & !0xfff) << 32)
}
/// Inverse of [`makedev`].
pub const fn dev_major_minor(dev: u64) -> (u32, u32) {
    ((((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff)) as u32, ((dev & 0xff) | ((dev >> 12) & !0xff)) as u32)
}

/// Where the doors of volumes are ([`Registry::add_door`]): `<port>-<n>` below this.
pub const DOORS: &str = "/.leandros-sb/vol/";

pub struct Mount {
    pub id: SbId,
    /// Mount id as `/proc/self/mountinfo` prints it and `statx` reports it.
    pub mnt_id: u32,
    /// IPC port of the legacy server (0 for a VFS-served mount).
    pub port: u32,
    pub dev: u64,
    /// `statfs.f_fsid`: (major, minor) of `dev`.
    pub fsid: [u32; 2],
    pub mnt_flags: u32,
    /// Where the mount is attached (routing key), no trailing slash except "/".
    pub prefix: Vec<u8>,
    pub fstype: &'static str,
    pub fs: Option<Arc<dyn Fs>>,
    pub info: Option<FsInfo>,
    pub dcache: Option<Arc<DCache>>,
    pub icache: Option<Arc<ICache>>,
    /// `dev` came from the anonymous allocator and returns to it on removal.
    anon: bool,
    /// Partial mount (/proc): when set, only paths under the prefix whose remainder (`/name...`) the
    /// predicate accepts route here; every other path under the prefix falls through to the next mount.
    pub claim: Option<fn(&[u8]) -> bool>,
    /// A further way into a mount that has its own entry ([`Registry::add_door`]): only a lookup by path finds it.
    pub door: bool,
}

/// What a lookup hands back: plain data, no reference into the snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub id: SbId,
    pub mnt_id: u32,
    pub port: u32,
    pub dev: u64,
    pub fsid: [u32; 2],
    pub mnt_flags: u32,
    /// Length of the matched prefix.
    pub plen: usize,
    /// The matched mount is a partial (claim) mount sharing its parent's `dev`.
    pub partial: bool,
    /// The path came in by a door of the mount ([`Registry::add_door`]).
    pub door: bool,
}

impl Mount {
    fn route(&self) -> Route {
        Route { id: self.id, mnt_id: self.mnt_id, port: self.port, dev: self.dev, fsid: self.fsid,
                mnt_flags: self.mnt_flags, plen: self.prefix.len(), partial: self.claim.is_some(), door: self.door }
    }
    fn covers(&self, path: &[u8]) -> bool {
        let pb = &self.prefix[..];
        path.starts_with(pb) && (pb == b"/" || path.len() == pb.len() || path.get(pb.len()) == Some(&b'/'))
            && self.claim.map_or(true, |c| c(&path[pb.len()..]))
    }
}

/// Immutable routing table, longest prefix first.
pub struct Snapshot {
    /// The first `PIECE` mounts: all of them on nearly every system, and a lookup is a scan of one array.
    first: Vec<Arc<Mount>>,
    /// Prefix length of each mount in `first`: for a path, most mounts are out by it alone, without a look at the mount.
    lens: Vec<u32>,
    /// The others, `PIECE` each but for the last one.
    more: Vec<Vec<Arc<Mount>>>,
}

/// Mounts per piece of a [`Snapshot`].
const PIECE: usize = crate::room::BLOCK / core::mem::size_of::<Arc<Mount>>();

impl Snapshot {
    /// Empty, with room for `n` mounts.
    fn with_room(n: usize) -> Box<Snapshot> {
        Box::new(Snapshot {
            first: Vec::with_capacity(n.min(PIECE)), // bounded: a page
            lens: Vec::with_capacity(n.min(PIECE)), // bounded: a page
            more: (1..n.div_ceil(PIECE)).map(|i| Vec::with_capacity((n - i * PIECE).min(PIECE))).collect(), // bounded: a page each
        })
    }
    /// [`Snapshot::with_room`], or `None` when memory is short.
    fn try_with_room(n: usize) -> Option<Box<Snapshot>> {
        let piece = |n: usize| -> Option<Vec<Arc<Mount>>> { let mut v = Vec::new(); v.try_reserve_exact(n.min(PIECE)).ok()?; Some(v) };
        let mut more = Vec::new();
        more.try_reserve_exact(n.div_ceil(PIECE).saturating_sub(1)).ok()?;
        for i in 1..n.div_ceil(PIECE) { more.push(piece(n - i * PIECE)?); }
        let mut lens = Vec::new();
        lens.try_reserve_exact(n.min(PIECE)).ok()?;
        Some(Box::new(Snapshot { first: piece(n)?, lens, more }))
    }
    /// Append `m`; there must be room.
    fn put(&mut self, m: Arc<Mount>) {
        if self.first.len() < self.first.capacity().min(self.lens.capacity()) { self.lens.push(m.prefix.len() as u32); self.first.push(m); }
        else if let Some(p) = self.more.iter_mut().find(|p| p.len() < p.capacity()) { p.push(m); } else { debug_assert!(false); }
    }
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Mount>> { self.first.iter().chain(self.more.iter().flatten()) }
    /// `iter().find(f)` for the lookups.
    #[inline]
    fn find(&self, mut f: impl FnMut(&Mount) -> bool) -> Option<&Arc<Mount>> {
        match self.first.iter().find(|m| f(m)) {
            None if !self.more.is_empty() => self.find_more(&mut f),
            m => m,
        }
    }
    #[cold]
    #[inline(never)]
    fn find_more(&self, f: &mut dyn FnMut(&Mount) -> bool) -> Option<&Arc<Mount>> { self.more.iter().flatten().find(|m| f(m)) }
    /// The first mount that covers `path`; `served`: that has a port.
    #[inline]
    fn covering(&self, path: &[u8], served: bool) -> Option<&Arc<Mount>> {
        // A prefix ends where a component of the path ends.
        let ends = |n: usize| n == 1 || match path.get(n) { Some(&c) => c == b'/', None => n == path.len() };
        for (i, &n) in self.lens.iter().enumerate() {
            if !ends(n as usize) { continue; }
            if let Some(m) = self.first.get(i).filter(|m| (!served || m.port != 0) && m.covers(path)) { return Some(m); }
        }
        if self.more.is_empty() { None } else { self.find_more(&mut |m| (!served || m.port != 0) && m.covers(path)) }
    }
    pub fn len(&self) -> usize { self.first.len() + self.more.iter().map(|p| p.len()).sum::<usize>() }
    pub fn route(&self, path: &[u8]) -> Option<Route> {
        self.route_to(path, false)
    }
    #[inline]
    fn route_to(&self, path: &[u8], served: bool) -> Option<Route> {
        let m = self.covering(path, served);
        if m.is_none_or(|m| m.prefix.len() <= 1) && path.starts_with(DOORS.as_bytes()) {
            if let Some(r) = self.closed_door(&path[DOORS.len()..]) { return Some(r); }
        }
        m.map(|m| m.route())
    }
    /// `rest` = `<port>-<n>[/...]`, a path by a door that is not in the table. The door closes when its mount takes the place of the
    /// volume's first one, or goes; a path that was translated just before still names it, and must not end up in the root file system.
    /// It leads to the volume as long as that is mounted. Not number 0, of which one asks whether it is open, and not the empty
    /// number, a name that is to lead nowhere.
    #[cold]
    #[inline(never)]
    fn closed_door(&self, rest: &[u8]) -> Option<Route> {
        let name = rest.split(|&c| c == b'/').next()?;
        let (port, n) = core::str::from_utf8(name).ok()?.split_once('-')?;
        if n == "0" || n.is_empty() || !n.bytes().all(|c| c.is_ascii_digit()) { return None; }
        let port: u32 = port.parse().ok().filter(|&p| p != 0)?;
        let m = self.find(|m| m.port == port && !m.door && m.claim.is_none())?;
        Some(Route { plen: DOORS.len() + name.len(), door: true, ..m.route() })
    }
}

struct Writer {
    ids: Ids,
    next_mnt: u32,
    /// Bit n = anonymous minor n in use.
    anon: Vec<u64>,
    /// Bit n = its owner gave minor n back while a mount or door still has it: free once the last of those is gone.
    left: Vec<u64>,
}

const RD_CPUS: usize = 64;
#[repr(align(64))]
struct Cnt(AtomicUsize);

#[inline]
pub(crate) fn rd_cpu() -> usize {
    #[cfg(feature = "kstore")]
    { (unsafe { sched::cpu_id() }) % RD_CPUS }
    #[cfg(not(feature = "kstore"))]
    { 0 }
}

/// A mount with its numbers that no lookup finds yet ([`Registry::prepare`]).
pub struct Prepared(Arc<Mount>);
impl Prepared { pub fn route(&self) -> Route { self.0.route() } }
/// The last names of a set of mount points, counted by hash: a walk asks for every name behind a link whether something may be
/// mounted there. No lock, no memory; a wrong yes only costs the exact look.
pub struct LastNames([AtomicU32; 1024]);
impl LastNames {
    pub const fn new() -> Self { LastNames([const { AtomicU32::new(0) }; 1024]) }
    fn at(&self, name: &[u8]) -> &AtomicU32 {
        let h = name.iter().fold(0x811c_9dc5u32, |h, &b| (h ^ b as u32).wrapping_mul(0x0100_0193));
        &self.0[((h ^ h >> 15) % 1024) as usize]
    }
    fn of(path: &[u8]) -> &[u8] { path.rsplit(|&b| b == b'/').next().unwrap_or(path) }
    pub fn add(&self, mount_point: &[u8]) { self.at(Self::of(mount_point)).fetch_add(1, SeqCst); }
    pub fn remove(&self, mount_point: &[u8]) { self.at(Self::of(mount_point)).fetch_sub(1, SeqCst); }
    pub fn may_have(&self, name: &[u8]) -> bool { self.at(name).load(SeqCst) != 0 }
}

pub struct Registry {
    names: LastNames,
    cur: AtomicPtr<Snapshot>,
    epoch: AtomicUsize,
    /// Reader counts per epoch parity and per CPU (cache-line padded): a route costs no write
    /// to a line other CPUs write. The writer sums every CPU.
    readers: [[Cnt; RD_CPUS]; 2],
    w: Mutex<Writer>,
    /// Swapped-out snapshots not yet proven unreferenced (addresses).
    retired: Mutex<Vec<usize>>,
}

static EMPTY: Snapshot = Snapshot { first: Vec::new(), lens: Vec::new(), more: Vec::new() };

impl Registry {
    pub const fn new() -> Self {
        Self {
            names: LastNames::new(),
            cur: AtomicPtr::new(core::ptr::null_mut()),
            epoch: AtomicUsize::new(0),
            readers: [const { [const { Cnt(AtomicUsize::new(0)) }; RD_CPUS] }; 2],
            retired: Mutex::new(Vec::new()),
            w: Mutex::new(Writer { ids: Ids::new(), next_mnt: MNT_ID_FIRST, anon: Vec::new(), left: Vec::new() }),
        }
    }

    /// Run `f` on the current snapshot without taking a lock. `f` must not block.
    pub fn read<R>(&self, f: impl FnOnce(&Snapshot) -> R) -> R {
        // The CPU is remembered: the decrement goes to the same counter even if the reader
        // migrated meanwhile (the writer sums them all).
        let cpu = rd_cpu();
        let slot = loop {
            let e = self.epoch.load(SeqCst);
            self.readers[e & 1][cpu].0.fetch_add(1, SeqCst);
            if self.epoch.load(SeqCst) == e { break e & 1; }
            self.readers[e & 1][cpu].0.fetch_sub(1, SeqCst);
        };
        let p = self.cur.load(SeqCst);
        let r = f(if p.is_null() { &EMPTY } else { unsafe { &*p } });
        self.readers[slot][cpu].0.fetch_sub(1, SeqCst);
        r
    }

    fn readers_active(&self) -> bool {
        self.readers.iter().any(|sl| sl.iter().any(|c| c.0.load(SeqCst) != 0))
    }

    pub fn route(&self, path: &[u8]) -> Option<Route> { self.read(|s| s.route(path)) }
    /// Bumped by every change of the routing table: a memo of a routing decision is good while it is unchanged.
    pub fn generation(&self) -> usize { self.epoch.load(SeqCst) }
    /// The port of the plain served mount at `prefix` when it is the only routing candidate for every path below
    /// it (no whole-mount claim predicate, no other mount below `prefix/` except those `ignore` names).
    pub fn sole_port_at(&self, prefix: &[u8], ignore: impl Fn(&[u8]) -> bool) -> Option<u32> { self.sole_at(prefix, false, ignore) }
    /// The port of the only served mount at `prefix` with none below it, also when it claims only some of the paths there. An
    /// unserved mount (port 0) that is older, so asked after it, does not count: /proc has one, for its line and its numbers.
    pub fn sole_claim_at(&self, prefix: &[u8]) -> Option<u32> { self.sole_at(prefix, true, |_| false) }
    fn sole_at(&self, prefix: &[u8], claims: bool, ignore: impl Fn(&[u8]) -> bool) -> Option<u32> {
        self.read(|s| {
            let mut port = None;
            for m in s.iter().filter(|m| !m.door) {
                if m.prefix == prefix {
                    if m.claim.is_some() && !claims || claims && (m.port != 0) == port.is_some() { return None; }
                    if port.is_none() && m.port != 0 { port = Some(m.port); }
                } else if m.prefix.len() > prefix.len() && m.prefix.starts_with(prefix) && m.prefix[prefix.len()] == b'/' && !ignore(&m.prefix) { return None; }
            }
            port
        })
    }
    pub fn by_port(&self, port: u32) -> Option<Route> {
        self.read(|s| s.find(|m| m.port == port && port != 0 && !m.door).map(|m| m.route()))
    }
    /// The device number of the mount served on `port`, also when only a door is left of it (it was unmounted lazily).
    pub fn dev_of_port(&self, port: u32) -> Option<u64> {
        self.read(|s| s.find(|m| m.port == port && port != 0).map(|m| m.dev))
    }
    pub fn by_dev(&self, dev: u64) -> Option<Route> {
        self.read(|s| s.find(|m| m.dev == dev && m.claim.is_none() && !m.door).map(|m| m.route()))
    }
    pub fn by_prefix(&self, prefix: &[u8]) -> Option<Route> {
        self.read(|s| s.find(|m| m.prefix == prefix && !m.door).map(|m| m.route()))
    }
    pub fn len(&self) -> usize { self.read(|s| s.len()) }
    /// Can `name` be the last name of some mount point?
    pub fn may_have_name(&self, name: &[u8]) -> bool { self.names.may_have(name) }

    /// Publish `new` (already sorted) as the snapshot and retire the old one.
    fn publish(&self, new: Box<Snapshot>) {
        for m in new.iter() { self.names.add(&m.prefix); }
        let new = Box::into_raw(new);
        let old = self.cur.swap(new, SeqCst);
        // (It is freed below at the earliest.)
        if !old.is_null() { for m in unsafe { (*old).iter() } { self.names.remove(&m.prefix); } }
        self.epoch.fetch_add(1, SeqCst);
        // A routing input changed: every `vfast` memo made before this is dead (after the swap, so a filler that
        // read the generation afterwards also read the new table).
        crate::vfast::bump();
        // A snapshot is freed only once BOTH reader slots are empty at a moment after it was
        // swapped out (every reader that could hold it incremented before the swap and stays
        // counted). On a timeout it stays on the retire list for a later publish: never freed
        // under a reader.
        let mut retired = self.retired.lock();
        if !old.is_null() { retired.push(old as usize); }
        let mut spins = 0u64;
        while self.readers_active() {
            core::hint::spin_loop();
            spins += 1;
            if spins > 200_000_000 { return; }
        }
        for p in retired.drain(..) { drop(unsafe { Box::from_raw(p as *mut Snapshot) }); }
    }

    /// Start a change: the writer lock, the current snapshot and an empty one with room for it and `extra` more mounts.
    fn begin(&self, extra: usize) -> (MutexGuard<'_, Writer>, &Snapshot, Box<Snapshot>) {
        loop { if let Some(b) = self.begin_with(extra, |n| Some(Snapshot::with_room(n))) { return b; } }
    }
    /// [`Registry::begin`] with the memory from `room`; `None` when that has none.
    fn begin_with(&self, extra: usize, room: impl Fn(usize) -> Option<Box<Snapshot>>) -> Option<(MutexGuard<'_, Writer>, &Snapshot, Box<Snapshot>)> {
        let mut full = 0;
        loop {
            let n = self.len() + extra;
            let new = room(n)?;
            let mut w = self.w.lock();
            // A new mount needs a superblock id: once in 4096 mounts look which ones of the next 4096 are free.
            if extra != 0 && !w.ids.ready() && full < sbid::WINS {
                let mut used = w.ids.next();
                drop(w);
                self.mark_used(&mut used);
                w = self.w.lock();
                w.ids.refill(&used);
                if !w.ids.ready() { full += 1; continue; }
            }
            let p = self.cur.load(SeqCst);
            // SAFETY: only a writer frees a snapshot, and writers are serialized by `w`, which the caller holds as long as the reference.
            let cur = if p.is_null() { &EMPTY } else { unsafe { &*p } };
            if cur.len() + extra <= n { return Some((w, cur, new)); }
        }
    }

    /// Everything that may still know a page-cache key with one of the ids `u` is about. A mapping that outlived its mount has its
    /// entry in the page cache.
    #[cold]
    #[inline(never)]
    fn mark_used(&self, u: &mut sbid::Used) {
        self.read(|s| for m in s.iter() { u.mark(m.id.0); });
        crate::fast::each_sb(|sb| u.mark(sb));
        #[cfg(feature = "kstore")]
        {
            let mut id = u.first().max(1);
            while let Some(sb) = crate::fast::key_of(SbId(id), 0).and_then(mm::pagecache::next_key).map(|k| (k >> 40) as u32 - 1) {
                if sb > u.last() { break; }
                u.mark(sb);
                id = sb + 1;
            }
        }
    }

    /// `cur` and `m` in front of the mounts with an equal prefix length: the newest entry wins among equal prefixes. (`publish` frees
    /// `cur`, so it is the caller that calls it, once nothing refers to `cur`.)
    fn added(cur: &Snapshot, mut new: Box<Snapshot>, m: Arc<Mount>) -> Box<Snapshot> {
        let mut m = Some(m);
        for x in cur.iter() {
            if let Some(m) = m.take_if(|m| x.prefix.len() <= m.prefix.len()) { new.put(m); }
            new.put(x.clone());
        }
        if let Some(m) = m { new.put(m); }
        new
    }

    fn blank(prefix: &[u8], port: u32, fstype: &'static str, mnt_flags: u32, claim: Option<fn(&[u8]) -> bool>) -> Arc<Mount> {
        Arc::new(Mount {
            id: SbId(0), mnt_id: 0, port, dev: 0, fsid: [0; 2], mnt_flags, prefix: prefix.to_vec(), fstype,
            fs: None, info: None, dcache: None, icache: None, anon: false, claim, door: false,
        })
    }
    /// Give `m` its numbers: `dev`, or an anonymous one.
    fn number(w: &mut Writer, m: &mut Arc<Mount>, dev: Option<u64>) -> Route {
        let (dev, anon) = match dev { Some(d) => (d, false), None => (Self::anon_alloc(w), true) };
        let (maj, min) = dev_major_minor(dev);
        let id = w.ids.take().unwrap_or(sbid::NONE);
        if let Some(m) = Arc::get_mut(m) { // always: nobody else has it yet
            (m.id, m.mnt_id, m.dev, m.fsid, m.anon) = (SbId(id), w.next_mnt, dev, [maj, min], anon);
        }
        w.next_mnt += 1;
        m.route()
    }

    fn anon_alloc(w: &mut Writer) -> u64 {
        let mut n = ANON_FIRST as usize;
        loop {
            let (i, b) = (n / 64, n % 64);
            if i >= w.anon.len() { w.anon.resize(i + 1, 0); w.left.resize(i + 1, 0); }
            if w.anon[i] & (1 << b) == 0 { w.anon[i] |= 1 << b; return makedev(0, n as u32); }
            n += 1;
        }
    }
    /// The owner of `dev` gives it back; `used`: a mount or door in the table has it still.
    fn anon_release(w: &mut Writer, dev: u64, used: bool) {
        let Some((i, bit)) = Self::anon_bit(dev) else { return };
        if used { if let Some(x) = w.left.get_mut(i) { *x |= bit; } return; }
        for v in [&mut w.anon, &mut w.left] { if let Some(x) = v.get_mut(i) { *x &= !bit; } }
    }
    fn anon_bit(dev: u64) -> Option<(usize, u64)> {
        let (maj, min) = dev_major_minor(dev);
        (maj == 0 && min >= ANON_FIRST).then_some((min as usize / 64, 1 << (min % 64)))
    }

    /// Allocate an anonymous `0:N` device number outside any mount (superblocks that live in
    /// the mount-namespace layer); give it back with [`Registry::anon_free`].
    pub fn anon_dev(&self) -> u64 { Self::anon_alloc(&mut self.w.lock()) }
    /// It is handed out again when no mount or door in the table has it either (a lazily unmounted mount keeps its number).
    pub fn anon_free(&self, dev: u64) {
        let mut w = self.w.lock();
        let used = self.read(|s| s.iter().any(|m| m.dev == dev));
        Self::anon_release(&mut w, dev, used)
    }

    /// Fresh mount id (monotonic, never reused).
    pub fn alloc_mnt_id(&self) -> u32 { let mut w = self.w.lock(); let i = w.next_mnt; w.next_mnt += 1; i }

    /// Register a mount at `prefix`. `dev` is the backing device's dev_t or a fixed anonymous
    /// number (kept as given when no other mount uses it); `None`, 0, or a clash allocates an
    /// anonymous minor. The newest entry wins among equal prefixes.
    pub fn add(&self, prefix: &[u8], port: u32, fstype: &'static str, dev: Option<u64>, mnt_flags: u32) -> Route {
        self.insert(self.prepare(prefix, port, fstype, dev, mnt_flags))
    }

    /// The first half of [`Registry::add`]: the mount has its numbers, but no lookup finds it before [`Registry::insert`]. What
    /// belongs to it elsewhere can be made in between.
    pub fn prepare(&self, prefix: &[u8], port: u32, fstype: &'static str, dev: Option<u64>, mnt_flags: u32) -> Prepared {
        let mut m = Self::blank(prefix, port, fstype, mnt_flags, None);
        let (mut w, cur, _) = self.begin(1); // 1: there is a superblock id to give then
        Self::number(&mut w, &mut m, dev.filter(|&d| d != 0 && !cur.iter().any(|m| m.dev == d)));
        Prepared(m)
    }
    pub fn insert(&self, m: Prepared) -> Route {
        let r = m.route();
        let (_w, cur, new) = self.begin(1);
        let new = Self::added(cur, new, m.0);
        self.publish(new);
        r
    }

    /// Register a partial (claim) mount at `prefix` that reports the st_dev of the existing non-claim mount at the same
    /// prefix (one superblock to userspace), without becoming the target of [`Registry::by_dev`]. Falls back to an
    /// anonymous device when no such mount exists.
    pub fn add_claim(&self, prefix: &[u8], port: u32, fstype: &'static str, mnt_flags: u32, claim: fn(&[u8]) -> bool) -> Route {
        let mut m = Self::blank(prefix, port, fstype, mnt_flags, Some(claim));
        let (mut w, cur, new) = self.begin(1);
        let r = Self::number(&mut w, &mut m, cur.iter().find(|m| m.prefix == prefix && m.claim.is_none()).map(|m| m.dev));
        let new = Self::added(cur, new, m);
        self.publish(new);
        r
    }

    /// A further way into the mount served on `port`: paths below `prefix` lead to it too, with its numbers. What is mounted over or
    /// below the mount's own prefix does not show there, nor the other way round. [`Registry::remove`] takes it away. One that is left
    /// when the mount itself goes still leads to the server: the way to the files of a lazily unmounted one.
    pub fn add_door(&self, prefix: &[u8], port: u32) -> bool {
        loop {
            let Some(old) = self.read(|s| s.iter().find(|m| m.port == port && port != 0 && !m.door).cloned()) else { return false };
            let mut m = Self::clone_with(&old, prefix.to_vec(), old.mnt_flags); // bounded: PATH_MAX
            (m.door, m.anon) = (true, false);
            let m = Arc::new(m);
            let (_w, cur, new) = self.begin(1);
            if !cur.iter().any(|x| Arc::ptr_eq(x, &old)) { continue; } // changed meanwhile
            let new = Self::added(cur, new, m);
            self.publish(new);
            return true;
        }
    }
    /// The doors into the mount served on `port`, or all.
    pub fn doors(&self, port: Option<u32>) -> Vec<Vec<u8>> {
        self.read(|s| s.iter().filter(|m| m.door && port.is_none_or(|p| m.port == p)).map(|m| m.prefix.clone()).collect())
    }
    /// Is a mount attached at or below `prefix` (doors do not count)?
    pub fn any_below(&self, prefix: &[u8]) -> bool {
        self.read(|s| s.iter().any(|m| !m.door && m.prefix.starts_with(prefix) && matches!(m.prefix.get(prefix.len()), None | Some(b'/'))))
    }

    /// Drop the mount at `prefix` served on `port`, returning its anonymous minor to the pool.
    pub fn remove(&self, prefix: &[u8], port: u32) -> bool {
        let (mut w, cur, mut new) = self.begin(0);
        let Some((i, gone)) = cur.iter().enumerate().find(|(_, m)| m.prefix == prefix && m.port == port) else { return false };
        for (k, m) in cur.iter().enumerate() { if k != i { new.put(m.clone()); } }
        let given_back = Self::anon_bit(gone.dev).is_some_and(|(i, bit)| w.left.get(i).is_some_and(|x| x & bit != 0));
        if gone.anon || given_back { Self::anon_release(&mut w, gone.dev, new.iter().any(|m| m.dev == gone.dev)); }
        self.publish(new);
        true
    }

    /// Rebuild the entry at `prefix`/`port` with `f` applied (flags, new prefix after pivot_root). False: there is none, or `room` has
    /// no memory for the new table.
    fn edit(&self, prefix: &[u8], port: u32, room: fn(usize) -> Option<Box<Snapshot>>, f: impl Fn(&Mount) -> Mount) -> bool {
        loop {
            let Some(old) = self.read(|s| s.iter().find(|m| m.prefix == prefix && m.port == port).cloned()) else { return false };
            let m = Arc::new(f(&old));
            let Some((_w, cur, mut new)) = self.begin_with(0, room) else { return false };
            if !cur.iter().any(|x| Arc::ptr_eq(x, &old)) { continue; } // changed meanwhile
            // Its place among equal lengths: the one it had, first when it got shorter, last when it got longer.
            let (was, len, mut m) = (old.prefix.len(), m.prefix.len(), Some(m));
            for x in cur.iter() {
                if Arc::ptr_eq(x, &old) { if was == len { if let Some(m) = m.take() { new.put(m); } } continue; }
                if was != len && (x.prefix.len() < len || (x.prefix.len() == len && was > len)) { if let Some(m) = m.take() { new.put(m); } }
                new.put(x.clone());
            }
            if let Some(m) = m { new.put(m); }
            self.publish(new);
            return true;
        }
    }

    fn clone_with(o: &Mount, prefix: Vec<u8>, mnt_flags: u32) -> Mount {
        Mount { id: o.id, mnt_id: o.mnt_id, port: o.port, dev: o.dev, fsid: o.fsid, mnt_flags, prefix,
                fstype: o.fstype, fs: o.fs.clone(), info: o.info, dcache: o.dcache.clone(), icache: o.icache.clone(), anon: o.anon, claim: o.claim, door: o.door }
    }

    /// Make the mount at `prefix`/`port` a partial mount that only claims the paths `claim` accepts.
    pub fn set_claim(&self, prefix: &[u8], port: u32, claim: fn(&[u8]) -> bool) -> bool {
        self.edit(prefix, port, |n| Some(Snapshot::with_room(n)), |o| { let mut m = Self::clone_with(o, o.prefix.clone(), o.mnt_flags); m.claim = Some(claim); m })
    }

    /// Update the mount flags of the mount at `prefix`/`port` (remount).
    pub fn set_flags(&self, prefix: &[u8], port: u32, mnt_flags: u32) -> bool {
        self.edit(prefix, port, |n| Some(Snapshot::with_room(n)), |o| Self::clone_with(o, o.prefix.clone(), mnt_flags))
    }
    /// Update the mount flags of every mount served on `port`, and of the doors into it.
    pub fn set_flags_port(&self, port: u32, mnt_flags: u32) -> bool {
        let (_w, cur, mut new) = self.begin(0);
        let mut hit = false;
        for m in cur.iter() {
            new.put(if m.port == port && port != 0 { hit = true; Arc::new(Self::clone_with(m, m.prefix.clone(), mnt_flags)) } else { m.clone() });
        }
        if hit { self.publish(new); }
        hit
    }
    /// Move a mount to a new prefix (pivot_root, the umount of a volume's first mount). The callers hold the lock of the mount table, where
    /// memory cannot be waited for: false, with nothing changed, when there is none.
    pub fn rename(&self, prefix: &[u8], port: u32, new_prefix: &[u8]) -> bool {
        self.edit(prefix, port, Snapshot::try_with_room, |o| Self::clone_with(o, new_prefix.to_vec(), o.mnt_flags))
    }
    /// Move a mount to a new prefix, where it has the flags `mnt_flags` from the first moment.
    pub fn rename_with(&self, prefix: &[u8], port: u32, new_prefix: &[u8], mnt_flags: u32) -> bool {
        self.edit(prefix, port, Snapshot::try_with_room, |o| Self::clone_with(o, new_prefix.to_vec(), mnt_flags))
    }
    /// Longest-prefix route over the mounts served by a port (legacy filesystem servers).
    pub fn route_port(&self, path: &[u8]) -> Option<Route> {
        self.read(|s| s.route_to(path, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_encoding_roundtrip() {
        for (a, b) in [(0, 1), (8, 17), (0, 300), (259, 70000), (4095, 0xfffff)] {
            assert_eq!(dev_major_minor(makedev(a, b)), (a, b));
        }
    }

    #[test]
    fn sole_claim() {
        let r = Registry::new();
        r.add(b"/", 1, "x", None, 0);
        r.add(b"/proc", 0, "proc", None, 0);
        assert_eq!(r.sole_claim_at(b"/proc"), None);
        r.add_claim(b"/proc", 5, "proc", 0, |_| true);
        assert_eq!(r.sole_claim_at(b"/proc"), Some(5)); // the older unserved one is below it
        assert_eq!(r.sole_port_at(b"/proc", |_| false), None);
        r.add(b"/process", 7, "x", None, 0);
        assert_eq!(r.sole_claim_at(b"/proc"), Some(5));
        r.add(b"/proc/sys", 0, "x", None, 0);
        assert_eq!(r.sole_claim_at(b"/proc"), None);
        let r = Registry::new();
        r.add_claim(b"/proc", 5, "proc", 0, |_| true);
        r.add(b"/proc", 0, "x", None, 0); // newer: asked first
        assert_eq!(r.sole_claim_at(b"/proc"), None);
        let r = Registry::new();
        r.add(b"/proc", 6, "x", None, 0);
        r.add_claim(b"/proc", 5, "proc", 0, |_| true);
        assert_eq!(r.sole_claim_at(b"/proc"), None);
    }

    #[test]
    fn route_longest_prefix_and_boundaries() {
        let r = Registry::new();
        let root = r.add(b"/", 10, "f2fs", Some(makedev(254, 1)), 0);
        let mnt = r.add(b"/mnt", 11, "f2fs", Some(makedev(254, 2)), 0);
        let tmp = r.add(b"/tmp", 0, "tmpfs", Some(makedev(0, 10)), 0);
        assert_eq!(r.route(b"/etc/x").unwrap().port, 10);
        assert_eq!(r.route(b"/mnt").unwrap().port, 11);
        assert_eq!(r.route(b"/mnt/a/b").unwrap().port, 11);
        assert_eq!(r.route(b"/mntx/a").unwrap().port, 10, "prefix must end at a component");
        assert_eq!(r.route(b"/tmp/z").unwrap().dev, tmp.dev);
        assert_ne!(root.dev, mnt.dev);
        assert_ne!(root.mnt_id, mnt.mnt_id);
        assert_eq!(r.by_port(11).unwrap().id, mnt.id);
        assert_eq!(r.by_dev(mnt.dev).unwrap().port, 11);
        assert_eq!(mnt.fsid, [254, 2]);
    }

    /// Superblock ids start again after the last one that has a page-cache key, without the ids of mounts that are still there.
    #[test]
    fn superblock_ids_go_round() {
        let r = Registry::new();
        let id = |p: &[u8]| r.add(p, 5, "tmpfs", None, 0).id.0;
        assert_eq!((id(b"/a"), id(b"/b"), id(b"/c")), (1, 2, 3));
        assert!(r.remove(b"/b", 5));
        r.w.lock().ids = Ids::near_the_end();
        let mut last = sbid::LAST - sbid::WIN + 1;
        for _ in 0..sbid::WIN - 1 {
            let n = id(b"/x");
            assert_eq!(n, last + 1);
            assert!(crate::fast::key_of(SbId(n), 1).is_some() && r.remove(b"/x", 5));
            last = n;
        }
        assert_eq!((id(b"/d"), id(b"/e")), (2, 4));
    }

    /// The order after every kind of change is the one a stable sort by falling prefix length gives.
    #[test]
    fn order_of_the_table() {
        let r = Registry::new();
        let list = |r: &Registry| r.read(|s| s.iter().map(|m| (m.prefix.clone(), m.port)).collect::<Vec<_>>());
        let mut want: Vec<(Vec<u8>, u32)> = Vec::new();
        let sort = |v: &mut Vec<(Vec<u8>, u32)>| v.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        for i in 0..60u32 {
            let p = alloc::format!("/{}", "x".repeat((i * 7 % 5) as usize)).into_bytes();
            r.add(&p, i, "x", None, 0);
            want.insert(0, (p, i));
            sort(&mut want);
            assert_eq!(list(&r), want);
        }
        for i in 0..60u32 {
            let k = want.iter().position(|e| e.1 == i).unwrap();
            let old = want[k].0.clone();
            if i % 3 == 0 { assert!(r.remove(&old, i)); want.remove(k); }
            else {
                let p = alloc::format!("/{}", "y".repeat((i % 6) as usize)).into_bytes();
                assert!(r.rename(&old, i, &p) && r.set_flags(&p, i, i) && r.set_flags_port(i, i));
                want[k].0 = p;
                sort(&mut want);
            }
            assert_eq!(list(&r), want);
        }
    }

    /// The search by prefix length finds the mount that asking every one finds.
    #[test]
    fn covering_is_the_first_that_covers() {
        let r = Registry::new();
        let paths: Vec<Vec<u8>> = (0..400u32).map(|i| {
            let mut p = Vec::new();
            for k in 0..i % 5 { p.push(b'/'); p.extend((0..=(i >> (2 * k)) % 3).map(|j| b'a' + ((i >> (k + j)) & 1) as u8)); }
            if p.is_empty() || i % 7 == 0 { p.push(b'/'); }
            p
        }).chain([b"".to_vec(), b"a".to_vec(), b"ab/a".to_vec()]).collect();
        let check = |r: &Registry| r.read(|s| {
            assert!(s.lens.iter().copied().eq(s.first.iter().map(|m| m.prefix.len() as u32)));
            for p in &paths { for served in [false, true] {
                let want = s.iter().find(|m| (!served || m.port != 0) && m.covers(p)).map(|m| m.mnt_id);
                assert_eq!(s.covering(p, served).map(|m| m.mnt_id), want, "{:?}", core::str::from_utf8(p));
            } }
        });
        check(&r);
        for (i, p) in paths.iter().step_by(3).enumerate() {
            r.add(p, i as u32 % 4, "x", None, 0);
            if i % 5 == 0 { r.add_claim(p, 9, "x", 0, |rest| rest.len() % 2 == 0); }
            if i % 9 == 0 { check(&r); }
        }
        for (i, p) in paths.iter().step_by(3).enumerate() { if i % 2 == 0 { r.remove(p, i as u32 % 4); } else { r.rename(p, i as u32 % 4, b"/moved"); } }
        check(&r);
    }

    /// A door leads to its mount by path only, whatever covers the mount's own prefix, and a mount below one place is not below the other.
    #[test]
    fn doors() {
        let r = Registry::new();
        r.add(b"/", 1, "x", Some(makedev(8, 1)), 0);
        let a = r.add(b"/a", 2, "x", Some(makedev(8, 2)), 0);
        assert!(!r.add_door(b"/d/9", 9) && r.add_door(b"/d/2", 2));
        let port = |p: &[u8]| r.route(p).map(|x| (x.port, x.door));
        let d = r.route(b"/d/2/x").unwrap();
        assert_eq!((d.port, d.dev, d.mnt_id, d.plen, d.door), (2, a.dev, a.mnt_id, 4, true));
        assert!(!r.by_port(2).unwrap().door && !r.by_dev(a.dev).unwrap().door && r.by_prefix(b"/d/2").is_none());
        r.add(b"/a", 3, "x", None, 0);
        r.add(b"/a/in", 4, "x", None, 0);
        assert_eq!((port(b"/a/x"), port(b"/a/in/x"), port(b"/d/2/x"), port(b"/d/2/in/x")), (Some((3, false)), Some((4, false)), Some((2, true)), Some((2, true))));
        assert!(!r.any_below(b"/d/2"));
        r.add(b"/d/2/in", 5, "x", None, 0);
        r.add(b"/d/2", 6, "x", None, 0);
        assert!(r.any_below(b"/d/2") && r.by_prefix(b"/d/2").unwrap().port == 6);
        assert_eq!((port(b"/d/2/x"), port(b"/d/2/in/x"), port(b"/a/in/x")), (Some((6, false)), Some((5, false)), Some((4, false))));
        assert!(r.remove(b"/d/2", 6) && r.rename(b"/a", 2, b"/b") && r.set_flags_port(2, 1));
        assert_eq!((port(b"/d/2/x"), port(b"/b/x")), (Some((2, true)), Some((2, false))));
        assert_eq!([b"/d/2/x".as_slice(), b"/b/x"].map(|p| r.route(p).map(|x| x.mnt_flags)), [Some(1); 2]);
        assert!(r.remove(b"/d/2", 2) && r.by_port(2).is_some());
        assert_eq!(port(b"/d/2/x"), Some((1, false)));
    }

    /// A path by a door that has closed still leads to the volume, wherever that is mounted now, and to nothing else.
    #[test]
    fn a_closed_door_leads_to_the_volume() {
        let r = Registry::new();
        r.add(b"/", 1, "x", Some(makedev(8, 1)), 0);
        let a = r.add(b"/a", 2, "x", Some(makedev(8, 2)), 0);
        let path = |name: &str| [DOORS, name].concat().into_bytes();
        let port = |name: &str| [r.route(&path(name)), r.route_port(&path(name))].map(|x| x.map(|x| (x.port, x.door)));
        assert!(r.add_door(&path("2-7"), 2));
        let open = r.route(&path("2-7/f"));
        // As when the first mount goes and the one behind the door takes its place.
        assert!(r.rename(b"/a", 2, b"/b") && r.remove(&path("2-7"), 2));
        assert_eq!((r.route(&path("2-7/f")), open.unwrap().mnt_id), (open, a.mnt_id));
        assert_eq!((port("2-7"), port("2-7/d/f")), ([Some((2, true)); 2], [Some((2, true)); 2]));
        for other in ["2-0/f", "2-/f", "2/f", "2-7x/f", "3-7/f", "0-7/f", "x-7/f", "", "/f"] { assert_eq!(port(other), [Some((1, false)); 2], "{other}"); }
        assert!(r.remove(b"/b", 2));
        assert_eq!(port("2-7/f"), [Some((1, false)); 2]);
    }

    /// A door that outlives its mount leads to the server, with the device number, which nobody else gets before the door goes.
    #[test]
    fn a_door_outlives_its_mount() {
        let r = Registry::new();
        r.add(b"/", 1, "x", Some(makedev(8, 1)), 0);
        // Once the number is its owner's (freed before the mount goes, as for a superblock), once the table's own.
        for own in [false, true] {
            let dev = if own { r.add(b"/a", 2, "x", None, 0).dev } else { let d = r.anon_dev(); r.add(b"/a", 2, "x", Some(d), 0); d };
            assert!(r.add_door(b"/d/2", 2));
            if !own { r.anon_free(dev); }
            assert!(r.remove(b"/a", 2) && r.by_port(2).is_none());
            assert_eq!(r.route(b"/d/2/x").map(|x| (x.port, x.dev, x.door)), Some((2, dev, true)));
            assert_eq!((r.dev_of_port(2), r.route(b"/a/x").map(|x| x.port)), (Some(dev), Some(1)));
            let next = r.add(b"/a", 3, "x", None, 0).dev;
            assert_ne!(next, dev);
            assert!(r.remove(b"/d/2", 2) && r.dev_of_port(2).is_none());
            assert_eq!(r.add(b"/b", 4, "x", None, 0).dev, dev, "free once the door is gone");
            assert!(r.remove(b"/a", 3) && r.remove(b"/b", 4));
        }
    }

    /// A prepared mount has its numbers and is not found; inserted, it is the first of its name with the same numbers.
    #[test]
    fn a_prepared_mount_is_not_found() {
        let r = Registry::new();
        let old = r.add(b"/m", 1, "x", None, 0);
        let p = r.prepare(b"/m", 2, "x", None, 3);
        let n = p.route();
        assert!(n.mnt_id > old.mnt_id && n.dev != old.dev);
        assert_eq!(r.route_port(b"/m/f").unwrap().port, 1);
        assert!(r.by_port(2).is_none());
        assert_eq!(r.insert(p).mnt_id, n.mnt_id);
        let now = r.by_prefix(b"/m").unwrap();
        assert_eq!((now.port, now.mnt_id, now.dev, now.mnt_flags), (2, n.mnt_id, n.dev, 3));
    }

    /// The first piece takes `PIECE` mounts, the next one starts the second; every lookup finds both ends.
    #[test]
    fn at_the_size_of_a_piece() {
        let (r, name) = (Registry::new(), |i: usize| alloc::format!("/{i:06}").into_bytes());
        let shape = |r: &Registry| r.read(|s| (s.first.len(), s.more.iter().map(|p| p.len()).sum::<usize>(), s.more.len()));
        let ends = |r: &Registry, n: usize| for i in [0, 1, n - 1] {
            let port = i as u32 + 1;
            assert_eq!([r.route(&name(i)), r.route_port(&name(i)), r.by_port(port), r.by_prefix(&name(i))].map(|x| x.unwrap().port), [port; 4]);
        };
        for i in 0..PIECE { r.add(&name(i), i as u32 + 1, "x", None, 0); }
        assert_eq!((shape(&r), r.len()), ((PIECE, 0, 0), PIECE));
        ends(&r, PIECE);
        assert!(r.by_port(PIECE as u32 + 1).is_none());
        r.add(&name(PIECE), PIECE as u32 + 1, "x", None, 0);
        assert_eq!((shape(&r), r.len()), ((PIECE, 1, 1), PIECE + 1));
        ends(&r, PIECE + 1);
        assert!(r.set_flags(&name(0), 1, 5) && r.remove(&name(PIECE), PIECE as u32 + 1));
        let (first, more, _) = shape(&r); // the second piece may stay, empty
        assert_eq!((first, more, r.by_port(1).unwrap().port), (PIECE, 0, 1));
    }

    /// No piece is above one page, and the pieces are one list.
    #[test]
    fn long_tables_are_in_pieces() {
        let r = Registry::new();
        for i in 0..PIECE + 10 { r.add(alloc::format!("/{i:06}").as_bytes(), i as u32 + 1, "x", None, 0); }
        r.read(|s| assert!(s.more.len() == 1 && s.first.len() == PIECE && s.more[0].capacity() <= PIECE));
        assert!(r.remove(b"/000005", 6) && r.route(b"/000005/a").is_none());
        assert_eq!((r.len(), r.route(b"/000006/a").unwrap().port), (PIECE + 9, 7));
    }

    #[test]
    fn anon_devs_distinct_and_reused() {
        let r = Registry::new();
        let a = r.add(b"/a", 1, "x", None, 0);
        let b = r.add(b"/b", 2, "x", None, 0);
        assert_ne!(a.dev, b.dev);
        assert_eq!(dev_major_minor(a.dev), (0, ANON_FIRST));
        assert!(r.remove(b"/a", 1));
        let c = r.add(b"/c", 3, "x", None, 0);
        assert_eq!(c.dev, a.dev, "lowest free minor is reused after umount");
        assert!(!r.remove(b"/nope", 1));
        assert_eq!(r.route(b"/a/f"), None);
    }

    #[test]
    fn clashing_block_dev_falls_back_to_anon() {
        let r = Registry::new();
        let d = makedev(254, 1);
        let a = r.add(b"/a", 1, "f2fs", Some(d), 0);
        let b = r.add(b"/b", 2, "f2fs", Some(d), 0);
        assert_eq!(a.dev, d);
        assert_ne!(b.dev, d);
        assert_eq!(dev_major_minor(b.dev).0, 0);
    }

    #[test]
    fn names_of_mount_points() {
        let r = Registry::new();
        assert!(!r.may_have_name(b"disk"));
        for i in 0..300 { r.add(format!("/run/{i}/merged").as_bytes(), i + 1, "x", None, 0); }
        r.add(b"/mnt/disk", 1000, "x", None, 0);
        assert!(r.may_have_name(b"disk") && r.may_have_name(b"merged") && !r.may_have_name(b"mnt"));
        assert!(r.rename(b"/mnt/disk", 1000, b"/mnt/other"));
        assert!(!r.may_have_name(b"disk") && r.may_have_name(b"other"));
        for i in 0..300 { assert!(r.may_have_name(b"merged")); r.remove(format!("/run/{i}/merged").as_bytes(), i + 1); }
        assert!(!r.may_have_name(b"merged") && r.may_have_name(b"other"));
    }

    #[test]
    fn mnt_ids_never_reused() {
        let r = Registry::new();
        let a = r.add(b"/a", 1, "x", None, 0);
        r.remove(b"/a", 1);
        let b = r.add(b"/a", 1, "x", None, 0);
        assert!(b.mnt_id > a.mnt_id);
    }

    #[test]
    fn concurrent_readers_see_consistent_snapshots() {
        let r = Arc::new(Registry::new());
        r.add(b"/", 1, "x", None, 0);
        let mut th = Vec::new();
        for _ in 0..4 {
            let r = r.clone();
            th.push(std::thread::spawn(move || {
                for _ in 0..20000 {
                    let x = r.route(b"/m/f").unwrap();
                    assert!(x.port == 1 || x.port == 2);
                }
            }));
        }
        for i in 0..200 {
            r.add(b"/m", 2, "x", None, i);
            r.remove(b"/m", 2);
        }
        for t in th { t.join().unwrap(); }
    }
}
