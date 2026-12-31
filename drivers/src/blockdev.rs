//! Block-device types shared by every backend and the disk registry (`blkdev.rs`).
//!
//! Always compiled, so a driver can implement [`BlockDevice`] regardless of
//! which façade the build selects as `drivers::blkdev`.

/// What [`BlockDevice::set_access`] is asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    ReadOnly,
    Writable,
    /// The disk holds the booted root: the driver decides by its own rule whether that makes it writable.
    BootRoot,
}

/// A whole disk as a driver presents it to the block registry.
///
/// Addressing is in the device's own logical sectors. Buffers passed to
/// `read_sectors`/`write_sectors` are always a non-zero multiple of
/// `sector_size()` bytes and may be arbitrarily long: the implementation
/// splits them into whatever transfer size its hardware supports.
///
/// **Locking contract:** methods take `&self` and may be called concurrently
/// from several threads; each device serializes its own requests (typically a
/// `spin::Mutex` around its queue state). The registry never holds a global
/// lock while calling into a device.
pub trait BlockDevice: Send + Sync {
    /// Logical sector size in bytes: 512 or 4096 (must divide 4096).
    fn sector_size(&self) -> u32;
    /// Capacity in logical sectors; 0 when the device cannot tell.
    fn capacity_sectors(&self) -> u64;
    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlkErr>;
    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr>;
    /// Panic-path write: must not wait for a lock another CPU may hold
    /// forever. A device that can fail fast overrides this to `Err(Io)` when
    /// busy; the default simply calls `write_sectors`.
    fn try_write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        self.write_sectors(lba, buf)
    }
    /// Write that is on stable media when it returns (Force Unit Access): shorthand for
    /// `write_sectors_flags(.., WRITE_FUA)`.
    fn write_sectors_fua(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        self.write_sectors_flags(lba, buf, WRITE_FUA)
    }
    /// Run several requests; a device that can keep many in flight queues them all at
    /// once and the completions come back in any order. The order of the requests among
    /// themselves is unspecified (like a Linux block plug); the default runs them one by
    /// one. One result per request.
    fn submit_batch(&self, reqs: &mut [BlkReq<'_>]) -> alloc::vec::Vec<Result<(), BlkErr>> {
        reqs.iter_mut().map(|r| match &mut r.buf {
            BlkBuf::Read(b) => self.read_sectors(r.lba, b),
            BlkBuf::Write(b) => self.write_sectors(r.lba, b),
            // Segments in order, each at the next sector; the first failure ends the request.
            BlkBuf::WriteV(v) => {
                let ss = self.sector_size() as usize;
                let mut lba = r.lba;
                for seg in v.iter() {
                    self.write_sectors(lba, seg)?;
                    lba += (seg.len() / ss) as u64;
                }
                Ok(())
            }
        }).collect()
    }
    /// Largest transfer, in bytes, the device runs as ONE command (NVMe: MDTS-bounded `max_xfer`).
    /// The block-layer batch caps a merged request here, so it grows when the driver's limit does.
    fn max_transfer(&self) -> usize { 128 * 1024 }
    /// True when `submit_batch` really overlaps its requests (NVMe). Others run them one by one,
    /// so the batch plug keeps today's serial order there.
    fn queued(&self) -> bool { false }
    /// Zero-copy transfer straight to/from pinned 4096-byte pages (`pages` holds their physical
    /// addresses, `pages.len() * 4096` bytes from `lba`). `None`: this device cannot (bounce
    /// through `read_sectors`/`write_sectors` instead). `Some(Err)` is a real failure; the pages
    /// may still be a DMA target then, so the caller must not release them.
    fn rw_pages(&self, _write: bool, _lba: u64, _pages: &[u64]) -> Option<Result<(), BlkErr>> { None }
    /// Count of confirmed stops of the controller's DMA (a reset that took effect, bus mastering turned
    /// off). A zero-copy request that failed with [`BlkErr::Hung`] holds its pages until this exceeds the
    /// value read after the failure: a stop before that was before the command's last submission and says
    /// nothing about it. Devices without such a count never advance it (pages stay pinned).
    fn dma_epoch(&self) -> u64 { 0 }
    /// Commit any volatile write cache to stable media (Linux `REQ_PREFLUSH`
    /// without data). **Contract:** when this returns `Ok`, every write that
    /// COMPLETED (its `write_sectors` returned) before `flush` was called is
    /// durable. Writes still in flight at the time are not covered. A device
    /// with no volatile cache (`has_volatile_cache() == false`) returns `Ok`
    /// without doing work: that is accurate, not a shortcut. A device that
    /// has a cache must never return `Ok` without committing it.
    fn flush(&self) -> Result<(), BlkErr>;
    /// True when a completed write may still sit in a volatile cache, so
    /// `flush` has real work to do. Default true (the safe assumption).
    fn has_volatile_cache(&self) -> bool { true }
    /// True when the device can make a single write durable by itself
    /// (Linux `REQ_FUA`: NVMe FUA bit, SCSI FUA). Default false: FUA is
    /// emulated as write + flush.
    fn supports_fua(&self) -> bool { false }
    /// Write with durability flags (`WRITE_PREFLUSH` | `WRITE_FUA`), the
    /// semantics of Linux `REQ_PREFLUSH` / `REQ_FUA`:
    ///
    /// * `WRITE_PREFLUSH`: every write completed before this request is durable
    ///   before this write starts (flush first, then write).
    /// * `WRITE_FUA`: when this write completes `Ok`, its own data is durable.
    ///
    /// The default emulates both with `flush` around a plain write, and skips
    /// the flushes on a device with no volatile cache. A device with native
    /// FUA overrides this and sets the bit on the command.
    fn write_sectors_flags(&self, lba: u64, buf: &[u8], flags: u32) -> Result<(), BlkErr> {
        let volatile = self.has_volatile_cache();
        if flags & WRITE_PREFLUSH != 0 && volatile { self.flush()?; }
        self.write_sectors(lba, buf)?;
        if flags & WRITE_FUA != 0 && volatile && !self.supports_fua() { self.flush()?; }
        Ok(())
    }
    /// Tell the device that `nsect` sectors from `lba` hold nothing of value (Linux `REQ_OP_DISCARD`: NVMe
    /// Deallocate). What they read as afterwards is the device's choice. `Unsupported`: it cannot, nothing happened.
    fn discard(&self, _lba: u64, _nsect: u32) -> Result<(), BlkErr> { Err(BlkErr::Unsupported) }
    /// What the device announces about [`Self::discard`]; `None`: it has none, or does not say enough to use it. The
    /// block layer calls `discard` only with whole granules and at most `max` sectors.
    fn discard_limits(&self) -> Option<DiscardLimits> { None }
    /// Its requests end as requests of other entries (a loop device). Those pass the suspend gate and are flushed themselves; a
    /// request that waited there while it is counted here would never let the count fall.
    fn stacked(&self) -> bool { false }
    /// Read-only for everyone but the holder of a write window (BLKWRWIN, checked by the VFS): the registry passes 4096-byte block
    /// writes on although `read_only` is true, and the driver itself refuses what it must not write.
    fn window_writes(&self) -> bool { false }
    /// True for hot-pluggable media (USB mass storage, SD readers).
    fn removable(&self) -> bool;
    /// Linux name class: `"vd"` for virtio-blk, `"sd"` for SCSI/USB mass
    /// storage, `"nvme"` for NVMe namespaces. The registry appends a letter
    /// (`sda`, `sdb`, …) unless [`Self::disk_name`] names the disk itself.
    fn name_class(&self) -> &'static str;
    /// True when the medium must not be written (write-protected stick, an
    /// NVMe disk without `nvme.rw=1`). The registry refuses every write to
    /// it and its partitions before it reaches the driver; the VFS answers
    /// EROFS and `mount` refuses a read-write mount.
    fn read_only(&self) -> bool { false }
    /// Change what [`Self::read_only`] says until the next boot. False: the driver refuses, nothing changed. The caller has
    /// checked who asks.
    fn set_access(&self, _a: Access) -> bool { false }
    /// SCSI START STOP UNIT: `op` 0 stops the drive, 1 starts it, 2 ejects the medium, 3 loads it; the write cache is
    /// flushed before 0 and 2. `None`: not a drive with that command. `Some(Ok(true))`: the medium has left.
    fn start_stop(&self, _op: u8) -> Option<Result<bool, BlkErr>> { None }
    /// A fixed disk name (`nvme0n1`) instead of `<class><letter>`.
    fn disk_name(&self) -> Option<&'static str> { None }
    /// See [`DiskDesc::special`]. Its partition table is not read either.
    fn special(&self) -> bool { false }
    /// The logical sector size to report (partition tables count in it): 512 for the SD card, whose driver takes 4096-byte
    /// blocks.
    fn logical_sector_size(&self) -> u32 { self.sector_size() }
    /// Directory below `/sys/devices` of the device the disk is on (`platform/usb1/1-3/1-3:1.0`); empty when it has none.
    /// Must not change.
    fn sys_parent(&self) -> &str { "" }
    /// Vendor and model as the device names itself; empty when unknown.
    fn product(&self) -> (&str, &str) { ("", "") }
}

/// How the registry holds a device: one that stays until the machine stops, or one that can be unplugged and is freed
/// when its entry is retired and the last request on it has returned.
pub enum DevRef<'a> { Fixed(&'a dyn BlockDevice), Plugged(alloc::sync::Arc<dyn BlockDevice>) }

impl Clone for DevRef<'_> {
    fn clone(&self) -> Self {
        match self { DevRef::Fixed(d) => DevRef::Fixed(*d), DevRef::Plugged(d) => DevRef::Plugged(d.clone()) }
    }
}
impl<'a> core::ops::Deref for DevRef<'a> {
    type Target = dyn BlockDevice + 'a;
    fn deref(&self) -> &Self::Target { match self { DevRef::Fixed(d) => *d, DevRef::Plugged(d) => &**d } }
}
impl<'a, D: BlockDevice + 'a> From<&'a D> for DevRef<'a> { fn from(d: &'a D) -> Self { DevRef::Fixed(d) } }

/// What a retired entry has in place of its device.
pub struct NoDisk;
impl BlockDevice for NoDisk {
    fn sector_size(&self) -> u32 { 512 }
    fn capacity_sectors(&self) -> u64 { 0 }
    fn read_sectors(&self, _lba: u64, _buf: &mut [u8]) -> Result<(), BlkErr> { Err(BlkErr::NoDevice) }
    fn write_sectors(&self, _lba: u64, _buf: &[u8]) -> Result<(), BlkErr> { Err(BlkErr::NoDevice) }
    fn flush(&self) -> Result<(), BlkErr> { Err(BlkErr::NoDevice) }
    fn removable(&self) -> bool { true }
    fn name_class(&self) -> &'static str { "" }
    fn read_only(&self) -> bool { true }
}

/// Discard geometry of a device, in its logical sectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscardLimits {
    /// Smallest unit the device can discard; at least 1.
    pub granularity: u32,
    /// First sector of the first whole unit.
    pub alignment: u32,
    /// Most sectors in one command.
    pub max: u32,
}

/// `write_sectors_flags`: this write's own data is durable on completion.
pub const WRITE_FUA: u32 = 1;
/// `write_sectors_flags`: all previously completed writes are durable first.
pub const WRITE_PREFLUSH: u32 = 2;
/// Why `blkdev::raw_write_flags` did not write (or did not complete the write). Never swallowed: the caller
/// decides (an XFS log write failing shuts the filesystem down).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawWriteErr {
    /// No such registry entry.
    NoDevice,
    /// The entry (or its disk) is read-only: the driver says so, or `blk.rw=` does.
    ReadOnly,
    /// A fence covers the range and the caller is not its owner (the same refusal as `raw_write`).
    Fenced,
    /// The token is not valid for this entry: wrong entry, or its fence is already lifted.
    BadOwner,
    /// Unknown flag bits.
    BadFlags,
    /// Offset or length is not a non-zero multiple of the device's sector size. The block layer never
    /// does a sub-sector read-modify-write: it could lose a concurrent writer's bytes.
    Unaligned,
    /// The range runs past the end of the entry.
    OutOfRange,
    /// The device failed or timed out. For FUA / PREFLUSH on a device without native support this
    /// includes the emulating flush.
    Io(BlkErr),
}

/// The data of one [`BlkReq`].
pub enum BlkBuf<'a> {
    /// Read into the buffer.
    Read(&'a mut [u8]),
    /// Write from the buffer.
    Write(&'a [u8]),
    /// A merged write: the segments, in order, are one contiguous run starting at the request's
    /// `lba` (each a non-zero multiple of the sector size).
    WriteV(&'a [&'a [u8]]),
}

impl BlkBuf<'_> {
    pub fn is_write(&self) -> bool { !matches!(self, BlkBuf::Read(_)) }
    /// Total bytes.
    pub fn len(&self) -> usize {
        match self { BlkBuf::Read(b) => b.len(), BlkBuf::Write(b) => b.len(), BlkBuf::WriteV(v) => v.iter().map(|s| s.len()).sum() }
    }
}

/// One request of [`BlockDevice::submit_batch`]: its length is a non-zero multiple of the sector
/// size. Plain `FUA`/`PREFLUSH` writes are never submitted here (they stay lone requests).
pub struct BlkReq<'a> {
    pub lba: u64,
    pub buf: BlkBuf<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlkErr {
    /// The device reported an error or timed out.
    Io,
    /// Request runs past the end of the device or partition.
    OutOfRange,
    /// Buffer length is zero or not a multiple of the sector size.
    BadBuffer,
    /// No such registry index.
    NoDevice,
    /// The device's sector size is not 512..=4096 dividing 4096.
    Unsupported,
    /// The registry is full.
    Full,
    /// The device is read-only (`BlockDevice::read_only`).
    ReadOnly,
    /// A zero-copy request timed out with no completion and the controller was not confirmed
    /// disabled since: the device may still DMA into the caller's pages (`BlockDevice::dma_epoch`).
    Hung,
}

/// What START STOP UNIT asks for (`BlockDevice::start_stop`'s `op`). `None` with a power condition (byte 4, bits 4-7): the
/// drive ignores START and LOEJ then, and no driver here sets power conditions.
pub fn start_stop_op(cdb: &[u8; 6]) -> Option<u8> {
    (cdb[0] == 0x1B && cdb[4] & 0xF0 == 0).then_some(cdb[4] & 3)
}

/// Which disks are being mounted from and which are being ejected or stopped: never both. A disk is named by its index.
/// `Err`: refused (EBUSY), also when the table is full.
pub struct Claims([Option<(usize, Claim)>; 32]);
#[derive(Clone, Copy, PartialEq, Eq)]
enum Claim { Mounts(u32), Ejecting }

impl Claims {
    pub const fn new() -> Claims { Claims([None; 32]) }
    fn slot(&mut self, disk: usize) -> Option<&mut Option<(usize, Claim)>> {
        let i = self.0.iter().position(|e| e.is_some_and(|e| e.0 == disk)).or_else(|| self.0.iter().position(|e| e.is_none()))?;
        self.0.get_mut(i)
    }
    /// A mount of `disk` or of a partition of it begins; several may run at once.
    pub fn mount(&mut self, disk: usize) -> Result<(), ()> {
        let s = self.slot(disk).ok_or(())?;
        *s = match *s {
            None => Some((disk, Claim::Mounts(1))),
            Some((_, Claim::Mounts(n))) => Some((disk, Claim::Mounts(n + 1))),
            Some((_, Claim::Ejecting)) => return Err(()),
        };
        Ok(())
    }
    pub fn eject(&mut self, disk: usize) -> Result<(), ()> {
        let s = self.slot(disk).ok_or(())?;
        if s.is_some() { return Err(()); }
        *s = Some((disk, Claim::Ejecting));
        Ok(())
    }
    /// The end of a successful `mount` or `eject`.
    pub fn done(&mut self, disk: usize) {
        for e in self.0.iter_mut().filter(|e| e.is_some_and(|e| e.0 == disk)) {
            *e = match *e { Some((_, Claim::Mounts(n))) if n > 1 => Some((disk, Claim::Mounts(n - 1))), _ => None };
        }
    }
}

/// Index of a registry entry in slot `slot` of a table of `N` slots, `old` being the index of the
/// slot's last entry: slot + generation * N. The first entry of a slot has generation 0, so its index
/// is the slot number. 2^24 generations fit into the `u32` for every table of up to 256 slots.
pub fn entry_id<const N: usize>(slot: usize, old: Option<u32>) -> u32 {
    let gen = old.map_or(0, |o| (o / N as u32 + 1) & 0x00FF_FFFF);
    gen * N as u32 + slot as u32
}

/// The slot of index `id` ([`entry_id`]); any number gives a slot of the table.
#[inline]
pub fn id_slot<const N: usize>(id: usize) -> usize { id % N }

/// The slot for a new registry entry: the first that never had one (`None`), else the one that was
/// retired longest ago before `now`. Each item is `(retired?, stamp when it was retired)`; stamps
/// count up and may wrap. `None` when every slot is live.
pub fn pick_slot(slots: impl Iterator<Item = Option<(bool, usize)>>, now: usize) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None; // (age, slot)
    for (i, s) in slots.enumerate() {
        match s {
            None => return Some(i),
            Some((true, at)) => {
                let age = now.wrapping_sub(at);
                if best.map_or(true, |b| age > b.0) { best = Some((age, i)); }
            }
            Some((false, _)) => {}
        }
    }
    best.map(|b| b.1)
}

#[cfg(test)]
mod slot_tests {
    extern crate std;
    use super::*;
    use std::{vec, vec::Vec};

    #[test]
    fn an_index_never_comes_back() {
        let mut seen = std::collections::BTreeSet::new();
        let mut old = None;
        for g in 0..1000u32 {
            let id = entry_id::<128>(5, old);
            assert_eq!(id_slot::<128>(id as usize), 5);
            assert!(seen.insert(id), "generation {g}");
            old = Some(id);
        }
        assert_eq!(entry_id::<128>(5, None), 5, "the first entry's index is its slot");
        assert_eq!(id_slot::<128>(usize::MAX), 127, "'no device' stays inside the table");
        // The last generation wraps to 0 and still fits.
        assert_eq!(entry_id::<128>(127, Some(0x00FF_FFFF * 128 + 127)), 127);
    }
    #[test]
    fn slots_fresh_first_then_oldest() {
        let live = Some((false, 0));
        assert_eq!(pick_slot([live, Some((true, 3)), None].into_iter(), 9), Some(2));
        assert_eq!(pick_slot([live, Some((true, 7)), Some((true, 3)), live].into_iter(), 9), Some(2));
        assert_eq!(pick_slot([live, live].into_iter(), 9), None);
        // Stamps wrap: MAX was before 1.
        assert_eq!(pick_slot([Some((true, 1)), Some((true, usize::MAX))].into_iter(), 2), Some(1));
    }
    #[test]
    fn plugging_goes_on_for_ever() {
        let mut t: Vec<Option<(bool, usize)>> = vec![None; 8];
        t[0] = Some((false, 0));
        for now in 1..1000 {
            let s = pick_slot(t.iter().copied(), now).expect("a free slot");
            assert_ne!(s, 0, "never the live one");
            t[s] = Some((true, now));
        }
    }
}

/// Longest registry name (`sdz15` and `mmcblk0p15` fit).
pub const NAME_MAX: usize = 16;

/// A registry entry as the VFS block layer needs to see it (no I/O to
/// produce, so it is safe to call with VFS locks held).
#[derive(Clone, Copy, Debug)]
pub struct DiskDesc {
    pub name: [u8; NAME_MAX],
    pub nlen: u8,
    /// Registry index of the whole disk for a partition; `None` for a disk.
    pub parent: Option<usize>,
    /// 1-based partition number (0 for a whole disk).
    pub pno: u32,
    /// Byte offset within the parent disk (0 for a whole disk).
    pub start_bytes: u64,
    /// Size in bytes (0 when unknown).
    pub bytes: u64,
    pub sector_size: u32,
    pub removable: bool,
    /// Writes are refused (`BlockDevice::read_only` of the disk).
    pub read_only: bool,
    /// `"vd"` / `"sd"` / `"nvme"` (inherited from the disk for a partition).
    pub class: &'static str,
    /// Per-class disk ordinal: vda = 0, vdb = 1, sda = 0 … (the parent's,
    /// for a partition). Drives Linux-style minor numbers in the VFS.
    pub ordinal: u16,
    /// Unplugged: the entry keeps its index but has no name or I/O.
    pub gone: bool,
    /// Boot-firmware device (Pi boot FAT): opened only by its explicit path,
    /// never listed by generic disk enumeration (/dev, /sys/class/block).
    pub special: bool,
    /// `BlockDevice::sys_parent` and `product` of the disk.
    pub sys_parent: &'static str,
    pub product: (&'static str, &'static str),
}

impl DiskDesc {
    pub fn name(&self) -> &[u8] { &self.name[..self.nlen as usize] }
}

/// Why `/dev/root` did not resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootErr {
    /// Nothing matches (yet) — the caller may retry after late enumeration.
    NotFound,
    /// More than one equally good candidate; refusing to guess.
    Ambiguous,
}

/// Identity of the disk the bootloader loaded the kernel from (Limine
/// `ExecutableFileRequest`): MBR disk signature or GPT disk GUID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootDisk {
    Mbr(u32),
    Gpt([u8; 16]),
}

pub const F2FS_MAGIC: u32 = 0xF2F5_2010;
/// Byte offset of the f2fs superblock magic within the volume's first block.
pub const F2FS_SB_OFFSET: usize = 1024;

/// True when `block0` (the first 4096 bytes of a volume) carries f2fs magic.
pub fn is_f2fs_block0(block0: &[u8]) -> bool {
    block0.len() >= F2FS_SB_OFFSET + 4
        && u32::from_le_bytes(block0[F2FS_SB_OFFSET..F2FS_SB_OFFSET + 4].try_into().unwrap())
            == F2FS_MAGIC
}

/// The UUID of a file system, as `UUID=` in /etc/fstab spells it (`blkid`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsUuid {
    /// f2fs, XFS: 32 hex digits with dashes.
    Full([u8; 16]),
    /// FAT, exFAT: the volume serial number, `XXXX-XXXX`.
    Serial(u32),
}

impl FsUuid {
    /// Is `id` this UUID? The case of the digits does not matter, their number and the dashes do.
    pub fn matches(&self, id: &str) -> bool {
        // (value of each byte in the order they are written, positions of the dashes)
        let serial;
        let (bytes, dashes): (&[u8], &[usize]) = match self {
            FsUuid::Full(b) => (b, &[8, 13, 18, 23]),
            FsUuid::Serial(n) => { serial = n.to_be_bytes(); (&serial, &[4]) }
        };
        let id = id.as_bytes();
        if id.len() != bytes.len() * 2 + dashes.len() { return false; }
        let mut digits = bytes.iter().flat_map(|b| [b >> 4, b & 15]);
        id.iter().enumerate().all(|(i, &c)| if dashes.contains(&i) { c == b'-' }
            else { digits.next().map(u32::from) == (c as char).to_digit(16) })
    }
}

/// The UUID of the file system whose first 4096 bytes are `head`; None: not f2fs, XFS, FAT or exFAT, or it has none.
pub fn fs_uuid(head: &[u8]) -> Option<FsUuid> {
    if head.len() < 4096 { return None; }
    let full = |at: usize| {
        let b: [u8; 16] = head[at..at + 16].try_into().unwrap();
        if b == [0; 16] { None } else { Some(FsUuid::Full(b)) }
    };
    let serial = |at: usize| Some(FsUuid::Serial(u32::from_le_bytes(head[at..at + 4].try_into().unwrap())));
    if &head[..4] == b"XFSB" { return full(32); }
    if is_f2fs_block0(head) { return full(F2FS_SB_OFFSET + 108); }
    if head[510..512] != [0x55, 0xaa] { return None; }
    if &head[3..11] == b"EXFAT   " { return serial(100); }
    // The extended boot signature says that the serial number is there. FAT32 first: its field is further on.
    if &head[82..90] == b"FAT32   " && head[66] == 0x29 { return serial(67); }
    if &head[54..57] == b"FAT" && head[38] == 0x29 { return serial(39); }
    None
}

/// The value of the last `root=` token on a kernel command line.
pub fn parse_root_arg(cmdline: &str) -> Option<&str> {
    cmdline.split_ascii_whitespace()
        .filter_map(|t| t.strip_prefix("root="))
        .filter(|v| !v.is_empty())
        .last()
}

/// The form of a `root=` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootForm<'a> {
    /// `/dev/<name>`
    Dev(&'a str),
    /// `PARTUUID=<id>`
    PartUuid(&'a str),
    /// `LABEL=<f2fs label>`
    Label(&'a str),
    /// Anything else (`UUID=`, a typo): never a reason to guess a root.
    Unknown(&'a str),
}

/// Classify a `root=` value.
pub fn root_form(spec: &str) -> RootForm<'_> {
    if let Some(n) = spec.strip_prefix("/dev/") { return RootForm::Dev(n); }
    if let Some(i) = spec.strip_prefix("PARTUUID=") { return RootForm::PartUuid(i); }
    if let Some(l) = spec.strip_prefix("LABEL=") { return RootForm::Label(l); }
    RootForm::Unknown(spec)
}

/// The one index in `matches`: none is `NotFound`, several `Ambiguous`
/// (an identity that is not unique is never resolved by enumeration order).
pub fn pick_unique(matches: impl Iterator<Item = usize>) -> Result<usize, RootErr> {
    let mut it = matches;
    match (it.next(), it.next()) {
        (None, _) => Err(RootErr::NotFound),
        (Some(i), None) => Ok(i),
        (Some(_), Some(_)) => Err(RootErr::Ambiguous),
    }
}

#[cfg(test)]
mod root_tests {
    use super::*;

    #[test]
    fn uuids() {
        let id: [u8; 16] = core::array::from_fn(|i| 0xf0 + i as u8);
        let text = "f0f1f2f3-f4f5-F6F7-f8f9-fafbfcfdfeff";
        let mut h = [0u8; 4096];
        assert_eq!(fs_uuid(&h), None);
        h[..4].copy_from_slice(b"XFSB");
        assert_eq!(fs_uuid(&h), None); // no UUID
        h[32..48].copy_from_slice(&id);
        let u = fs_uuid(&h).unwrap();
        assert!(u.matches(text) && !u.matches("") && !u.matches(&text[1..]) && !u.matches(&text.replace('-', "0")));
        assert!(!u.matches("f0f1f2f3-f4f5-f6f7-f8f9-fafbfcfdfefe") && !u.matches("f0f1f2f3f-4f5-f6f7-f8f9-fafbfcfdfeff"));
        let mut h = [0u8; 4096];
        h[F2FS_SB_OFFSET..F2FS_SB_OFFSET + 4].copy_from_slice(&F2FS_MAGIC.to_le_bytes());
        h[F2FS_SB_OFFSET + 108..F2FS_SB_OFFSET + 124].copy_from_slice(&id);
        assert!(fs_uuid(&h).unwrap().matches(text));
        // FAT: the serial number is little endian on the disk.
        for (name, at, sig, n) in [(&b"FAT32   "[..], 82, 66, 67), (b"FAT16   ", 54, 38, 39)] {
            let mut h = [0u8; 4096];
            h[at..at + 8].copy_from_slice(name);
            h[n..n + 4].copy_from_slice(&[0xcd, 0xab, 0x34, 0x12]);
            h[510..512].copy_from_slice(&[0x55, 0xaa]);
            assert_eq!(fs_uuid(&h), None);
            h[sig] = 0x29;
            assert!(fs_uuid(&h).unwrap().matches("1234-abCD") && !fs_uuid(&h).unwrap().matches("1234abcd0"));
        }
        assert_eq!(fs_uuid(&h[..512]), None);
    }

    #[test]
    fn forms() {
        assert_eq!(root_form("/dev/vdb"), RootForm::Dev("vdb"));
        assert_eq!(root_form("PARTUUID=ab-02"), RootForm::PartUuid("ab-02"));
        assert_eq!(root_form("LABEL=leandros-root"), RootForm::Label("leandros-root"));
        assert_eq!(root_form("UUID=1234"), RootForm::Unknown("UUID=1234"));
        assert_eq!(root_form("/devv/sda"), RootForm::Unknown("/devv/sda"));
        assert_eq!(root_form("partuuid=ab"), RootForm::Unknown("partuuid=ab"));
    }
    #[test]
    fn unique() {
        assert_eq!(pick_unique([].into_iter()), Err(RootErr::NotFound));
        assert_eq!(pick_unique([3].into_iter()), Ok(3));
        assert_eq!(pick_unique([3, 5].into_iter()), Err(RootErr::Ambiguous));
        assert_eq!(pick_unique([5, 3, 4].into_iter()), Err(RootErr::Ambiguous));
    }
    #[test]
    fn last_nonempty_root_wins() {
        assert_eq!(parse_root_arg("root=/dev/a root="), Some("/dev/a"));
        assert_eq!(parse_root_arg("root= root=/dev/a root=/dev/b"), Some("/dev/b"));
        assert_eq!(parse_root_arg("root="), None);
        assert_eq!(parse_root_arg("xroot=/dev/a"), None);
    }
}
