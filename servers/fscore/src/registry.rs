//! Mount registry (fscommon.md sec. 4): one `Mount` per mounted superblock, the single
//! source of `st_dev`, `fsid` and the mount id, plus a lock-free routing snapshot.
//!
//! * `st_dev` is the backing block device's dev_t, or an anonymous `0:N` minor handed
//!   out by one allocator (lowest free minor, reused after umount, like Linux `ida`).
//!   Minors below `ANON_FIRST` are reserved for fixed legacy numbers (0:1, tmpfs roots).
//! * Routing reads the current snapshot without taking any lock: readers register in one
//!   of two epoch counters, writers (mount/umount, rare) build a fresh immutable snapshot,
//!   swap the pointer, then wait for the readers of the old epoch to drain before freeing.
//!   A mount/umount therefore costs a Vec clone; a path lookup costs two atomic RMWs.
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering::SeqCst};
use spin::Mutex;

use crate::traits::Fs;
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
    /// Partial mount (procfs.synth): when set, only paths under the prefix whose remainder (`/name...`) the
    /// predicate accepts route here; every other path under the prefix falls through to the next mount.
    pub claim: Option<fn(&[u8]) -> bool>,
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
}

impl Mount {
    fn route(&self) -> Route {
        Route { id: self.id, mnt_id: self.mnt_id, port: self.port, dev: self.dev, fsid: self.fsid,
                mnt_flags: self.mnt_flags, plen: self.prefix.len(), partial: self.claim.is_some() }
    }
    fn covers(&self, path: &[u8]) -> bool {
        let pb = &self.prefix[..];
        path.starts_with(pb) && (pb == b"/" || path.len() == pb.len() || path.get(pb.len()) == Some(&b'/'))
            && self.claim.map_or(true, |c| c(&path[pb.len()..]))
    }
}

/// Immutable routing table, longest prefix first.
pub struct Snapshot {
    pub mounts: Vec<Arc<Mount>>,
}

impl Snapshot {
    pub fn route(&self, path: &[u8]) -> Option<Route> {
        self.mounts.iter().find(|m| m.covers(path)).map(|m| m.route())
    }
}

struct Writer {
    next_sb: u32,
    next_mnt: u32,
    /// Bit n = anonymous minor n in use.
    anon: Vec<u64>,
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

static EMPTY: Snapshot = Snapshot { mounts: Vec::new() };

impl Registry {
    pub const fn new() -> Self {
        Self {
            names: LastNames::new(),
            cur: AtomicPtr::new(core::ptr::null_mut()),
            epoch: AtomicUsize::new(0),
            readers: [const { [const { Cnt(AtomicUsize::new(0)) }; RD_CPUS] }; 2],
            retired: Mutex::new(Vec::new()),
            w: Mutex::new(Writer { next_sb: 1, next_mnt: MNT_ID_FIRST, anon: Vec::new() }),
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
    pub fn sole_port_at(&self, prefix: &[u8], ignore: impl Fn(&[u8]) -> bool) -> Option<u32> {
        self.read(|s| {
            let mut port = None;
            for m in s.mounts.iter() {
                if m.prefix == prefix {
                    if m.claim.is_some() { return None; }
                    if port.is_none() && m.port != 0 { port = Some(m.port); }
                } else if m.prefix.len() > prefix.len() && m.prefix.starts_with(prefix) && m.prefix[prefix.len()] == b'/' && !ignore(&m.prefix) { return None; }
            }
            port
        })
    }
    pub fn by_port(&self, port: u32) -> Option<Route> {
        self.read(|s| s.mounts.iter().find(|m| m.port == port && port != 0).map(|m| m.route()))
    }
    pub fn by_dev(&self, dev: u64) -> Option<Route> {
        self.read(|s| s.mounts.iter().find(|m| m.dev == dev && m.claim.is_none()).map(|m| m.route()))
    }
    pub fn by_prefix(&self, prefix: &[u8]) -> Option<Route> {
        self.read(|s| s.mounts.iter().find(|m| m.prefix == prefix).map(|m| m.route()))
    }
    pub fn len(&self) -> usize { self.read(|s| s.mounts.len()) }
    /// Can `name` be the last name of some mount point?
    pub fn may_have_name(&self, name: &[u8]) -> bool { self.names.may_have(name) }

    /// Publish `list` (already sorted) as the new snapshot and retire the old one.
    fn publish(&self, list: Vec<Arc<Mount>>) {
        for m in list.iter() { self.names.add(&m.prefix); }
        let new = Box::into_raw(Box::new(Snapshot { mounts: list }));
        let old = self.cur.swap(new, SeqCst);
        // (It is freed below at the earliest.)
        if !old.is_null() { for m in unsafe { (*old).mounts.iter() } { self.names.remove(&m.prefix); } }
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

    fn current(&self) -> Vec<Arc<Mount>> {
        // Writers are serialized by `w`, so reading the pointer plainly is fine.
        let p = self.cur.load(SeqCst);
        if p.is_null() { Vec::new() } else { unsafe { (*p).mounts.clone() } }
    }

    fn sorted(mut v: Vec<Arc<Mount>>) -> Vec<Arc<Mount>> {
        v.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
        v
    }

    fn anon_alloc(w: &mut Writer) -> u64 {
        let mut n = ANON_FIRST as usize;
        loop {
            let (i, b) = (n / 64, n % 64);
            if i >= w.anon.len() { w.anon.resize(i + 1, 0); }
            if w.anon[i] & (1 << b) == 0 { w.anon[i] |= 1 << b; return makedev(0, n as u32); }
            n += 1;
        }
    }
    fn anon_release(w: &mut Writer, dev: u64) {
        let (maj, min) = dev_major_minor(dev);
        if maj != 0 || min < ANON_FIRST { return; }
        let (i, b) = (min as usize / 64, min as usize % 64);
        if let Some(x) = w.anon.get_mut(i) { *x &= !(1 << b); }
    }

    /// Allocate an anonymous `0:N` device number outside any mount (superblocks that live in
    /// the mount-namespace layer); give it back with [`Registry::anon_free`].
    pub fn anon_dev(&self) -> u64 { Self::anon_alloc(&mut self.w.lock()) }
    pub fn anon_free(&self, dev: u64) { Self::anon_release(&mut self.w.lock(), dev) }

    /// Fresh mount id (monotonic, never reused).
    pub fn alloc_mnt_id(&self) -> u32 { let mut w = self.w.lock(); let i = w.next_mnt; w.next_mnt += 1; i }

    /// Register a mount at `prefix`. `dev` is the backing device's dev_t or a fixed anonymous
    /// number (kept as given when no other mount uses it); `None`, 0, or a clash allocates an
    /// anonymous minor. The newest entry wins among equal prefixes.
    pub fn add(&self, prefix: &[u8], port: u32, fstype: &'static str, dev: Option<u64>, mnt_flags: u32) -> Route {
        let mut w = self.w.lock();
        let mut list = self.current();
        let (dev, anon) = match dev.filter(|&d| d != 0 && !list.iter().any(|m| m.dev == d)) {
            Some(d) => (d, false),
            None => (Self::anon_alloc(&mut w), true),
        };
        let id = w.next_sb; w.next_sb += 1;
        let mnt_id = w.next_mnt; w.next_mnt += 1;
        let (maj, min) = dev_major_minor(dev);
        let m = Arc::new(Mount {
            id: SbId(id), mnt_id, port, dev, fsid: [maj, min], mnt_flags, prefix: prefix.to_vec(), fstype,
            fs: None, info: None, dcache: None, icache: None, anon, claim: None,
        });
        let r = m.route();
        list.insert(0, m);
        self.publish(Self::sorted(list));
        r
    }

    /// Register a partial (claim) mount at `prefix` that reports the st_dev of the existing non-claim mount at the same
    /// prefix (one superblock to userspace), without becoming the target of [`Registry::by_dev`]. Falls back to an
    /// anonymous device when no such mount exists.
    pub fn add_claim(&self, prefix: &[u8], port: u32, fstype: &'static str, mnt_flags: u32, claim: fn(&[u8]) -> bool) -> Route {
        let mut w = self.w.lock();
        let mut list = self.current();
        let parent = list.iter().find(|m| m.prefix == prefix && m.claim.is_none()).map(|m| m.dev);
        let (dev, anon) = match parent { Some(d) => (d, false), None => (Self::anon_alloc(&mut w), true) };
        let id = w.next_sb; w.next_sb += 1;
        let mnt_id = w.next_mnt; w.next_mnt += 1;
        let (maj, min) = dev_major_minor(dev);
        let m = Arc::new(Mount {
            id: SbId(id), mnt_id, port, dev, fsid: [maj, min], mnt_flags, prefix: prefix.to_vec(), fstype,
            fs: None, info: None, dcache: None, icache: None, anon, claim: Some(claim),
        });
        let r = m.route();
        list.insert(0, m);
        self.publish(Self::sorted(list));
        r
    }

    /// Drop the mount at `prefix` served on `port`, returning its anonymous minor to the pool.
    pub fn remove(&self, prefix: &[u8], port: u32) -> bool {
        let mut w = self.w.lock();
        let mut list = self.current();
        let Some(i) = list.iter().position(|m| m.prefix == prefix && m.port == port) else { return false };
        let old = list.remove(i);
        if old.anon { Self::anon_release(&mut w, old.dev); }
        self.publish(list);
        true
    }

    /// Rebuild the entry at `prefix`/`port` with `f` applied (flags, new prefix after pivot_root).
    fn edit(&self, prefix: &[u8], port: u32, f: impl Fn(&Mount) -> Mount) -> bool {
        let _w = self.w.lock();
        let mut list = self.current();
        let Some(i) = list.iter().position(|m| m.prefix == prefix && m.port == port) else { return false };
        list[i] = Arc::new(f(&list[i]));
        self.publish(Self::sorted(list));
        true
    }

    fn clone_with(o: &Mount, prefix: Vec<u8>, mnt_flags: u32) -> Mount {
        Mount { id: o.id, mnt_id: o.mnt_id, port: o.port, dev: o.dev, fsid: o.fsid, mnt_flags, prefix,
                fstype: o.fstype, fs: o.fs.clone(), info: o.info, dcache: o.dcache.clone(), icache: o.icache.clone(), anon: o.anon, claim: o.claim }
    }

    /// Make the mount at `prefix`/`port` a partial mount that only claims the paths `claim` accepts.
    pub fn set_claim(&self, prefix: &[u8], port: u32, claim: fn(&[u8]) -> bool) -> bool {
        self.edit(prefix, port, |o| { let mut m = Self::clone_with(o, o.prefix.clone(), o.mnt_flags); m.claim = Some(claim); m })
    }

    /// Update the mount flags of the mount at `prefix`/`port` (remount).
    pub fn set_flags(&self, prefix: &[u8], port: u32, mnt_flags: u32) -> bool {
        self.edit(prefix, port, |o| Self::clone_with(o, o.prefix.clone(), mnt_flags))
    }
    /// Update the mount flags of every mount served on `port`.
    pub fn set_flags_port(&self, port: u32, mnt_flags: u32) -> bool {
        let _w = self.w.lock();
        let mut list = self.current();
        let mut hit = false;
        for m in list.iter_mut().filter(|m| m.port == port && port != 0) {
            *m = Arc::new(Self::clone_with(m, m.prefix.clone(), mnt_flags)); hit = true;
        }
        if hit { self.publish(list); }
        hit
    }
    /// Move a mount to a new prefix (pivot_root).
    pub fn rename(&self, prefix: &[u8], port: u32, new_prefix: &[u8]) -> bool {
        self.edit(prefix, port, |o| Self::clone_with(o, new_prefix.to_vec(), o.mnt_flags))
    }
    /// Longest-prefix route over the mounts served by a port (legacy filesystem servers).
    pub fn route_port(&self, path: &[u8]) -> Option<Route> {
        self.read(|s| s.mounts.iter().find(|m| m.port != 0 && m.covers(path)).map(|m| m.route()))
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
