//! Block devices: `/dev/vd*`, partitions, loop devices, and the synthesized
//! `/sys/class/block` tree.
//!
//! # Why this lives inside `vfs-server`
//!
//! Everything a block device is, from userspace's point of view, is a VFS
//! question: a node in `/dev`, a subtree of `/sys`, an fd with a file offset,
//! and a handful of ioctls. The one thing that is *not* a VFS question is the
//! raw platter I/O, and `vfs-server` deliberately does not depend on the
//! `drivers` crate (see the `DMABUF_RELEASE` note in `lib.rs` — the VFS sits
//! below the device layer and an edge the other way would be a cycle in
//! spirit if not in cargo). So the disk backend arrives as a `&'static
//! DiskOps` vtable that `kernel/src/init.rs` registers once at boot, exactly
//! the shape the DRM dmabuf hook already uses. A null registration means "no
//! block backend on this build", and then every entry point here answers
//! ENXIO rather than inventing a device.
//!
//! # Why sysfs is synthesized on demand rather than stored
//!
//! The real kernel's sysfs is a view over live objects, not a filesystem with
//! contents. Materialising it here would mean N directory entries and ~8
//! attribute files per device in the tmpfs pool (a fixed 128-slot BSS array
//! whose slots real userland already competes for), *and* a coherence
//! problem: every BLKPG add/delete, every LOOP_SET_FD/LOOP_CLR_FD and every
//! `ftruncate` of a backing file would have to rewrite that tree, and any
//! path that forgot to would hand out a stale `size`. Synthesising means the
//! registry below is the single source of truth and a reader physically
//! cannot observe anything else: directories are `VnodeKind::SysBlock`
//! vnodes carrying only `(registry slot, level)`, and attribute files are
//! generated into an ephemeral pool slot at `open` time — the same mechanism
//! `/proc/meminfo` already uses (`gen_proc_system`).
//!
//! # Locking
//!
//! `BDEVS` and `LOOPS` are leaf locks: nothing is ever called *out* of this
//! module with either held. That matters because loop I/O re-enters the VFS
//! (`call_port` to the mount that owns the backing file), and `call_port`
//! runs the target server's handler synchronously on this very thread
//! (`ipc::port::send`). Every path here therefore copies what it needs out
//! from under the lock, drops it, and only then performs I/O.
//! `LOOP_FILES[n]` is taken before them: a loop request holds it shared while it uses the backing
//! file, a change of the binding exclusively. It sleeps; user memory is never touched with it held.
//! `LOOP_BIND[n]` is taken before that one and before every other lock: calls that bind, unbind or
//! resize one device or change its partitions take turns. Requests don't take it.

use super::*;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use sched::ksync::KRwLock;

/// Registry capacity: up to 32 virtio disks + 8 loop devices + partitions
/// (the kernel-scanned ones, a hot-plugged USB disk's, and BLKPG-added ones).
pub const MAX_BDEV: usize = 512;
/// Loop devices created at boot. Linux's `max_loop` default is 8 and every
/// node exists whether or not a backing file is attached, which is precisely
/// the contract `LOOP_CTL_GET_FREE` + `open("/dev/loopN")` relies on.
pub const BOOT_LOOPS: usize = 8;
/// Highest loop device count (indices 0..MAX_LOOPS). Beyond the boot set
/// nodes are created on demand by `LOOP_CTL_ADD` / `LOOP_CTL_GET_FREE`; any
/// is removed by `LOOP_CTL_REMOVE`, as Linux's loop-control does (lane taskmax).
pub const MAX_LOOPS: usize = 256;
/// Longest device name we store inline (`loop0p15` is 8).
pub const NAME_MAX: usize = 16;

/// Slot id naming `/dev/loop-control`, which is a *character* device with no
/// registry entry of its own.
pub const LOOP_CONTROL: u16 = 0xFFFE;
/// "not a device" — the `/sys/class/block` container directory, which
/// belongs to no particular device.
pub const NO_DEV: u16 = 0xFFFF;

/// The 512-byte unit every `size`/`start` sysfs attribute is counted in.
/// Linux reports these in 512-byte sectors *regardless* of the device's
/// logical block size, and disks-rs multiplies straight back by 512
/// (`disks::SECTOR_SIZE`), so anything else here scales every size wrongly.
pub const SECTOR: u64 = 512;

/// The block granularity of the disk backend (`drivers::blkdev` speaks 4096).
const DISK_BLOCK: usize = 4096;

// ── sysfs directory levels ───────────────────────────────────────────────────
//
// Only `/sys/class/block` and below are synthesized; `/sys` and `/sys/class`
// themselves are staged on disk (see mkfs-f2fs-populated.py) and resolved by
// the normal mount lookup, so there is no LVL_SYS/LVL_CLASS here.

pub const LVL_BLOCK: u8 = 2; // /sys/class/block
pub const LVL_DEV: u8 = 3; // /sys/class/block/<name>
pub const LVL_QUEUE: u8 = 4; // /sys/class/block/<name>/queue
pub const LVL_DEVICE: u8 = 5; // /sys/class/block/<name>/device
pub const LVL_LOOP: u8 = 6; // /sys/class/block/<name>/loop

// ── Disk backend vtable ──────────────────────────────────────────────────────

/// The raw disk backend, registered once at boot from `kernel/src/init.rs`.
/// See the module docs for why this is a vtable and not a direct dependency.
pub struct DiskOps {
    /// Slots of the backend's table that were ever used (whole disks and the partitions the
    /// kernel found on them); at most [`MAX_BACKEND`].
    pub disk_slots: fn() -> usize,
    /// Index of the live entry in a slot. An index names one entry for good; the slot is
    /// reused after the entry is gone, for an entry with another index.
    pub disk_at: fn(usize) -> Option<usize>,
    /// Name, parent and geometry of entry `idx`. Must not perform I/O (it is
    /// called with the registry lock held).
    pub describe: fn(usize) -> Option<DiskInfo>,
    /// Read `buf.len() / 4096` contiguous 4096-byte blocks from block `blk`.
    /// `buf.len()` is always a non-zero multiple of 4096.
    pub read_blocks: fn(usize, u64, &mut [u8]) -> bool,
    /// Write exactly one 4096-byte block.
    pub write_block: fn(usize, u64, &[u8]) -> bool,
    /// Write `buf.len() / 4096` contiguous blocks from block `blk` as one
    /// backend call (`buf.len()` a non-zero multiple of 4096): the driver
    /// issues large requests instead of one per block.
    pub write_blocks: fn(usize, u64, &[u8]) -> bool,
    /// Zero-copy read or write of `pages.len()` 4096-byte pages (physical addresses, pinned by the
    /// caller) at block `blk`: `(idx, write, blk, pages)`; see [`ZcRes`] for who unpins when.
    pub rw_pages: fn(usize, bool, u64, &[u64]) -> ZcRes,
    /// Count of confirmed controller stops of backend entry `idx` (a [`ZcRes::Hung`] carries the
    /// value read before its submit; the pages are free to unpin once this is larger).
    pub dma_epoch: fn(usize) -> u64,
    /// Commit the device's volatile write cache.
    pub flush: fn(usize) -> bool,
    /// `[read ios, read sectors, write ios, write sectors, read ms, write ms,
    /// flush ios, flush ms, in flight, io ms, weighted ms]` of backend entry
    /// `idx` (512-byte sectors), for `/proc/diskstats`.
    pub io_stats: fn(usize) -> [u64; 11],
    /// Writes merged into another request (diskstats write-merges column).
    pub io_merges: fn(usize) -> u64,
    /// `[ios, sectors, ms]` of the discards of entry `idx`.
    pub io_discards: fn(usize) -> [u64; 3],
    /// Discard `len` bytes at byte `off` of entry `idx`: 0 or a negative errno (-95: no such thing here). `allowed(off, len)`
    /// is asked before every command to the device, which may be many seconds after the first; false ends it with -16.
    pub discard: fn(usize, u64, u64, &dyn Fn(u64, u64) -> bool) -> isize,
    /// `[unit, first whole unit, largest request]` in bytes; `None`: the entry has no discard.
    pub discard_info: fn(usize) -> Option<[u64; 3]>,
    /// Changes whenever a backend entry appears or goes away.
    pub registry_gen: fn() -> usize,
    /// Enable writes on whole disk `idx` (an NVMe disk) until the next boot.
    pub set_rw: fn(usize) -> bool,
    /// Make whole disk `idx` (an NVMe disk) read-only again.
    pub set_ro: fn(usize) -> bool,
    /// Absolute byte range of whole disk `idx` that a mounted filesystem
    /// owns (the root): `write(2)` on any node overlapping it is EBUSY.
    pub busy: fn(usize) -> Option<(u64, u64)>,
    /// Would a raw write of `len` bytes at absolute byte `off` of whole disk `idx` overlap ANY byte a
    /// mounted filesystem owns (the root, every fenced partition)? `busy` shows one range only.
    pub busy_hits: fn(usize, u64, usize) -> bool,
    /// BLKPG add: register partition `pno` (byte start, byte length) of whole
    /// disk `idx` so `/dev/<part>` resolves for mount. False when refused.
    pub part_add: fn(usize, u32, u64, u64) -> bool,
    /// BLKPG delete: retire partition `pno` of whole disk `idx`.
    pub part_del: fn(usize, u32) -> bool,
    /// BLKRRPART: re-read whole disk `idx`'s table into the registry.
    pub rescan: fn(usize) -> bool,
    /// A filesystem is mounted on partition `pno` of whole disk `idx`
    /// (`pno` 0: on any partition of it).
    pub part_mounted: fn(usize, u32) -> bool,
    /// Is a filesystem of any kind mounted on a partition of whole disk `idx`, or on the disk itself, that has one of
    /// the `len` bytes at absolute byte `off`? Unlike `busy_hits` also one that does not keep raw writes out.
    pub mounted_hits: fn(usize, u64, u64) -> bool,
    /// The START STOP UNIT command `cdb` for whole disk `idx`. EBUSY for a stop or an eject while a filesystem on it is mounted
    /// or a mount is under way, ENOTTY for a disk without the command and for a power condition.
    pub start_stop: fn(usize, [u8; 6]) -> isize,
}

/// NVMe controller identity (model / serial strings are already trimmed).
#[derive(Clone, Copy)]
pub struct DiskIdent {
    pub model: [u8; 40],
    pub mlen: u8,
    pub serial: [u8; 20],
    pub slen: u8,
    /// Amazon vendor-specific device name (`sda1`, `/dev/xvda`).
    pub ebs: [u8; 32],
    pub elen: u8,
    pub amzn: bool,
    pub nsid: u32,
}

/// One backend entry as `DiskOps::describe` reports it.
#[derive(Clone, Copy)]
pub struct DiskInfo {
    pub name: [u8; NAME_MAX],
    pub nlen: u8,
    /// Backend index of the whole disk, for a partition the kernel scanned.
    pub parent: Option<usize>,
    /// 1-based partition number (0 for a whole disk).
    pub pno: u32,
    /// Byte offset within the parent disk.
    pub start: u64,
    /// Size in bytes (0 when unknown).
    pub bytes: u64,
    /// Logical sector size in bytes.
    pub lbs: u32,
    pub removable: bool,
    /// SCSI-class (`sd*`, Linux major 8) rather than virtio (`vd*`, 254).
    pub scsi: bool,
    /// NVMe namespace (`nvme0n1`, Linux major 259, "blkext").
    pub nvme: bool,
    /// SD/MMC card (`mmcblk0`, Linux major 179). Its partition table is
    /// read here (`rrpart`), not by the kernel registry.
    pub mmc: bool,
    /// Root-only node (0600 root:root), inherited by its partitions.
    pub private: bool,
    /// The disk refuses writes: `write(2)` answers EROFS, sysfs `ro` reads 1,
    /// BLKROGET returns 1.
    pub ro: bool,
    /// Per-class disk ordinal (vda/sda = 0); minors are `ordinal * 16 + pno`.
    pub ordinal: u16,
    /// Unplugged: the index is retired (no node, no I/O).
    pub gone: bool,
    /// Boot-firmware device: reachable by explicit path, hidden from listings.
    pub special: bool,
    /// NVMe controller identity (disks and their partitions).
    pub ident: Option<DiskIdent>,
    /// Directory below `/sys/devices` of the device a disk is on (`platform/usb1/1-3/1-3:1.0`); empty: none known.
    pub sys_parent: &'static str,
    /// Vendor and model as the device names itself; empty: unknown.
    pub product: (&'static str, &'static str),
}

static DISK_OPS: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
/// `registry_gen` of the backend when the registry below was last brought up to date.
static SEEN_GEN: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(usize::MAX);
/// Most slots a backend table has.
const MAX_BACKEND: usize = 256;
/// Per backend slot: index + 1 of the entry mirrored last (0: none). Each entry is mirrored once: a
/// partition node that BLKPG or BLKRRPART dropped here does not come back before the backend knows.
/// Only touched with `BDEVS` held.
static MIRRORED: [core::sync::atomic::AtomicU32; MAX_BACKEND] =
    [const { core::sync::atomic::AtomicU32::new(0) }; MAX_BACKEND];

fn ops() -> Option<&'static DiskOps> {
    let p = DISK_OPS.load(core::sync::atomic::Ordering::Acquire);
    if p == 0 { None } else { Some(unsafe { &*(p as *const DiskOps) }) }
}

// ── Registry ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Backing {
    /// Whole disk `idx` of the backend.
    Disk(u32),
    /// Loop device `n` (bound or not — the node always exists).
    Loop(u8),
    /// Partition `pno` of registry slot `parent`.
    Part { parent: u16, pno: u32 },
}

#[derive(Clone, Copy)]
struct BDev {
    in_use: bool,
    /// Registration number, never given out twice: the generation of the node's sysfs handles, its disk sequence number,
    /// and what an open checks (`same_node`). Set by `place`.
    seq: u32,
    name: [u8; NAME_MAX],
    nlen: u8,
    backing: Backing,
    /// Byte offset of this device within its parent (0 for whole devices).
    start: u64,
    /// Length in bytes.
    size: u64,
    /// Logical (addressable) block size in bytes — 512 for everything we have.
    lbs: u32,
    major: u32,
    minor: u32,
    /// Hot-pluggable media (USB): sysfs `removable` reads 1.
    removable: bool,
    /// Read-only medium (an NVMe disk without `nvme.rw=1`).
    ro: bool,
    /// Hidden from /dev and /sys/class/block listings (explicit open still works).
    special: bool,
    /// 0600 root:root instead of 0660 root:disk (the whole SD card).
    private: bool,
    ident: Option<DiskIdent>,
    /// See `DiskInfo`.
    sys_parent: &'static str,
    product: (&'static str, &'static str),
}

impl BDev {
    const fn empty() -> Self {
        Self {
            in_use: false,
            seq: 0,
            name: [0; NAME_MAX],
            nlen: 0,
            backing: Backing::Disk(0),
            start: 0,
            size: 0,
            lbs: 512,
            major: 0,
            minor: 0,
            removable: false,
            ro: false,
            special: false,
            private: false,
            ident: None,
            sys_parent: "",
            product: ("", ""),
        }
    }
    fn name(&self) -> &[u8] { &self.name[..self.nlen as usize] }
}

static BDEVS: Mutex<[BDev; MAX_BDEV]> =
    Mutex::new([const { BDev::empty() }; MAX_BDEV]);

/// What sysfs and the checks made under `BDEVS` see of a loop device's binding; the file itself is in `LOOP_FILES`.
/// Written only with that lock held exclusively.
#[derive(Clone, Copy)]
struct LoopState {
    bound: bool,
    path: [u8; 128],
    plen: u8,
    /// LO_FLAGS_*.
    flags: u32,
    /// Bind generation: a fresh nonzero value per binding, never used twice. Its low part is the
    /// generation of the `loop/` sysfs node (and its attributes) while bound.
    gen: u64,
    /// lo_device and lo_inode: `st_dev` and `st_ino` of the file.
    id: [u64; 2],
    /// lo_offset and lo_sizelimit in bytes.
    offset: u64,
    limit: u64,
    /// Holes can be punched into the file: the device has a discard.
    punch: bool,
}

static LOOP_BINDS: AtomicU64 = AtomicU64::new(0);

impl LoopState {
    const fn empty() -> Self {
        Self { bound: false, path: [0; 128], plen: 0, flags: 0, gen: 0, id: [0; 2], offset: 0, limit: 0, punch: false }
    }
}

/// The backing file of a bound loop device: the open file of the descriptor it was bound with, held by a reference of
/// its own (`HeldFile`), so it outlives that descriptor and its number goes to nobody else.
struct LoopFile { kind: VnodeKind, gen: u64, offset: u64, limit: u64, /** of the device */ size: u64 }

/// Every request holds its device's entry shared while it uses the file. Holding it exclusively is Linux's frozen
/// queue: no request runs, later ones wait and then see the new binding.
static LOOP_FILES: [KRwLock<Option<LoopFile>>; MAX_LOOPS] = [const { KRwLock::new(None) }; MAX_LOOPS];

/// Held while a device is bound, unbound, resized or gets other partitions, so that these change together. A sleeping lock;
/// a file that doesn't answer holds up only its own device.
static LOOP_BIND: [sched::ksync::KMutex<()>; MAX_LOOPS] = [const { sched::ksync::KMutex::new(()) }; MAX_LOOPS];

static LOOPS: Mutex<[LoopState; MAX_LOOPS]> =
    Mutex::new([const { LoopState::empty() }; MAX_LOOPS]);

// ── Boot-time registration ───────────────────────────────────────────────────

/// Publish the disk backend and populate the registry with one node per
/// backend entry (disks, then the partitions the kernel scanned) plus the
/// eight always-present loop devices.
pub fn init(disk_ops: &'static DiskOps) {
    DISK_OPS.store(disk_ops as *const DiskOps as usize,
                   core::sync::atomic::Ordering::Release);
    let mut b = BDEVS.lock();
    sync_disks(&mut b);
    for l in 0..BOOT_LOOPS { if !add_loop_node(&mut b, l) { break; } }
}

/// Create the registry node of loop device `l` (false: registry full). The
/// node of an index that already exists is left alone (true).
fn add_loop_node(b: &mut [BDev; MAX_BDEV], l: usize) -> bool {
    crate::devtmpfs::mark_dirty();
    if b.iter().any(|e| e.in_use && matches!(e.backing, Backing::Loop(n) if n as usize == l)) { return true; }
    let mut name = [0u8; NAME_MAX];
    name[..4].copy_from_slice(b"loop");
    let mut digits = [0u8; 3];
    let mut nd = 0;
    let mut v = l;
    loop { digits[nd] = b'0' + (v % 10) as u8; nd += 1; v /= 10; if v == 0 { break; } }
    for k in 0..nd { name[4 + k] = digits[nd - 1 - k]; }
    place(b, BDev {
        in_use: true,
        seq: 0,
        name,
        nlen: (4 + nd) as u8,
        backing: Backing::Loop(l as u8),
        start: 0,
        size: 0, // unbound: Linux reports 0 sectors, and so do we
        lbs: 512,
        major: 7,
        minor: l as u32,
        removable: false,
        ro: false,
        special: false,
        private: false,
        ident: None,
        sys_parent: "",
        product: ("", ""),
    }).is_some()
}

/// Drop the node of loop device `l` and its partition nodes: 0, ENODEV when there is none, EBUSY while it is bound to a
/// file or anybody has it or a partition of it open. Binding needs an open descriptor of the node, so nobody can bind
/// it between the check and the removal; an open that looked the node up before finds it gone (ENXIO).
fn remove_loop_node(b: &mut [BDev; MAX_BDEV], l: usize) -> isize {
    let Some(slot) = b.iter().position(|e| e.in_use && matches!(e.backing, Backing::Loop(n) if n as usize == l)) else { return -19 };
    let open = |i: usize| crate::blk_open_count(i as u16) != 0;
    if open(slot) || LOOPS.lock()[l].bound || b.iter().enumerate().any(|(i, e)| e.in_use
        && matches!(e.backing, Backing::Part { parent, .. } if parent as usize == slot) && open(i)) { return -16; }
    for e in b.iter_mut() {
        if e.in_use && matches!(e.backing, Backing::Part { parent, .. } if parent as usize == slot) { e.in_use = false; }
    }
    b[slot].in_use = false;
    crate::devtmpfs::mark_dirty();
    0
}

/// A descriptor of the node in slot `dev`, which `lookup` (the lookup that found it) must still find now; None (ENXIO)
/// when the slot has gone to another device. The caller installs it and asks [`same_node`] then.
pub(crate) fn open_node(dev: u16, flags: u32, lookup: impl Fn() -> Option<u16>) -> Option<VnodeKind> {
    let seq = if dev == LOOP_CONTROL { 0 } else { BDEVS.lock().get(dev as usize).filter(|e| e.in_use)?.seq };
    if lookup() != Some(dev) { return None; }
    let pos = if flags & O_APPEND != 0 { dev_size(dev) } else { 0 };
    Some(VnodeKind::BlockDev { dev, seq, pos })
}

// ── Exclusive opens ──────────────────────────────────────────────────────────
//
// As on Linux an open file made with O_EXCL has the device to itself among those that ask for that: a second O_EXCL open and
// a mount are EBUSY while it lives, and it is EBUSY itself on a mounted device. Other opens are not refused. A partition
// stands in the way of its whole disk and the other way round; two partitions do not touch each other.

/// Who has the device `seq` of the whole disk `whole` (registration numbers, `BDev::seq`: the same number for the disk itself).
#[derive(Clone, Copy)]
struct Excl { /** the open file description; 0: a mount that is being made */ ofd: u32, seq: u32, whole: u32 }
impl Excl {
    fn meets(&self, o: &Excl) -> bool { self.whole == o.whole && (self.seq == o.seq || self.seq == self.whole || o.seq == o.whole) }
}
static EXCL: Mutex<alloc::vec::Vec<Excl>> = Mutex::new(alloc::vec::Vec::new());
/// Entries of `EXCL`, stored under its lock: the last close of a description looks here first.
static EXCL_LIVE: AtomicU32 = AtomicU32::new(0);

/// `(seq, whole)` of the node in slot `dev`.
fn excl_id(b: &[BDev; MAX_BDEV], dev: u16) -> Option<(u32, u32)> {
    let e = b.get(dev as usize).filter(|e| e.in_use)?;
    let whole = match e.backing { Backing::Part { parent, .. } => b[parent as usize].seq, _ => e.seq };
    Some((e.seq, whole))
}
/// Enter `x` unless one of the others that `against` names has the device: EBUSY; ENOMEM.
fn excl_add(x: Excl, against: impl Fn(&Excl) -> bool) -> Result<(), i32> {
    let mut t = EXCL.lock();
    if t.iter().any(|o| o.meets(&x) && against(o)) { return Err(-16); }
    t.try_reserve(1).map_err(|_| -12)?;
    t.push(x);
    EXCL_LIVE.store(t.len() as u32, Ordering::SeqCst);
    Ok(())
}
fn excl_drop(mut which: impl FnMut(&Excl) -> bool) {
    let mut t = EXCL.lock();
    if let Some(i) = t.iter().position(|x| which(x)) { t.swap_remove(i); }
    EXCL_LIVE.store(t.len() as u32, Ordering::SeqCst);
}

/// The description `ofd`, just made, is an open of `kind` with `flags`: for a block device with O_EXCL it gets the device to
/// itself, until its last reference goes. ENFILE without a description. No lock may be held.
pub(crate) fn excl_open(kind: &VnodeKind, flags: u32, ofd: u32) -> Result<(), i32> {
    let VnodeKind::BlockDev { dev, seq, .. } = *kind else { return Ok(()) };
    if flags & crate::O_EXCL == 0 || flags & crate::O_PATH != 0 || dev == LOOP_CONTROL { return Ok(()); }
    if ofd == 0 { return Err(-23); }
    let id = excl_id(&BDEVS.lock(), dev);
    let Some((_, whole)) = id.filter(|i| i.0 == seq) else { return Err(-6) }; // ENXIO
    // The hook first: with the description gone nobody else would take the entry out.
    crate::ofd::mark_watched(ofd);
    excl_add(Excl { ofd, seq, whole }, |_| true)?;
    // Then what is mounted: a mount enters itself above before it looks for exclusive opens, and is in the tables that are
    // asked here before it leaves. (After EBUSY the caller drops the description, and the entry with it.)
    if mounted(dev) { Err(-16) } else { Ok(()) }
}
/// Description `ofd` is gone.
pub(crate) fn excl_closed(ofd: u32) {
    if EXCL_LIVE.load(Ordering::SeqCst) != 0 { excl_drop(|x| x.ofd == ofd); }
}

/// Is a file system mounted on the device, on its whole disk, or on a partition of it?
fn mounted(dev: u16) -> bool {
    match resolve(dev) {
        Some((Root::Disk(i), base, size)) => ops().is_some_and(|o| (o.mounted_hits)(i as usize, base, size)),
        Some((Root::Loop(n), ..)) => {
            let parent = match BDEVS.lock()[dev as usize].backing { Backing::Part { parent, .. } => Some(parent), _ => None };
            match parent {
                Some(p) => [dev, p].iter().any(|&d| MOUNTED_DEV[d as usize].load(Ordering::SeqCst) != 0),
                None => MOUNTED[n as usize].load(Ordering::SeqCst) != 0,
            }
        }
        None => false,
    }
}

/// A mount of a device is being made: until it is dropped no O_EXCL open of it succeeds. The mount is in the table of its file
/// system by then, or failed. Its thread must not be removed meanwhile.
pub struct Mounting(Option<Excl>);
impl Drop for Mounting {
    fn drop(&mut self) {
        if let Some(m) = self.0 { excl_drop(|x| x.ofd == 0 && (x.seq, x.whole) == (m.seq, m.whole)); }
    }
}
/// The device node `name` is about to be mounted. EBUSY: somebody has it open with O_EXCL. A device without a node is free.
pub fn mount_begins(name: &[u8]) -> Result<Mounting, isize> {
    let id = { let b = synced(); find_name(&b, name).and_then(|d| excl_id(&b, d)) };
    let Some((seq, whole)) = id else { return Ok(Mounting(None)) };
    let x = Excl { ofd: 0, seq, whole };
    excl_add(x, |o| o.ofd != 0).map_err(|e| e as isize)?;
    Ok(Mounting(Some(x)))
}

/// The slot still holds the node an open found in it. Asked after the open is counted (`blk_open_count`): from then on
/// nothing removes the node or gives the slot away, because all that look at the count under this lock.
pub(crate) fn same_node(dev: u16, seq: u32) -> bool {
    dev == LOOP_CONTROL || BDEVS.lock().get(dev as usize).map_or(false, |e| e.in_use && e.seq == seq)
}

/// Put `e` into a free slot: not in use and no open file on it (a file still open on an unplugged
/// disk must fail, not reach a new device). Round robin, so a slot rests as
/// long as possible. `None` when the registry is full.
fn place(b: &mut [BDev; MAX_BDEV], mut e: BDev) -> Option<usize> {
    use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let from = NEXT.load(Ordering::Relaxed);
    let slot = (0..MAX_BDEV).map(|k| (from + k) % MAX_BDEV).find(|&i| slot_free(b, i))?;
    NEXT.store(slot + 1, Ordering::Relaxed);
    e.seq = SEQ.fetch_add(1, Ordering::Relaxed);
    b[slot] = e;
    Some(slot)
}

fn slot_free(b: &[BDev; MAX_BDEV], i: usize) -> bool { !b[i].in_use && crate::blk_open_count(i as u16) == 0 }

/// A backend entry has no node because no slot was free: tried again as soon as one is.
static UNPLACED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// `blk.rw=` can make an entry read-only after its node was made: which partitions the list names is known only once they
/// are registered, after their disk. Never the other way round: that is BLKROSET's.
fn refresh_ro(b: &mut [BDev; MAX_BDEV], o: &DiskOps) {
    for k in 0..(o.disk_slots)().min(MAX_BACKEND) {
        let Some(id) = (o.disk_at)(k) else { continue };
        let Some(d) = (o.describe)(id).filter(|d| d.ro && !d.gone) else { continue };
        let backing = match d.parent {
            None => Backing::Disk(id as u32),
            Some(p) => {
                let Some(ps) = b.iter().position(|e| e.in_use && e.backing == Backing::Disk(p as u32)) else { continue };
                Backing::Part { parent: ps as u16, pno: d.pno }
            }
        };
        if let Some(e) = b.iter_mut().find(|e| e.in_use && e.backing == backing) { e.ro = true; }
    }
}

/// Drop the nodes of disks the backend removed, and their partitions.
fn retire_removed(b: &mut [BDev; MAX_BDEV], o: &DiskOps) {
    let mut any = false;
    for i in 0..MAX_BDEV {
        if let (true, Backing::Disk(d)) = (b[i].in_use, b[i].backing) {
            if (o.describe)(d as usize).map_or(true, |x| x.gone) { b[i].in_use = false; any = true; }
        }
    }
    if !any { return; }
    for i in 0..MAX_BDEV {
        if let (true, Backing::Part { parent, .. }) = (b[i].in_use, b[i].backing) {
            if !b[parent as usize].in_use { b[i].in_use = false; }
        }
    }
}

/// Mirror the backend's table: drop what it lost, add what it gained (boot disks on the first call; a
/// USB disk and its partitions whenever it shows up). Runs with `BDEVS` held: `describe` is a
/// lock-and-copy in the driver registry, never I/O, and that registry never calls back into the VFS,
/// so this adds no cycle to the lock graph.
fn sync_disks(b: &mut [BDev; MAX_BDEV]) {
    use core::sync::atomic::Ordering;
    let Some(o) = ops() else { return };
    // Read before the walk: an entry added meanwhile is found by the next call at the latest.
    let gen = (o.registry_gen)();
    let news = gen != SEEN_GEN.load(Ordering::Acquire);
    if !news && !(UNPLACED.load(Ordering::Relaxed) && (0..MAX_BDEV).any(|i| slot_free(b, i))) { return; }
    if news { retire_removed(b, o); }
    let (mut added, mut left) = (false, false);
    let n = (o.disk_slots)().min(MAX_BACKEND);
    // Whole disks first: a partition's entry may sit in a lower slot than its disk's.
    for parts in [false, true] {
        for k in 0..n {
            let Some(id) = (o.disk_at)(k) else { continue };
            if MIRRORED[k].load(Ordering::Relaxed) == id as u32 + 1 { continue; }
            let Some(d) = (o.describe)(id).filter(|d| !d.gone && d.parent.is_some() == parts) else { continue };
            // No room: the entry stays unmarked and is tried again.
            if mirror(b, id, &d) { MIRRORED[k].store(id as u32 + 1, Ordering::Relaxed); added = true; } else { left = true; }
        }
    }
    UNPLACED.store(left, Ordering::Relaxed);
    if news { refresh_ro(b, o); } else if !added { return; }
    SEEN_GEN.store(gen, Ordering::Release);
    crate::devtmpfs::mark_dirty();
    crate::sysfs_ev::emit(crate::sysfs_ev::BLOCK);
}

/// Add the node of backend entry `id`. False when the registry is full.
fn mirror(b: &mut [BDev; MAX_BDEV], id: usize, d: &DiskInfo) -> bool {
    // 254 is what QEMU/Linux hands virtio-blk, 8 is SCSI/USB disks; 16
    // minors per disk leaves room for its partition nodes.
    let major = if d.nvme { 259 } else if d.scsi { 8 } else if d.mmc { 179 } else { 254 };
    let base_minor = d.ordinal as u32 * 16;
    let (backing, minor) = match d.parent {
        None => (Backing::Disk(id as u32), base_minor),
        Some(p) => {
            // Without its disk (registry full) the partition waits, too.
            let Some(ps) = b.iter().position(|e| e.in_use && e.backing == Backing::Disk(p as u32)) else { return false };
            let part = Backing::Part { parent: ps as u16, pno: d.pno };
            // A BLKPG/BLKRRPART node already made for this partition (the registry entry follows
            // it) is not mirrored twice.
            if b.iter().any(|e| e.in_use && e.backing == part) { return true; }
            (part, base_minor + d.pno)
        }
    };
    let entry = BDev {
        in_use: true, seq: 0, name: d.name, nlen: d.nlen, backing, start: d.start, size: d.bytes, lbs: d.lbs,
        major, minor, removable: d.removable, ro: d.ro, special: d.special, private: d.private, ident: d.ident,
        sys_parent: d.sys_parent, product: d.product,
    };
    let Some(slot) = place(b, entry) else { return false };
    if d.mmc && d.parent.is_none() {
        PENDING_SCAN[slot / 64].fetch_or(1 << (slot % 64), core::sync::atomic::Ordering::AcqRel);
        SCAN_WANTED.store(true, core::sync::atomic::Ordering::Release);
    }
    true
}

/// `BDEVS`, brought up to date with the backend first. Every path that
/// resolves or enumerates *names* goes through here, so a disk registered at
/// runtime appears in `/dev` and `/sys/class/block` on the next lookup.
fn synced() -> spin::MutexGuard<'static, [BDev; MAX_BDEV]> {
    use core::sync::atomic::Ordering;
    let b = synced_inner();
    if !SCAN_WANTED.load(Ordering::Acquire) { return b; }
    // First sight of an SD card: read its MBR into partition nodes, as Linux
    // does at probe. I/O cannot run under BDEVS (leaf lock), so drop it.
    drop(b);
    SCAN_WANTED.store(false, Ordering::Release);
    for (w, bits) in PENDING_SCAN.iter().enumerate() {
        let p = bits.swap(0, Ordering::AcqRel);
        for i in (0..64).filter(|i| p & (1 << i) != 0) { let _ = rrpart((w * 64 + i) as u16); }
    }
    synced_inner()
}

/// Whole disks (registry slot bits) whose partition table the VFS still has
/// to read (see `DiskInfo::mmc`).
static PENDING_SCAN: [core::sync::atomic::AtomicU64; MAX_BDEV / 64] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_BDEV / 64];
/// Some bit of `PENDING_SCAN` is set.
static SCAN_WANTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn synced_inner() -> spin::MutexGuard<'static, [BDev; MAX_BDEV]> {
    let mut b = BDEVS.lock();
    sync_disks(&mut b);
    b
}

// ── Lookup ───────────────────────────────────────────────────────────────────

fn find_name(b: &[BDev; MAX_BDEV], name: &[u8]) -> Option<u16> {
    b.iter().position(|e| e.in_use && e.name() == name).map(|i| i as u16)
}

/// Resolve an absolute `/dev/...` path to a registry slot (or `LOOP_CONTROL`).
pub fn lookup_dev_node(path: &[u8]) -> Option<u16> {
    if path == b"/dev/loop-control" { return Some(LOOP_CONTROL); }
    let name = path.strip_prefix(b"/dev/".as_slice())?;
    if let Some(link) = name.strip_prefix(b"disk/by-id/".as_slice()) {
        return find_by_id(&synced(), link);
    }
    if name.is_empty() || name.contains(&b'/') { return None; }
    find_name(&synced(), name)
}

/// Append `s` with every byte outside `[A-Za-z0-9._-]` turned into `_`
/// (udev's `ID_MODEL_ENC` flattening of "Amazon Elastic Block Store").
fn push_id(out: &mut alloc::vec::Vec<u8>, s: &[u8]) {
    for &c in s { out.push(if c.is_ascii_alphanumeric() || c == b'.' || c == b'-' { c } else { b'_' }); }
}

/// `nvme-<model>_<serial>[_<nsid>][-part<N>]` of `e` (namespace 1 carries no
/// suffix, as udev's 60-persistent-storage rules do).
fn by_id_link(e: &BDev) -> Option<alloc::vec::Vec<u8>> {
    let i = e.ident?;
    let mut v = alloc::vec::Vec::from(b"nvme-".as_slice());
    push_id(&mut v, &i.model[..i.mlen as usize]);
    v.push(b'_');
    push_id(&mut v, &i.serial[..i.slen as usize]);
    if i.nsid > 1 {
        v.push(b'_');
        let mut d = [0u8; 10];
        let mut n = i.nsid;
        let mut k = 0;
        while n > 0 { d[k] = b'0' + (n % 10) as u8; k += 1; n /= 10; }
        while k > 0 { k -= 1; v.push(d[k]); }
    }
    if let Backing::Part { pno, .. } = e.backing {
        v.extend_from_slice(b"-part");
        let mut d = [0u8; 10];
        let mut n = pno;
        let mut k = 0;
        while n > 0 { d[k] = b'0' + (n % 10) as u8; k += 1; n /= 10; }
        while k > 0 { k -= 1; v.push(d[k]); }
    }
    Some(v)
}

/// `/dev/disk/by-id/<link>` -> registry slot.
fn find_by_id(b: &[BDev; MAX_BDEV], link: &[u8]) -> Option<u16> {
    if !link.starts_with(b"nvme-") { return None; }
    b.iter().position(|e| e.in_use && !e.special && by_id_link(e).map_or(false, |l| l == link)).map(|i| i as u16)
}

/// `/dev/<name>` of the block device numbered `major:minor`, appended to `out`.
pub fn path_for_rdev(major: u32, minor: u32, out: &mut alloc::vec::Vec<u8>) -> bool {
    if (major, minor) == (10, 237) { out.extend_from_slice(b"/dev/loop-control"); return true; }
    let b = synced();
    match b.iter().find(|e| e.in_use && e.major == major && e.minor == minor) {
        Some(e) => { out.extend_from_slice(b"/dev/"); out.extend_from_slice(e.name()); true }
        None => false,
    }
}

/// Registry slot of the device numbered `major:minor` (`/dev/loop-control` is the char 10:237).
pub fn dev_for_rdev(major: u32, minor: u32) -> Option<u16> {
    if (major, minor) == (10, 237) { return Some(LOOP_CONTROL); }
    let b = synced();
    b.iter().position(|e| e.in_use && e.major == major && e.minor == minor).map(|i| i as u16)
}

/// Logical block size of the block device numbered `major:minor` (None if not registered).
pub fn lbs_of_rdev(major: u32, minor: u32) -> Option<u32> {
    let b = synced();
    b.iter().find(|e| e.in_use && e.major == major && e.minor == minor).map(|e| e.lbs)
}

/// The `idx`-th visible device's `(major, minor)`, in `/sys/class/block` order
/// (the entries of `/sys/dev/block`).
pub fn rdev_at(idx: usize) -> Option<(u32, u32)> {
    let b = synced();
    let e = b.iter().filter(|e| e.in_use && !e.special).nth(idx)?;
    Some((e.major, e.minor))
}

/// Name of the visible device numbered `major:minor`, copied to `out`.
pub fn name_of_rdev(major: u32, minor: u32, out: &mut [u8; NAME_MAX]) -> Option<usize> {
    let b = synced();
    let e = b.iter().find(|e| e.in_use && !e.special && e.major == major && e.minor == minor)?;
    let n = e.nlen as usize;
    out[..n].copy_from_slice(e.name());
    Some(n)
}

/// Registry slots (with names) of `roots` and of every partition whose parent is one of them,
/// one pass. BLKPG-created partitions live only here.
pub fn family_slots(roots: &[u16]) -> alloc::vec::Vec<(u16, alloc::string::String)> {
    let b = BDEVS.lock();
    let mut out = alloc::vec::Vec::new();
    for (i, e) in b.iter().enumerate() {
        if !e.in_use { continue; }
        let hit = roots.contains(&(i as u16))
            || matches!(e.backing, Backing::Part { parent, .. } if roots.contains(&(parent as u16)));
        if hit { out.push((i as u16, alloc::string::String::from_utf8_lossy(e.name()).into_owned())); }
    }
    out
}

/// Every visible block node as `(name, major, minor, private)` (devtmpfs population).
pub fn visible_nodes() -> alloc::vec::Vec<(alloc::vec::Vec<u8>, u32, u32, bool)> {
    let b = synced();
    b.iter().filter(|e| e.in_use && !e.special).map(|e| (e.name().to_vec(), e.major, e.minor, e.private)).collect()
}

/// Nodes devtmpfs creates: every registered device, including the hidden/special boot-FAT
/// `/dev/vdc` (hidden only from `/sys/class/block` and listings of the registry, not from `/dev`).
pub fn devtmpfs_nodes() -> alloc::vec::Vec<(alloc::vec::Vec<u8>, u32, u32, bool)> {
    let b = synced();
    b.iter().filter(|e| e.in_use).map(|e| (e.name().to_vec(), e.major, e.minor, e.private)).collect()
}

/// Bring the registry up to date with the backend.
pub fn settle() { drop(synced()); }

/// True when the disk backend has devices the registry has not seen yet (or lost some).
pub fn stale() -> bool {
    ops().map_or(false, |o| (o.registry_gen)() != SEEN_GEN.load(core::sync::atomic::Ordering::Acquire))
}

/// Name of the `idx`-th registry entry, for enumerating `/dev`.
pub fn dev_node_name(idx: usize, out: &mut [u8; NAME_MAX]) -> Option<usize> {
    let b = synced();
    let e = b.iter().filter(|e| e.in_use && !e.special).nth(idx)?;
    let n = e.nlen as usize;
    out[..n].copy_from_slice(e.name());
    Some(n)
}

/// Size in bytes of `dev` (0 for `/dev/loop-control` and unbound loops).
pub fn dev_size(dev: u16) -> u64 {
    if dev == LOOP_CONTROL || dev == NO_DEV { return 0; }
    let b = BDEVS.lock();
    b.get(dev as usize).filter(|e| e.in_use).map_or(0, |e| e.size)
}

/// `st_rdev` for the node, as a Linux `dev_t`.
pub fn dev_rdev(dev: u16) -> u64 {
    // /dev/loop-control is the misc device 10:237 on every Linux system, and
    // `fs::metadata` on it is part of the contract disks-rs exercises.
    if dev == LOOP_CONTROL { return makedev(10, 237); }
    let b = BDEVS.lock();
    b.get(dev as usize).filter(|e| e.in_use).map_or(0, |e| makedev(e.major, e.minor))
}

/// True when the node is a character device (`/dev/loop-control`); everything
/// else in the registry is a block device and must report `S_IFBLK`.
pub fn dev_is_char(dev: u16) -> bool { dev == LOOP_CONTROL }

/// `(mode bits, gid)` of the node: 0600 root:root for a private disk (the
/// whole SD card and its partitions: the card holds the boot firmware),
/// else 0660 root:disk.
pub fn dev_perm(dev: u16) -> (u16, u32) {
    if dev == LOOP_CONTROL || dev == NO_DEV { return (0o660, 6); }
    let b = BDEVS.lock();
    match b.get(dev as usize) {
        Some(e) if e.in_use && e.private => (0o600, 0),
        _ => (0o660, 6),
    }
}

/// A stable inode number for a block node, distinct from the pipe
/// (0x1000_0000), tmpfs (0x2000_0000) and pty ranges.
pub fn dev_ino(dev: u16) -> u64 { 0x4000_0000 + dev as u64 }

// ── Offset resolution ────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum Root {
    Disk(u32),
    Loop(u8),
}

/// Collapse a registry slot to its backing root plus the absolute byte range
/// it occupies there. Partitions are never nested, so this walks at most one
/// level.
fn resolve(dev: u16) -> Option<(Root, u64, u64)> {
    let b = BDEVS.lock();
    let d = dev as usize;
    if d >= MAX_BDEV || !b[d].in_use { return None; }
    match b[d].backing {
        Backing::Disk(i) => Some((Root::Disk(i), 0, b[d].size)),
        Backing::Loop(n) => Some((Root::Loop(n), 0, b[d].size)),
        Backing::Part { parent, .. } => {
            let p = parent as usize;
            if p >= MAX_BDEV || !b[p].in_use { return None; }
            let root = match b[p].backing {
                Backing::Disk(i) => Root::Disk(i),
                Backing::Loop(n) => Root::Loop(n),
                // A partition of a partition cannot be created (BLKPG only
                // ever names a whole device), so this is unreachable.
                Backing::Part { .. } => return None,
            };
            Some((root, b[d].start, b[d].size))
        }
    }
}

// ── Raw disk I/O (4096-byte blocks, with read-modify-write bouncing) ─────────

fn disk_read(idx: usize, off: u64, buf: &mut [u8]) -> bool {
    let o = match ops() { Some(o) => o, None => return false };
    let mut done = 0usize;
    while done < buf.len() {
        let abs = off + done as u64;
        let blk = abs / DISK_BLOCK as u64;
        let within = (abs % DISK_BLOCK as u64) as usize;
        let left = buf.len() - done;
        if within == 0 && left >= DISK_BLOCK {
            let nblk = left / DISK_BLOCK;
            if !(o.read_blocks)(idx, blk, &mut buf[done..done + nblk * DISK_BLOCK]) {
                return false;
            }
            done += nblk * DISK_BLOCK;
        } else {
            // Unaligned head or short tail: bounce one block through the heap.
            // Never a stack array — a 4 KiB frame in a VFS call chain is how
            // this kernel overflows its guard-page-less stack.
            let mut tmp = alloc::vec![0u8; DISK_BLOCK];
            if !(o.read_blocks)(idx, blk, &mut tmp) { return false; }
            let n = (DISK_BLOCK - within).min(left);
            buf[done..done + n].copy_from_slice(&tmp[within..within + n]);
            done += n;
        }
    }
    true
}

fn disk_write(idx: usize, off: u64, buf: &[u8]) -> bool {
    let o = match ops() { Some(o) => o, None => return false };
    if buf.is_empty() { return true; }
    let bs = DISK_BLOCK as u64;
    let head = (off % bs) as usize;
    let end = off + buf.len() as u64;
    let tail_pad = ((bs - end % bs) % bs) as usize;
    let first = off / bs;
    if head == 0 && tail_pad == 0 {
        // Aligned: one multi-block write (a per-block loop cost one
        // virtio-blk round trip, with its IRQ park, per 4 KiB).
        return (o.write_blocks)(idx, first, buf);
    }
    // Unaligned head and/or tail: read-modify-write only the partial first and
    // last blocks, then write the whole span in ONE multi-block request (the
    // head and tail used to bounce one block at a time: a read and a write
    // each, on top of the body run).
    let span = head + buf.len() + tail_pad;
    let nblk = span / DISK_BLOCK;
    let last = nblk - 1;
    let mut v = alloc::vec::Vec::new();
    if v.try_reserve_exact(span).is_err() {
        // No block for the whole span: the partial blocks go through one page each, the whole ones between them straight.
        let cut = if head != 0 { (DISK_BLOCK - head).min(buf.len()) } else { (buf.len() / DISK_BLOCK) * DISK_BLOCK };
        if cut == buf.len() || cut == 0 {
            // One partial block.
            let mut b = alloc::vec![0u8; DISK_BLOCK];
            if !(o.read_blocks)(idx, first, &mut b) { return false; }
            b[head..head + buf.len()].copy_from_slice(buf);
            return (o.write_blocks)(idx, first, &b);
        }
        return disk_write(idx, off, &buf[..cut]) && disk_write(idx, off + cut as u64, &buf[cut..]);
    }
    v.resize(span, 0);
    if head != 0 && !(o.read_blocks)(idx, first, &mut v[..DISK_BLOCK]) { return false; }
    if tail_pad != 0 && !(head != 0 && last == 0)
        && !(o.read_blocks)(idx, first + last as u64, &mut v[last * DISK_BLOCK..]) { return false; }
    v[head..head + buf.len()].copy_from_slice(buf);
    (o.write_blocks)(idx, first, &v)
}

// ── Backing-file I/O (loop devices) ─────────────────────────────────────────

/// Read `buf.len()` bytes at `off` from a loop device's backing file. Holes
/// (a short read from a sparse file, or EOF) read back as zeros, which is
/// what a block device must do.
fn backing_read(kind: VnodeKind, off: u64, buf: &mut [u8]) -> bool {
    match kind {
        VnodeKind::MountedFile { port, file_id } => {
            // Positional: requests on one loop device run at the same time, all on this one open file.
            let mut done = 0usize;
            while done < buf.len() {
                match fscore::fast::pread(port, file_id as u64, unsafe { buf.as_mut_ptr().add(done) }, buf.len() - done,
                                          off + done as u64, sched::current_pid()) {
                    Some(0) => break, // hole / EOF: the zeros already in `buf`
                    Some(n) if n > 0 => done += n as usize,
                    _ => return false,
                }
            }
            true
        }
        VnodeKind::TmpFile { idx, .. } => {
            let tmp = TMP_FILES.lock();
            let idx = tmp_owner(&tmp[..], idx);
            if !tmp[idx].in_use() { return false; }
            // Holes and the tail past EOF stay as the zeros already in `buf`.
            let _ = tmp_read_kernel(&tmp, idx, off as usize, buf);
            true
        }
        _ => false,
    }
}

/// Err(-12): a file of the built-in tmpfs found no memory, the same write can be made again. Err(-5): anything else.
fn backing_write(kind: VnodeKind, off: u64, buf: &[u8]) -> Result<(), i64> {
    match kind {
        VnodeKind::MountedFile { port, file_id } => {
            let mut done = 0usize;
            while done < buf.len() {
                let (p, left, at) = (unsafe { buf.as_ptr().add(done) }, buf.len() - done, off + done as u64);
                // None: the mount takes this write only as a message (`serve.fastw=0`, an owner-gated mount), positional too.
                let n = fscore::fast::pwrite(port, file_id as u64, p, left, at, false, sched::current_pid())
                    .unwrap_or_else(|| reply_val(&mount_write_msg(port, file_id, p as usize, left, false, Some(at))) as isize);
                if n <= 0 { return Err(-5); }
                done += n as usize;
            }
            Ok(())
        }
        VnodeKind::TmpFile { idx, writable: true, .. } => {
            let mut tmp = TMP_FILES.lock();
            let idx = tmp_owner(&tmp[..], idx);
            if !tmp[idx].in_use() || memfd_seals_of(idx) & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 { return Err(-5); }
            tmp_write_kernel(&mut tmp, idx, off as usize, buf).map_err(|e| if e == -12 { e } else { -5 })
        }
        _ => Err(-5),
    }
}

/// Run `io(file, offset in the file)` for `len` bytes at `off` of the part of loop device `n` that starts at byte `base`
/// (`dev`: the node the request came through), the binding held meanwhile. `bind` names the binding the call began with
/// (0: this is its first request): the rest of a long read or write never goes to a file bound since. 0, a negative errno, or
/// `CHANGED` when the device shows another part of its file by now and the range is not in it.
fn loop_rq(n: u8, dev: u16, base: u64, off: u64, len: usize, bind: &mut u64, io: impl FnOnce(VnodeKind, u64) -> Result<(), i64>) -> isize {
    let g = LOOP_FILES[n as usize].read();
    let Some(f) = g.as_ref() else { return -6 }; // ENXIO: unbound
    if *bind == 0 { *bind = f.gen; }
    if *bind != f.gen { return -6; }
    // The node and the size were looked up before the lock.
    if !matches!(resolve(dev), Some((Root::Loop(l), b, _)) if l == n && b == base) { return CHANGED; }
    let end = base.checked_add(off).and_then(|p| p.checked_add(len as u64));
    if end.map_or(true, |e| e > f.size) { return CHANGED; }
    match io(f.kind, f.offset + base + off) { Ok(()) => 0, Err(e) => e as isize }
}
/// `Ok` or EIO for [`loop_rq`].
fn eio(ok: bool) -> Result<(), i64> { if ok { Ok(()) } else { Err(-5) } }
/// Write `buf` at `off` as [`loop_rq`] does. Without memory it waits for the OOM killer, the binding not held: an I/O error
/// would damage the filesystem on the loop device. The binding may change meanwhile, so it is asked again each time.
fn loop_put_bytes(n: u8, dev: u16, base: u64, off: u64, bind: &mut u64, buf: &[u8]) -> isize {
    let mut w = fscore::kstore::OomWait::new();
    loop {
        match loop_rq(n, dev, base, off, buf.len(), bind, |k, at| backing_write(k, at, buf)) {
            -12 if w.again() => {}
            -12 => return -5,
            r => return r,
        }
    }
}

/// The binding loop `n` has now (0: none), for `loop_rq`.
fn loop_gen(n: u8) -> u64 { LOOPS.lock()[n as usize].gen }

// ── Mounted loop devices (kernel/src/loopdisk.rs) ───────────────────────────

/// A bound loop device, or a partition of one, that a mount uses. It counts like an open descriptor of the node: LOOP_CLR_FD
/// then waits for the last close, LOOP_CTL_REMOVE and a new partition table are EBUSY.
#[derive(Clone, Copy)]
pub struct LoopRef { dev: u16, seq: u32, n: u8, bind: u64, start: u64, pub size: u64, pub lbs: u32, pub ro: bool }

impl LoopRef {
    /// The same node with the same file: size and block size may have changed in between (LOOP_SET_CAPACITY).
    pub fn same_device(&self, o: &LoopRef) -> bool { (self.dev, self.seq, self.bind, self.start) == (o.dev, o.seq, o.bind, o.start) }
}

/// Take the loop device node `name` for a mount. None: no loop device; EINVAL: no file is bound to it, or an empty one.
pub fn loop_take(name: &[u8]) -> Option<Result<LoopRef, isize>> {
    let b = synced();
    let dev = find_name(&b, name)?;
    let e = &b[dev as usize];
    let n = match e.backing {
        Backing::Loop(n) => n,
        Backing::Part { parent, .. } => match b[parent as usize].backing { Backing::Loop(n) => n, _ => return None },
        Backing::Disk(_) => return None,
    };
    let mut r = LoopRef { dev, seq: e.seq, n, bind: 0, start: e.start, size: e.size, lbs: e.lbs, ro: e.ro };
    // Counted under BDEVS, like an open: from here on the node stays. Should the file go in this moment all the same, `bind`
    // makes every request fail.
    crate::tmp_fdref_inc(&VnodeKind::BlockDev { dev, seq: e.seq, pos: 0 });
    drop(b);
    MOUNTED[n as usize].fetch_add(1, Ordering::SeqCst);
    MOUNTED_DEV[dev as usize].fetch_add(1, Ordering::SeqCst);
    let l = LOOPS.lock()[n as usize];
    if !l.bound || r.size < r.lbs as u64 { loop_put(r); return Some(Err(-22)); }
    r.bind = l.gen;
    Some(Ok(r))
}
/// Would a mount of the loop device node `name` find a read-only device? None: it is no loop device with a file.
pub fn loop_read_only(name: &[u8]) -> Option<bool> {
    let b = synced();
    let e = &b[find_name(&b, name)? as usize];
    let n = match e.backing {
        Backing::Loop(n) => n,
        Backing::Part { parent, .. } => match b[parent as usize].backing { Backing::Loop(n) => n, _ => return None },
        Backing::Disk(_) => return None,
    };
    LOOPS.lock()[n as usize].bound.then_some(e.ro)
}
/// How many [`LoopRef`]s there are of each loop device.
static MOUNTED: [AtomicU32; MAX_LOOPS] = [const { AtomicU32::new(0) }; MAX_LOOPS];
/// The same by registry slot: of the device itself or of one partition.
static MOUNTED_DEV: [AtomicU32; MAX_BDEV] = [const { AtomicU32::new(0) }; MAX_BDEV];
/// The binding under which an f2fs volume was mounted from the device (`loop_f2fs_ok`).
static F2FS_ON: [AtomicU64; MAX_LOOPS] = [const { AtomicU64::new(0) }; MAX_LOOPS];
/// A new file for a mounted device against a new f2fs mount: one of them sees the other.
static CHAIN: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

/// The mount is done with it. Sleeps: a device marked for that is released here.
pub fn loop_put(r: LoopRef) {
    MOUNTED[r.n as usize].fetch_sub(1, Ordering::SeqCst);
    MOUNTED_DEV[r.dev as usize].fetch_sub(1, Ordering::SeqCst);
    crate::tmp_fdref_dec(&VnodeKind::BlockDev { dev: r.dev, seq: r.seq, pos: 0 });
    closed();
}

/// Read into a kernel buffer; what the file does not have is zeros.
pub fn loop_read(r: &LoopRef, off: u64, buf: &mut [u8]) -> bool {
    buf.fill(0);
    loop_rq(r.n, r.dev, r.start, off, buf.len(), &mut { r.bind }, |k, at| eio(backing_read(k, at, buf))) == 0
}
pub fn loop_write(r: &LoopRef, off: u64, buf: &[u8]) -> bool {
    loop_put_bytes(r.n, r.dev, r.start, off, &mut { r.bind }, buf) == 0
}
pub fn loop_flush(r: &LoopRef) -> bool { flush_dev(r.dev, r.bind) == 0 }

/// Go down from the open file `kind`: `f(file system, loop device it is on)` for each file system, until it says true. False:
/// it never did, and the last one is on a disk or in memory. None: where one of them is cannot be told (a mount that has been
/// taken out of the tree).
fn below(mut kind: VnodeKind, f: &mut dyn FnMut(&fscore::serve::Serve, Option<u8>) -> bool) -> Option<bool> {
    for _ in 0..=MAX_LOOPS {
        let VnodeKind::MountedFile { port, .. } = kind else { return Some(false) }; // the built-in tmpfs
        let sv = fscore::serve::get(port)?;
        let dev = crate::mounts().find(|e| e.port == port).map(|e| e.device);
        let on = dev.and_then(|d| d.strip_prefix("/dev/")).and_then(|name| {
            let b = BDEVS.lock();
            let mut e = b[find_name(&b, name.as_bytes())? as usize];
            if let Backing::Part { parent, .. } = e.backing { e = b[parent as usize]; }
            if let Backing::Loop(n) = e.backing { Some(n) } else { None }
        });
        if f(&sv, on) { return Some(true); }
        let Some(n) = on else {
            return if dev.is_some() || sv.info.wpolicy == fscore::WritePolicy::Memory { Some(false) } else { None };
        };
        kind = match LOOP_FILES[n as usize].read().as_ref() { Some(l) => l.kind, None => return Some(false) };
    }
    None
}

/// File systems whose files are somewhere else than on a device of their own.
fn elsewhere(sv: &fscore::serve::Serve) -> bool { sv.info.name == "overlay" || sv.info.features.has(fscore::FsFeatures::REMOTE) }
fn f2fs_free(kind: VnodeKind) -> bool { below(kind, &mut |sv, _| sv.info.name == "f2fs" || elsewhere(sv)) == Some(false) }

/// May the mounted loop device `n` have the file `kind` from now on? Under `CHAIN`. 0 or a negative errno.
fn new_file_ok(n: u8, kind: VnodeKind) -> isize {
    // A file on a volume that is mounted from this very device would be read through itself.
    if below(kind, &mut |sv, on| on == Some(n) || elsewhere(sv)) != Some(false) { return -22; }
    let l = LOOPS.lock();
    let f2fs = F2FS_ON.iter().zip(l.iter()).any(|(g, l)| l.bound && g.load(Ordering::SeqCst) == l.gen);
    drop(l);
    if f2fs && !f2fs_free(kind) { -95 } else { 0 }
}

/// Can the f2fs server mount the volume on `r`? It has one lock for all volumes and holds it while it mounts, unmounts and shuts
/// down, so no request of the device may end in f2fs again: not directly, and not through a file system that has its files elsewhere.
pub fn loop_f2fs_ok(r: &LoopRef) -> bool {
    let _g = CHAIN.lock();
    let Some(kind) = LOOP_FILES[r.n as usize].read().as_ref().map(|l| l.kind) else { return false };
    let ok = f2fs_free(kind);
    if ok { F2FS_ON[r.n as usize].store(r.bind, Ordering::SeqCst); }
    ok
}

// ── Public byte I/O ──────────────────────────────────────────────────────────

/// Largest single transfer we will bounce through the heap, matching the
/// virtio driver's own 256 KiB DMA window so one call never asks the buddy
/// allocator for a bigger contiguous run than the device path already uses.
/// A larger request is a short read/write, which `read_exact`/`write_all`
/// loop over — the same thing a real block device does.
const MAX_XFER: usize = 256 * 1024;

/// `loop_rq`: the loop device got another geometry after the request was checked; nothing was transferred.
const CHANGED: isize = isize::MIN;

/// Do a chunk again, all checks included, as often as the device changes under it. A killed task stops.
fn settled(mut chunk: impl FnMut() -> isize) -> isize {
    loop {
        let r = chunk();
        if r != CHANGED { return r; }
        if sched::signal::fatal_signal_pending() { return -4; } // EINTR
    }
}

/// `read(2)` on a block node: loops `MAX_XFER` chunks until `len` is satisfied,
/// the device ends, or an error (bytes so far win over the error).
pub fn read_at(dev: u16, off: u64, buf_ptr: usize, len: usize) -> isize {
    let (mut done, mut bind) = (0usize, 0u64);
    while done < len {
        let r = settled(|| read_chunk(dev, off + done as u64, buf_ptr + done, len - done, &mut bind));
        if r < 0 { return if done > 0 { done as isize } else { r }; }
        if r == 0 { break; }
        done += r as usize;
    }
    done as isize
}

/// `write(2)` on a block node, chunked like `read_at`.
/// The bytes written or a negative errno, and with `dsync` the result of making them durable (0 or a negative errno).
pub fn write_at(dev: u16, off: u64, buf_ptr: usize, len: usize, dsync: bool) -> (isize, isize) {
    let (mut done, mut bind) = (0usize, 0u64);
    while done < len {
        let r = settled(|| write_chunk(dev, off + done as u64, buf_ptr + done, len - done, &mut bind));
        if r < 0 { if done == 0 { return (r, 0); } break; }
        if r == 0 { break; }
        done += r as usize;
    }
    (done as isize, if dsync && done > 0 { flush_dev(dev, bind) } else { 0 })
}

/// Smallest request that pins the caller's pages and DMAs straight into them; below this the
/// bounce copy is cheaper than the pin.
const ZC_MIN: usize = 32 * 1024;
/// Largest zero-copy request in one call (the driver splits it by MDTS).
const ZC_MAX: usize = 512 * 1024;
/// Pin buffer: physical addresses of up to `ZC_MAX / 4096` pages.
const ZC_PAGES: usize = ZC_MAX / DISK_BLOCK;

/// A request that may go zero-copy: a raw disk, page-aligned buffer and device offset, big enough.
fn zc_candidate(root: Root, abs: u64, buf_ptr: usize, len: usize) -> bool {
    matches!(root, Root::Disk(_)) && len >= ZC_MIN && buf_ptr & (DISK_BLOCK - 1) == 0 && abs & (DISK_BLOCK as u64 - 1) == 0
}

/// Try to move `n` bytes (a multiple of 4096, at least `ZC_MIN`) at absolute disk offset `abs`
/// straight between the device and the caller's pages at `buf_ptr`. `Some(result)` is final
/// (bytes moved, or a negative errno); `None` means nothing happened and the bounce path runs.
fn zc_xfer(idx: u32, write: bool, abs: u64, buf_ptr: usize, n: usize) -> Option<isize> {
    if n < ZC_MIN || buf_ptr & (DISK_BLOCK - 1) != 0 || abs & (DISK_BLOCK as u64 - 1) != 0 { return None; }
    let o = ops()?;
    let np = n.min(ZC_MAX) / DISK_BLOCK;
    let mut pages = [0u64; ZC_PAGES];
    // A device writes into the pages for a read(2); it only reads them for a write(2).
    if !sched::pin_user_pages(buf_ptr, !write, &mut pages[..np]) { return None; }
    reap_hung(o);
    match (o.rw_pages)(idx as usize, write, abs / DISK_BLOCK as u64, &pages[..np]) {
        ZcRes::Done => { sched::unpin_user_pages(&pages[..np]); Some((np * DISK_BLOCK) as isize) }
        // Refused, or completed with an error status: the device is done with the pages.
        ZcRes::Failed => { sched::unpin_user_pages(&pages[..np]); Some(-5) }
        // Timed out with no completion: the controller may still be writing into them. Keep
        // the pins until a controller reset confirms it stopped (`reap_hung`).
        ZcRes::Hung(epoch) => { park_hung_pins(idx as usize, epoch, &pages[..np]); Some(-5) }
        ZcRes::NoZc => { sched::unpin_user_pages(&pages[..np]); None }
    }
}

/// Outcome of `DiskOps::rw_pages`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ZcRes {
    /// Transferred.
    Done,
    /// Not supported here; nothing was submitted, the caller bounces.
    NoZc,
    /// Refused or failed with a completion status: the caller unpins at once.
    Failed,
    /// Timed out with no completion: pages stay pinned until `dma_epoch` exceeds the carried value.
    Hung(u64),
}

struct HungPins { idx: u32, epoch: u64, pages: Vec<u64> }
static HUNG: spin::Mutex<Vec<HungPins>> = spin::Mutex::new(Vec::new());

/// Unpin the pages of timed-out requests whose controller has since been reset with CC.EN = 0
/// confirmed.
fn reap_hung(o: &DiskOps) {
    let mut h = HUNG.lock();
    if h.is_empty() { return; }
    let mut i = 0;
    while i < h.len() {
        if (o.dma_epoch)(h[i].idx as usize) > h[i].epoch {
            let e = h.swap_remove(i);
            sched::unpin_user_pages(&e.pages);
        } else { i += 1; }
    }
}

/// Keep `pages` pinned for a timed-out zero-copy request on registry device `idx` until the
/// controller has been stopped past `epoch` (used by the f2fs O_DIRECT read path).
pub fn park_hung_pins(idx: usize, epoch: u64, pages: &[u64]) {
    if let Some(o) = ops() { reap_hung(o); }
    let mut v = Vec::new();
    // No memory to remember them: they stay pinned for good, which is safe.
    if v.try_reserve_exact(pages.len()).is_err() { return; }
    v.extend_from_slice(pages);
    let mut h = HUNG.lock();
    if h.try_reserve(1).is_ok() { h.push(HungPins { idx: idx as u32, epoch, pages: v }); }
}

/// Pages still pinned for timed-out zero-copy requests (diagnostics).
pub fn hung_pages() -> usize { HUNG.lock().iter().map(|e| e.pages.len()).sum() }

/// `want` bytes for a transfer, or half of it and so on down to one page when memory is fragmented or short (the caller then
/// moves less and comes back). None: not even that (ENOMEM). Contents unspecified.
fn bounce(want: usize) -> Option<alloc::vec::Vec<u8>> {
    let mut n = want;
    loop {
        let mut v = alloc::vec::Vec::<u8>::new();
        if v.try_reserve_exact(n).is_ok() {
            // SAFETY: u8 has no invalid bit patterns; the callers fill the buffer before anything reads it.
            unsafe { v.set_len(n); }
            return Some(v);
        }
        if n <= DISK_BLOCK { return None; }
        n = (n / 2).next_multiple_of(DISK_BLOCK);
    }
}

/// One chunk of `read_at`: copy `len` bytes at `off` into the caller's
/// buffer. `buf_ptr` is a user pointer and is touched with **no lock held**,
/// so a demand-paging fault there resolves normally.
fn read_chunk(dev: u16, off: u64, buf_ptr: usize, len: usize, bind: &mut u64) -> isize {
    let (root, base, size) = match resolve(dev) { Some(r) => r, None => return -6 }; // ENXIO
    if off >= size { return 0; }
    let zc = zc_candidate(root, base + off, buf_ptr, len);
    let n = len.min((size - off) as usize).min(if zc { ZC_MAX } else { MAX_XFER });
    if n == 0 { return 0; }
    if let (true, Root::Disk(i)) = (zc, root) {
        if let Some(r) = zc_xfer(i, false, base + off, buf_ptr, n & !(DISK_BLOCK - 1)) { return r; }
    }
    let Some(mut v) = bounce(n.min(MAX_XFER)) else { return -12 };
    let n = v.len();
    // A device overwrites every byte (or the call fails): no zeroing pass.
    if !matches!(root, Root::Disk(_)) { v.fill(0); }
    let ok = match root {
        Root::Disk(i) => disk_read(i as usize, base + off, &mut v),
        Root::Loop(l) => match loop_rq(l, dev, base, off, n, bind, |k, at| eio(backing_read(k, at, &mut v))) { 0 => true, e => return e },
    };
    if !ok { return -5; } // EIO
    if unsafe { sched::uaccess::copy_raw(buf_ptr as *mut u8, v.as_ptr(), n) } != 0 { return -14; }
    n as isize
}

/// True when `dev` sits on a read-only disk (partitions inherit it).
pub fn dev_read_only(dev: u16) -> bool {
    if dev == LOOP_CONTROL || dev == NO_DEV { return false; }
    let b = BDEVS.lock();
    b.get(dev as usize).map_or(false, |e| e.in_use && e.ro)
}

/// Raw block-node writes refused (EROFS read-only/outside window, EBUSY mounted root).
static WR_REFUSED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// `/proc/leandros_sd` per-node write policy for the SD card (`mmcblk0*`) plus
/// the refused-write counter of the raw block-node path.
pub fn sd_policy_text() -> alloc::string::String {
    use alloc::string::String;
    use core::fmt::Write;
    let mut out = String::new();
    let b = BDEVS.lock();
    for e in b.iter().filter(|e| e.in_use && e.nlen >= 7 && &e.name[..7] == b"mmcblk0") {
        let name = core::str::from_utf8(&e.name[..e.nlen as usize]).unwrap_or("?");
        let disk = match e.backing { Backing::Disk(i) => Some((i, e.start)), Backing::Part { parent, .. } => match b[parent as usize].backing { Backing::Disk(i) => Some((i, e.start)), _ => None }, _ => None };
        let busy = disk.map_or(false, |(i, st)| ops().map_or(false, |o| (o.busy_hits)(i as usize, st, e.size as usize)));
        // Every policy that applies, '+'-joined: a read-only node that overlaps
        // the mounted root is EROFS outside the root range and EBUSY inside it.
        let pol = match (e.ro, busy) {
            (true, true) => "read-only(window-only)+ebusy-root-range",
            (true, false) => "read-only(window-only)",
            (false, true) => "ebusy-mounted-root",
            (false, false) => "writable",
        };
        let _ = writeln!(out, "node={} start={} bytes={} write={}", name, e.start, e.size, pol);
    }
    let _ = writeln!(out, "node_writes_refused={}", WR_REFUSED.load(core::sync::atomic::Ordering::Relaxed));
    out
}

/// `write(2)` on a block node. Writes past the end of the device are refused
/// with ENOSPC rather than silently truncated; a read-only disk (NVMe without
/// `nvme.rw=1`) answers EROFS.
/// A live BLKWRWIN window on this disk is the only way to write it when it is read-only, and confines writes to its
/// ranges when it is not.
fn write_refused(dev: u16, root: Root, abs: u64, n: u64) -> bool {
    // A partition registered since the last look can have made this node read-only (`refresh_ro`).
    if ops().map_or(false, |o| (o.registry_gen)() != SEEN_GEN.load(core::sync::atomic::Ordering::Acquire)) { drop(synced_inner()); }
    match root {
        Root::Disk(i) => match window_check(i, abs, n) {
            WinCheck::Inside => false,
            WinCheck::Outside => true,
            WinCheck::None => dev_read_only(dev),
        },
        _ => dev_read_only(dev),
    }
}

/// BLKDISCARD: `arg` points to `u64 { start, length }` in bytes. The same bytes are off limits as for a write, and those of
/// every mounted filesystem (EBUSY). On Linux only a program that opens the device with O_EXCL, as blkdiscard(8) does, is kept from those.
fn discard(dev: u16, arg: usize) -> isize {
    let Some([off, len]) = sched::uaccess::read_user::<[u64; 2]>(arg) else { return -14 };
    let (root, base, size) = match resolve(dev) { Some(r) => r, None => return -6 };
    let lbs = { let b = BDEVS.lock(); b[dev as usize].lbs as u64 };
    if lbs == 0 || off % lbs != 0 || len % lbs != 0 || len == 0 { return -22; }
    if off.checked_add(len).map_or(true, |end| end > size) { return -22; }
    // Before the check: that is for the file bound now.
    let mut bind = 0;
    if let Root::Loop(n) = root {
        bind = loop_gen(n);
        if bind == 0 { return -6; } // 0 would mean any binding to `loop_rq`
    }
    if write_refused(dev, root, base + off, len) { return -1; }
    match (root, ops()) {
        (Root::Disk(i), Some(o)) => {
            let refused = |at: u64, n: u64| -> isize {
                if !matches!(resolve(dev), Some((Root::Disk(j), b, s)) if j == i && b == base && s == size) { return -6; }
                if write_refused(dev, root, at, n) { return -1; }
                if (o.busy_hits)(i as usize, at, n as usize) || (o.mounted_hits)(i as usize, at, n) { return -16; }
                0
            };
            match refused(base + off, len) { 0 => {} e => return e }
            let why = core::cell::Cell::new(0);
            let r = (o.discard)(i as usize, base + off, len, &|at, n| { why.set(refused(at, n)); why.get() == 0 });
            if why.get() != 0 { why.get() } else { r }
        }
        // As Linux: a hole in the backing file.
        (Root::Loop(n), _) => {
            let mut r = 0;
            match loop_rq(n, dev, base, off, len as usize, &mut bind, |k, at| { r = super::backing_punch(k, at, len) as isize; Ok(()) }) {
                0 => r,
                CHANGED => -5,
                e => e,
            }
        }
        _ => -95,
    }
}

fn write_chunk(dev: u16, off: u64, buf_ptr: usize, len: usize, bind: &mut u64) -> isize {
    let (root, base, size) = match resolve(dev) { Some(r) => r, None => return -6 };
    // Before the read-only check and the copy, which may take long: both are for the file bound now.
    if let (0, Root::Loop(l)) = (*bind, root) {
        *bind = loop_gen(l);
        if *bind == 0 { return -6; } // 0 would mean any binding to `loop_rq`
    }
    if off >= size { return if dev_read_only(dev) { WR_REFUSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed); -30 } else { -28 }; } // EROFS / ENOSPC
    let zc = zc_candidate(root, base + off, buf_ptr, len);
    let n = len.min((size - off) as usize).min(if zc { ZC_MAX } else { MAX_XFER });
    // Bytes a mounted filesystem owns are never written through a raw node.
    if let (Root::Disk(i), Some(o)) = (root, ops()) {
        if n > 0 && (o.busy_hits)(i as usize, base + off, n) {
            WR_REFUSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return -16; // EBUSY
        }
    }
    if write_refused(dev, root, base + off, n as u64) {
        WR_REFUSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return -30; // EROFS
    }
    if n == 0 { return 0; }
    if let (true, Root::Disk(i)) = (zc, root) {
        if let Some(r) = zc_xfer(i, true, base + off, buf_ptr, n & !(DISK_BLOCK - 1)) { return r; }
    }
    let Some(mut v) = bounce(n.min(MAX_XFER)) else { return -12 };
    let n = v.len();
    if unsafe { sched::uaccess::copy_raw(v.as_mut_ptr(), buf_ptr as *const u8, n) } != 0 { return -14; }
    let ok = match root {
        Root::Disk(i) => disk_write(i as usize, base + off, &v),
        Root::Loop(l) => match loop_put_bytes(l, dev, base, off, bind, &v) { 0 => true, e => return e },
    };
    if !ok { return -5; }
    n as isize
}

// ── BLKWRWIN: install-time write windows ────────────────────────────────────

/// `BLKWRWIN` = `_IOW(0x12, 0xF0, struct blkwrwin)` (264 bytes). Root only, on
/// an open whole-disk node. Ranges are in 512-byte units whatever the logical
/// block size. While the open file description that set it is alive, writes
/// through any node of that disk succeed only inside the ranges (and do
/// succeed there even on a read-only disk); everything else is EROFS.
/// A second BLKWRWIN on the same description replaces the window; count 0
/// closes it. The window dies with the description.
const BLKWRWIN: usize = 0x4108_12F0;
const WRWIN_MAX_RANGES: usize = 16;
const WRWIN_SLOTS: usize = 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct WrWinRange { start: u64, len: u64 }

#[repr(C)]
#[derive(Clone, Copy)]
struct WrWin { count: u32, flags: u32, r: [WrWinRange; WRWIN_MAX_RANGES] }

#[derive(Clone, Copy)]
struct WinSlot { used: bool, disk: u32, ofd: u32, n: u8, r: [(u64, u64); WRWIN_MAX_RANGES] }

static WINDOWS: Mutex<[WinSlot; WRWIN_SLOTS]> =
    Mutex::new([WinSlot { used: false, disk: 0, ofd: 0, n: 0, r: [(0, 0); WRWIN_MAX_RANGES] }; WRWIN_SLOTS]);

/// Windows in use, so that the close of another file does not look.
static WINDOWS_LIVE: AtomicU32 = AtomicU32::new(0);

/// Description `ofd` is gone: so is its window.
pub(crate) fn window_closed(ofd: u32) {
    if WINDOWS_LIVE.load(Ordering::Acquire) == 0 { return; }
    let mut w = WINDOWS.lock();
    for s in w.iter_mut().filter(|s| s.used && s.ofd == ofd) { win_drop(s); }
}

fn win_drop(s: &mut WinSlot) {
    s.used = false;
    WINDOWS_LIVE.fetch_sub(1, Ordering::Release);
    super::dbg_str("[BLK] write window closed (disk "); super::dbg_dec(s.disk as usize); super::dbg_str(")\n");
}

enum WinCheck { None, Inside, Outside }

/// Windows of disk `i` whose description is still open. Stale slots are
/// dropped here (and logged), which is the "closed" half of the window life.
fn window_check(i: u32, abs: u64, n: u64) -> WinCheck {
    let mut w = WINDOWS.lock();
    let mut any = false;
    let mut inside = false;
    for s in w.iter_mut().filter(|s| s.used && s.disk == i) {
        if !super::ofd::live(s.ofd) {
            win_drop(s);
            continue;
        }
        any = true;
        if s.r[..s.n as usize].iter().any(|&(a, l)| abs >= a && abs + n <= a + l) { inside = true; }
    }
    if !any { WinCheck::None } else if inside { WinCheck::Inside } else { WinCheck::Outside }
}

/// True while any BLKWRWIN window is live on the whole disk behind `backing`
/// (a partition's `parent` is a BDEVS index, resolved to its disk here).
/// Must not be called with BDEVS held.
fn window_live_on(backing: Backing) -> bool {
    let disk = match backing {
        Backing::Disk(i) => Some(i),
        Backing::Part { parent, .. } => {
            let b = BDEVS.lock();
            match b.get(parent as usize) { Some(p) if p.in_use => match p.backing { Backing::Disk(i) => Some(i), _ => None }, _ => None }
        }
        _ => None,
    };
    disk.map_or(false, |i| !matches!(window_check(i, 0, 0), WinCheck::None))
}

fn blkwrwin(pid: u32, ofd_id: u32, backing: Backing, size: u64, ro: bool, arg: usize) -> isize {
    if !sched::caps::host_capable_of(pid, sched::caps::CAP_SYS_ADMIN) { return -13; } // EACCES
    let i = match backing { Backing::Disk(i) => i, _ => return -22 }; // whole disk only
    if arg == 0 { return -14; }
    let req = match sched::uaccess::read_user::<WrWin>(arg) { Some(v) => v, None => return -14 };
    let cnt = req.count as usize;
    if cnt > WRWIN_MAX_RANGES || req.flags != 0 { return -22; }
    let mut r = [(0u64, 0u64); WRWIN_MAX_RANGES];
    for k in 0..cnt {
        let (a, l) = (req.r[k].start.checked_mul(512), req.r[k].len.checked_mul(512));
        let (a, l) = match (a, l) { (Some(a), Some(l)) if l > 0 => (a, l), _ => return -22 };
        match a.checked_add(l) { Some(e) if e <= size => {}, _ => return -22 }
        r[k] = (a, l);
    }
    // Its last close must come to `window_closed`. False: closed already.
    if !super::ofd::mark_watched(ofd_id) { return -9; }
    let special = BDEVS.lock().iter().any(|e| e.in_use && e.special && e.backing == Backing::Disk(i));
    if cnt > 0 && ro && !special {
        // Implied runtime write enable, unless the boot policy (blk.rw=) forbids it.
        match ops() {
            Some(o) => {
                if !(o.set_rw)(i as usize) { return -13; }
                // The SD whole-card node (mmc) stays read-only by design:
                // set_rw above is true only on the own, granted card and the window
                // itself is the grant. Every other disk must be writable now.
                if (o.describe)(i as usize).map_or(true, |d| d.ro && !d.mmc) { return -1; } // EPERM
            }
            None => return -6,
        }
    }
    let mut w = WINDOWS.lock();
    let slot = w.iter().position(|s| s.used && s.disk == i && s.ofd == ofd_id)
        .or_else(|| w.iter().position(|s| !s.used || !super::ofd::live(s.ofd)));
    let slot = match slot { Some(s) => s, None => return -16 }; // EBUSY
    if w[slot].used && (cnt == 0 || w[slot].ofd != ofd_id) { win_drop(&mut w[slot]); }
    if cnt != 0 {
        if !w[slot].used { WINDOWS_LIVE.fetch_add(1, Ordering::Release); }
        w[slot] = WinSlot { used: true, disk: i, ofd: ofd_id, n: cnt as u8, r };
    }
    drop(w);
    // Closed meanwhile: that close did not see the window.
    if !super::ofd::live(ofd_id) { window_closed(ofd_id); return -9; }
    super::dbg_str("[BLK] write window set on disk "); super::dbg_dec(i as usize);
    super::dbg_str(", ranges "); super::dbg_dec(cnt); super::dbg_str(" by pid "); super::dbg_dec(pid as usize);
    super::dbg_str("\n");
    0
}

/// `fsync(2)` on a block node.
/// `bind`: only while a loop device still has the binding the data was written to (0: any), else ENXIO.
pub fn flush_dev(dev: u16, bind: u64) -> isize {
    let (root, _, _) = match resolve(dev) { Some(r) => r, None => return -6 };
    match root {
        Root::Disk(i) => match ops() {
            Some(o) => if (o.flush)(i as usize) { 0 } else { -5 },
            None => -6,
        },
        // What was written is in the file's cache: make the file durable, as Linux's loop driver does for a flush
        // (`lo_req_flush`). With a reference instead of the binding held: a FUSE daemon may use the device meanwhile,
        // and would wait behind a LOOP_CLR_FD that waits for this. Nothing is bound: nothing is pending.
        Root::Loop(l) => {
            let file = match LOOP_FILES[l as usize].read().as_ref() {
                Some(f) if bind == 0 || bind == f.gen => HeldFile::again(f.kind),
                _ => return if bind == 0 { 0 } else { -6 },
            };
            file.sync()
        }
    }
}

// ── /sys/class/block path parsing ────────────────────────────────────────────

const SYS_BLOCK: &[u8] = b"/sys/class/block";

/// Split `/sys/class/block/<a>[/<b>[/<c>]]` into at most three components.
/// Returns `None` for anything outside the tree or deeper than three.
fn sys_split(path: &[u8]) -> Option<(&[u8], Option<&[u8]>, Option<&[u8]>)> {
    let rest = path.strip_prefix(SYS_BLOCK)?;
    if rest.len() < 2 || rest[0] != b'/' { return None; }
    let mut parts: [&[u8]; 3] = [b"", b"", b""];
    let mut n = 0usize;
    for seg in rest[1..].split(|&c| c == b'/') {
        if seg.is_empty() || n == 3 { return None; }
        parts[n] = seg;
        n += 1;
    }
    match n {
        1 => Some((parts[0], None, None)),
        2 => Some((parts[0], Some(parts[1]), None)),
        3 => Some((parts[0], Some(parts[1]), Some(parts[2]))),
        _ => None,
    }
}

/// The subdirectory level named by `sub` under device `dev`, if any.
fn sub_level(dev: u16, e: &BDev, sub: &[u8]) -> Option<u8> {
    match sub {
        b"queue" => Some(LVL_QUEUE),
        // Partitions carry no `device` link on Linux either.
        b"device" => match e.backing {
            Backing::Part { .. } => None,
            _ => Some(LVL_DEVICE),
        },
        b"loop" => match e.backing {
            Backing::Loop(n) if LOOPS.lock()[n as usize].bound => Some(LVL_LOOP),
            _ => None,
        },
        _ => { let _ = dev; None }
    }
}

/// True when `path` is inside the synthesized sysfs tree: only
/// `/sys/class/block` and its descendants are synthesized here. The rest of
/// `/sys` (including `/sys` and `/sys/class` themselves) is staged on disk
/// and resolved by the normal mount lookup, exactly like any other path.
pub fn is_sysfs_path(path: &[u8]) -> bool {
    path == SYS_BLOCK || path.starts_with(b"/sys/class/block/")
}

/// Path of sysfs directory `(dev, level)` (the inverse of `sysfs_dir`), for the
/// path an O_PATH fd of it reports.
pub fn sysfs_dir_path(dev: u16, level: u8) -> Option<alloc::vec::Vec<u8>> {
    let mut p = SYS_BLOCK.to_vec();
    if level == LVL_BLOCK { return Some(p); }
    let b = BDEVS.lock();
    let d = dev as usize;
    if d >= MAX_BDEV || !b[d].in_use { return None; }
    p.push(b'/');
    p.extend_from_slice(b[d].name());
    drop(b);
    let sub: &[u8] = match level {
        LVL_DEV => return Some(p),
        LVL_QUEUE => b"queue", LVL_DEVICE => b"device", LVL_LOOP => b"loop",
        _ => return None,
    };
    p.push(b'/');
    p.extend_from_slice(sub);
    Some(p)
}

/// Place of disk or partition `name` in the device tree, from /sys: `devices/platform/disks/block/vda/vda1`. The sysfs server
/// builds the tree from this; the attributes stay with the functions below, which know the device as
/// `/sys/class/block/<name>`. `drivers::blkdev` sends uevents with the same path.
pub fn sys_devpath(name: &[u8]) -> Option<alloc::string::String> {
    let b = synced();
    let e = b[find_name(&b, name)? as usize];
    let disk = match e.backing { Backing::Part { parent, .. } => b[parent as usize], _ => e };
    drop(b);
    let mut p = alloc::string::String::from("devices/");
    p.push_str(match disk.backing { Backing::Loop(_) => "virtual", _ if disk.sys_parent.is_empty() => "platform/disks", _ => disk.sys_parent });
    p.push_str("/block/");
    p.push_str(core::str::from_utf8(disk.name()).ok()?);
    if matches!(e.backing, Backing::Part { .. }) {
        p.push('/');
        p.push_str(core::str::from_utf8(e.name()).ok()?);
    }
    Some(p)
}

/// Sequence number of the disk `name` is or belongs to (BLKGETDISKSEQ).
pub fn diskseq(name: &[u8]) -> Option<u32> {
    let b = synced();
    let i = find_name(&b, name)? as usize;
    Some(match b[i].backing { Backing::Part { parent, .. } => b[parent as usize].seq, _ => b[i].seq })
}

/// The lines of the `uevent` file of disk or partition `name`.
pub fn uevent_props(name: &[u8]) -> Option<alloc::vec::Vec<(&'static str, alloc::string::String)>> {
    let seq = diskseq(name)?;
    let b = synced();
    let dev = find_name(&b, name)?;
    let e = b[dev as usize];
    drop(b);
    let (mode, gid) = dev_perm(dev);
    let mut v = alloc::vec![
        ("MAJOR", alloc::format!("{}", e.major)), ("MINOR", alloc::format!("{}", e.minor)),
        ("DEVNAME", core::str::from_utf8(name).ok()?.into()),
        ("DEVTYPE", (if matches!(e.backing, Backing::Part { .. }) { "partition" } else { "disk" }).into()),
        ("DISKSEQ", alloc::format!("{}", seq)),
        ("DEVMODE", alloc::format!("{:#05o}", mode).replacen("0o", "0", 1)), ("DEVGID", alloc::format!("{}", gid)),
    ];
    if let Backing::Part { pno, .. } = e.backing { v.push(("PARTN", alloc::format!("{}", pno))); }
    Some(v)
}

/// Resolve `path` to a sysfs *directory*, as `(registry slot, level)`.
pub fn sysfs_dir(path: &[u8]) -> Option<(u16, u8)> {
    if path == SYS_BLOCK { return Some((NO_DEV, LVL_BLOCK)); }
    let (a, b, c) = sys_split(path)?;
    if c.is_some() { return None; } // three components are always an attribute
    let devs = synced();
    let dev = find_name(&devs, a)?;
    let e = devs[dev as usize];
    drop(devs);
    match b {
        None => Some((dev, LVL_DEV)),
        Some(sub) => {
            if let Some(l) = sub_level(dev, &e, sub) { return Some((dev, l)); }
            // `/sys/class/block/<disk>/<part>` — a partition also appears as a
            // child of its disk, which is how disks-rs discovers it
            // (disks/src/disk.rs reads the disk's directory and re-resolves
            // every entry as a top-level partition node).
            let devs = BDEVS.lock();
            let p = find_name(&devs, sub)?;
            match devs[p as usize].backing {
                Backing::Part { parent, .. } if parent as u16 == dev => Some((p, LVL_DEV)),
                _ => None,
            }
        }
    }
}

// ── sysfs node ids (kernfs-like) ─────────────────────────────────────────────
//
// Every synthesized block sysfs node has a registered id that decodes without
// any table: a directory is `SYS_DIR_BASE + dev*8 + level`, an attribute is
// `SYS_ATTR_BASE + (dev*8 + level)*32 + index` (its position in the parent's
// `sysfs_dirent` listing). The handle's generation is the node's registration
// generation: the bind generation for `loop/` and its attributes, the device's
// registration number for the rest. A removed node, or one re-added under the
// same id with a new generation, is ESTALE.

pub const SYS_DIR_BASE: u64 = 0x5100_0000;
pub const SYS_ATTR_BASE: u64 = 0x5200_0000;
const SYS_ATTR_END: u64 = SYS_ATTR_BASE + (MAX_BDEV as u64 * 8 + 8) * 32;

pub fn sysfs_dir_ino(dev: u16, level: u8) -> u64 { SYS_DIR_BASE + (dev as u64) * 8 + level as u64 }

/// Is `ino` in the id range of block sysfs nodes?
pub fn is_sysfs_ino(ino: u64) -> bool {
    (SYS_DIR_BASE..SYS_DIR_BASE + (MAX_BDEV as u64 * 8 + 8)).contains(&ino) || (SYS_ATTR_BASE..SYS_ATTR_END).contains(&ino)
}

/// Registration generation of the live directory `(dev, level)`.
fn dir_gen(dev: u16, level: u8) -> Option<u32> {
    if level == LVL_BLOCK { return Some(1); }
    let b = BDEVS.lock();
    let e = b.get(dev as usize)?;
    if !e.in_use { return None; }
    match (level, e.backing) {
        (LVL_LOOP, Backing::Loop(n)) => { let l = LOOPS.lock()[n as usize]; l.bound.then(|| (l.gen as u32).max(1)) }
        (LVL_LOOP, _) => None,
        _ => Some(e.seq),
    }
}

/// `(id, generation)` of the node `path` names, `None` when it does not exist.
pub fn sysfs_node_id(path: &[u8]) -> Option<(u64, u32)> {
    if let Some((dev, level)) = sysfs_dir(path) { return Some((sysfs_dir_ino(dev, level), dir_gen(dev, level)?)); }
    let mut tmp = [0u8; 256];
    sysfs_attr(path, &mut tmp)?;
    let slash = path.iter().rposition(|&c| c == b'/')?;
    let (dev, level) = sysfs_dir(&path[..slash])?;
    let leaf = &path[slash + 1..];
    let mut n = [0u8; NAME_MAX];
    for idx in 0..32usize {
        let (l, d) = sysfs_dirent(dev, level, idx, &mut n)?;
        if !d && &n[..l] == leaf {
            return Some((SYS_ATTR_BASE + ((dev as u64) * 8 + level as u64) * 32 + idx as u64, dir_gen(dev, level)?));
        }
    }
    None
}

/// Inverse of `sysfs_node_id`: the path and generation of the live node `id`.
pub fn sysfs_node_by_id(id: u64) -> Option<(alloc::vec::Vec<u8>, u32)> {
    if !is_sysfs_ino(id) { return None; }
    if id < SYS_ATTR_BASE {
        let r = id - SYS_DIR_BASE;
        let (dev, level) = ((r / 8) as u16, (r % 8) as u8);
        let p = sysfs_dir_path(dev, level)?;
        if sysfs_dir(&p) != Some((dev, level)) { return None; }
        return Some((p, dir_gen(dev, level)?));
    }
    let r = id - SYS_ATTR_BASE;
    let idx = (r % 32) as usize;
    let (dev, level) = ((r / 32 / 8) as u16, ((r / 32) % 8) as u8);
    let g = dir_gen(dev, level)?;
    let mut p = sysfs_dir_path(dev, level)?;
    let mut n = [0u8; NAME_MAX];
    let (l, d) = sysfs_dirent(dev, level, idx, &mut n)?;
    if d { return None; }
    p.push(b'/');
    p.extend_from_slice(&n[..l]);
    let mut tmp = [0u8; 256];
    sysfs_attr(&p, &mut tmp)?;
    Some((p, g))
}

// ── sysfs attribute generation ───────────────────────────────────────────────

fn put(out: &mut [u8], pos: usize, s: &[u8]) -> usize {
    let n = s.len().min(out.len().saturating_sub(pos));
    out[pos..pos + n].copy_from_slice(&s[..n]);
    pos + n
}

fn put_u64(out: &mut [u8], pos: usize, mut v: u64) -> usize {
    let mut d = [0u8; 20];
    let mut i = 0;
    if v == 0 { d[0] = b'0'; i = 1; }
    while v > 0 { d[i] = b'0' + (v % 10) as u8; i += 1; v /= 10; }
    let mut p = pos;
    while i > 0 { i -= 1; p = put(out, p, &d[i..i + 1]); }
    p
}

/// Generate the contents of a sysfs *attribute file*, or `None` when `path`
/// does not name one. The caller parks the bytes in an ephemeral pool slot.
pub fn sysfs_attr(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let (a, b, c) = sys_split(path)?;
    let devs = synced();
    let dev = find_name(&devs, a)?;
    let e = devs[dev as usize];
    drop(devs);
    let sub = b?;
    match c {
        // `<name>/<key>` — an attribute of the device itself.
        None => attr_of(&e, sub, out),
        // `<name>/<subdir>/<leaf>` — queue/device/loop.
        Some(leaf) => {
            let level = sub_level(dev, &e, sub)?;
            sub_attr(&e, level, leaf, out)
        }
    }
}

/// `[unit, first whole unit, largest request]` of a discard on `e`, in bytes; zeros: it has none. A partition has its
/// disk's unit and size, and its first whole unit counted from its own start. No lock may be held.
fn discard_geom(e: &BDev) -> [u64; 3] {
    let whole = |b: Backing| match b {
        Backing::Disk(i) => ops().and_then(|o| (o.discard_info)(i as usize)),
        Backing::Loop(n) => Some([DISK_BLOCK as u64, 0, 1 << 30]).filter(|_| LOOPS.lock()[n as usize].punch),
        Backing::Part { .. } => None,
    };
    let Backing::Part { parent, .. } = e.backing else { return whole(e.backing).unwrap_or([0; 3]) };
    let p = { let b = BDEVS.lock(); match b.get(parent as usize) { Some(p) if p.in_use => p.backing, _ => return [0; 3] } };
    match whole(p) {
        Some([g, first, max]) if g != 0 => [g, (first + g - e.start % g) % g, max],
        _ => [0; 3],
    }
}

/// `<name>/<sub>/<leaf>` attributes (queue/device/loop).
fn sub_attr(e: &BDev, level: u8, leaf: &[u8], out: &mut [u8]) -> Option<usize> {
    match level {
        LVL_QUEUE => match leaf {
            b"logical_block_size" | b"hw_sector_size" => {
                let p = put_u64(out, 0, e.lbs as u64);
                Some(put(out, p, b"\n"))
            }
            b"physical_block_size" => {
                let p = put_u64(out, 0, DISK_BLOCK as u64);
                Some(put(out, p, b"\n"))
            }
            b"minimum_io_size" => {
                let p = put_u64(out, 0, e.lbs as u64);
                Some(put(out, p, b"\n"))
            }
            b"rotational" => Some(put(out, 0, b"0\n")),
            b"discard_granularity" => { let p = put_u64(out, 0, discard_geom(e)[0]); Some(put(out, p, b"\n")) }
            b"discard_max_bytes" | b"discard_max_hw_bytes" => { let p = put_u64(out, 0, discard_geom(e)[2]); Some(put(out, p, b"\n")) }
            b"discard_zeroes_data" => Some(put(out, 0, b"0\n")),
            _ => None,
        },
        LVL_DEVICE => match leaf {
            b"model" if !e.product.1.is_empty() => { let p = put(out, 0, e.product.1.as_bytes()); Some(put(out, p, b"\n")) }
            b"vendor" if !e.product.0.is_empty() => { let p = put(out, 0, e.product.0.as_bytes()); Some(put(out, p, b"\n")) }
            b"model" => Some(put(out, 0, match e.backing {
                Backing::Loop(_) => b"Loopback\n".as_slice(),
                _ if e.major == 8 => b"Mass Storage Device\n".as_slice(),
                _ if e.major == 259 => b"NVMe SSD\n".as_slice(),
                _ => b"VirtIO Block Device\n".as_slice(),
            })),
            b"vendor" => Some(put(out, 0, b"LeandrOS\n")),
            b"serial" => {
                let i = e.ident?;
                let p = put(out, 0, &i.serial[..i.slen as usize]);
                Some(put(out, p, b"\n"))
            }
            // Amazon only: the vendor-specific block-device name (`sda1`).
            b"ebs_device" => {
                let i = e.ident.filter(|i| i.amzn && i.elen > 0)?;
                let p = put(out, 0, &i.ebs[..i.elen as usize]);
                Some(put(out, p, b"\n"))
            }
            _ => None,
        },
        LVL_LOOP => {
            let n = match e.backing { Backing::Loop(n) => n, _ => return None };
            match leaf {
                b"backing_file" => {
                    let l = LOOPS.lock();
                    let s = l[n as usize];
                    if !s.bound { return None; }
                    let plen = s.plen as usize;
                    let mut buf = [0u8; 128];
                    buf[..plen].copy_from_slice(&s.path[..plen]);
                    drop(l);
                    let p = put(out, 0, &buf[..plen]);
                    Some(put(out, p, b"\n"))
                }
                b"offset" | b"sizelimit" | b"autoclear" | b"partscan" => {
                    let s = LOOPS.lock()[n as usize];
                    if !s.bound { return None; }
                    let p = put_u64(out, 0, match leaf {
                        b"offset" => s.offset,
                        b"sizelimit" => s.limit,
                        b"autoclear" => (s.flags & LO_FLAGS_AUTOCLEAR != 0) as u64,
                        _ => (s.flags & LO_FLAGS_PARTSCAN != 0) as u64,
                    });
                    Some(put(out, p, b"\n"))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn attr_of(e: &BDev, key: &[u8], out: &mut [u8]) -> Option<usize> {
    match key {
        // ALWAYS 512-byte units, whatever the logical block size — this is
        // the one Linux quirk disks-rs hard-codes (`SECTOR_SIZE = 512`).
        b"size" => {
            let p = put_u64(out, 0, e.size / SECTOR);
            Some(put(out, p, b"\n"))
        }
        b"start" => match e.backing {
            Backing::Part { .. } => {
                let p = put_u64(out, 0, e.start / SECTOR);
                Some(put(out, p, b"\n"))
            }
            _ => None,
        },
        b"partition" => match e.backing {
            Backing::Part { pno, .. } => {
                let p = put_u64(out, 0, pno as u64);
                Some(put(out, p, b"\n"))
            }
            _ => None,
        },
        b"removable" => Some(put(out, 0, if e.removable { b"1\n" } else { b"0\n" })),
        b"ro" => {
            // Like BLKROGET: a live BLKWRWIN window on the disk makes the node look writable.
            let win = e.ro && window_live_on(e.backing);
            Some(put(out, 0, if e.ro && !win { b"1\n" } else { b"0\n" }))
        }
        b"hidden" => Some(put(out, 0, b"0\n")),
        b"discard_alignment" => { let p = put_u64(out, 0, discard_geom(e)[1]); Some(put(out, p, b"\n")) }
        b"dev" => {
            let p = put_u64(out, 0, e.major as u64);
            let p = put(out, p, b":");
            let p = put_u64(out, p, e.minor as u64);
            Some(put(out, p, b"\n"))
        }
        _ => None,
    }
}

// ── sysfs directory enumeration ──────────────────────────────────────────────

/// The `idx`-th entry of sysfs directory `(dev, level)`. Returns the name
/// length written into `out` and whether the entry is itself a directory.
pub fn sysfs_dirent(dev: u16, level: u8, idx: usize, out: &mut [u8; NAME_MAX])
    -> Option<(usize, bool)>
{
    let emit = |out: &mut [u8; NAME_MAX], s: &[u8], is_dir: bool| {
        let n = s.len().min(NAME_MAX);
        out[..n].copy_from_slice(&s[..n]);
        Some((n, is_dir))
    };
    match level {
        LVL_BLOCK => {
            let b = synced();
            let e = b.iter().filter(|e| e.in_use && !e.special).nth(idx)?;
            let n = e.nlen as usize;
            out[..n].copy_from_slice(e.name());
            Some((n, true))
        }
        LVL_QUEUE => {
            const K: [&[u8]; 9] = [b"logical_block_size", b"physical_block_size",
                                   b"hw_sector_size", b"minimum_io_size", b"rotational",
                                   b"discard_granularity", b"discard_max_bytes", b"discard_max_hw_bytes", b"discard_zeroes_data"];
            emit(out, K.get(idx)?, false)
        }
        LVL_DEVICE => {
            const K: [&[u8]; 2] = [b"model", b"vendor"];
            emit(out, K.get(idx)?, false)
        }
        LVL_LOOP => {
            const K: [&[u8]; 4] = [b"backing_file", b"offset", b"sizelimit", b"autoclear"];
            emit(out, K.get(idx)?, false)
        }
        LVL_DEV => {
            let b = BDEVS.lock();
            let d = dev as usize;
            if d >= MAX_BDEV || !b[d].in_use { return None; }
            let backing = b[d].backing;
            drop(b);
            // Fixed attributes, then the per-kind ones, then child partitions.
            let mut i = idx;
            const BASE: [&[u8]; 5] = [b"size", b"ro", b"removable", b"dev", b"discard_alignment"];
            if i < BASE.len() { return emit(out, BASE[i], false); }
            i -= BASE.len();
            if i == 0 { return emit(out, b"queue", true); }
            i -= 1;
            match backing {
                Backing::Part { .. } => {
                    const P: [&[u8]; 2] = [b"partition", b"start"];
                    if i < P.len() { return emit(out, P[i], false); }
                    i -= P.len();
                }
                _ => {
                    if i == 0 { return emit(out, b"device", true); }
                    i -= 1;
                    if let Backing::Loop(n) = backing {
                        if LOOPS.lock()[n as usize].bound {
                            if i == 0 { return emit(out, b"loop", true); }
                            i -= 1;
                        }
                    }
                }
            }
            // Child partitions — a partition must be visible BOTH here and at
            // the top level, because disks-rs reads this directory and then
            // re-resolves each entry name as `/sys/class/block/<entry>`.
            let b = BDEVS.lock();
            let e = b.iter().filter(|e| {
                e.in_use && matches!(e.backing, Backing::Part { parent, .. } if parent as u16 == dev)
            }).nth(i)?;
            let n = e.nlen as usize;
            out[..n].copy_from_slice(e.name());
            Some((n, true))
        }
        _ => None,
    }
}

// ── ioctls ───────────────────────────────────────────────────────────────────

// Block-layer ioctls (asm-generic, `_IO(0x12, n)`).
/// `BLKISBOOTFAT` = `_IOR(0x12, 0xF1, int)`: 1 on the Pi boot-FAT device (MBR p1), else 0.
const BLKISBOOTFAT: usize = 0x8004_12F1;
const BLKROSET: usize = 0x125D;
const BLKROGET: usize = 0x125E;
const BLKRRPART: usize = 0x125F;
const BLKGETSIZE: usize = 0x1260;
const BLKFLSBUF: usize = 0x1261;
const CDROMEJECT: usize = 0x5309;
const CDROMCLOSETRAY: usize = 0x5319;
const SG_IO: usize = 0x2285;
const BLKSSZGET: usize = 0x1268;
const BLKPG: usize = 0x1269;
const BLKGETSIZE64: usize = 0x8008_1272;
const BLKPBSZGET: usize = 0x127B;
const BLKIOMIN: usize = 0x1278;
const BLKIOOPT: usize = 0x1279;
const BLKALIGNOFF: usize = 0x127A;
const BLKDISCARD: usize = 0x1277;
const BLKDISCARDZEROES: usize = 0x127C;
/// `BLKGETDISKSEQ` = `_IOR(0x12, 128, __u64)`: a nonzero, per-registration
/// disk sequence number. libblkid's ioctl topology prober needs it (without it
/// the prober gives up and mkfs.xfs sees sector size 0).
const BLKGETDISKSEQ: usize = 0x8008_1280;
/// `BLKBSZGET` / `BLKBSZSET` = `_IOR/_IOW(0x12, 112/113, size_t)`: the soft
/// block size of the buffer cache (userspace passes an `int *`, despite `size_t` in the ioctl number). We have no per-bdev buffer cache, so SET
/// only validates (power of two, 512..=4096, like Linux) and GET reports the
/// logical block size.
const BLKBSZGET: usize = 0x8008_1270;
const BLKBSZSET: usize = 0x4008_1271;

// Loop device ioctls.
const LOOP_SET_FD: usize = 0x4C00;
const LOOP_CLR_FD: usize = 0x4C01;
const LOOP_SET_STATUS64: usize = 0x4C04;
const LOOP_GET_STATUS64: usize = 0x4C05;
const LOOP_CHANGE_FD: usize = 0x4C06;
const LOOP_SET_CAPACITY: usize = 0x4C07;
const LOOP_CONFIGURE: usize = 0x4C0A;
const LOOP_CTL_ADD: usize = 0x4C80;
const LOOP_CTL_REMOVE: usize = 0x4C81;
const LOOP_CTL_GET_FREE: usize = 0x4C82;
const LO_FLAGS_READ_ONLY: u32 = 1;
const LO_FLAGS_AUTOCLEAR: u32 = 4;
const LO_FLAGS_PARTSCAN: u32 = 8;
const LO_FLAGS_DIRECT_IO: u32 = 16;

const ENOTTY: isize = -25;

/// `struct blkpg_ioctl_arg` — `{ int op; int flags; int datalen; void *data; }`.
/// The pointer is 8-byte aligned on both our targets, so `data` sits at 16,
/// not 12, and the struct is 24 bytes.
const BLKPG_OP: usize = 0;
const BLKPG_DATA: usize = 16;
const BLKPG_ADD: i32 = 1;
const BLKPG_DEL: i32 = 2;

/// Store an ioctl result at user address `arg`: 0, or EFAULT (NULL or a
/// pointer the fault-tolerant copy could not complete).
fn put_user<T: Copy>(arg: usize, v: T) -> isize {
    if sched::uaccess::write_user(arg, v) { 0 } else { -14 }
}

/// `wr`: the descriptor is open for writing.
pub fn ioctl(pid: u32, ofd_id: u32, wr: bool, dev: u16, cmd: usize, arg: usize) -> isize {
    if cmd == BLKDISCARD && dev != LOOP_CONTROL { return if wr { discard(dev, arg) } else { -9 }; }
    let r = ioctl_inner(pid, ofd_id, wr, dev, cmd, arg);
    // (loop ioctls: LOOP_SET_STATUS64 PARTSCAN rescans too) A partition-table change adds/retires/resizes /dev/<disk>pN nodes: the /dev instance must see it before the caller's next lookup.
    if cmd == BLKRRPART || cmd == BLKPG || cmd == CDROMEJECT || cmd == SG_IO || (0x4C00..0x4D00).contains(&cmd) { crate::devtmpfs::changed(); }
    r
}

/// START STOP UNIT for an open node, for `CDROMEJECT`, `CDROMCLOSETRAY` and [`SG_IO`]. Linux: a partition passes such
/// commands on to the disk only with CAP_SYS_RAWIO.
fn start_stop(pid: u32, backing: Backing, cdb: [u8; 6]) -> isize {
    let disk = match backing {
        Backing::Disk(i) => i,
        Backing::Part { parent, .. } if sched::caps::host_capable_of(pid, sched::caps::CAP_SYS_RAWIO) => match BDEVS.lock()[parent as usize].backing {
            Backing::Disk(i) => i,
            _ => return ENOTTY,
        },
        _ => return ENOTTY,
    };
    ops().map_or(ENOTTY, |o| (o.start_stop)(disk as usize, cdb))
}

/// `struct sg_io_hdr` (64 bit).
#[repr(C)]
#[derive(Clone, Copy)]
struct SgIoHdr {
    interface_id: i32,
    dxfer_direction: i32,
    cmd_len: u8,
    mx_sb_len: u8,
    iovec_count: u16,
    dxfer_len: u32,
    dxferp: usize,
    cmdp: usize,
    sbp: usize,
    timeout: u32,
    flags: u32,
    pack_id: i32,
    _pad: u32,
    usr_ptr: usize,
    status: u8,
    masked_status: u8,
    msg_status: u8,
    sb_len_wr: u8,
    host_status: u16,
    driver_status: u16,
    resid: i32,
    duration: u32,
    info: u32,
    _pad2: u32,
}
const _: () = assert!(core::mem::size_of::<SgIoHdr>() == 88);

/// `SG_IO`: only the two commands without data that udisks sends before it switches a drive off, SYNCHRONIZE CACHE(10) and
/// START STOP UNIT; any other is ENOTTY, as on a disk without SCSI. The device's own answer is in the header, as on Linux.
fn sg_io(pid: u32, backing: Backing, dev: u16, wr: bool, arg: usize) -> isize {
    let Some(mut h) = sched::uaccess::read_user::<SgIoHdr>(arg) else { return -14 };
    if h.interface_id != b'S' as i32 { return -22; }
    let scsi = match backing { Backing::Disk(i) => ops().and_then(|o| (o.describe)(i as usize)).map_or(false, |d| d.scsi), _ => false };
    if !scsi || h.dxfer_len != 0 { return ENOTTY; }
    let Some(cmd) = sched::uaccess::read_user::<[u8; 6]>(h.cmdp) else { return -14 };
    if !matches!((cmd[0], h.cmd_len), (0x35, 10) | (0x1B, 6)) { return ENOTTY; }
    if !wr { return -1; } // EPERM
    let r = match (cmd[0], h.cmd_len) {
        (0x35, 10) => flush_dev(dev, 0),
        _ => match start_stop(pid, backing, cmd) {
            r @ (-16 | ENOTTY) => return r,
            r => r,
        },
    };
    h.status = 0;
    h.masked_status = 0;
    h.msg_status = 0;
    h.sb_len_wr = 0;
    h.host_status = if r == 0 { 0 } else { 7 }; // DID_ERROR
    h.driver_status = 0;
    h.resid = 0;
    h.duration = 0;
    h.info = (r != 0) as u32; // SG_INFO_CHECK
    put_user(arg, h)
}

fn ioctl_inner(pid: u32, ofd_id: u32, wr: bool, dev: u16, cmd: usize, arg: usize) -> isize {
    if dev == LOOP_CONTROL { return loop_control_ioctl(cmd, arg); }
    let (backing, size, lbs, ro) = {
        let b = BDEVS.lock();
        let d = dev as usize;
        if d >= MAX_BDEV || !b[d].in_use { return -6; }
        (b[d].backing, b[d].size, b[d].lbs, b[d].ro)
    };
    if cmd == BLKISBOOTFAT {
        let sp = { let b = BDEVS.lock(); b[dev as usize].special };
        return put_user(arg, sp as i32);
    }

    // These change or flush the device: for the administrator only, whoever
    // was handed the open descriptor (Linux block/ioctl.c, EACCES too).
    if matches!(cmd, BLKRRPART | BLKFLSBUF | BLKPG)
        && !sched::caps::host_capable_of(pid, sched::caps::CAP_SYS_ADMIN) { return -13; }

    match cmd {
        BLKGETSIZE64 => {
            put_user(arg, size as u64)
        }
        BLKGETSIZE => {
            put_user(arg, (size / SECTOR) as u64)
        }
        BLKSSZGET | BLKIOMIN => {
            put_user(arg, lbs as i32)
        }
        BLKPBSZGET | BLKIOOPT => {
            put_user(arg, DISK_BLOCK as i32)
        }
        BLKBSZGET => {
            put_user(arg, lbs as i32)
        }
        BLKBSZSET => {
            let v = match sched::uaccess::read_user::<i32>(arg) { Some(v) => v, None => return -14 };
            if !(512..=4096).contains(&v) || !(v as u32).is_power_of_two() { return -22; }
            0
        }
        BLKGETDISKSEQ => {
            // A partition reports the number of its disk, as on Linux.
            let b = BDEVS.lock();
            let d = match backing { Backing::Part { parent, .. } => parent as usize, _ => dev as usize };
            let seq = b[d].seq;
            drop(b);
            put_user(arg, seq as u64)
        }
        BLKALIGNOFF | BLKDISCARDZEROES => {
            put_user(arg, 0i32)
        }
        BLKROGET => {
            // Under a live BLKWRWIN window the node reports writable so e2fsprogs
            // open it; writes outside the window are still EROFS (write_chunk).
            let win = ro && window_live_on(backing);
            put_user(arg, (ro && !win) as i32)
        }
        // Read-only-ness is the driver's (an NVMe disk without nvme.rw=1).
        // "Make it writable" succeeds only where the driver allows it;
        // "make it read-only" works only on a whole NVMe disk (root), to undo a
        // runtime write enable; anything else is EINVAL rather than a lie.
        BLKROSET => {
            if arg == 0 { return -14; }
            let v = match sched::uaccess::read_user::<i32>(arg) { Some(v) => v, None => return -14 };
            if v != 0 {
                if ro { return 0; }
                if !sched::caps::host_capable_of(pid, sched::caps::CAP_SYS_ADMIN) { return -13; }
                return match backing {
                    Backing::Disk(i) => match ops() {
                        Some(o) if (o.set_ro)(i as usize) => {
                            let mut b = BDEVS.lock();
                            let slot = b.iter().position(|e| e.in_use && e.backing == Backing::Disk(i));
                            for (k, e) in b.iter_mut().enumerate().filter(|(_, e)| e.in_use) {
                                let me = match e.backing {
                                    Backing::Part { parent, .. } => Some(parent as usize) == slot,
                                    _ => Some(k) == slot,
                                };
                                if me { e.ro = true; }
                            }
                            0
                        }
                        _ => -22,
                    },
                    _ => -22,
                };
            }
            if !ro { return 0; }
            // Runtime write enable: root only, whole NVMe disk only, this boot only.
            if !sched::caps::host_capable_of(pid, sched::caps::CAP_SYS_ADMIN) { return -13; }
            match backing {
                Backing::Disk(i) => match ops() {
                    // blk.rw= still holds after the controller is writable.
                    Some(o) if (o.set_rw)(i as usize) && !(o.describe)(i as usize).map_or(true, |d| d.ro) => {
                        let mut b = BDEVS.lock();
                        let slot = b.iter().position(|e| e.in_use && e.backing == Backing::Disk(i));
                        for (k, e) in b.iter_mut().enumerate().filter(|(_, e)| e.in_use) {
                            let me = match e.backing {
                                Backing::Part { parent, .. } => Some(parent as usize) == slot,
                                _ => Some(k) == slot,
                            };
                            if me { e.ro = false; }
                        }
                        0
                    }
                    _ => -13,
                },
                _ => -13,
            }
        }
        // The partition table is only ever changed through BLKPG here, so a
        // re-read has nothing to do — and succeeding is what Linux does for a
        // device with no partitions open.
        BLKWRWIN => blkwrwin(pid, ofd_id, backing, size, ro, arg),
        BLKRRPART => match backing {
            Backing::Disk(_) => rrpart(dev),
            Backing::Loop(n) => {
                let _turn = LOOP_BIND[n as usize].lock();
                if LOOPS.lock()[n as usize].flags & LO_FLAGS_PARTSCAN != 0 { rrpart(dev) } else { 0 }
            }
            // A loop without LO_FLAGS_PARTSCAN keeps its BLKPG-made table
            // (disks-rs), and a partition has nothing to re-read.
            _ => 0,
        },
        BLKFLSBUF => flush_dev(dev, 0),
        CDROMEJECT => start_stop(pid, backing, [0x1B, 0, 0, 0, 2, 0]),
        CDROMCLOSETRAY => start_stop(pid, backing, [0x1B, 0, 0, 0, 3, 0]),
        SG_IO => sg_io(pid, backing, dev, wr, arg),
        BLKPG => {
            let _turn = if let Backing::Loop(n) = backing { Some(LOOP_BIND[n as usize].lock()) } else { None };
            blkpg(dev, arg)
        }
        LOOP_SET_FD | LOOP_CLR_FD | LOOP_SET_STATUS64 | LOOP_GET_STATUS64
        | LOOP_SET_CAPACITY | LOOP_CHANGE_FD | LOOP_CONFIGURE => match backing {
            Backing::Loop(n) => loop_ioctl(pid, ofd_id, wr, n, dev, cmd, arg),
            _ => ENOTTY,
        },
        _ => ENOTTY,
    }
}

fn loop_control_ioctl(cmd: usize, arg: usize) -> isize {
    match cmd {
        LOOP_CTL_GET_FREE => {
            let mut b = BDEVS.lock();
            let l = LOOPS.lock();
            // An existing unbound node first, else create the next index.
            for n in 0..MAX_LOOPS {
                let exists = b.iter().any(|e| e.in_use && matches!(e.backing, Backing::Loop(x) if x as usize == n));
                if exists && !l[n].bound { return n as isize; }
                if !exists {
                    return if add_loop_node(&mut b, n) { n as isize } else { -28 };
                }
            }
            -24 // EMFILE
        }
        LOOP_CTL_ADD => {
            let n = arg as i64;
            if n < 0 || n as usize >= MAX_LOOPS { return -22; }
            let mut b = BDEVS.lock();
            if b.iter().any(|e| e.in_use && matches!(e.backing, Backing::Loop(x) if x as i64 == n)) { return -17; } // EEXIST
            if add_loop_node(&mut b, n as usize) { n as isize } else { -28 }
        }
        LOOP_CTL_REMOVE => {
            let n = arg as i64;
            if n < 0 || n as usize >= MAX_LOOPS { return -22; }
            let r = remove_loop_node(&mut BDEVS.lock(), n as usize);
            if r == 0 { crate::sysfs_ev::emit(crate::sysfs_ev::BLOCK); }
            r
        }
        _ => ENOTTY,
    }
}

/// The fields of `struct loop_info64` that are used, and `lbs` from `struct loop_config`.
#[derive(Clone, Copy, Default)]
struct LoopCfg { offset: u64, limit: u64, flags: u32, lbs: u32 }

/// `struct loop_info64` (232 bytes) at user address `arg`.
fn read_loop_info(arg: usize) -> Result<LoopCfg, isize> {
    use sched::uaccess::read_user;
    if arg == 0 { return Err(-14); }
    let long = |o: usize| read_user::<u64>(arg + o).ok_or(-14isize);
    let word = |o: usize| read_user::<u32>(arg + o).ok_or(-14isize);
    let (c, crypt) = (LoopCfg { offset: long(24)?, limit: long(32)?, flags: word(52)?, lbs: 0 }, word(44)?);
    if crypt != 0 { return Err(-22); }
    if c.offset > i64::MAX as u64 || c.limit > i64::MAX as u64 { return Err(-75); } // EOVERFLOW
    Ok(c)
}

/// Size of the device on a file of `len` bytes (Linux `get_size`): whole sectors.
fn loop_size(len: u64, offset: u64, limit: u64) -> u64 {
    let left = len.saturating_sub(offset);
    (if limit != 0 { left.min(limit) } else { left }) & !(SECTOR - 1)
}

/// Change the binding of loop `n` with the length of its file: `f(file, length)` runs with the binding held exclusively.
/// The length comes from the file system, which may take long or for ever (FUSE), so it is asked for before that, with a
/// reference of its own; when the device has another file by then, once more. ENXIO: unbound.
fn loop_with_len(n: u8, mut f: impl FnMut(&mut LoopFile, u64) -> isize) -> isize {
    loop {
        let file = match LOOP_FILES[n as usize].read().as_ref() {
            None => return -6,
            Some(l) => HeldFile::again(l.kind), // the binding's own reference keeps it for this step
        };
        let len = match file.len() { Ok(v) => v, Err(e) => return e };
        let mut g = LOOP_FILES[n as usize].write();
        match g.as_mut() {
            None => return -6,
            Some(l) if file.is(&l.kind) => return f(l, len),
            Some(_) => {}
        }
    }
}

/// Bind the unbound device to the open file `fd` (LOOP_SET_FD, LOOP_CONFIGURE).
fn loop_bind(pid: u32, wr: bool, n: u8, dev: u16, fd: usize, c: LoopCfg) -> isize {
    let file = match HeldFile::of_fd(pid, fd) { Ok(v) => v, Err(e) => return e };
    // Only shown (sysfs, LOOP_GET_STATUS64): cut short if need be.
    let mut path = [0u8; 128];
    let plen = fd_path_kernel(pid, fd, &mut path, None).unwrap_or(0).min(path.len() - 1);
    let id = file_id(pid, fd);
    let punch = super::backing_punchable(file.kind);
    let len = file.len(); // may take long: not with the binding held
    {
        let mut f = LOOP_FILES[n as usize].write();
        match len {
            _ if f.is_some() => return -16, // EBUSY
            Err(e) => return e,
            Ok(len) => {
                let size = loop_size(len, c.offset, c.limit);
                let gen = LOOP_BINDS.fetch_add(1, core::sync::atomic::Ordering::AcqRel) + 1;
                let flags = c.flags | if wr && file.writable { 0 } else { LO_FLAGS_READ_ONLY };
                *f = Some(LoopFile { kind: file.keep(), gen, offset: c.offset, limit: c.limit, size });
                LOOPS.lock()[n as usize] = LoopState { bound: true, path, plen: plen as u8, flags, gen, id, offset: c.offset, limit: c.limit, punch };
                set_disk(dev, size, flags & LO_FLAGS_READ_ONLY != 0, if c.lbs != 0 { c.lbs } else { SECTOR as u32 });
            }
        }
    }
    crate::sysfs_ev::emit(crate::sysfs_ev::BLOCK);
    if c.flags & LO_FLAGS_PARTSCAN != 0 { let _ = rrpart(dev); }
    0
}

/// Release the backing file once the running requests are through; the node stays. While somebody else has the device
/// or a partition of it open (more than the `own` descriptors), it is only marked, for the last close.
/// `marked`: do it only if that mark is there.
fn loop_clear(n: u8, dev: u16, own: u32, marked: bool) -> isize {
    let file = {
        let _turn = LOOP_BIND[n as usize].lock();
        let mut f = LOOP_FILES[n as usize].write();
        if f.is_none() { return -6; } // ENXIO
        if marked && LOOPS.lock()[n as usize].flags & LO_FLAGS_AUTOCLEAR == 0 { return 0; }
        // Marked first: a close that is not counted any more below, or comes later, finds the mark.
        LOOPS.lock()[n as usize].flags |= LO_FLAGS_AUTOCLEAR;
        if crate::blk_open_count(dev) > own || !drop_partitions_of(dev) { return 0; }
        let Some(file) = f.take() else { return -6 };
        LOOPS.lock()[n as usize] = LoopState::empty();
        set_disk(dev, 0, false, SECTOR as u32);
        HeldFile::taken(file.kind)
    };
    drop(file); // after the lock: the last reference closes the file
    crate::sysfs_ev::emit(crate::sysfs_ev::BLOCK);
    0
}

/// A descriptor of a block device is gone: release the loop devices marked for it that nobody has open any more. Not
/// only the one closed: its partition node may be gone already. Called without locks.
pub(crate) fn closed() {
    if !crate::BLK_RELEASED.load(core::sync::atomic::Ordering::Acquire) { return; }
    let _run = MustFinish::new(); // a killed task must not lose what it takes here
    crate::BLK_RELEASED.store(false, core::sync::atomic::Ordering::Release);
    // The slot it held may be the one a new disk waits for; nobody looks a disk up before its uevent.
    if UNPLACED.load(core::sync::atomic::Ordering::Relaxed) { drop(synced_inner()); }
    let mut from = 0;
    loop {
        let found = {
            let b = BDEVS.lock();
            let l = LOOPS.lock();
            let open = |i: usize| crate::blk_open_count(i as u16) != 0;
            (from..MAX_BDEV).find_map(|d| match b[d].backing {
                Backing::Loop(n) if b[d].in_use && l[n as usize].flags & LO_FLAGS_AUTOCLEAR != 0 && !open(d)
                    && !b.iter().enumerate().any(|(i, e)| e.in_use && open(i)
                        && matches!(e.backing, Backing::Part { parent, .. } if parent as usize == d)) => Some((n, d)),
                _ => None,
            })
        };
        let Some((n, d)) = found else { return };
        let _ = loop_clear(n, d as u16, 0, true);
        crate::devtmpfs::changed();
        from = d + 1;
    }
}

fn loop_ioctl(pid: u32, ofd_id: u32, wr: bool, n: u8, dev: u16, cmd: usize, arg: usize) -> isize {
    // As Linux (`lo_ioctl`): with a read-only descriptor only the administrator changes a bound device.
    if matches!(cmd, LOOP_SET_STATUS64 | LOOP_SET_CAPACITY) && !wr && !sched::caps::host_capable(sched::caps::CAP_SYS_ADMIN) { return -1; }
    // LOOP_CLR_FD takes it itself, and LOOP_GET_STATUS64 changes nothing.
    let _turn = if matches!(cmd, LOOP_CLR_FD | LOOP_GET_STATUS64) { None } else { Some(LOOP_BIND[n as usize].lock()) };
    match cmd {
        LOOP_SET_FD => loop_bind(pid, wr, n, dev, arg, LoopCfg::default()),
        // struct loop_config { u32 fd; u32 block_size; struct loop_info64 info; u64 reserved[8]; }
        LOOP_CONFIGURE => {
            use sched::uaccess::read_user;
            if arg == 0 { return -14; }
            let (Some(fd), Some(lbs)) = (read_user::<u32>(arg), read_user::<u32>(arg + 4)) else { return -14 };
            let mut c = match read_loop_info(arg + 8) { Ok(c) => c, Err(e) => return e };
            if c.flags & !(LO_FLAGS_READ_ONLY | LO_FLAGS_AUTOCLEAR | LO_FLAGS_PARTSCAN | LO_FLAGS_DIRECT_IO) != 0 { return -22; }
            // As on Linux when the file can't do it: buffered, and the flag isn't shown.
            c.flags &= !LO_FLAGS_DIRECT_IO;
            if lbs != 0 && (!(512..=4096).contains(&lbs) || !lbs.is_power_of_two()) { return -22; }
            c.lbs = lbs;
            loop_bind(pid, wr, n, dev, fd as usize, c)
        }
        // The descriptors of the caller's own description are one opener.
        LOOP_CLR_FD => loop_clear(n, dev, super::ofd::refs(ofd_id).max(1), false),
        // Another file of the same size below a read-only device.
        LOOP_CHANGE_FD => {
            let file = match HeldFile::of_fd(pid, arg) { Ok(v) => v, Err(e) => return e };
            let mut path = [0u8; 128];
            let plen = fd_path_kernel(pid, arg, &mut path, None).unwrap_or(0).min(path.len() - 1);
            let id = file_id(pid, arg);
            let punch = super::backing_punchable(file.kind);
            let len = match file.len() { Ok(v) => v, Err(e) => return e };
            let (old, scan) = {
                let _g = if MOUNTED[n as usize].load(Ordering::SeqCst) != 0 { Some(CHAIN.lock()) } else { None };
                if _g.is_some() { let r = new_file_ok(n, file.kind); if r != 0 { return r; } }
                let mut f = LOOP_FILES[n as usize].write();
                let flags = LOOPS.lock()[n as usize].flags;
                match f.as_mut() {
                    None => return -6,
                    Some(f) if flags & LO_FLAGS_READ_ONLY == 0 || loop_size(len, f.offset, f.limit) != f.size => return -22,
                    Some(f) => {
                        let mut l = LOOPS.lock();
                        l[n as usize].path = path;
                        l[n as usize].plen = plen as u8;
                        l[n as usize].punch = punch;
                        l[n as usize].id = id;
                        drop(l);
                        (HeldFile::taken(core::mem::replace(&mut f.kind, file.keep())), flags & LO_FLAGS_PARTSCAN != 0)
                    }
                }
            };
            drop(old);
            if scan { let _ = rrpart(dev); }
            0
        }
        // AUTOCLEAR can be switched on and off, PARTSCAN only on (Linux LOOP_SET_STATUS_{SETT,CLEAR}ABLE_FLAGS).
        LOOP_SET_STATUS64 => {
            let c = match read_loop_info(arg) { Ok(c) => c, Err(e) => return e };
            let mut scan = false;
            let r = loop_with_len(n, |f, len| {
                if (c.offset, c.limit) != (f.offset, f.limit) {
                    (f.offset, f.limit, f.size) = (c.offset, c.limit, loop_size(len, c.offset, c.limit));
                    set_size(dev, f.size);
                }
                let mut l = LOOPS.lock();
                let s = &mut l[n as usize];
                let was = s.flags;
                s.flags = was & !LO_FLAGS_AUTOCLEAR | c.flags & (LO_FLAGS_AUTOCLEAR | LO_FLAGS_PARTSCAN);
                (s.offset, s.limit) = (c.offset, c.limit);
                scan = (s.flags & !was) & LO_FLAGS_PARTSCAN != 0;
                0
            });
            // Linux scans the table when PARTSCAN is switched on.
            if scan { let _ = rrpart(dev); }
            r
        }
        LOOP_GET_STATUS64 => {
            if arg == 0 { return -14; }
            // Through the lock: who has the device open and is told a file here keeps that file.
            let s = { let _f = LOOP_FILES[n as usize].read(); LOOPS.lock()[n as usize] };
            if !s.bound { return -6; }
            let mut info = alloc::vec![0u8; 232];
            info[0..8].copy_from_slice(&s.id[0].to_le_bytes()); // lo_device
            info[8..16].copy_from_slice(&s.id[1].to_le_bytes()); // lo_inode
            info[24..32].copy_from_slice(&s.offset.to_le_bytes());
            info[32..40].copy_from_slice(&s.limit.to_le_bytes());
            info[40..44].copy_from_slice(&(n as u32).to_le_bytes()); // lo_number
            info[52..56].copy_from_slice(&s.flags.to_le_bytes());
            let c = (s.plen as usize).min(63);
            info[56..56 + c].copy_from_slice(&s.path[..c]); // lo_file_name
            if unsafe { sched::uaccess::copy_to_user(arg, info.as_ptr(), 232) } != 0 { return -14; }
            0
        }
        LOOP_SET_CAPACITY => loop_with_len(n, |f, len| {
            f.size = loop_size(len, f.offset, f.limit);
            set_size(dev, f.size);
            0
        }),
        _ => ENOTTY,
    }
}

/// `st_dev` and `st_ino` of the open file `fd`, zeros when it can't be asked. Only shown.
fn file_id(pid: u32, fd: usize) -> [u64; 2] {
    let mut st = [0u64; 20];
    if reply_val(&super::handle_fstat(pid, fd, st.as_mut_ptr() as usize, None)) == 0 { [st[0], st[1]] } else { [0; 2] }
}

fn set_size(dev: u16, size: u64) {
    let mut b = BDEVS.lock();
    let d = dev as usize;
    if d < MAX_BDEV && b[d].in_use { b[d].size = size; }
}

/// Size, write protection and logical block size of whole device `dev`.
fn set_disk(dev: u16, size: u64, ro: bool, lbs: u32) {
    let mut b = BDEVS.lock();
    let d = dev as usize;
    if d < MAX_BDEV && b[d].in_use { (b[d].size, b[d].ro, b[d].lbs) = (size, ro, lbs); }
}

/// Read `fd`'s path into a kernel buffer, reusing the VFS's own `fd_path`
/// machinery. Legal with a kernel destination: every server in this system
/// runs in the caller's address space (`ipc::port::send` dispatches
/// registered handlers synchronously on this thread), so a kernel pointer is
/// just another valid address.
pub(crate) fn fd_path_kernel(pid: u32, fd: usize, out: &mut [u8; 128], h: Held) -> Option<usize> {
    let ptr = out.as_mut_ptr() as usize;
    let len = out.len();
    let r = reply_val(&handle_fd_path(pid, fd, ptr, len, h));
    if r <= 0 { None } else { Some((r as usize).min(len)) }
}

// ── BLKRRPART: re-read the partition table ──────────────────────────────────

#[path = "../../../drivers/src/partscan.rs"]
#[allow(dead_code)]
mod partscan;


/// Re-read whole device `dev`'s MBR/GPT and make its partition nodes match:
/// an entry whose number, start and length are unchanged keeps its node (an
/// open fd on it stays valid), a changed or vanished one is dropped, a new
/// one is added. No table at all drops every partition, as on Linux. The
/// mounted root is protected by the `busy` range, not by its node here.
fn rrpart(dev: u16) -> isize {
    let (root, base, size) = match resolve(dev) { Some(r) => r, None => return -6 };
    let (lbs, part) = {
        let b = BDEVS.lock();
        (b[dev as usize].lbs.max(512), matches!(b[dev as usize].backing, Backing::Part { .. }))
    };
    if part { return -22; }
    // Linux blk_drop_partitions: a rescan fails with EBUSY while any
    // partition of the disk is open.
    if any_partition_open(dev) { return -16; }
    if let (Root::Disk(d), Some(o)) = (root, ops()) {
        if (o.part_mounted)(d as usize, 0) { return -16; }
    }
    // The table belongs to this binding: nothing of it goes onto a device that got another one during the scan.
    let binding = || match root {
        Root::Loop(l) => { let s = LOOPS.lock()[l as usize]; (s.gen, s.offset, s.limit) }
        Root::Disk(_) => (0, 0, 0),
    };
    let bound = binding();
    let res = partscan::scan(lbs, size / lbs as u64, |lba, buf| {
        let at = lba * lbs as u64;
        match root {
            Root::Disk(i) => disk_read(i as usize, base + at, buf),
            Root::Loop(l) => loop_rq(l, dev, base, at, buf.len(), &mut 0, |k, at| eio(backing_read(k, at, buf))) == 0,
        }
    });
    let want: alloc::vec::Vec<(u32, u64, u64)> = res.parts.iter()
        .map(|p| (p.pno, p.start_lba * lbs as u64, p.num_lbas * lbs as u64))
        .filter(|&(_, s, l)| l > 0 && s.checked_add(l).map_or(false, |e| e <= size))
        .collect();
    let mut keep: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
    let _binding = if let Root::Loop(l) = root { Some(LOOP_FILES[l as usize].read()) } else { None };
    if binding() != bound || BDEVS.lock()[dev as usize].lbs.max(512) != lbs { return -16; }
    {
        let mut b = BDEVS.lock();
        for (i, e) in b.iter_mut().enumerate() {
            if !e.in_use { continue; }
            if let Backing::Part { parent, pno } = e.backing {
                if parent as u16 != dev { continue; }
                if want.iter().any(|&(p, s, l)| p == pno && s == e.start && l == e.size) {
                    keep.push(pno);
                } else if crate::blk_open_count(i as u16) != 0 {
                    return -16; // opened since the check above
                } else {
                    *e = BDev::empty();
                }
            }
        }
    }
    let mut rc = 0;
    for &(p, s, l) in want.iter().filter(|w| !keep.contains(&w.0)) {
        let r = add_partition(dev, p, s as i64, l as i64);
        if r != 0 { rc = r; }
    }
    // Keep the kernel registry (what mount(2), LABEL= and PARTUUID= resolve
    // through) in step with the nodes.
    if let (Root::Disk(d), Some(o)) = (root, ops()) { let _ = (o.rescan)(d as usize); }
    rc
}

// ── BLKPG ────────────────────────────────────────────────────────────────────

fn blkpg(dev: u16, arg: usize) -> isize {
    if arg == 0 { return -14; }
    use sched::uaccess::read_user;
    let op = match read_user::<i32>(arg + BLKPG_OP) { Some(v) => v, None => return -14 };
    let data = match read_user::<u64>(arg + BLKPG_DATA) { Some(v) => v as usize, None => return -14 };
    if data == 0 { return -14; }
    // struct blkpg_partition { long long start; long long length; int pno; ... }
    let start = match read_user::<i64>(data) { Some(v) => v, None => return -14 };
    let length = match read_user::<i64>(data + 8) { Some(v) => v, None => return -14 };
    let pno = match read_user::<i32>(data + 16) { Some(v) => v, None => return -14 };
    if pno <= 0 { return -22; }

    match op {
        BLKPG_ADD => {
            let r = add_partition(dev, pno as u32, start, length);
            if r == 0 { registry_part(dev, |o, d| { (o.part_add)(d, pno as u32, start as u64, length as u64); }); }
            r
        }
        BLKPG_DEL => {
            // Linux bdev_del_partition: EBUSY while the partition is mounted.
            let mounted = registry_part_q(dev, |o, d| (o.part_mounted)(d, pno as u32));
            if mounted { return -16; }
            let r = del_partition(dev, pno as u32);
            if r == 0 { registry_part(dev, |o, d| { (o.part_del)(d, pno as u32); }); }
            r
        }
        // BLKPG_RESIZE_PARTITION (3) and the newer ops are not implemented;
        // Linux answers EINVAL for an op it does not know.
        _ => -22,
    }
}

/// Run `f` with the backend index of `dev` when it is a whole backend disk.
fn registry_part(dev: u16, f: impl FnOnce(&DiskOps, usize)) {
    let d = match BDEVS.lock().get(dev as usize) {
        Some(e) if e.in_use => match e.backing { Backing::Disk(i) => i as usize, _ => return },
        _ => return,
    };
    if let Some(o) = ops() { f(o, d); }
}

fn registry_part_q(dev: u16, f: impl FnOnce(&DiskOps, usize) -> bool) -> bool {
    let mut r = false;
    registry_part(dev, |o, d| r = f(o, d));
    r
}

/// Partition node name: `<disk>N`, or `<disk>pN` when the disk name already
/// ends in a digit (`loop0` → `loop0p1`) — the udev rule every tool assumes.
fn part_name(disk: &[u8], pno: u32, out: &mut [u8; NAME_MAX]) -> Option<usize> {
    let mut n = disk.len();
    if n >= NAME_MAX { return None; }
    out[..n].copy_from_slice(disk);
    if disk[n - 1].is_ascii_digit() {
        if n + 1 >= NAME_MAX { return None; }
        out[n] = b'p';
        n += 1;
    }
    let mut d = [0u8; 10];
    let mut i = 0;
    let mut v = pno;
    if v == 0 { d[0] = b'0'; i = 1; }
    while v > 0 { d[i] = b'0' + (v % 10) as u8; i += 1; v /= 10; }
    if n + i > NAME_MAX { return None; }
    while i > 0 { i -= 1; out[n] = d[i]; n += 1; }
    Some(n)
}

fn add_partition(dev: u16, pno: u32, start: i64, length: i64) -> isize {
    if start < 0 || length <= 0 { return -22; }
    let (start, length) = (start as u64, length as u64);
    let mut b = BDEVS.lock();
    let d = dev as usize;
    if d >= MAX_BDEV || !b[d].in_use { return -6; }
    // Only a whole device can carry partitions.
    if let Backing::Part { .. } = b[d].backing { return -22; }
    if start + length > b[d].size { return -22; }
    // Existing partition with the same number, or an overlap: Linux answers
    // EBUSY for both, and `remove_kernel_partitions` runs first precisely so
    // that this cannot fire on the happy path.
    for e in b.iter() {
        if !e.in_use { continue; }
        if let Backing::Part { parent, pno: p } = e.backing {
            if parent as u16 != dev { continue; }
            if p == pno { return -16; }
            if start < e.start + e.size && e.start < start + length { return -16; }
        }
    }
    let mut name = [0u8; NAME_MAX];
    let nlen = match part_name(b[d].name(), pno, &mut name) { Some(n) => n, None => return -22 };
    let (major, base_minor, lbs, removable, ro, private) = (b[d].major, b[d].minor, b[d].lbs, b[d].removable, b[d].ro, b[d].private);
    let new = BDev {
        in_use: true,
        seq: 0,
        name,
        nlen: nlen as u8,
        backing: Backing::Part { parent: dev as u16, pno },
        start,
        size: length,
        lbs,
        major,
        // A loop's index is its minor, so base+pno would be another loop's number: the rdev-keyed /dev instance resolves by it.
        minor: if matches!(b[d].backing, Backing::Loop(_)) { 0x400 + base_minor * 16 + pno } else { base_minor + pno },
        removable,
        ro,
        special: false,
        private,
        ident: None,
        sys_parent: "",
        product: ("", ""),
    };
    if place(&mut b, new).is_some() { 0 } else { -28 } // ENOSPC
}

fn del_partition(dev: u16, pno: u32) -> isize {
    let mut b = BDEVS.lock();
    let found = b.iter().position(|e| {
        e.in_use && matches!(e.backing, Backing::Part { parent, pno: p }
                             if parent as u16 == dev && p == pno)
    });
    match found {
        // Linux bdev_del_partition: EBUSY while the partition is open.
        Some(i) if crate::blk_open_count(i as u16) != 0 => -16,
        Some(i) => { b[i] = BDev::empty(); 0 }
        None => -6, // ENXIO, as Linux reports for a partition that is not there
    }
}

/// Drop every partition node of `dev` (a loop detach invalidates them all). False, and nothing done, when one is open.
fn drop_partitions_of(dev: u16) -> bool {
    let mut b = BDEVS.lock();
    let of_dev = |e: &BDev| e.in_use && matches!(e.backing, Backing::Part { parent, .. } if parent as u16 == dev);
    if b.iter().enumerate().any(|(i, e)| of_dev(e) && crate::blk_open_count(i as u16) != 0) { return false; }
    for e in b.iter_mut().filter(|e| of_dev(e)) { *e = BDev::empty(); }
    true
}

/// True when any partition node of whole device `dev` has an open fd.
fn any_partition_open(dev: u16) -> bool {
    let b = BDEVS.lock();
    b.iter().enumerate().any(|(i, e)| e.in_use
        && matches!(e.backing, Backing::Part { parent, .. } if parent as u16 == dev)
        && crate::blk_open_count(i as u16) != 0)
}

/// `/proc/partitions`, Linux format: header, blank line, then each whole disk
/// followed by its partitions as `%4d %7d %10llu name` in 1 KiB blocks.
/// Output stops at a line boundary when `buf` is full. Returns the length.
pub fn proc_partitions(buf: &mut [u8]) -> usize {
    use core::fmt::Write;
    struct W<'a> { b: &'a mut [u8], n: usize }
    impl Write for W<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            if self.n + s.len() > self.b.len() { return Err(core::fmt::Error); }
            self.b[self.n..self.n + s.len()].copy_from_slice(s.as_bytes());
            self.n += s.len();
            Ok(())
        }
    }
    let mut w = W { b: buf, n: 0 };
    let _ = w.write_str("major minor  #blocks  name\n\n");
    let b = synced();
    for (i, e) in b.iter().enumerate() {
        if !e.in_use || e.special || e.size == 0 || matches!(e.backing, Backing::Part { .. }) { continue; }
        let mark = w.n;
        if write!(w, "{:4} {:7} {:10} {}\n", e.major, e.minor, e.size / 1024,
                  core::str::from_utf8(e.name()).unwrap_or("?")).is_err() { w.n = mark; break; }
        for p in b.iter() {
            if !p.in_use || p.size == 0 { continue; }
            if !matches!(p.backing, Backing::Part { parent, .. } if parent as usize == i) { continue; }
            let mark = w.n;
            if write!(w, "{:4} {:7} {:10} {}\n", p.major, p.minor, p.size / 1024,
                      core::str::from_utf8(p.name()).unwrap_or("?")).is_err() { w.n = mark; return w.n; }
        }
    }
    w.n
}

/// `/proc/diskstats`, Linux 5.5+ layout: `major minor name` and 17 counters
/// (reads, writes, discards, flushes: ios, merges, sectors, ticks; in flight,
/// io ticks, weighted ticks). Read/write ios and sectors are real counts of
/// completed backend requests (raw nodes and the mounted filesystems alike); a
/// whole disk also includes the I/O of its partitions, as on Linux. Read/write/flush
/// ms, in-flight, io_ticks and time_in_queue come from the shared block layer's
/// accounting. Read merges are 0 (the layer never merges reads). Stops at a line boundary when `buf` is full.
pub fn proc_diskstats(buf: &mut [u8]) -> usize {
    use core::fmt::Write;
    struct W<'a> { b: &'a mut [u8], n: usize }
    impl Write for W<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            if self.n + s.len() > self.b.len() { return Err(core::fmt::Error); }
            self.b[self.n..self.n + s.len()].copy_from_slice(s.as_bytes());
            self.n += s.len();
            Ok(())
        }
    }
    let mut w = W { b: buf, n: 0 };
    let b = synced();
    let o = ops();
    for e in b.iter() {
        if !e.in_use || e.special || e.size == 0 { continue; }
        let mut st = [0u64; 11];
        let mut wm = 0u64;
        let mut ds = [0u64; 3];
        if let Some(o) = o {
            for k in (0..(o.disk_slots)()).filter_map(o.disk_at) {
                let d = match (o.describe)(k) { Some(d) => d, None => continue };
                if d.gone { continue; }
                let mine = match e.backing {
                    // A whole disk: itself plus its partitions (as on Linux).
                    Backing::Disk(i) => k == i as usize || d.parent == Some(i as usize),
                    Backing::Part { .. } => d.parent.is_some() && d.name[..d.nlen as usize] == *e.name(),
                    Backing::Loop(_) => false,
                };
                if !mine { continue; }
                let q = (o.io_stats)(k);
                for j in 0..11 { st[j] += q[j]; }
                wm += (o.io_merges)(k);
                let q = (o.io_discards)(k);
                for j in 0..3 { ds[j] += q[j]; }
            }
        }
        let mark = w.n;
        // reads: ios merges sectors ms; writes: same; in flight, io ticks, time in queue;
        // discards: ios merges sectors ms; flushes: ios ms.
        if write!(w, "{:4} {:7} {} {} 0 {} {} {} {} {} {} {} {} {} {} 0 {} {} {} {}\n", e.major, e.minor,
                  core::str::from_utf8(e.name()).unwrap_or("?"), st[0], st[1], st[4], st[2], wm, st[3], st[5],
                  st[8], st[9], st[10], ds[0], ds[1], ds[2], st[6], st[7]).is_err() { w.n = mark; break; }
    }
    w.n
}

/// Read sectors (512 B) summed over every device entry (counters are per entry; partitions roll up only on display).
pub fn total_read_sectors() -> u64 {
    let o = match ops() { Some(o) => o, None => return 0 };
    let mut sec = 0u64;
    for k in (0..(o.disk_slots)()).filter_map(o.disk_at) {
        if let Some(d) = (o.describe)(k) { if !d.gone { sec += (o.io_stats)(k)[1]; } }
    }
    sec
}
