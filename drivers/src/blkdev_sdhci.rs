//! `drivers::blkdev` on rpi5/raspi4b: the SD-card driver, selected at compile
//! time exactly as before (no PCI, no USB, no runtime registry on these
//! boards). The block façade is `sdhci`'s own functions, re-exported
//! unchanged; this file only adds the name/root helpers the kernel's
//! `sys_mount` and the VFS `DiskOps` call on every build, answering them with
//! the fixed virtio-style naming the SD driver already mirrors (the card is
//! index 1, i.e. `vdb` — see `sdhci::init`).
//!
//! Mounted loop devices are in the runtime registry of the other builds (`blkreg`), which has nothing else in it here. Its indices
//! begin after those of the SD devices; every function that takes an index passes one of them on (`up`). `device_count` and `id_at` count only
//! the SD devices.

use crate::blkreg as reg;
pub use crate::sdhci::{device_count, init};

/// Is `idx` an entry of the registry (a loop device)?
#[inline]
fn up(idx: usize) -> bool { idx >= reg::RESERVED }

pub fn has_f2fs(dev_idx: usize) -> bool { if up(dev_idx) { reg::has_f2fs(dev_idx) } else { crate::sdhci::has_f2fs(dev_idx) } }
pub fn info(dev_idx: usize) -> Option<crate::BlkDevInfo> { if up(dev_idx) { reg::info(dev_idx) } else { crate::sdhci::info(dev_idx) } }
pub fn read_only(dev_idx: usize) -> bool { if up(dev_idx) { reg::read_only(dev_idx) } else { crate::sdhci::read_only(dev_idx) } }
/// Read-only by itself, not through a fence: an SD card has no fence.
pub fn read_only_disk(dev_idx: usize) -> bool { if up(dev_idx) { reg::read_only_disk(dev_idx) } else { crate::sdhci::read_only(dev_idx) } }
/// The SD card has a write window instead (`sdhci`); every other disk as on the other boards.
pub fn set_access(idx: usize, a: crate::blockdev::Access) -> bool { up(idx) && reg::set_access(idx, a) }
/// The root is on the SD card here.
pub fn boot_root_access(_idx: usize, _cmdline: Option<&str>, _boot: Option<BootDisk>) {}

const SD_BLOCK: usize = 4096;
/// SD I/O lights the Pi 5 ACT LED (DTB `led-act` trigger `mmc0`).
#[inline]
fn act() {
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    crate::pi5_board::act_activity();
}
/// `/proc/diskstats` counters, same struct and semantics as the generic
/// `blkdev` (counted on success, 512-byte sectors).
static IO_STATS: crate::iostats::IoStats<8> = crate::iostats::IoStats::new();
#[inline]
fn counted(dev_idx: usize, write: bool, bytes: usize, f: impl FnOnce() -> bool) -> bool {
    // As in the generic `blkdev`: the per-thread count of device reads is what makes a page fault a major one.
    if !write { sched::note_block_read(); }
    let k = if write { crate::iostats::Kind::Write } else { crate::iostats::Kind::Read };
    IO_STATS.timed(dev_idx, k, bytes, f)
}
/// Commit the card's write cache, counted as a flush.
pub fn flush(dev_idx: usize) -> bool {
    if up(dev_idx) { return reg::flush(dev_idx); }
    IO_STATS.timed(dev_idx, crate::iostats::Kind::Flush, 0, || crate::sdhci::flush(dev_idx))
}
pub fn read_block(dev_idx: usize, blk: u64, buf: &mut [u8; SD_BLOCK]) -> bool {
    if up(dev_idx) { return reg::read_block(dev_idx, blk, buf); }
    act();
    counted(dev_idx, false, SD_BLOCK, || crate::sdhci::read_block(dev_idx, blk, buf))
}
pub fn read_blocks(dev_idx: usize, blk: u64, buf: &mut [u8]) -> bool {
    if up(dev_idx) { return reg::read_blocks(dev_idx, blk, buf); }
    act();
    let n = buf.len();
    counted(dev_idx, false, n, || crate::sdhci::read_blocks(dev_idx, blk, buf))
}
pub fn write_block(dev_idx: usize, blk: u64, buf: &[u8; SD_BLOCK]) -> bool {
    if up(dev_idx) { return reg::write_block(dev_idx, blk, buf); }
    act();
    counted(dev_idx, true, SD_BLOCK, || crate::sdhci::write_block(dev_idx, blk, buf))
}
pub use crate::blockdev::{
    is_f2fs_block0, parse_root_arg, BlkBuf, BlkErr, BlkReq, BlockDevice, BootDisk, DiskDesc, RootErr, NAME_MAX,
};

const PATHS: [&str; 8] = [
    "/dev/vda", "/dev/vdb", "/dev/vdc", "/dev/vdd",
    "/dev/vde", "/dev/vdf", "/dev/vdg", "/dev/vdh",
];

/// Index of `vd<letter>`, if that index exists.
pub fn lookup_name(name: &str) -> Option<usize> {
    let b = name.as_bytes();
    if b.len() == 3 && &b[..2] == b"vd" && b[2].is_ascii_lowercase() {
        let i = (b[2] - b'a') as usize;
        if i < device_count() && !crate::sdhci::is_whole_card(i) { return Some(i); }
    }
    None
}

pub fn dev_path(idx: usize) -> &'static str {
    if up(idx) { return reg::dev_path(idx); }
    if crate::sdhci::is_whole_card(idx) { return "/dev/mmcblk0"; }
    PATHS.get(idx).copied().unwrap_or("/dev/?")
}

pub fn describe(idx: usize) -> Option<DiskDesc> {
    if up(idx) { return reg::describe(idx); }
    if idx >= device_count() || idx >= PATHS.len() { return None; }
    let mut name = [0u8; NAME_MAX];
    let whole = crate::sdhci::is_whole_card(idx);
    let nlen = if whole {
        name[..7].copy_from_slice(b"mmcblk0");
        7
    } else {
        name[..3].copy_from_slice(&PATHS[idx].as_bytes()[5..8]);
        3
    };
    Some(DiskDesc {
        name,
        nlen,
        parent: None,
        pno: 0,
        start_bytes: 0,
        bytes: info(idx).map_or(0, |i| i.total_blocks * 4096), // 0 = unknown
        sector_size: 512,
        removable: false,
        read_only: read_only(idx),
        gone: false,
        special: crate::sdhci::is_boot_fat(idx),
        // The whole card: the VFS scans its MBR into mmcblk0p1..p4 itself.
        class: if whole { "mmcblk" } else { "vd" },
        ordinal: if whole { 0 } else { idx as u16 },
        sys_parent: crate::sdhci::sys_parent(),
        product: ("", ""),
    })
}

static HINT_WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// True if the card at `idx` is f2fs with volume label `label` (UTF-16LE
/// `volume_name`, byte 124 of the superblock; ASCII labels only).
fn label_is(idx: usize, label: &str) -> bool {
    const NAME: usize = 1024 + 124;
    let l = label.as_bytes();
    if l.is_empty() || l.len() >= 512 || idx >= device_count() { return false; }
    let mut buf = alloc::vec![0u8; 4096];
    if !read_blocks(idx, 0, &mut buf) || !is_f2fs_block0(&buf) { return false; }
    let u = |i: usize| u16::from_le_bytes([buf[NAME + 2 * i], buf[NAME + 2 * i + 1]]);
    l.iter().enumerate().all(|(i, &c)| u(i) == c as u16) && u(l.len()) == 0
}

/// `/dev/root` on this board: `root=/dev/vdX` or `root=LABEL=<f2fs label>`
/// when it names the card, else the card at index 1 if it holds f2fs.
///
/// The card is probed synchronously in `sdhci::init`, before userspace runs,
/// and nothing hotplugs here, so a `root=` that names nothing now never will.
/// Answering `NotFound` for it made init wait its full 30 s for a root that
/// was already present: with no cmdline.txt the Pi firmware appends its own
/// default `root=/dev/mmcblk0p2 rootfstype=ext4 rootwait`. Such a hint is
/// logged once and the card is used. Any other unresolved `root=` (an unknown
/// form, `PARTUUID=`, another `/dev/` name, a LABEL the card lacks) is `NotFound`.
pub fn resolve_root(cmdline: Option<&str>, _boot: Option<BootDisk>) -> Result<usize, RootErr> {
    if let Some(spec) = cmdline.and_then(parse_root_arg) {
        match crate::blockdev::root_form(spec) {
            crate::blockdev::RootForm::Dev(name) => {
                if let Some(i) = lookup_name(name).filter(|&i| !read_only(i)) { return Ok(i); }
                // The Pi firmware's own default (no cmdline.txt) is the one
                // hint that names no device here and is still the card.
                if !name.starts_with("mmcblk0p") { return Err(RootErr::NotFound); }
            }
            crate::blockdev::RootForm::Label(label) => {
                if label_is(1, label) && !read_only(1) { return Ok(1); }
                return Err(RootErr::NotFound);
            }
            // PARTUUID=, UUID=, a typo: nothing here can verify them.
            _ => return Err(RootErr::NotFound),
        }
        if !HINT_WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            crate::pci::serial_debug("[BLK] root=");
            crate::pci::serial_debug(spec);
            crate::pci::serial_debug(" names no device on this board; using the SD card\n");
        }
    }
    if 1 < device_count() && has_f2fs(1) && !read_only(1) { Ok(1) } else { Err(RootErr::NotFound) }
}

/// The SD path has no runtime registration of disks; always `Unsupported`.
pub fn register(_dev: &'static dyn BlockDevice) -> Result<usize, BlkErr> {
    Err(BlkErr::Unsupported)
}

pub fn register_plugged(_dev: alloc::sync::Arc<dyn BlockDevice>) -> Result<usize, BlkErr> { Err(BlkErr::Unsupported) }
/// The one kind of disk that comes and goes here.
pub use reg::register_stacked;

/// No log partition support on the SD-card boards.
pub fn find_log_partition(_boot: Option<BootDisk>) -> Option<usize> { None }

/// Partition-table identity of whole disk `idx`: the SD path does not record one.
pub fn disk_id_of(_idx: usize) -> Option<BootDisk> { None }
// Access by sector: loop devices only.
pub fn raw_geometry(idx: usize) -> Option<(u32, u64)> { if up(idx) { reg::raw_geometry(idx) } else { None } }
pub fn raw_read(idx: usize, byte_off: u64, buf: &mut [u8]) -> bool { up(idx) && reg::raw_read(idx, byte_off, buf) }
pub fn raw_write(idx: usize, byte_off: u64, buf: &[u8], panic_path: bool) -> bool { up(idx) && reg::raw_write(idx, byte_off, buf, panic_path) }
pub fn raw_flush(idx: usize) -> bool { up(idx) && reg::raw_flush(idx) }
/// The SD card is fixed and USB disks never register on this build, so
/// there is nothing to unplug; a loop device goes with its last mount.
pub fn remove_disk(idx: usize) -> usize { if up(idx) { reg::remove_disk(idx) } else { 0 } }
pub fn remove_disk_sync(idx: usize, ms: u64) -> (usize, bool) { if up(idx) { reg::remove_disk_sync(idx, ms) } else { (0, true) } }
pub use reg::{claim_eject, claim_mount, intern_name, DiskClaim};
/// Nothing is ejected on this build.
pub fn start_stop(_idx: usize, _op: u8) -> isize { -25 }

/// FUA/PREFLUSH variant. The SD card path has no native FUA: PREFLUSH = flush
/// first, FUA = flush after (a flush is a real CMD13 program-done wait).
pub fn write_blocks_flags(dev_idx: usize, blk: u64, buf: &[u8], flags: u32) -> bool {
    if up(dev_idx) { return reg::write_blocks_flags(dev_idx, blk, buf, flags); }
    if flags & crate::blockdev::WRITE_PREFLUSH != 0 && !flush(dev_idx) { return false; }
    if !write_blocks(dev_idx, blk, buf) { return false; }
    if flags & crate::blockdev::WRITE_FUA != 0 { return flush(dev_idx); }
    true
}

/// Multi-block write: the controller is driven one block at a time (PIO),
/// so this is a loop over `write_block`. `false` on a short buffer or the
/// first failing block.
pub fn write_blocks(dev_idx: usize, blk: u64, buf: &[u8]) -> bool {
    if up(dev_idx) { return reg::write_blocks(dev_idx, blk, buf); }
    const BS: usize = 4096;
    if buf.is_empty() || buf.len() % BS != 0 { return false; }
    act();
    counted(dev_idx, true, buf.len(), || crate::sdhci::write_blocks(dev_idx, blk, buf))
}

/// Nothing is ever unplugged on this build (see `remove_disk`).
pub fn registry_generation() -> usize { device_count() }
/// Index of the entry in slot `slot`: here they are the same.
pub fn id_at(slot: usize) -> Option<usize> { (slot < device_count()).then_some(slot) }

/// `blk.rw=` policy: the SD facade has no per-disk write policy (boot FAT is read-only by construction).
pub fn set_rw_list(_cmdline: &str) {}

/// Flush every SD device before reboot/poweroff: `(ok, failed)`. Empty
/// slots of the sparse device table (slot 0) are skipped, not failures.
pub fn flush_all_disks() -> (usize, usize) {
    let t = flush_all_disks_tally();
    (t.ok + t.unsupported, t.failed)
}

pub fn flush_all_disks_tally() -> crate::flush_logic::FlushTally {
    let mut t = crate::flush_logic::FlushTally::default();
    for i in 0..device_count() {
        let present = crate::sdhci::device_present(i);
        let ok = present && flush(i);
        if let Some(r) = crate::flush_logic::slot_flush_result(present, ok) {
            if r == crate::flush_logic::FlushResult::Failed {
                crate::pci::serial_debug("[REBOOT] disk flush failed: ");
                crate::pci::serial_debug(dev_path(i));
                crate::pci::serial_debug("\n");
            }
            t.add(r);
        }
    }
    t
}

/// `LABEL=` / `UUID=` / `PARTUUID=` mount sources are not resolved on the SD-card
/// build (no partition registry): `None` lets the caller fall back to a
/// plain device path.
pub fn resolve_source(_spec: &str, _cmdline: Option<&str>, _boot: Option<BootDisk>)
    -> Option<Result<usize, RootErr>>
{
    None
}

/// No-op on the rpi5 SDHCI backend: writes are synchronous, nothing to drain.
pub fn pm_freeze(_timeout_ms: u64) -> Result<alloc::string::String, alloc::string::String> {
    Ok(alloc::string::String::from("sdhci: nothing to freeze"))
}

pub fn pm_thaw() -> Result<alloc::string::String, alloc::string::String> {
    Ok(alloc::string::String::from("sdhci: nothing to thaw"))
}

/// `/dev/<name>` of device `idx`. The SD facade has no partition registry
/// (the boot-FAT window, vdc, is its own device index, never a child of vdb),
/// so a family is just the device itself.
pub fn family_paths(idx: usize) -> alloc::vec::Vec<&'static str> {
    if up(idx) { return reg::family_paths(idx); }
    if idx < device_count() && idx < PATHS.len() { alloc::vec![dev_path(idx)] } else { alloc::vec::Vec::new() }
}

/// As `family_paths`.
pub fn family_ids(idx: usize) -> alloc::vec::Vec<usize> { if idx < device_count() { alloc::vec![idx] } else { alloc::vec::Vec::new() } }

/// No per-disk write policy on the SD facade (see `set_rw_list`).
pub fn rw_list_active() -> bool { false }

/// No partition registry, hence no f2fs label lookup.
pub fn f2fs_label_is(_idx: usize, _label: &str) -> bool { false }

/// Absolute byte range of device `idx` the mounted root filesystem occupies.
pub fn busy_range(idx: usize) -> Option<(u64, u64)> { if up(idx) { None } else { crate::sdhci::busy_range(idx) } }

/// Would a raw write of `len` bytes at `off` of device `idx` overlap the mounted root? (The facade has
/// one busy range per device.)
pub fn busy_hits(idx: usize, off: u64, len: usize) -> bool {
    len != 0 && busy_range(idx).map_or(false, |(s, l)| off < s.saturating_add(l) && s < off.saturating_add(len as u64))
}
/// Test hook stubs (no registry on the SD facade; ktest skips before using them).
#[doc(hidden)]
pub fn root_override(_idx: usize, _fs_bytes: u64) -> (usize, u64) { (usize::MAX, 0) }
#[doc(hidden)]
pub fn root_override_restore(_old: (usize, u64)) {}

// Runtime partition-table changes (BLKPG/BLKRRPART): the SD-card path has no
// kernel registry to update; the VFS owns its partition nodes.
pub fn part_add(_disk: usize, _pno: u32, _start: u64, _bytes: u64) -> Result<usize, BlkErr> { Err(BlkErr::Unsupported) }
pub fn part_del(_disk: usize, _pno: u32) -> bool { false }
pub fn rescan(_idx: usize) -> Result<(), BlkErr> { Err(BlkErr::Unsupported) }
pub fn part_indices(_disk: usize) -> alloc::vec::Vec<usize> { alloc::vec::Vec::new() }

/// See [`crate::iostats::NSTAT`] for the layout; device `dev_idx`.
pub fn io_stats(dev_idx: usize) -> [u64; crate::iostats::NSTAT] { if up(dev_idx) { reg::io_stats(dev_idx) } else { IO_STATS.get(dev_idx) } }

/// `[ios, sectors, ms]` of the discards.
pub fn io_discards(dev_idx: usize) -> [u64; 3] { if up(dev_idx) { reg::io_discards(dev_idx) } else { IO_STATS.discards(dev_idx) } }

/// A sector is the unit an SDHC card erases, a block that of everything else here.
const DISCARD_SECTORS: u32 = 8;

/// SD: only the root file system's partition, and only with `sdhci.discard=1` on a card that has it (`sdhci::discard_limits`).
pub fn discard_info(idx: usize) -> Option<[u64; 3]> {
    if up(idx) { return reg::discard_info(idx); }
    let (_, max) = crate::sdhci::discard_limits(idx)?;
    Some([DISCARD_SECTORS as u64 * 512, 0, max as u64 * 512])
}
/// As the registry's `raw_discard`: whole units inside the range, `allowed` asked before every command, ended by a fatal signal.
pub fn raw_discard(idx: usize, byte_off: u64, len: u64, allowed: &dyn Fn(u64, u64) -> bool) -> Result<(), RawWriteErr> {
    if up(idx) { return reg::raw_discard(idx, byte_off, len, allowed); }
    if len == 0 { return Ok(()); }
    if byte_off % 512 != 0 || len % 512 != 0 { return Err(RawWriteErr::Unaligned); }
    let Some((bytes, max)) = crate::sdhci::discard_limits(idx) else { return Err(RawWriteErr::Io(BlkErr::Unsupported)) };
    let limits = crate::blockdev::DiscardLimits { granularity: DISCARD_SECTORS, alignment: 0, max };
    if byte_off.checked_add(len).map_or(true, |e| e > bytes) { return Err(RawWriteErr::OutOfRange); }
    if crate::sdhci::read_only(idx) { return Err(RawWriteErr::ReadOnly); }
    for (k, (at, n)) in crate::discard::pieces(byte_off / 512, len / 512, limits, 512).enumerate() {
        if k > 0 && sched::signal::fatal_signal_pending() { break; }
        if !allowed(at * 512, n as u64 * 512) { return Err(RawWriteErr::Fenced); }
        let mut res = Ok(());
        let _finish = sched::ksync::MustFinish::new(); // per command, so that a killed task ends between two
        IO_STATS.timed(idx, crate::iostats::Kind::Discard, n as usize * 512, || {
            res = crate::sdhci::discard(idx, at, n);
            res.is_ok()
        });
        res.map_err(RawWriteErr::Io)?;
    }
    Ok(())
}

/// Writes absorbed into another request; the SD path never merges.
pub fn io_write_merges(_dev_idx: usize) -> u64 { 0 }

/// Outcome of [`rw_pages`] (mirrors `blkdev::ZcRes`; the SD path has no zero-copy transfer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZcRes { Done, NoZc, Failed, Hung(u64) }

/// Zero-copy page I/O is not offered on the SD path: the caller bounces through `read_blocks`/`write_blocks`.
pub fn rw_pages(_dev_idx: usize, _write: bool, _blk: u64, _pages: &[u64]) -> ZcRes { ZcRes::NoZc }

/// No device DMA outlives a request on the SD path.
pub fn dma_epoch(_dev_idx: usize) -> u64 { 0 }

// The file systems that go by sectors (XFS, FAT, ext4) and their write fence: on loop devices only. An SD device has no raw access, so it is
// in none of these: `fence_ro` does nothing for it and `raw_write_flags` knows no such device.
pub fn has_xfs(dev_idx: usize) -> bool { up(dev_idx) && reg::has_xfs(dev_idx) }
pub fn fence_ro(idx: usize) { if up(idx) { reg::fence_ro(idx) } }
pub fn unfence(idx: usize) { if up(idx) { reg::unfence(idx) } }
pub fn is_fenced(idx: usize) -> bool { up(idx) && reg::is_fenced(idx) }
pub use crate::blockdev::RawWriteErr;
pub use reg::{fence_owned, fence_owner_valid, fence_release, queues, raw_discard_by, raw_write_batch, raw_write_flags, FenceOwner};

/// Write plug with the same API as the registry-backed `blkdev::Batch`. The SD card is driven
/// by PIO one block at a time and has no queueing, so every write completes before `write`
/// returns and `finish` only reports what failed.
#[must_use = "call finish() and check its result"]
pub struct Batch<'a> {
    idx: usize,
    accepted: usize,
    failed: usize,
    first_failed: usize,
    _buf: core::marker::PhantomData<&'a [u8]>,
}

impl<'a> Batch<'a> {
    pub fn new(dev_idx: usize) -> Option<Batch<'a>> { Some(Batch { idx: dev_idx, accepted: 0, failed: 0, first_failed: 0, _buf: core::marker::PhantomData }) }
    pub fn with_limit(dev_idx: usize, _limit_bytes: usize) -> Option<Batch<'a>> { Self::new(dev_idx) }
    pub fn is_queued(&self) -> bool { false }
    pub fn write(&mut self, blk: u64, buf: &'a [u8]) -> bool {
        if buf.is_empty() || buf.len() % 4096 != 0 { return false; }
        let n = self.accepted;
        self.accepted += 1;
        if !write_blocks(self.idx, blk, buf) {
            if self.failed == 0 { self.first_failed = n; }
            self.failed += 1;
        }
        true
    }
    pub fn finish(self) -> Result<(), (usize, usize)> {
        if self.failed == 0 { Ok(()) } else { Err((self.first_failed, self.failed)) }
    }
    pub fn submits(&self) -> u64 { self.accepted as u64 }
}
