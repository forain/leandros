//! Runtime block-device registry and the 4096-byte block façade.
//!
//! Every disk — virtio-blk at boot, USB mass storage whenever it finishes
//! enumerating — is a `BlockDevice` (shared, `DevRef`, when it can be unplugged) registered here and gets an
//! index plus a Linux name. Partitions found on a disk become further entries
//! (`sda2`, `vda1`) that point at the same device with a sector offset.
//!
//! # Index and name stability
//!
//! * Indices are **append-only**: an entry, once registered, keeps its index
//!   for the life of the kernel and is never removed.
//! * At boot, every virtio disk is registered first, in PCI order, before any
//!   partition scan — so QEMU's vda/vdb/vdc stay at indices 0/1/2 exactly as
//!   before. Partitions of those disks (the vda boot image's ESP) are scanned
//!   only afterwards and land at index 3 and up.
//! * Names are `<class><letter>` with a per-class letter counter (`vda`,
//!   `vdb`, …; `sda`, `sdb`, …), and `<disk><N>` (or `<disk>p<N>` when the
//!   disk name ends in a digit) for partitions.
//!
//! # The façade
//!
//! `read_block`/`read_blocks`/`write_block`/`flush`/`has_f2fs`/`info`/
//! `device_count` keep the signatures every caller (servers/f2fs, the VFS
//! `DiskOps`, `sys_mount`) already used with the old compile-time
//! `virtio_blk` alias. Blocks are 4096 bytes; the façade converts to device
//! sectors, adds a partition's start, and refuses I/O past a partition's end.
//!
//! # Locking
//!
//! `REG` is held only to copy an entry out or append one. All I/O runs after
//! it is dropped, against the device's own lock, so a slow USB stick never
//! stalls virtio I/O and registration from a USB enumeration thread never
//! blocks readers.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use spin::Mutex;

pub use crate::blockdev::{
    is_f2fs_block0, parse_root_arg, BlkBuf, BlkErr, BlkReq, BlockDevice, BootDisk, DiskDesc, RootErr, NAME_MAX,
};
use crate::blockdev::{entry_id, id_slot, DevRef};
use crate::partscan::{self, PartType, PartUuid, Table};
use crate::pci::{serial_debug as log, serial_debug_dec as log_dec};

/// Registry capacity: disks plus their partitions.
pub const MAX_ENTRIES: usize = 128;
const BLOCK: usize = 4096;

#[derive(Clone)]
struct Entry {
    dev: DevRef<'static>,
    /// `BlockDevice::sys_parent` and `product`, kept for good (`intern`): the VFS mirror and sysfs name them later.
    sys_parent: &'static str,
    product: (&'static str, &'static str),
    name: [u8; NAME_MAX],
    nlen: u8,
    /// `/dev/<name>` (`intern_path`).
    path: &'static str,
    parent: Option<u32>,
    pno: u32,
    /// First sector within `dev` (0 for a whole disk).
    start: u64,
    /// Length in sectors (0 = unknown, whole disks only).
    nsectors: u64,
    ss: u32,
    /// Starts on a 4096-byte boundary of the device: required for f2fs.
    aligned: bool,
    ptype: Option<PartType>,
    partuuid: Option<PartUuid>,
    /// Disk-level identity from its partition table (whole disks only).
    disk_id: Option<BootDisk>,
    class: &'static str,
    ordinal: u16,
    removable: bool,
    /// The device was unplugged (lane usbunplug): open files that still name the entry fail with
    /// EIO, and it no longer has a name, I/O or geometry. Its slot may be given to a new entry.
    gone: bool,
    /// The index callers know this entry by: `blockdev::entry_id(slot, generation)`. An index
    /// whose slot was given to another entry since no longer matches and finds nothing.
    id: u32,
    /// `BlockDevice::stacked`.
    stacked: bool,
    /// `REG_GEN` when it was retired: the slot retired longest ago is reused first.
    retired: usize,
}

impl Entry {
    fn name(&self) -> &[u8] { &self.name[..self.nlen as usize] }
    /// The guard for a request on this entry: a stacked one is not counted, the requests it makes below are.
    fn gate(&self, io: IoGuard) -> Option<IoGuard> { if self.stacked { None } else { Some(io) } }
}

struct Registry {
    e: [Option<Entry>; MAX_ENTRIES],
    /// Slots ever used (high-water mark).
    n: usize,
}

static REG: Mutex<Registry> = Mutex::new(Registry { e: [const { None }; MAX_ENTRIES], n: 0 });
/// Published `Registry::n`: a slot below it always holds an entry (perhaps a retired one).
static COUNT: AtomicUsize = AtomicUsize::new(0);

/// Per-entry I/O accounting for `/proc/diskstats`: [read ios, read sectors,
/// write ios, write sectors], sectors in 512-byte units. Counted on success.
/// Counted per slot; `IO_BASE` holds what a slot had counted when its present entry took it.
static IO_STATS: crate::iostats::IoStats<MAX_ENTRIES> = crate::iostats::IoStats::new();
static IO_BASE: Mutex<[([u64; crate::iostats::NSTAT], u64, [u64; 3]); MAX_ENTRIES]> = Mutex::new([([0; crate::iostats::NSTAT], 0, [0; 3]); MAX_ENTRIES]);
/// Slot of index `idx`, for `IO_STATS`.
#[inline]
fn st(idx: usize) -> usize { id_slot::<MAX_ENTRIES>(idx) }

/// Run one device request under the entry's `/proc/diskstats` accounting.
#[inline]
fn timed(dev_idx: usize, write: bool, bytes: usize, f: impl FnOnce() -> bool) -> bool {
    let k = if write { crate::iostats::Kind::Write } else { crate::iostats::Kind::Read };
    IO_STATS.timed(st(dev_idx), k, bytes, f)
}

/// Writes of entry `dev_idx` absorbed into another request by [`Batch`].
pub fn io_write_merges(dev_idx: usize) -> u64 {
    if get_any(dev_idx).is_none() { return 0; }
    IO_STATS.merges(st(dev_idx)).saturating_sub(IO_BASE.lock()[st(dev_idx)].1)
}

/// `[ios, sectors, ms]` of the discards of entry `dev_idx`.
pub fn io_discards(dev_idx: usize) -> [u64; 3] {
    if get_any(dev_idx).is_none() { return [0; 3]; }
    let (v, base) = (IO_STATS.discards(st(dev_idx)), IO_BASE.lock()[st(dev_idx)].2);
    [v[0].saturating_sub(base[0]), v[1].saturating_sub(base[1]), v[2].saturating_sub(base[2])]
}

/// See [`crate::iostats::NSTAT`] for the layout; entry `dev_idx`.
pub fn io_stats(dev_idx: usize) -> [u64; crate::iostats::NSTAT] {
    if get_any(dev_idx).is_none() { return [0; crate::iostats::NSTAT]; }
    let mut v = IO_STATS.get(st(dev_idx));
    let base = IO_BASE.lock()[st(dev_idx)].0;
    for (i, (v, b)) in v.iter_mut().zip(base).enumerate() {
        if i != crate::iostats::IN_FLIGHT { *v = v.saturating_sub(b); } // a gauge, not a counter
    }
    v
}
/// Serializes whole registrations (a disk plus its partition scan). `REG`
/// alone only makes each `push` atomic: two disks registering at once (an
/// NVMe namespace and a USB stick, each from its own probe thread) used to
/// interleave, so a disk's partitions did not follow it at consecutive
/// indices, and `init` scanned `first..first + n` assuming they did. A
/// sleeping lock, because a partition scan reads the disk.
static REGISTER: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

fn get(idx: usize) -> Option<Entry> {
    get_any(idx).filter(|e| !e.gone)
}

/// [`get`], including entries whose device was unplugged.
fn get_any(idx: usize) -> Option<Entry> {
    if id_slot::<MAX_ENTRIES>(idx) >= COUNT.load(Ordering::Acquire) { return None; }
    REG.lock().entry(idx).cloned()
}

impl Registry {
    /// The entry known by index `idx`: none when its slot belongs to a later entry.
    fn entry(&self, idx: usize) -> Option<&Entry> {
        self.e[id_slot::<MAX_ENTRIES>(idx)].as_ref().filter(|e| e.id as usize == idx)
    }
    fn entry_mut(&mut self, idx: usize) -> Option<&mut Entry> {
        self.e[id_slot::<MAX_ENTRIES>(idx)].as_mut().filter(|e| e.id as usize == idx)
    }
    /// Entries with a device, in slot order.
    fn live(&self) -> impl Iterator<Item = &Entry> {
        self.e[..self.n].iter().flatten().filter(|e| !e.gone)
    }
}

/// Index of the live entry in slot `slot` (`0..device_count()`): how to walk the registry. A walk
/// that must see every entry of a disk may not assume that partitions follow it.
pub fn id_at(slot: usize) -> Option<usize> {
    if slot >= COUNT.load(Ordering::Acquire) { return None; }
    REG.lock().e[slot].as_ref().filter(|e| !e.gone).map(|e| e.id as usize)
}

/// Indices of every live entry of a real disk, in slot order: where a file system is looked for by its label.
fn live_ids() -> alloc::vec::Vec<usize> {
    (0..device_count()).filter_map(id_at).filter(|&i| get(i).map_or(false, |e| !e.stacked)).collect()
}

/// Bumped whenever an entry appears or goes away: the VFS mirror rescans when it changes.
static REG_GEN: AtomicUsize = AtomicUsize::new(0);

pub fn registry_generation() -> usize { REG_GEN.load(Ordering::Acquire) }

/// Tell the desktop (NETLINK_KOBJECT_UEVENT, subsystem `block`) that `e` appeared, changed or went
/// away. DEVPATH is where the entry is in /sys (`vfs_server::block::sys_devpath`). Callers hold `REGISTER` (it keeps the order), not `REG`.
fn uevent(action: &str, e: &Entry) {
    if e.stacked { return; } // the VFS announces its nodes itself
    let name = core::str::from_utf8(e.name()).unwrap_or("?");
    // The numbers the VFS gives the node (`vfs_server::block`, `mirror`): 16 minors per disk, one per CD drive,
    // whose partitions are in the "blkext" major.
    let ord = e.ordinal as u32;
    let (major, minor) = match (e.class, e.parent) {
        ("sr", None) => (11, ord),
        ("sr", Some(_)) => (259, 0x1000 + ord * 0x800 + e.pno),
        (c, _) => (match c { "nvme" => 259, "sd" => 8, "mmcblk" => 179, _ => 254 }, ord * 16 + e.pno),
    };
    let mut props = alloc::vec![
        ("SUBSYSTEM", alloc::string::String::from("block")),
        ("MAJOR", alloc::format!("{}", major)),
        ("MINOR", alloc::format!("{}", minor)),
        ("DEVNAME", alloc::string::String::from(name)),
        ("DEVTYPE", alloc::string::String::from(if e.parent.is_some() { "partition" } else { "disk" })),
    ];
    // The node's permissions (`dev_perm` there): udevd sets what the event says, else it would make every node 0600.
    let (mode, gid) = if e.class == "mmcblk" { ("0600", "0") } else { ("0660", "6") };
    props.push(("DEVMODE", mode.into()));
    props.push(("DEVGID", gid.into()));
    if e.parent.is_some() { props.push(("PARTN", alloc::format!("{}", e.pno))); }
    let at = match e.sys_parent { "" => "platform/disks", p => p };
    let mut path = alloc::format!("/devices/{}/block/", at);
    if let Some(d) = e.parent.and_then(|p| get_any(p as usize)) {
        path.push_str(core::str::from_utf8(d.name()).unwrap_or("?"));
        path.push('/');
    }
    path.push_str(name);
    ipc::uevent::emit(action, &path, &props);
}

/// Mark `e` as gone. The caller holds `REG` and drops the returned device after it let `REG` go: that may free it.
#[must_use = "drop it without REG"]
fn retire(e: &mut Entry) -> DevRef<'static> {
    e.gone = true;
    e.retired = REG_GEN.fetch_add(1, Ordering::AcqRel);
    core::mem::replace(&mut e.dev, DevRef::Fixed(&crate::blockdev::NoDisk))
}

/// Retire disk `idx` and its partitions after the device was unplugged.
/// An index never names a second entry (only its slot is reused, `entry_id`),
/// so an open file, mount or module that still holds one of them fails every
/// request (EIO) instead of reaching a different disk. The registry lets go of
/// the device: a `Plugged` one is freed when the last request on it returns.
/// Returns the number of entries retired.
pub fn remove_disk(idx: usize) -> usize { remove_disk_sync(idx, 0).0 }

/// [`remove_disk`], then wait up to `ms` until no request is inside the device any more. The second value: none is, so
/// what the device object points to may be freed (always true for an index that names no disk).
pub fn remove_disk_sync(idx: usize, ms: u64) -> (usize, bool) {
    let g = REGISTER.lock();
    // Partitions first, as on Linux.
    let mut out: alloc::vec::Vec<(usize, Entry)> = live_parts(idx);
    if let Some(e) = get(idx) { out.push((idx, e)); }
    for (i, _) in &out {
        // `_dev` goes after the lock: `out` still holds the device, so nothing is freed here either way.
        let _dev = REG.lock().entry_mut(*i).map(retire);
    }
    for (_, e) in &out { uevent("remove", e); }
    drop(g);
    let n = out.len();
    let dev = out.pop().map(|(_, e)| e.dev);
    drop(out);
    let Some(DevRef::Plugged(d)) = dev else { return (n, dev.is_none()) };
    let end = sched::monotonic_ns().saturating_add(ms * 1_000_000);
    loop {
        // Entries give out no new reference now, so the count only falls.
        if alloc::sync::Arc::strong_count(&d) == 1 { return (n, true); }
        if sched::monotonic_ns() >= end { return (n, false); }
        sched::kthread::msleep(1);
    }
}

static CLAIMS: Mutex<crate::blockdev::Claims> = Mutex::new(crate::blockdev::Claims::new());

/// Held by a mount until it is in the tables of its file system, or by an eject. Its thread is not removed before the drop,
/// also when it is killed: a claim left behind would refuse every later eject or mount of the disk.
pub struct DiskClaim(usize, #[allow(dead_code)] sched::ksync::MustFinish);
impl Drop for DiskClaim {
    fn drop(&mut self) { CLAIMS.lock().done(self.0); }
}

/// A mount of entry `idx` begins. `None`: its disk is being ejected (EBUSY).
pub fn claim_mount(idx: usize) -> Option<DiskClaim> {
    let disk = get_any(idx).and_then(|e| e.parent).map_or(idx, |p| p as usize);
    let finish = sched::ksync::MustFinish::new();
    CLAIMS.lock().mount(disk).ok()?;
    Some(DiskClaim(disk, finish))
}

/// Whole disk `idx` is about to be ejected or stopped: until the claim is dropped no mount begins. `None`: one is under way.
/// What is mounted already is for the caller to check, with the claim held.
pub fn claim_eject(idx: usize) -> Option<DiskClaim> {
    let finish = sched::ksync::MustFinish::new();
    CLAIMS.lock().eject(idx).ok()?;
    Some(DiskClaim(idx, finish))
}

/// [`BlockDevice::start_stop`] on whole disk `idx`; -errno on failure. When the medium has left, the disk and its
/// partitions go away as after an unplug: there is no block device without a medium here.
pub fn start_stop(idx: usize, op: u8) -> isize {
    let Some(e) = get(idx).filter(|e| e.parent.is_none()) else { return -6 };
    match e.dev.start_stop(op) {
        None => -25,
        Some(Err(_)) => -5,
        Some(Ok(left)) => {
            if left { remove_disk(idx); }
            0
        }
    }
}

/// `/dev/<name>` of disk `idx` and of its live partitions (a mount names one of them).
pub fn family_paths(idx: usize) -> alloc::vec::Vec<&'static str> {
    let t = REG.lock();
    t.live().filter(|e| e.id as usize == idx || e.parent.map(|p| p as usize) == Some(idx)).map(|e| e.path).collect()
}

/// Index of disk `idx` and of its live partitions.
pub fn family_ids(idx: usize) -> alloc::vec::Vec<usize> {
    let t = REG.lock();
    t.live().filter(|e| e.id as usize == idx || e.parent.map(|p| p as usize) == Some(idx)).map(|e| e.id as usize).collect()
}

/// `/dev/<name>` for good. None: no memory. Callers hold `REGISTER`, not `REG`.
fn intern_path(name: &[u8]) -> Option<&'static str> {
    intern("/dev/", core::str::from_utf8(name).unwrap_or("?"))
}

/// `s` for good, stored once ([`intern`]): the class or name of a module's disk. Task context, no lock held.
pub fn intern_name(s: &str) -> Option<&'static str> {
    let _g = REGISTER.lock();
    intern("", s)
}

/// `prefix` + `s` for good: each text is stored once, however often a disk of that name, place or model comes back.
/// None: no memory. Callers hold `REGISTER`, not `REG`.
fn intern(prefix: &str, s: &str) -> Option<&'static str> {
    static TEXTS: Mutex<alloc::vec::Vec<&'static str>> = Mutex::new(alloc::vec::Vec::new());
    if prefix.is_empty() && s.is_empty() { return Some(""); }
    if let Some(p) = TEXTS.lock().iter().copied().find(|p| p.strip_prefix(prefix) == Some(s)) { return Some(p); }
    let mut n = alloc::string::String::new();
    n.try_reserve_exact(prefix.len() + s.len()).ok()?;
    n.push_str(prefix);
    n.push_str(s);
    // Only registrations add texts and REGISTER lets one at a time in: nobody else grows the list now.
    let mut grown: alloc::vec::Vec<&'static str> = alloc::vec::Vec::new();
    let len = TEXTS.lock().len();
    if len == TEXTS.lock().capacity() { grown.try_reserve_exact(len * 2 + 16).ok()?; }
    let p: &'static str = n.leak();
    let mut l = TEXTS.lock();
    if grown.capacity() != 0 { grown.extend_from_slice(&l); core::mem::swap(&mut *l, &mut grown); }
    l.push(p);
    drop(l); // the old list is freed after the lock
    Some(p)
}

fn push_dec(out: &mut [u8; NAME_MAX], mut n: usize, v: u32) -> Option<usize> {
    let mut d = [0u8; 10];
    let mut i = 0;
    let mut x = v;
    loop { d[i] = b'0' + (x % 10) as u8; i += 1; x /= 10; if x == 0 { break; } }
    if n + i > NAME_MAX { return None; }
    while i > 0 { i -= 1; out[n] = d[i]; n += 1; }
    Some(n)
}

/// Name an entry and put it into a slot: a fresh one, else the one retired longest ago. The caller
/// holds `REGISTER`, so nobody else adds an entry between the two holds of `REG` and no two
/// registrations of a class draw the same letter.
fn push(mut e: Entry) -> Result<usize, BlkErr> {
    let t = REG.lock();
    let mut name = [0u8; NAME_MAX];
    let nlen = match e.parent {
        None => {
            // Lowest ordinal no live disk of the class holds: a stick that
            // is unplugged and plugged back in gets its old name again.
            let taken = |o: usize| t.live()
                .any(|x| x.parent.is_none() && x.class == e.class && x.ordinal as usize == o);
            let ord = (0..).find(|&o| !taken(o)).unwrap_or(0);
            e.ordinal = ord as u16;
            if let Some(fixed) = e.dev.disk_name() {
                // The driver names the disk itself (`nvme0n1`).
                let f = fixed.as_bytes();
                if f.is_empty() || f.len() > NAME_MAX - 3 { return Err(BlkErr::Unsupported); }
                if t.live().any(|x| x.name() == f) { return Err(BlkErr::Unsupported); }
                name[..f.len()].copy_from_slice(f);
                // A fixed `<class><letter>` (vdb, the SD card of a module) has that letter's ordinal: its minors, and the
                // letter stays taken for the next disk of the class.
                if let Some([l @ b'a'..=b'z']) = f.strip_prefix(e.class.as_bytes()) { e.ordinal = (l - b'a') as u16; }
                f.len()
            } else {
                let c = e.class.as_bytes();
                let mut n = c.len().min(NAME_MAX - 2);
                name[..n].copy_from_slice(&c[..n]);
                // a..z, then aa..zz (Linux sd naming).
                if ord >= 26 {
                    name[n] = b'a' + ((ord / 26 - 1) % 26) as u8;
                    n += 1;
                }
                name[n] = b'a' + (ord % 26) as u8;
                n += 1;
                n
            }
        }
        Some(p) => {
            let parent = t.entry(p as usize).filter(|p| !p.gone).ok_or(BlkErr::NoDevice)?;
            let pn = parent.name();
            let mut n = pn.len();
            name[..n].copy_from_slice(pn);
            if pn.last().map_or(false, |c| c.is_ascii_digit()) {
                if n + 1 >= NAME_MAX { return Err(BlkErr::Full); }
                name[n] = b'p';
                n += 1;
            }
            e.ordinal = parent.ordinal;
            push_dec(&mut name, n, e.pno).ok_or(BlkErr::Full)?
        }
    };
    e.name = name;
    e.nlen = nlen as u8;
    let slots = t.e.iter().map(|s| s.as_ref().map(|e| (e.gone, e.retired)));
    let slot = crate::blockdev::pick_slot(slots, registry_generation()).ok_or(BlkErr::Full)?;
    e.id = entry_id::<MAX_ENTRIES>(slot, t.e[slot].as_ref().map(|old| old.id));
    drop(t);
    e.path = intern_path(&name[..nlen]).ok_or(BlkErr::Full)?;
    // The slot's counters go on from the last owner: remember where this entry starts.
    let base = (IO_STATS.get(slot), IO_STATS.merges(slot), IO_STATS.discards(slot));
    IO_BASE.lock()[slot] = base;
    let id = e.id as usize;
    let mut t = REG.lock();
    // The old entry is a retired one: it holds no device.
    t.e[slot] = Some(e);
    t.n = t.n.max(slot + 1);
    COUNT.store(t.n, Ordering::Release);
    REG_GEN.fetch_add(1, Ordering::AcqRel);
    Ok(id)
}

fn add_disk(dev: DevRef<'static>) -> Result<usize, BlkErr> {
    let ss = dev.sector_size();
    if ss < 512 || ss > BLOCK as u32 || !ss.is_power_of_two() { return Err(BlkErr::Unsupported); }
    let (vendor, model) = dev.product();
    let idx = push(Entry {
        sys_parent: intern("", dev.sys_parent()).ok_or(BlkErr::Full)?,
        product: (intern("", vendor).ok_or(BlkErr::Full)?, intern("", model).ok_or(BlkErr::Full)?),
        dev: dev.clone(),
        name: [0; NAME_MAX],
        nlen: 0,
        path: "",
        parent: None,
        pno: 0,
        start: 0,
        nsectors: dev.capacity_sectors(),
        ss,
        aligned: true,
        ptype: None,
        partuuid: None,
        disk_id: None,
        class: dev.name_class(),
        ordinal: 0,
        removable: dev.removable(),
        stacked: dev.stacked(),
        gone: false, id: 0, retired: 0,
    })?;
    if let Some(e) = get(idx) {
        log("[BLK] ");
        log(e.path);
        log(": ");
        log_dec(e.nsectors);
        log(" x ");
        log_dec(ss as u64);
        log(if e.removable { "-byte sectors, removable" } else { "-byte sectors" });
        log(if dev.read_only() { ", read-only\n" } else { "\n" });
    }
    Ok(idx)
}

/// Whether whole disk `e` has its partitions in here. An SD card only while it is open for writing as a card of another
/// system (an installer mounts what it wrote): on LeandrOS's own card the root partition is the device vdb already.
fn takes_parts(e: &Entry) -> bool {
    if e.class == "sr" { return false; }
    #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
    if e.class == "mmcblk" { return crate::sdhci::foreign_open(); }
    e.class != "mmcblk"
}

/// The partition table of whole disk `e`, in sectors of the entry.
fn read_table(e: &Entry) -> partscan::ScanResult {
    let dev = &e.dev;
    if e.class != "mmcblk" { return partscan::scan(e.ss, e.nsectors, |lba, buf| dev.read_sectors(lba, buf).is_ok()); }
    // The table of an SD card counts 512-byte sectors, its device 4096-byte ones.
    let mut res = partscan::scan(512, e.nsectors.saturating_mul(8), |lba, buf| {
        let skip = (lba % 8) as usize * 512;
        let mut b = alloc::vec::Vec::new();
        let n = (skip + buf.len()).next_multiple_of(BLOCK);
        if b.try_reserve_exact(n).is_err() { return false; }
        b.resize(n, 0u8);
        let ok = dev.read_sectors(lba / 8, &mut b).is_ok();
        buf.copy_from_slice(&b[skip..skip + buf.len()]);
        ok
    });
    res.parts.retain_mut(|p| {
        let fits = p.start_lba % 8 == 0 && p.num_lbas >= 8;
        p.start_lba /= 8;
        p.num_lbas /= 8;
        fits
    });
    res
}

/// Read the partition table of whole disk `idx` and append its partitions.
fn scan_partitions(idx: usize) {
    // The VFS reads the table of an SD card (`mmcblk`) itself; nothing reads a boot-firmware device.
    let e = match get(idx) { Some(e) if e.parent.is_none() && e.class != "mmcblk" && !e.dev.special() => e, _ => return };
    let res = read_table(&e);
    let disk_id = match res.table {
        Table::None => return,
        // The GPT of a disc (a hybrid ISO image) is used, so that `root=PARTUUID=` finds the live system there; Linux
        // shows no partitions on `sr` (GENHD_FL_NO_PART). An MBR is not: its units, 512 bytes or the disc's sector, are not known.
        Table::Mbr { .. } if e.class == "sr" => return,
        Table::Mbr { disk_sig } => BootDisk::Mbr(disk_sig),
        Table::Gpt { disk_guid, backup } => {
            if backup {
                log("[BLK] ");
                log(e.path);
                log(": primary GPT invalid, using backup header\n");
            }
            BootDisk::Gpt(disk_guid)
        }
    };
    if let Some(e) = REG.lock().entry_mut(idx) { e.disk_id = Some(disk_id); }
    for p in res.parts {
        if !push_part(idx, &e, &p) { break; }
    }
}

/// Append partition `p` of whole disk `idx` (entry `e`) to the registry.
/// False when the registry is full.
fn push_part(idx: usize, e: &Entry, p: &partscan::Partition) -> bool {
    let aligned = p.aligned_4k(e.ss);
    let r = push(Entry {
        dev: e.dev.clone(),
        sys_parent: e.sys_parent,
        product: e.product,
        name: [0; NAME_MAX],
        nlen: 0,
        path: "",
        parent: Some(idx as u32),
        pno: p.pno,
        start: p.start_lba,
        nsectors: p.num_lbas,
        ss: e.ss,
        aligned,
        ptype: Some(p.ptype),
        partuuid: Some(p.uuid),
        disk_id: None,
        class: e.class,
        ordinal: 0,
        removable: e.removable,
        stacked: e.stacked,
        gone: false, id: 0, retired: 0,
    });
    match r {
        Ok(pi) => {
            if let Some(pe) = get(pi) {
                log("[BLK] ");
                log(pe.path);
                log(": start ");
                log_dec(p.start_lba);
                log(", ");
                log_dec(p.num_lbas);
                log(" sectors");
                if p.ptype.is_linux_fs() { log(", linux"); }
                if !aligned { log(", NOT 4K-aligned (no f2fs)"); }
                log("\n");
            }
            true
        }
        Err(_) => { log("[BLK] registry full, partition dropped\n"); false }
    }
}

/// Live partition entries of whole disk `idx`: (registry index, entry).
fn live_parts(idx: usize) -> alloc::vec::Vec<(usize, Entry)> {
    let t = REG.lock();
    t.live().filter(|e| e.parent == Some(idx as u32)).map(|e| (e.id as usize, e.clone())).collect()
}

/// Registry indices of every live partition of whole disk `disk`.
pub fn part_indices(disk: usize) -> alloc::vec::Vec<usize> {
    live_parts(disk).into_iter().map(|(i, _)| i).collect()
}

/// BLKPG ADD_PARTITION at runtime: make `/dev/<part>` resolvable for mount.
/// The partition carries no PARTUUID/type (BLKPG does not know them; a later
/// rescan fills them in). Errors: EBUSY same number or overlap, EINVAL range.
pub fn part_add(disk: usize, pno: u32, start_bytes: u64, bytes: u64) -> Result<usize, BlkErr> {
    let _g = REGISTER.lock();
    let e = match get(disk) { Some(e) if e.parent.is_none() && takes_parts(&e) => e, _ => return Err(BlkErr::NoDevice) };
    let ss = e.ss as u64;
    if start_bytes % ss != 0 || bytes % ss != 0 || bytes == 0 { return Err(BlkErr::Unsupported); }
    let (start, n) = (start_bytes / ss, bytes / ss);
    if start.checked_add(n).map_or(true, |x| x > e.nsectors) { return Err(BlkErr::Unsupported); }
    for (_, o) in live_parts(disk) {
        if o.pno == pno || (start < o.start + o.nsectors && o.start < start + n) { return Err(BlkErr::Unsupported); }
    }
    let aligned = start_bytes % BLOCK as u64 == 0;
    let i = push(Entry {
        dev: e.dev.clone(), sys_parent: e.sys_parent, product: e.product, name: [0; NAME_MAX], nlen: 0, path: "", parent: Some(disk as u32), pno,
        start, nsectors: n, ss: e.ss, aligned, ptype: None, partuuid: None, disk_id: None,
        class: e.class, ordinal: 0, removable: e.removable, stacked: e.stacked, gone: false, id: 0, retired: 0,
    })?;
    if let Some(e) = get(i) { uevent("add", &e); }
    Ok(i)
}

/// BLKPG DEL_PARTITION at runtime: the name stops resolving, the index is dead.
pub fn part_del(disk: usize, pno: u32) -> bool {
    let _g = REGISTER.lock();
    let Some((i, e)) = live_parts(disk).into_iter().find(|(_, e)| e.pno == pno) else { return false };
    let _dev = REG.lock().entry_mut(i).map(retire);
    uevent("remove", &e);
    true
}

/// BLKRRPART at runtime: re-read whole disk `idx`'s table and make the
/// registry match. Unchanged partitions keep their index (and gain a PARTUUID
/// if a BLKPG add left it unknown); changed or vanished ones are retired; new
/// ones are appended. Write policy (`blk.rw=`) is evaluated per entry from its
/// PARTUUID as always, so a rescan never makes an unlisted partition writable.
pub fn rescan(idx: usize) -> Result<(), BlkErr> {
    let _g = REGISTER.lock();
    let e = match get(idx) { Some(e) if e.parent.is_none() && takes_parts(&e) => e, _ => return Err(BlkErr::NoDevice) };
    let res = read_table(&e);
    if let Table::Gpt { disk_guid, .. } = res.table {
        if let Some(slot) = REG.lock().entry_mut(idx) { slot.disk_id = Some(BootDisk::Gpt(disk_guid)); }
    } else if let Table::Mbr { disk_sig } = res.table {
        if let Some(slot) = REG.lock().entry_mut(idx) { slot.disk_id = Some(BootDisk::Mbr(disk_sig)); }
    }
    let mut kept = alloc::vec::Vec::new();
    for (i, o) in live_parts(idx) {
        match res.parts.iter().find(|p| p.pno == o.pno && p.start_lba == o.start && p.num_lbas == o.nsectors) {
            Some(p) => {
                kept.push(p.pno);
                if o.partuuid.is_none() {
                    if let Some(slot) = REG.lock().entry_mut(i) {
                        slot.partuuid = Some(p.uuid);
                        slot.ptype = Some(p.ptype);
                    }
                }
            }
            None => { let _dev = REG.lock().entry_mut(i).map(retire); uevent("remove", &o); }
        }
    }
    for p in res.parts.iter().filter(|p| !kept.contains(&p.pno)) {
        if !push_part(idx, &e, p) { return Err(BlkErr::Full); }
        if let Some((_, e)) = live_parts(idx).into_iter().find(|(_, e)| e.pno == p.pno) { uevent("add", &e); }
    }
    uevent("change", &e);
    Ok(())
}

// ── Registration API (boot + runtime) ────────────────────────────────────────

/// Register a whole disk and every partition on it; returns the disk's index.
///
/// Callable at any time after `init()` from thread context (it performs I/O:
/// sector 0, the GPT headers and the GPT entry array). The device must live
/// forever; one that can be unplugged goes through [`register_plugged`]. The
/// returned index and the indices of its partitions name these entries for
/// good, but say nothing about each other: partitions take free slots, which
/// need not follow the disk's (`part_indices` finds them). Registrations are
/// serialized. Errors: `Unsupported` sector size, or `Full` registry.
pub fn register(dev: &'static dyn BlockDevice) -> Result<usize, BlkErr> { register_ref(DevRef::Fixed(dev)) }

/// [`register`] for a device that can be unplugged: the registry shares it until [`remove_disk`].
pub fn register_plugged(dev: alloc::sync::Arc<dyn BlockDevice>) -> Result<usize, BlkErr> { register_ref(DevRef::Plugged(dev)) }

/// [`register_plugged`] for a [`BlockDevice::stacked`] device: one entry, no partitions (its driver has nodes for them) and no event.
pub fn register_stacked(dev: alloc::sync::Arc<dyn BlockDevice>) -> Result<usize, BlkErr> {
    let _g = REGISTER.lock();
    add_disk(DevRef::Plugged(dev))
}

fn register_ref(dev: DevRef<'static>) -> Result<usize, BlkErr> {
    let _g = REGISTER.lock();
    let idx = add_disk(dev)?;
    scan_partitions(idx);
    if let Some(e) = get(idx) { uevent("add", &e); }
    for (_, e) in live_parts(idx) { uevent("add", &e); }
    Ok(idx)
}

/// Probe the boot-time disks: every virtio-blk device first (indices 0..n in
/// PCI order), then the SD card, then the partition tables of the disks added.
pub fn init() {
    #[allow(unused_mut)]
    let mut disks: alloc::vec::Vec<&'static dyn BlockDevice> = alloc::vec::Vec::new();
    #[cfg(feature = "drv-virtio-blk")]
    disks.extend(crate::virtio_blk::probe_all().into_iter().map(|d| d as &'static dyn BlockDevice));
    #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
    {
        crate::sdhci::init();
        disks.extend(crate::sdhci_blk::probe_all());
    }
    let _g = REGISTER.lock();
    let mut added: alloc::vec::Vec<usize> = alloc::vec::Vec::with_capacity(disks.len());
    for d in disks {
        match add_disk(DevRef::Fixed(d)) {
            Ok(i) => added.push(i),
            Err(_) => log("[BLK] could not register a disk found at boot\n"),
        }
    }
    // Exactly the disks added above (a disk that failed to register leaves
    // no index behind, so `first..first + n` could name a partition).
    for i in added { scan_partitions(i); }
}

// ── 4096-byte block façade ───────────────────────────────────────────────────

/// Absolute device LBA of 4K block `blk` for a `len`-byte transfer, or None
/// when it would leave the entry.
fn locate(e: &Entry, blk: u64, len: usize) -> Option<u64> {
    let spb = (BLOCK / e.ss as usize) as u64;
    let lba = blk.checked_mul(spb)?;
    let n = (len / e.ss as usize) as u64;
    if e.nsectors != 0 && lba.checked_add(n)? > e.nsectors { return None; }
    e.start.checked_add(lba)
}

/// Slots ever used; `id_at` gives the index of the entry in each.
pub fn device_count() -> usize { COUNT.load(Ordering::Acquire) }

/// Read one 4096-byte block from device `dev_idx` at logical block `blk`.
pub fn read_block(dev_idx: usize, blk: u64, buf: &mut [u8; BLOCK]) -> bool {
    read_blocks(dev_idx, blk, buf)
}

/// Read `buf.len() / 4096` contiguous blocks starting at logical block `blk`.
/// `buf.len()` must be a non-zero multiple of 4096.
pub fn read_blocks(dev_idx: usize, blk: u64, buf: &mut [u8]) -> bool {
    if buf.is_empty() || buf.len() % BLOCK != 0 { return false; }
    let io = io_enter();
    let e = match get(dev_idx) { Some(e) => e, None => return false };
    let _io = e.gate(io);
    // Per-thread device-read count: tells a major page fault from a
    // page-cache hit (sched::page_fault).
    sched::note_block_read();
    match locate(&e, blk, buf.len()) {
        Some(lba) => {
            let ok = timed(dev_idx, false, buf.len(), || e.dev.read_sectors(lba, buf).is_ok());
            ok
        }
        None => false,
    }
}


// ── Boot-time write allow-list (`blk.rw=`) ───────────────────────────────────

/// Entries of `blk.rw=`, lower-cased: `partuuid=<id>` or `disk:<guid>`.
static RW_LIST: Mutex<alloc::vec::Vec<alloc::string::String>> = Mutex::new(alloc::vec::Vec::new());

/// Parse the last `blk.rw=A,B,...` token of the command line. Each item is
/// `PARTUUID=<id>` (or a bare id) or `disk:<GPT disk GUID>`. Call before any
/// registry query; the policy is evaluated lazily.
pub fn set_rw_list(cmdline: &str) {
    let tb = cmdline.split_ascii_whitespace().filter_map(|t| t.strip_prefix("sdhci.test_bootfat=")).last()
        .and_then(|v| v.parse::<i64>().ok()).unwrap_or(-1);
    TEST_BOOTFAT.store(tb, core::sync::atomic::Ordering::Relaxed);
    let mut l = RW_LIST.lock();
    l.clear();
    let Some(v) = cmdline.split_ascii_whitespace().filter_map(|t| t.strip_prefix("blk.rw=")).last() else { return };
    for item in v.split(',').filter(|i| !i.is_empty()) {
        let low = item.to_ascii_lowercase();
        let norm = if let Some(r) = low.strip_prefix("partuuid=") { alloc::format!("partuuid={}", r) } else if low.starts_with("disk:") { low } else { alloc::format!("partuuid={}", low) };
        l.push(norm);
    }
}

/// True when a `blk.rw=` list was given.
pub fn rw_list_active() -> bool { !RW_LIST.lock().is_empty() }

fn rw_listed(prefix: &str, id: &PartUuid) -> bool {
    let mut b = [0u8; 36];
    let n = id.format(&mut b);
    let txt = core::str::from_utf8(&b[..n]).unwrap_or("");
    RW_LIST.lock().iter().any(|i| i.strip_prefix(prefix) == Some(txt))
}

/// Write policy of entry `idx` from `blk.rw=`: true when it is read-only
/// because its disk holds a listed partition and `idx` is not listed (or is
/// the whole disk). NVMe disks are always governed once a list is given (a mistyped id must not leave one writable); other disks only when they hold a listed partition.
fn policy_ro(idx: usize) -> bool {
    if !rw_list_active() { return false; }
    let Some(e) = get(idx) else { return false };
    let di = e.parent.map_or(idx, |p| p as usize);
    let Some(d) = get(di) else { return false };
    if let Some(BootDisk::Gpt(g)) = d.disk_id {
        if rw_listed("disk:", &PartUuid::Gpt(g)) { return false; }
    }
    // RW_LIST inside REG: nothing takes them the other way round.
    let governed = d.class == "nvme" || REG.lock().live().any(|x| x.parent == Some(di as u32)
        && x.partuuid.map_or(false, |u| rw_listed("partuuid=", &u)));
    if !governed { return false; }
    match e.partuuid {
        Some(u) if e.parent.is_some() => !rw_listed("partuuid=", &u),
        _ => true,
    }
}

// ── Write fence for read-only filesystem servers (lane xfsrosrv) ─────────────

/// One fence reference on an entry. `id` 0 = plain (`fence_ro`): nobody may write. `id` != 0 = owned
/// (`fence_owned`): the holder of the matching [`FenceOwner`] may write through [`raw_write_flags`].
/// Ids come from a counter that never repeats, so a token outliving its fence stays invalid for good.
struct Fence { idx: usize, id: u64, inflight: alloc::sync::Arc<core::sync::atomic::AtomicU32> }

/// Entries a read-only filesystem server has mounted (`fence_ro`). Every write entry point of this
/// module refuses them, whoever asks (a raw block node, f2fs, klog): the server itself has no write
/// path, and nothing else can reach the bytes either while the mount is alive. The one exception is the
/// owner of an owned fence, through [`raw_write_flags`] only.
static FENCED: Mutex<alloc::vec::Vec<Fence>> = Mutex::new(alloc::vec::Vec::new());
static FENCE_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

fn fence_push(idx: usize, id: u64) {
    FENCED.lock().push(Fence { idx, id, inflight: alloc::sync::Arc::new(core::sync::atomic::AtomicU32::new(0)) });
}

/// Fence entry `idx` against writes (a counted reference: nested mounts of one device unfence in pairs).
pub fn fence_ro(idx: usize) { fence_push(idx, 0); }

/// Proof that the holder is the filesystem that owns the fence on one entry. Not `Clone`/`Copy`, fields
/// private, only [`fence_owned`] makes one, and the id behind it is never reused: nothing outside this
/// module (and no user space) can forge a valid one, and it stops being valid the moment the fence is
/// lifted ([`fence_release`], or [`unfence`] on umount / forced umount / module unload).
#[derive(Debug)]
pub struct FenceOwner { idx: usize, id: u64 }

/// Fence entry `idx` like [`fence_ro`] and hand the owner a token that lets it (and only it) write the
/// entry with [`raw_write_flags`]. Every other writer stays refused exactly as under `fence_ro`.
pub fn fence_owned(idx: usize) -> FenceOwner {
    let id = FENCE_ID.fetch_add(1, Ordering::Relaxed);
    fence_push(idx, id);
    FenceOwner { idx, id }
}

/// True while the fence behind `o` is up.
pub fn fence_owner_valid(o: &FenceOwner) -> bool {
    o.id != 0 && FENCED.lock().iter().any(|f| f.id == o.id && f.idx == o.idx)
}

/// Wait until no owner write of a just-removed fence is in flight (it was admitted before removal).
/// Call `unfence` / `fence_release` from sleepable context: the atomic fallback only polls, so on the CPU of
/// a preempted writer it would never end.
fn fence_drain(f: &Fence) {
    while f.inflight.load(Ordering::Acquire) != 0 {
        if sched::irqctx::can_sleep() { sched::kthread::msleep(1); } else { sched::kthread::udelay(100); }
    }
}

/// Lift the owned fence behind `o` (idempotent). Returns once every owner write admitted before the
/// lift has completed, so the filesystem's last write is on the device before the mount goes away.
pub fn fence_release(o: &FenceOwner) {
    let f = {
        let mut g = FENCED.lock();
        match g.iter().position(|f| f.id == o.id && f.idx == o.idx) { Some(i) => Some(g.swap_remove(i)), None => None }
    };
    if let Some(f) = f { fence_drain(&f); }
}

/// Drop one reference taken by [`fence_ro`] (or, with none left, one taken by [`fence_owned`]: this is the
/// umount path and it invalidates the token either way).
pub fn unfence(idx: usize) {
    let f = {
        let mut g = FENCED.lock();
        let i = g.iter().position(|f| f.idx == idx && f.id == 0).or_else(|| g.iter().position(|f| f.idx == idx));
        i.map(|i| g.swap_remove(i))
    };
    if let Some(f) = f { fence_drain(&f); }
}

/// True while `idx` itself is fenced.
pub fn is_fenced(idx: usize) -> bool { FENCED.lock().iter().any(|f| f.idx == idx) }

/// Byte range (absolute on whole disk `idx`, or the whole of `idx` for the fenced entry itself) that a
/// fence covers, for entry `idx`: `(start, len)`, the largest one when several apply.
pub fn fenced_range(idx: usize) -> Option<(u64, u64)> {
    let f: alloc::vec::Vec<usize> = FENCED.lock().iter().map(|f| f.idx).collect();
    if f.is_empty() { return None; }
    let me = get_any(idx)?;
    let mut best: Option<(u64, u64)> = None;
    let mut add = |r: (u64, u64)| { if best.map_or(true, |b| r.1 > b.1) { best = Some(r); } };
    for x in f {
        if x == idx || me.parent.map_or(false, |p| p as usize == x) { add((0, u64::MAX / 2)); continue; }
        if let Some(fe) = get_any(x) {
            if fe.parent.map_or(false, |p| p as usize == idx) {
                let len = if fe.nsectors != 0 { fe.nsectors.saturating_mul(fe.ss as u64) } else { u64::MAX / 2 };
                add((fe.start.saturating_mul(fe.ss as u64), len));
            }
        }
    }
    best
}

/// Would a write of `len` bytes at `byte_off` of entry `idx` land in fenced bytes?
fn fence_hits(idx: usize, byte_off: u64, len: usize) -> bool { fence_hits_except(idx, byte_off, len, 0) }

/// [`fence_hits`] ignoring the fence with owner id `skip` (0 = ignore none). Looks at every fence, not only
/// the largest range: two mounted partitions of one disk are both protected from a whole-disk write.
/// Lock order: FENCED, then REG (`get_any`); nothing takes them the other way round.
fn fence_hits_except(idx: usize, byte_off: u64, len: usize, skip: u64) -> bool {
    let g = FENCED.lock();
    if g.is_empty() { return false; }
    let Some(me) = get_any(idx) else { return false };
    let end = byte_off.saturating_add(len as u64);
    g.iter().filter(|f| skip == 0 || f.id != skip).any(|f| {
        if f.idx == idx || me.parent.map_or(false, |p| p as usize == f.idx) { return true; }
        let Some(fe) = get_any(f.idx) else { return false };
        if fe.parent.map_or(true, |p| p as usize != idx) { return false; }
        let s = fe.start.saturating_mul(fe.ss as u64);
        let l = if fe.nsectors != 0 { fe.nsectors.saturating_mul(fe.ss as u64) } else { u64::MAX / 2 };
        byte_off < s.saturating_add(l) && s < end
    })
}

/// Entry `idx` refuses writes: the driver says so, or `blk.rw=` does.
///
/// The registry gates only partition entries: the VFS writes every node
/// through its whole-disk entry at an absolute offset and enforces the
/// per-node policy itself (`DiskDesc::read_only` below carries the full
/// answer, whole disks included).
fn entry_ro(idx: usize, e: &Entry) -> bool {
    e.dev.read_only() || (e.parent.is_some() && policy_ro(idx)) || is_fenced(idx)
        || e.parent.map_or(false, |p| is_fenced(p as usize))
}

/// As [`entry_ro`], for a 4096-byte block write: a device that takes writes through a window decides itself (`window_writes`).
fn write_ro(idx: usize, e: &Entry) -> bool {
    entry_ro(idx, e) && !(e.parent.is_none() && e.dev.window_writes() && !is_fenced(idx))
}

/// True when entry `dev_idx` (or the disk it is a partition of) refuses
/// writes. Every write entry point below checks it before the device sees
/// the request.
pub fn read_only(dev_idx: usize) -> bool {
    get(dev_idx).map_or(false, |e| entry_ro(dev_idx, &e))
}

/// As [`read_only`], without the fences: does the disk itself, or the policy for it, refuse writes?
pub fn read_only_disk(dev_idx: usize) -> bool {
    get(dev_idx).map_or(false, |e| e.dev.read_only() || (e.parent.is_some() && policy_ro(dev_idx)))
}

/// Change the write access of whole disk `idx` until the next boot ([`BlockDevice::set_access`]). False: no such disk, a
/// partition, or its driver refuses.
pub fn set_access(idx: usize, a: crate::blockdev::Access) -> bool {
    get(idx).map_or(false, |e| e.parent.is_none() && e.dev.set_access(a))
}

/// Tell the driver of whole disk `idx` when the booted root is on it (`root=`, or the disk the kernel came from): it may
/// then let the disk be written ([`crate::blockdev::Access::BootRoot`]).
pub fn boot_root_access(idx: usize, cmdline: Option<&str>, boot: Option<BootDisk>) {
    // The root that is mounted already, else what `root=` names now. Nothing is recorded: this disk may not be it.
    let root = Some(ROOT_IDX.load(Ordering::Acquire)).filter(|&r| get(r).is_some())
        .or_else(|| resolve_root_inner(cmdline, boot).ok());
    let holds = root.and_then(disk_of) == Some(idx) || (boot.is_some() && disk_id_of(idx) == boot);
    // The VFS may have read the old answer since the disk was registered.
    if holds && set_access(idx, crate::blockdev::Access::BootRoot) { REG_GEN.fetch_add(1, Ordering::AcqRel); }
}

/// Write one 4096-byte block to device `dev_idx` at logical block `blk`.
pub fn write_block(dev_idx: usize, blk: u64, buf: &[u8; BLOCK]) -> bool {
    let io = io_enter();
    let e = match get(dev_idx) { Some(e) => e, None => return false };
    let _io = e.gate(io);
    if write_ro(dev_idx, &e) || fence_hits(dev_idx, blk.saturating_mul(BLOCK as u64), BLOCK) { return false; }
    match locate(&e, blk, BLOCK) {
        Some(lba) => {
            let ok = timed(dev_idx, true, buf.len(), || e.dev.write_sectors(lba, buf).is_ok());
            ok
        }
        None => false,
    }
}

/// Write `buf.len() / 4096` contiguous blocks starting at logical block `blk`
/// as one device request (`buf.len()` a non-zero multiple of 4096). Lets
/// f2fs write back a run of adjacent dirty blocks with one command instead
/// of one per block — on a USB stick each small write is expensive.
pub fn write_blocks(dev_idx: usize, blk: u64, buf: &[u8]) -> bool {
    if buf.is_empty() || buf.len() % BLOCK != 0 { return false; }
    let io = io_enter();
    let e = match get(dev_idx) { Some(e) => e, None => return false };
    let _io = e.gate(io);
    if write_ro(dev_idx, &e) || fence_hits(dev_idx, blk.saturating_mul(BLOCK as u64), buf.len()) { return false; }
    match locate(&e, blk, buf.len()) {
        Some(lba) => {
            let ok = timed(dev_idx, true, buf.len(), || e.dev.write_sectors(lba, buf).is_ok());
            ok
        }
        None => false,
    }
}

/// Zero-copy read or write of `pages.len()` 4096-byte pages (physical addresses, pinned by the
/// caller) at logical block `blk`. `None`: the device cannot do it (use `read_blocks`/`write_blocks`).
pub fn rw_pages(dev_idx: usize, write: bool, blk: u64, pages: &[u64]) -> ZcRes {
    if pages.is_empty() { return ZcRes::NoZc; }
    let _io = io_enter();
    let Some(e) = get(dev_idx) else { return ZcRes::NoZc };
    // Refused before anything was submitted: the pages were never a DMA target.
    let len = pages.len() * BLOCK;
    if write && (write_ro(dev_idx, &e) || fence_hits(dev_idx, blk.saturating_mul(BLOCK as u64), len)) { return ZcRes::Failed; }
    let Some(lba) = locate(&e, blk, len) else { return ZcRes::Failed };
    if !write { sched::note_block_read(); }
    let k = if write { crate::iostats::Kind::Write } else { crate::iostats::Kind::Read };
    let t0 = IO_STATS.begin(st(dev_idx));
    let r = e.dev.rw_pages(write, lba, pages);
    // NoZc: nothing was submitted, so it is not a request.
    IO_STATS.end(st(dev_idx), k, len, t0, matches!(r, Some(Ok(()))));
    match r {
        None => ZcRes::NoZc,
        Some(Ok(())) => ZcRes::Done,
        // Read now, not before the request: the driver may have reset the controller and sent the command again.
        Some(Err(BlkErr::Hung)) => ZcRes::Hung(e.dev.dma_epoch()),
        Some(Err(_)) => ZcRes::Failed,
    }
}

/// Outcome of [`rw_pages`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZcRes {
    /// Transferred.
    Done,
    /// Not supported here (nothing was submitted): the caller bounces.
    NoZc,
    /// Refused, or completed with an error: the device no longer touches the pages.
    Failed,
    /// Timed out with no completion: the device may still DMA into the pages until
    /// [`dma_epoch`] exceeds the carried value.
    Hung(u64),
}

/// `BlockDevice::dma_epoch` of registry entry `dev_idx` (`u64::MAX`-free: 0 if the entry is gone).
pub fn dma_epoch(dev_idx: usize) -> u64 { get(dev_idx).map_or(0, |e| e.dev.dma_epoch()) }

/// Like `write_blocks` with durability flags (`blockdev::WRITE_FUA` /
/// `WRITE_PREFLUSH`): the device honours them natively or the trait default
/// emulates them with flush.
pub fn write_blocks_flags(dev_idx: usize, blk: u64, buf: &[u8], flags: u32) -> bool {
    if buf.is_empty() || buf.len() % BLOCK != 0 { return false; }
    let io = io_enter();
    let e = match get(dev_idx) { Some(e) => e, None => return false };
    let _io = e.gate(io);
    if write_ro(dev_idx, &e) || fence_hits(dev_idx, blk.saturating_mul(BLOCK as u64), buf.len()) { return false; }
    match locate(&e, blk, buf.len()) {
        Some(lba) => {
            let ok = timed(dev_idx, true, buf.len(), || e.dev.write_sectors_flags(lba, buf, flags).is_ok());
            ok
        }
        None => false,
    }
}

/// Block-layer write plug over registry entry `dev_idx` (see `batch.rs` for the ordering rules).
///
/// `write` queues a plain 4096-block-aligned write; contiguous ones merge into one segmented
/// request, all go out with one `submit_batch` at `finish` (or earlier at a bound / overlap).
/// Flagged (FUA/PREFLUSH) writes are not accepted: `finish`, then `write_blocks_flags`. On a
/// device without a volatile cache or without real queueing every write runs serially, as before.
///
/// **Call `finish` and check it** before any flush/commit that depends on the writes: `Drop` only
/// submits as a safety net and cannot report an error (it logs, counts, and trips a debug assert).
/// A batch holds the registry I/O guard for its whole life, which stalls `pm_freeze` (up to 10 s):
/// keep batches short-lived (a checkpoint interval, not a mount). One living over ~1 s logs a warning.
#[must_use = "call finish() and check its result"]
pub struct Batch<'a> {
    idx: usize,
    e: Entry,
    core: crate::batch::Core<'a>,
    /// Accepted-write origins that were refused up front (read-only, out of range, bad buffer).
    refused: usize,
    accounted: crate::batch::Counts,
    t0: u64,
    done: bool,
    /// The fence whose owner writes this batch (0: none).
    skip: u64,
    _own: Option<OwnerGuard>,
    _io: Option<IoGuard>,
}

impl<'a> Batch<'a> {
    pub fn new(dev_idx: usize) -> Option<Batch<'a>> { Self::with_limit(dev_idx, crate::batch::MAX_BATCH_BYTES) }
    /// Like `new`, bounded to `limit_bytes` queued bytes (use under a lock held across the batch).
    pub fn with_limit(dev_idx: usize, limit_bytes: usize) -> Option<Batch<'a>> {
        let io = io_enter();
        let e = get(dev_idx)?;
        let io = e.gate(io);
        let mut core = crate::batch::Core::new(e.dev.clone(), limit_bytes);
        core.set_nomem(|| mm::failinj::fail(mm::failinj::BLK_BATCH));
        Some(Batch { idx: dev_idx, e, core, refused: 0,
                     accounted: crate::batch::Counts::default(), t0: sched::monotonic_ns(), done: false, skip: 0, _own: None, _io: io })
    }
    /// True when writes really overlap (else every `write` completes before it returns).
    pub fn is_queued(&self) -> bool { !self.core.is_serial() }
    /// Queue `buf` (a non-zero multiple of 4096 bytes) at logical block `blk`. False: refused
    /// (read-only, out of range, bad length) and nothing was queued. A queued write that later
    /// fails shows up in `finish`.
    pub fn write(&mut self, blk: u64, buf: &'a [u8]) -> bool {
        if buf.is_empty() || buf.len() % BLOCK != 0 || self.ro()
            || fence_hits_except(self.idx, blk.saturating_mul(BLOCK as u64), buf.len(), self.skip) { self.refused += 1; return false; }
        match locate(&self.e, blk, buf.len()) {
            Some(lba) => { let ok = self.core.write(lba, buf).is_some(); self.account(); ok }
            None => { self.refused += 1; false }
        }
    }
    /// Does the entry refuse writes? A fence does not count for the owner of one: `write` asks for the others' fences.
    fn ro(&self) -> bool {
        if self.skip == 0 { entry_ro(self.idx, &self.e) } else { self.e.dev.read_only() || (self.e.parent.is_some() && policy_ro(self.idx)) }
    }
    fn account(&mut self) {
        let c = self.core.counts;
        let (n, b, m) = (c.ios - self.accounted.ios, c.bytes - self.accounted.bytes, c.merges - self.accounted.merges);
        if n != 0 {
            // One request = one io; sectors counted in total.
            // One io per request, the bytes summed into the first (the batch is timed as a whole by
            // the caller; per-request latency is not tracked here).
            let k = crate::iostats::Kind::Write;
            let t = IO_STATS.begin(st(self.idx));
            IO_STATS.end(st(self.idx), k, b as usize, t, true);
            for _ in 1..n { let t = IO_STATS.begin(st(self.idx)); IO_STATS.end(st(self.idx), k, 0, t, true); }
        }
        if m != 0 { IO_STATS.account_merges(st(self.idx), m); }
        self.accounted = c;
    }
    /// Submit what is queued and wait for all of it (a flush issued after this covers it).
    /// `Err((first failed write index, failed count))`; write indexes count accepted writes from 0.
    pub fn finish(mut self) -> Result<(), (usize, usize)> { self.done = true; self.finish_ref() }
    fn finish_ref(&mut self) -> Result<(), (usize, usize)> {
        let r = self.core.finish();
        self.account();
        let live = sched::monotonic_ns().saturating_sub(self.t0);
        if live > 1_000_000_000 { log("[blk] batch lived >1 s (holds the I/O guard, stalls pm_freeze)\n"); }
        r
    }
    /// How many `submit_batch` calls this batch made (tests, perf counters).
    pub fn submits(&self) -> u64 { self.core.submits() }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if self.done { return; }
        let r = self.finish_ref();
        log("[blk] BUG: Batch dropped without finish()\n");
        if let Err((first, n)) = r {
            log("[blk] BUG: dropped Batch lost write errors, first index ");
            log_dec(first as u64);
            log(", count ");
            log_dec(n as u64);
            log("\n");
        }
        debug_assert!(false, "blkdev::Batch dropped without finish()");
    }
}

/// Commit `dev_idx`'s (or its disk's) volatile write cache: every write that
/// completed before this call is durable when it returns true.
pub fn flush(dev_idx: usize) -> bool {
    let io = io_enter();
    match get(dev_idx) {
        Some(e) => { let _io = e.gate(io); IO_STATS.timed(st(dev_idx), crate::iostats::Kind::Flush, 0, || e.dev.flush().is_ok()) }
        None => false,
    }
}

/// True if entry `dev_idx` starts with an XFS superblock (magic "XFSB", big endian 0x58465342).
pub fn has_xfs(dev_idx: usize) -> bool {
    if get(dev_idx).is_none() { return false; }
    let mut b = alloc::vec![0u8; 512];
    raw_read(dev_idx, 0, &mut b) && &b[0..4] == b"XFSB"
}

/// True if entry `dev_idx` holds an f2fs volume (magic at byte 1024 of block
/// 0). Always false for a partition that does not start 4096-aligned.
pub fn has_f2fs(dev_idx: usize) -> bool {
    match get(dev_idx) { Some(e) if e.aligned => {}, _ => return false }
    // Heap, not stack: a 4 KiB frame inlined into a large caller has
    // overflowed this kernel's stack on AArch64 before.
    let mut buf = alloc::vec![0u8; BLOCK];
    read_blocks(dev_idx, 0, &mut buf) && is_f2fs_block0(&buf)
}

/// The f2fs volume label of the persistent `/home` volume: QEMU's vdc image
/// (`scripts/mkfs-f2fs-home.py`) and a USB stick's home partition
/// (`scripts/write-usb.sh`) both carry it, and `/etc/fstab` mounts
/// `LABEL=leandros-home` on `/home`. Never a root candidate.
pub const HOME_LABEL: &str = "leandros-home";

/// True if entry `idx` holds an f2fs volume whose label (the superblock's
/// UTF-16LE `volume_name`, byte 124 of the superblock) is exactly `label`.
/// ASCII labels only, which is all mkfs.f2fs -l and our scripts write.
pub fn f2fs_label_is(idx: usize, label: &str) -> bool {
    const SB: usize = 1024;
    const NAME: usize = SB + 124;
    match get(idx) { Some(e) if e.aligned => {}, _ => return false }
    let l = label.as_bytes();
    if l.is_empty() || l.len() >= 512 { return false; }
    let mut buf = alloc::vec![0u8; BLOCK];
    if !read_blocks(idx, 0, &mut buf) || !is_f2fs_block0(&buf) { return false; }
    let u = |i: usize| u16::from_le_bytes([buf[NAME + 2 * i], buf[NAME + 2 * i + 1]]);
    l.iter().enumerate().all(|(i, &c)| u(i) == c as u16) && u(l.len()) == 0
}

/// True if entry `idx` holds a file system with the UUID `id` ([`crate::blockdev::fs_uuid`]).
fn fs_uuid_is(idx: usize, id: &str) -> bool {
    if get(idx).is_none() { return false; }
    let mut b = alloc::vec![0u8; BLOCK];
    raw_read(idx, 0, &mut b) && crate::blockdev::fs_uuid(&b).map_or(false, |u| u.matches(id))
}

/// The whole disk an entry lives on (itself for a whole disk).
fn disk_of(idx: usize) -> Option<usize> {
    get(idx).map(|e| match e.parent {
        Some(p) => p as usize,
        None if is_sd_home(&e) => lookup_name("vdb").unwrap_or(idx), // on the card of the root volume
        None => idx,
    })
}

/// The registry entry whose PARTUUID is `id`; two matches are `Ambiguous`.
fn resolve_partuuid(id: &str) -> Result<usize, RootErr> {
    let t = REG.lock();
    crate::blockdev::pick_unique(t.live()
        .filter(|e| e.partuuid.map_or(false, |u| u.matches(id))).map(|e| e.id as usize))
}

/// Resolve a mount source given by identity rather than name:
/// `LABEL=<f2fs label>`, `UUID=<id of the f2fs, XFS or FAT volume>` or
/// `PARTUUID=<id>`. Several volumes with one label or UUID (clones of one image)
/// are told apart by the disk: one on the root's disk wins, then one on the
/// boot disk; a remaining tie is `Ambiguous`. `None` for any other form.
pub fn resolve_source(spec: &str, cmdline: Option<&str>, boot: Option<BootDisk>)
    -> Option<Result<usize, RootErr>>
{
    if let Some(id) = spec.strip_prefix("PARTUUID=") {
        return Some(resolve_partuuid(id));
    }
    let mut cands: alloc::vec::Vec<usize> = if let Some(id) = spec.strip_prefix("UUID=") {
        live_ids().into_iter().filter(|&i| fs_uuid_is(i, id)).collect()
    } else {
        let label = spec.strip_prefix("LABEL=")?;
        live_ids().into_iter().filter(|&i| f2fs_label_is(i, label)).collect()
    };
    if cands.len() > 1 {
        let root_disk = resolve_root(cmdline, boot).ok().and_then(disk_of);
        let on_root: alloc::vec::Vec<usize> =
            cands.iter().copied().filter(|&i| root_disk.is_some() && disk_of(i) == root_disk).collect();
        if !on_root.is_empty() {
            cands = on_root;
        } else if let Some(bd) = boot {
            let on_boot: alloc::vec::Vec<usize> = cands.iter().copied()
                .filter(|&i| disk_of(i).and_then(get).and_then(|d| d.disk_id) == Some(bd)).collect();
            if !on_boot.is_empty() { cands = on_boot; }
        }
    }
    Some(match cands.len() {
        0 => Err(RootErr::NotFound),
        1 => Ok(cands[0]),
        _ => {
            log("[BLK] ");
            log(spec);
            log(" is ambiguous between:");
            for &i in &cands { log(" "); log(dev_path(i)); }
            log("\n");
            Err(RootErr::Ambiguous)
        }
    })
}

/// Metadata for `lsblk` (SYS_BLKDEV_INFO).
pub fn info(dev_idx: usize) -> Option<crate::BlkDevInfo> {
    let e = get(dev_idx)?;
    Some(crate::BlkDevInfo {
        total_blocks: e.nsectors * e.ss as u64 / BLOCK as u64,
        block_size: BLOCK as u32,
        fstype: if has_f2fs(dev_idx) { Some("f2fs") } else { None },
    })
}

// ── Raw log partition ────────────────────────────────────────────────────────

/// Registry index of the raw kernel-log partition (MBR type 0xDA or the
/// `LOG_GPT_GUID` type) on the disk the kernel booted from. Identified by
/// type, never by partition number. When the boot disk is unknown, a log
/// partition is accepted only if exactly one exists.
pub fn find_log_partition(boot: Option<BootDisk>) -> Option<usize> {
    let t = REG.lock();
    let mut found = None;
    let mut count = 0;
    for e in t.live() {
        let i = e.id as usize;
        match (e.parent, e.ptype) {
            (Some(p), Some(pt)) if pt.is_log() => {
                let pd = t.entry(p as usize).and_then(|d| d.disk_id);
                match boot {
                    Some(b) => if pd == Some(b) { return Some(i); },
                    None => { count += 1; found = Some(i); }
                }
            }
            _ => {}
        }
    }
    if count == 1 { found } else { None }
}

/// Sector size and length in bytes of entry `idx`, for raw access.
pub fn raw_geometry(idx: usize) -> Option<(u32, u64)> {
    let e = get(idx)?;
    Some((e.ss, e.nsectors * e.ss as u64))
}

fn raw_locate(e: &Entry, byte_off: u64, len: usize) -> Option<u64> {
    let ss = e.ss as u64;
    if byte_off % ss != 0 || len == 0 || len as u64 % ss != 0 { return None; }
    let n = len as u64 / ss;
    let lba = byte_off / ss;
    if e.nsectors != 0 && lba.checked_add(n)? > e.nsectors { return None; }
    e.start.checked_add(lba)
}

/// Read `buf.len()` bytes at `byte_off` within entry `idx`; both must be
/// multiples of the sector size.
pub fn raw_read(idx: usize, byte_off: u64, buf: &mut [u8]) -> bool {
    let io = io_enter();
    let e = match get(idx) { Some(e) => e, None => return false };
    let _io = e.gate(io);
    sched::note_block_read();
    match raw_locate(&e, byte_off, buf.len()) {
        Some(lba) => {
            let ok = timed(idx, false, buf.len(), || e.dev.read_sectors(lba, buf).is_ok());
            ok
        }
        None => false,
    }
}

/// Write `buf` at `byte_off` within entry `idx`. `panic_path` selects the
/// device's `try_write_sectors` (fails fast instead of waiting for a lock)
/// and avoids the registry lock being waited on.
pub fn raw_write(idx: usize, byte_off: u64, buf: &[u8], panic_path: bool) -> bool {
    let e = if panic_path {
        // The registry lock may be held by the panicking CPU.
        let t = match REG.try_lock() { Some(t) => t, None => return false };
        match t.entry(idx).cloned() { Some(e) => e, None => return false }
    } else {
        match get(idx) { Some(e) => e, None => return false }
    };
    let _io = if panic_path { None } else { e.gate(io_enter()) };
    if e.dev.read_only() || (!panic_path && e.parent.is_some() && policy_ro(idx)) { return false; }
    if !panic_path && fence_hits(idx, byte_off, buf.len()) { return false; }
    match raw_locate(&e, byte_off, buf.len()) {
        Some(lba) => {
            // The panic path skips the accounting (no clock or atomics while dying).
            if panic_path {
                let ok = e.dev.try_write_sectors(lba, buf).is_ok();
                core::mem::forget(e); // never the one that frees a device while dying
                ok
            }
            else { timed(idx, true, buf.len(), || e.dev.write_sectors(lba, buf).is_ok()) }
        }
        None => false,
    }
}

pub use crate::blockdev::RawWriteErr;

/// Decrements a fence's in-flight owner-write count on every exit path.
struct OwnerGuard(alloc::sync::Arc<core::sync::atomic::AtomicU32>);
impl Drop for OwnerGuard { fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Release); } }

/// Write `buf` at `byte_off` within entry `idx` with durability `flags` (`blockdev::WRITE_FUA` /
/// `WRITE_PREFLUSH`, Linux `REQ_FUA` / `REQ_PREFLUSH`): a filesystem log write.
///
/// * `byte_off` and `buf.len()` are multiples of the device sector size (512 B on virtio-blk and the
///   usual NVMe namespace), not of 4096. Anything else is `Unaligned`: no read-modify-write is done.
/// * `WRITE_PREFLUSH`: every write completed before this call is durable before this write starts.
///   `WRITE_FUA`: when `Ok` is returned this write's own data is durable. A device without native FUA
///   (virtio-blk, or NVMe without a volatile cache where nothing is needed) gets write + flush; a failed
///   flush is an error.
/// * A fenced entry refuses the write (`Fenced`, exactly as `raw_write`) unless `owner` is the token of
///   the fence on this very entry and no other fence covers the range. `owner` of a lifted fence is
///   `BadOwner`.
///
/// The `blk.rw=` policy and the device's own read-only flag apply to the owner too.
pub fn raw_write_flags(idx: usize, byte_off: u64, buf: &[u8], flags: u32, owner: Option<&FenceOwner>)
    -> Result<(), RawWriteErr>
{
    use crate::blockdev::{WRITE_FUA, WRITE_PREFLUSH};
    if flags & !(WRITE_FUA | WRITE_PREFLUSH) != 0 { return Err(RawWriteErr::BadFlags); }
    let io = io_enter();
    let e = get(idx).ok_or(RawWriteErr::NoDevice)?;
    let _io = e.gate(io);
    if e.dev.read_only() || (e.parent.is_some() && policy_ro(idx)) { return Err(RawWriteErr::ReadOnly); }
    // Admit the owner: its fence must still be up, and it counts this write in flight so a concurrent
    // `unfence` / `fence_release` waits for it. Counted under the FENCED lock, so no write is admitted
    // after the fence was removed.
    let (skip, _guard) = match owner {
        None => (0, None),
        Some(o) => (o.id, Some(admit(idx, o)?)),
    };
    if fence_hits_except(idx, byte_off, buf.len(), skip) { return Err(RawWriteErr::Fenced); }
    let ss = e.ss as u64;
    if buf.is_empty() || byte_off % ss != 0 || buf.len() as u64 % ss != 0 { return Err(RawWriteErr::Unaligned); }
    let lba = byte_off / ss;
    let n = buf.len() as u64 / ss;
    if e.nsectors != 0 && lba.checked_add(n).map_or(true, |end| end > e.nsectors) { return Err(RawWriteErr::OutOfRange); }
    let lba = e.start.checked_add(lba).ok_or(RawWriteErr::OutOfRange)?;
    let mut res = Ok(());
    timed(idx, true, buf.len(), || {
        res = e.dev.write_sectors_flags(lba, buf, flags);
        res.is_ok()
    });
    res.map_err(RawWriteErr::Io)
}

/// Count a write of the fence's owner in flight, until the guard is dropped. `BadOwner`: the fence is not up (any more).
fn admit(idx: usize, o: &FenceOwner) -> Result<OwnerGuard, RawWriteErr> {
    if o.id == 0 || o.idx != idx { return Err(RawWriteErr::BadOwner); }
    let g = FENCED.lock();
    let f = g.iter().find(|f| f.id == o.id && f.idx == idx).ok_or(RawWriteErr::BadOwner)?;
    f.inflight.fetch_add(1, Ordering::Acquire);
    Ok(OwnerGuard(f.inflight.clone()))
}

/// Writes of the fence's owner that may overlap in time, by [`Batch`]: `(block, data)`, whole blocks of 4096 bytes. All of them have
/// ended when this returns, and a flush after it covers them. The error comes with the index of the first write that is not done;
/// later ones may be.
pub fn raw_write_batch<'a>(idx: usize, reqs: impl Iterator<Item = (u64, &'a [u8])>, owner: &FenceOwner) -> Result<(), (usize, RawWriteErr)> {
    let own = admit(idx, owner).map_err(|e| (0, e))?;
    let mut b = Batch::new(idx).ok_or((0, RawWriteErr::NoDevice))?;
    (b.skip, b._own) = (owner.id, Some(own));
    let mut refused = None;
    for (i, (blk, data)) in reqs.enumerate() {
        if !b.write(blk, data) {
            // What it said no to, for the caller; an entry that changes meanwhile gives another reason, never success.
            let e = if data.is_empty() || data.len() % BLOCK != 0 { RawWriteErr::Unaligned }
                else if b.ro() { RawWriteErr::ReadOnly }
                else if locate(&b.e, blk, data.len()).is_none() { RawWriteErr::OutOfRange }
                else { RawWriteErr::Fenced };
            refused = Some((i, e));
            break;
        }
    }
    // (every write before the refused one was accepted, so the indexes are those of `reqs`)
    b.finish().map_err(|(first, _)| (first, RawWriteErr::Io(BlkErr::Io)))?;
    refused.map_or(Ok(()), Err)
}

/// Do the writes of a [`Batch`] on entry `idx` really overlap?
pub fn queues(idx: usize) -> bool { Batch::new(idx).is_some_and(|b| { let q = b.is_queued(); let _ = b.finish(); q }) }

/// `[granularity, first whole unit, largest request]` of a discard on entry `idx`, in bytes; `None`: no discard. For
/// a partition the first unit is counted from its own start.
pub fn discard_info(idx: usize) -> Option<[u64; 3]> {
    let e = get(idx)?;
    let l = crate::discard::usable(e.dev.discard_limits()?)?;
    let (ss, g) = (e.ss as u64, l.granularity as u64);
    let max = (l.max as u64 * ss).min(crate::discard::MAX_BYTES);
    if max < g * ss { return None; }
    let first = (l.alignment as u64 + g - e.start % g) % g;
    Some([g * ss, first * ss, max / (g * ss) * (g * ss)])
}

/// Discard `len` bytes at `byte_off` of entry `idx` (multiples of the sector size), with the refusals of
/// [`raw_write_flags`]: read-only entries, the `blk.rw=` policy and every fence. Only the whole units of the device
/// inside the range are sent ([`crate::discard::pieces`]); a range that holds none is `Ok`: a discard is a hint.
/// Stops after a fatal signal (`Ok`). `Io(Unsupported)`: the device has no discard.
/// `allowed(byte offset, bytes)` is asked before every command, with no lock held: false is `Fenced`.
pub fn raw_discard(idx: usize, byte_off: u64, len: u64, allowed: &dyn Fn(u64, u64) -> bool) -> Result<(), RawWriteErr> {
    raw_discard_by(idx, byte_off, len, allowed, None)
}
/// The same by the owner of the fence on the entry.
pub fn raw_discard_by(idx: usize, byte_off: u64, len: u64, allowed: &dyn Fn(u64, u64) -> bool, owner: Option<&FenceOwner>) -> Result<(), RawWriteErr> {
    if len == 0 { return Ok(()); }
    let e = get(idx).ok_or(RawWriteErr::NoDevice)?;
    let ss = e.ss as u64;
    if byte_off % ss != 0 || len % ss != 0 { return Err(RawWriteErr::Unaligned); }
    let (lba, cnt) = (byte_off / ss, len / ss);
    // A device of unknown size: nothing proves the range is on it.
    if lba.checked_add(cnt).map_or(true, |end| end > e.nsectors) { return Err(RawWriteErr::OutOfRange); }
    let first = e.start.checked_add(lba).ok_or(RawWriteErr::OutOfRange)?;
    let limits = e.dev.discard_limits().ok_or(RawWriteErr::Io(BlkErr::Unsupported))?;
    let start = e.start;
    for (k, (at, n)) in crate::discard::pieces(first, cnt, limits, e.ss).enumerate() {
        if k > 0 && sched::signal::fatal_signal_pending() { break; }
        if !allowed((at - start) * ss, n as u64 * ss) { return Err(RawWriteErr::Fenced); }
        let _io = io_enter();
        // Looked up again for every command: the disk may have gone, or the partition changed.
        let e = get(idx).ok_or(RawWriteErr::NoDevice)?;
        if e.start != start || at + n as u64 > e.start.saturating_add(e.nsectors) { return Err(RawWriteErr::OutOfRange); }
        if e.dev.read_only() || (e.parent.is_some() && policy_ro(idx)) { return Err(RawWriteErr::ReadOnly); }
        let bytes = n as usize * ss as usize;
        let _own = owner.map(|o| admit(idx, o)).transpose()?;
        if fence_hits_except(idx, (at - e.start) * ss, bytes, owner.map_or(0, |o| o.id)) { return Err(RawWriteErr::Fenced); }
        let mut res = Ok(());
        IO_STATS.timed(st(idx), crate::iostats::Kind::Discard, bytes, || {
            res = e.dev.discard(at, n);
            res.is_ok()
        });
        res.map_err(RawWriteErr::Io)?;
    }
    Ok(())
}

/// Commit the device's write cache (best effort).
pub fn raw_flush(idx: usize) -> bool { flush(idx) }

/// Reboot / power-off: commit the write cache of every writable whole disk
/// (a USB stick gets SYNCHRONIZE CACHE after the kernel log's final write;
/// Linux `sd_shutdown`). Read-only disks are skipped. Returns (flushed,
/// failed); a device answering `Unsupported` is counted apart in
/// `flush_all_disks_tally`, not as a failure.
pub fn flush_all_disks() -> (usize, usize) {
    let t = flush_all_disks_tally();
    (t.ok + t.unsupported, t.failed)
}

pub fn flush_all_disks_tally() -> crate::flush_logic::FlushTally {
    use crate::flush_logic::{FlushResult, FlushTally};
    let mut t = FlushTally::default();
    for i in (0..device_count()).filter_map(id_at) {
        let e = match get(i) { Some(e) => e, None => continue };
        if e.parent.is_some() || e.stacked || e.dev.read_only() { continue; }
        t.add(match e.dev.flush() {
            Ok(()) => FlushResult::Ok,
            Err(BlkErr::Unsupported) => FlushResult::Unsupported,
            Err(_) => {
                crate::pci::serial_debug("[REBOOT] disk flush failed: ");
                crate::pci::serial_debug(dev_path(i));
                crate::pci::serial_debug("\n");
                FlushResult::Failed
            }
        });
    }
    t
}

// ── System sleep gate (kernel pm) ───────────────────────────────────────────

/// Set while the devices are quiesced for a suspend cycle: new requests wait
/// (bounded, so a stuck cycle cannot wedge the system: after `PM_WAIT_MAX_NS`
/// a request goes through anyway and is counted in `PM_LEAKED`).
static PM_FROZEN: AtomicBool = AtomicBool::new(false);
static PM_INFLIGHT: AtomicUsize = AtomicUsize::new(0);
static PM_WAITED: AtomicUsize = AtomicUsize::new(0);
static PM_LEAKED: AtomicUsize = AtomicUsize::new(0);
const PM_WAIT_MAX_NS: u64 = 10_000_000_000;

struct IoGuard;
impl Drop for IoGuard {
    fn drop(&mut self) { PM_INFLIGHT.fetch_sub(1, Ordering::SeqCst); }
}

fn io_enter() -> IoGuard {
    PM_INFLIGHT.fetch_add(1, Ordering::SeqCst);
    if !PM_FROZEN.load(Ordering::SeqCst) { return IoGuard; }
    PM_INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    PM_WAITED.fetch_add(1, Ordering::Relaxed);
    let deadline = sched::monotonic_ns().saturating_add(PM_WAIT_MAX_NS);
    loop {
        if sched::irqctx::can_sleep() { sched::kthread::msleep(1); } else { sched::kthread::udelay(200); }
        PM_INFLIGHT.fetch_add(1, Ordering::SeqCst);
        if !PM_FROZEN.load(Ordering::SeqCst) { return IoGuard; }
        if sched::monotonic_ns() >= deadline { PM_LEAKED.fetch_add(1, Ordering::Relaxed); return IoGuard; }
        PM_INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Suspend hook: stop new requests, wait up to `timeout_ms` for the ones in
/// flight (all requests are synchronous), then commit every disk's write
/// cache. On a drain timeout the gate is reopened and the hook fails.
pub fn pm_freeze(timeout_ms: u64) -> Result<alloc::string::String, alloc::string::String> {
    PM_WAITED.store(0, Ordering::Relaxed);
    PM_LEAKED.store(0, Ordering::Relaxed);
    PM_FROZEN.store(true, Ordering::SeqCst);
    let t = sched::monotonic_ns();
    let deadline = t.saturating_add(timeout_ms * 1_000_000);
    while PM_INFLIGHT.load(Ordering::SeqCst) != 0 {
        if sched::monotonic_ns() >= deadline {
            PM_FROZEN.store(false, Ordering::SeqCst);
            return Err(alloc::format!("{} request(s) still in flight after {} ms", PM_INFLIGHT.load(Ordering::SeqCst), timeout_ms));
        }
        sched::kthread::msleep(1);
    }
    let drained = (sched::monotonic_ns() - t) / 1000;
    // flush_all_disks goes straight to the devices, under the gate.
    let (ok, bad) = flush_all_disks();
    if bad != 0 {
        PM_FROZEN.store(false, Ordering::SeqCst);
        return Err(alloc::format!("write-cache flush failed on {} of {} disk(s)", bad, ok + bad));
    }
    Ok(alloc::format!("{} disk(s): drained in {} us, write caches flushed", ok, drained))
}

/// Resume hook: reopen the gate; reports how many requests waited.
pub fn pm_thaw() -> Result<alloc::string::String, alloc::string::String> {
    PM_FROZEN.store(false, Ordering::SeqCst);
    let (w, l) = (PM_WAITED.load(Ordering::Relaxed), PM_LEAKED.load(Ordering::Relaxed));
    if l != 0 { return Err(alloc::format!("{} request(s) waited, {} passed the gate on timeout", w, l)); }
    Ok(alloc::format!("gate open; {} request(s) waited", w))
}

// ── Names ────────────────────────────────────────────────────────────────────

/// Registry index of `name` (`"vdb"`, `"sda2"`; no `/dev/` prefix).
pub fn lookup_name(name: &str) -> Option<usize> {
    let t = REG.lock();
    let i = t.live().find(|e| e.name() == name.as_bytes()).map(|e| e.id as usize);
    i
}

/// `/dev/<name>` of entry `idx` (`"/dev/?"` when there is none).
pub fn dev_path(idx: usize) -> &'static str {
    get(idx).map_or("/dev/?", |e| e.path)
}

/// Partition-table identity (MBR signature / GPT GUID) of whole disk `idx`.
pub fn disk_id_of(idx: usize) -> Option<BootDisk> { get_any(idx).and_then(|e| e.disk_id) }

/// Name, parent and geometry of entry `idx`, without any I/O.
pub fn describe(idx: usize) -> Option<DiskDesc> {
    let e = get_any(idx)?;
    let tb = test_bootfat(&e);
    Some(DiskDesc {
        name: e.name,
        nlen: e.nlen,
        parent: e.parent.map(|p| p as usize),
        pno: e.pno,
        start_bytes: e.start * e.ss as u64,
        bytes: e.nsectors * e.ss as u64,
        sector_size: e.dev.logical_sector_size(),
        removable: e.removable,
        read_only: e.dev.read_only() || policy_ro(idx) || tb,
        class: e.class,
        ordinal: e.ordinal,
        gone: e.gone,
        special: tb || e.dev.special(),
        sys_parent: e.sys_parent,
        product: e.product,
    })
}

/// Test-only knob `sdhci.test_bootfat=<virtio disk ordinal>`: marks that whole
/// virtio disk as a Pi-style boot-FAT device (read-only, hidden, BLKISBOOTFAT=1,
/// BLKWRWIN-only writes). Inert unless the cmdline names it.
static TEST_BOOTFAT: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(-1);
fn test_bootfat(e: &Entry) -> bool {
    e.parent.is_none() && e.class == "vd"
        && TEST_BOOTFAT.load(core::sync::atomic::Ordering::Relaxed) == e.ordinal as i64
}

// ── /dev/root ────────────────────────────────────────────────────────────────

static NO_HINT_WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// `root=LABEL=<f2fs label>`: the volume carrying that label. QEMU boot
/// images name their root this way (`leandros-root`), so extra virtio disks
/// cannot reorder it. A tie (e.g. a USB stick written from the same root
/// image) goes to the one whole virtio disk or SD root volume among them, else `Ambiguous`.
/// No match is `NotFound`: the disk may still be enumerating.
fn resolve_root_label(label: &str) -> Result<usize, RootErr> {
    let mut cands: alloc::vec::Vec<usize> =
        live_ids().into_iter().filter(|&i| f2fs_label_is(i, label) && !get(i).map_or(true, |e| sd_no_root(&e))).collect();
    if cands.len() > 1 {
        let vd: alloc::vec::Vec<usize> = cands.iter().copied()
            .filter(|&i| get(i).map_or(false, |e| e.parent.is_none() && e.class == "vd")).collect();
        if vd.len() == 1 { cands = vd; }
    }
    match cands.len() {
        0 => Err(RootErr::NotFound),
        1 => Ok(cands[0]),
        _ => {
            log("[BLK] root=LABEL=");
            log(label);
            log(" is ambiguous between:");
            for &i in &cands { log(" "); log(dev_path(i)); }
            log("\n");
            Err(RootErr::Ambiguous)
        }
    }
}

/// Resolve `/dev/root`, in order:
///
/// 1. `root=` on the kernel command line: `/dev/<name>`, `PARTUUID=<id>` or
///    `LABEL=<f2fs label>` (what QEMU boot images pass).
///    An explicit `root=` that matches nothing is `NotFound` (the disk may
///    still be enumerating), never a silent fall-through to a guess; so is a
///    form we do not understand (`UUID=`, a typo). A `PARTUUID=` carried by
///    two partitions is `Ambiguous`.
/// 2. No hint (old images; logged once as a warning). Legacy: index 1 when it is a whole virtio disk with f2fs magic — QEMU's
///    vdb, so the default boot is unchanged.
/// 3. The unique removable or `sd*` disk/partition with f2fs magic that is not
///    the home volume (label `HOME_LABEL`). Ties are
///    broken first by the boot disk (`boot`, from Limine), then by partition
///    type (MBR 0x83 / GPT Linux filesystem GUID); a remaining tie is
///    `Ambiguous`.
pub fn resolve_root(cmdline: Option<&str>, boot: Option<BootDisk>) -> Result<usize, RootErr> {
    let r = resolve_root_inner(cmdline, boot);
    if let Ok(i) = r { ROOT_IDX.store(i, Ordering::Release); }
    r
}

/// Registry index of the resolved root (`usize::MAX` until resolved).
static ROOT_IDX: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Byte length of the root F2FS filesystem (superblock), 0 until read.
static ROOT_FS_BYTES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Absolute byte range of whole disk `idx` that the mounted root filesystem
/// occupies: raw writes there (from a block node) must be refused, the
/// filesystem owns those bytes. `[0, fs)` for a root on a whole disk,
/// `[partition start, + fs)` on the parent disk of a root partition.
pub fn busy_range(idx: usize) -> Option<(u64, u64)> {
    // Display / summary: the larger of the root range and the fence ranges. The write check is
    // `busy_hits`, which looks at every one of them.
    match (fenced_range(idx), root_busy_range(idx)) {
        (Some(f), Some(r)) => Some(if r.1 > f.1 { r } else { f }),
        (f, r) => f.or(r),
    }
}

/// The mounted root's range on whole disk `idx` (see [`busy_range`]), without the fences.
fn root_busy_range(idx: usize) -> Option<(u64, u64)> {
    // The SD card's root volume (vdb) is no partition of the whole card (mmcblk0) in here: its driver knows where it lies.
    #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
    if get(idx).map_or(false, |e| e.class == "mmcblk" && e.parent.is_none()) {
        return crate::sdhci::busy_range(crate::sdhci::WHOLE_IDX);
    }
    let r = ROOT_IDX.load(Ordering::Acquire);
    let e = get(r)?;
    let base = match e.parent {
        None if r == idx => 0,
        Some(p) if p as usize == idx => e.start * e.ss as u64,
        _ => return None,
    };
    let mut fs = ROOT_FS_BYTES.load(Ordering::Relaxed);
    if fs == 0 {
        let mut b = alloc::vec![0u8; BLOCK];
        if read_blocks(r, 0, &mut b) && is_f2fs_block0(&b) {
            let log_bs = u32::from_le_bytes(b[1024 + 16..1024 + 20].try_into().unwrap());
            let blocks = u64::from_le_bytes(b[1024 + 36..1024 + 44].try_into().unwrap());
            if (9..=16).contains(&log_bs) { fs = blocks << log_bs; }
        }
        // Unknown filesystem size: the whole root device is in use.
        if fs == 0 { fs = e.nsectors.saturating_mul(e.ss as u64); }
        if fs == 0 { fs = u64::MAX / 2; }
        ROOT_FS_BYTES.store(fs, Ordering::Relaxed);
    }
    Some((base, fs))
}

/// Would a raw write of `len` bytes at absolute byte `off` of whole disk `idx` land in bytes a mounted
/// filesystem owns? True when it overlaps the mounted root OR any fenced (mounted read-only / owned)
/// partition: every busy range is checked, not only the largest. No allocation (the root size is
/// cached after the first call).
pub fn busy_hits(idx: usize, off: u64, len: usize) -> bool {
    if len == 0 { return false; }
    let end = off.saturating_add(len as u64);
    if let Some((s, l)) = root_busy_range(idx) {
        if off < s.saturating_add(l) && s < end { return true; }
    }
    #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
    if get(idx).map_or(false, |e| e.class == "mmcblk" && e.parent.is_none()) && crate::sdhci::owned_hits(off, len as u64) { return true; }
    fence_hits(idx, off, len)
}

/// Test hook (ktest): pretend entry `idx` is the mounted root with `fs_bytes` of filesystem. Returns the
/// previous `(root idx, fs bytes)` for [`root_override_restore`].
#[doc(hidden)]
pub fn root_override(idx: usize, fs_bytes: u64) -> (usize, u64) {
    (ROOT_IDX.swap(idx, Ordering::AcqRel), ROOT_FS_BYTES.swap(fs_bytes, Ordering::AcqRel))
}
#[doc(hidden)]
pub fn root_override_restore(old: (usize, u64)) {
    ROOT_IDX.store(old.0, Ordering::Release);
    ROOT_FS_BYTES.store(old.1, Ordering::Release);
}

/// The home partition of the SD card, a device of its own like the root volume.
fn is_sd_home(e: &Entry) -> bool { e.class == "vd" && e.dev.disk_name() == Some("vdd") }

/// Parts of an SD card that are never the root: the whole card, the boot FAT, the home partition, and the root volume of a card
/// whose write protection is on.
fn sd_no_root(e: &Entry) -> bool {
    e.class == "mmcblk" || is_sd_home(e) || e.class == "vd" && e.dev.disk_name().is_some() && e.dev.read_only()
}

/// Does `PARTUUID=<id>` name the root partition of the SD card? It is no registry partition, but the device vdb.
#[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
fn sd_partuuid(id: &str) -> bool { crate::sdhci::is_root_partuuid(id) }
#[cfg(not(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci")))]
fn sd_partuuid(_id: &str) -> bool { false }

/// The root volume on the SD card: `vdb`, at whatever index (no virtio boot disk holds index 0).
fn sd_root() -> Option<usize> {
    let i = lookup_name("vdb")?;
    let e = get(i)?;
    (e.parent.is_none() && e.dev.disk_name() == Some("vdb") && !sd_no_root(&e) && has_f2fs(i)).then_some(i)
}

fn resolve_root_inner(cmdline: Option<&str>, boot: Option<BootDisk>) -> Result<usize, RootErr> {
    if let Some(spec) = cmdline.and_then(parse_root_arg) {
        match crate::blockdev::root_form(spec) {
            crate::blockdev::RootForm::Dev(name) => return match lookup_name(name) {
                Some(i) if get(i).map_or(true, |e| sd_no_root(&e)) => Err(RootErr::NotFound),
                Some(i) => Ok(i),
                // The Pi firmware's own default (no cmdline.txt) is `root=/dev/mmcblk0p2`: the SD card's root volume.
                None if name.starts_with("mmcblk0p") => {
                    static SAID: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
                    let r = sd_root().ok_or(RootErr::NotFound);
                    if r.is_ok() && !SAID.swap(true, core::sync::atomic::Ordering::Relaxed) {
                        log("[BLK] root=/dev/"); log(name); log(" names no device on this board; using the SD card\n");
                    }
                    r
                }
                None => Err(RootErr::NotFound),
            },
            crate::blockdev::RootForm::PartUuid(id) => {
                if sd_partuuid(id) { return sd_root().ok_or(RootErr::NotFound); }
                let r = resolve_partuuid(id);
                if r == Err(RootErr::Ambiguous) {
                    log("[BLK] root=PARTUUID=");
                    log(id);
                    log(" matches more than one partition\n");
                }
                return r;
            }
            crate::blockdev::RootForm::Label(label) => return resolve_root_label(label),
            crate::blockdev::RootForm::Unknown(_) => {
                // A root= that names nothing we understand must never fall
                // through to a guess (vdb, the lone removable f2fs).
                log("[BLK] root=");
                log(spec);
                log(" is not understood (want /dev/<name>, PARTUUID= or LABEL=); refusing to guess\n");
                return Err(RootErr::NotFound);
            }
        }
    } else if !NO_HINT_WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
        log("[BLK] warning: no root= on the kernel command line; guessing /dev/root \
             from probe order (pass root=LABEL=, PARTUUID= or /dev/<name>)\n");
    }

    if let Some(e) = get(1) {
        if e.parent.is_none() && e.class == "vd" && !sd_no_root(&e) && has_f2fs(1) { return Ok(1); }
    }
    if let Some(i) = sd_root() { return Ok(i); }
    // A lone whole "vd" disk.
    if device_count() == 1 {
        if let Some(e) = get(0) {
            if e.parent.is_none() && e.class == "vd" && !sd_no_root(&e) && has_f2fs(0) { return Ok(0); }
        }
    }

    // Snapshot, then probe for magic with the lock dropped.
    let mut cands: alloc::vec::Vec<(usize, Entry)> = alloc::vec::Vec::new();
    for i in live_ids() {
        if let Some(e) = get(i) {
            // The home volume is f2fs too, on the same stick as the root:
            // it must never be taken for the root.
            if (e.removable || e.class == "sd") && has_f2fs(i) && !f2fs_label_is(i, HOME_LABEL) {
                cands.push((i, e));
            }
        }
    }
    if let Some(bd) = boot {
        let on_boot: alloc::vec::Vec<(usize, Entry)> = cands.iter().filter(|(_, e)| {
            let id = match e.parent { Some(p) => get(p as usize).and_then(|d| d.disk_id), None => e.disk_id };
            id == Some(bd)
        }).cloned().collect();
        if !on_boot.is_empty() { cands = on_boot; }
    }
    let linux: alloc::vec::Vec<usize> = cands.iter()
        .filter(|(_, e)| e.ptype.map_or(false, |t| t.is_linux_fs()))
        .map(|(i, _)| *i).collect();
    let pick = match (linux.len(), cands.len()) {
        (1, _) => Ok(linux[0]),
        (0, 1) => Ok(cands[0].0),
        (_, 0) => Err(RootErr::NotFound),
        _ => Err(RootErr::Ambiguous),
    };
    if pick == Err(RootErr::Ambiguous) {
        log("[BLK] /dev/root is ambiguous between:");
        for (_, e) in &cands { log(" "); log(e.path); }
        log(" (pass root= on the kernel command line)\n");
    }
    pick
}
