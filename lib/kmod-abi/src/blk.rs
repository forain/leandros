//! Block-device class (kmod W2-3): the descriptor and ops table a block-driver module registers
//! through `kapi_blk_register`, plus the few scheduler helpers the storage drivers need.
//! Add-only: nothing here changes an existing signature.

/// Disk description. `class` is the Linux name class ("vd", "sd", "nvme", "mmcblk", NUL padded); a non-empty
/// `name` names the disk itself ("nvme0n1") instead of `<class><letter>`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KBlkDesc {
    pub size: u32,
    pub sector_size: u32,
    pub nsectors: u64,
    pub removable: u8,
    pub read_only: u8,
    pub class: [u8; 16],
    pub name: [u8; 32],
    pub model: [u8; 48],
    /// Added after `model`: present only when `size` covers it. The `KUsbIf::handle` of the interface the disk is on, 0 for a disk
    /// that is not on USB. The kernel takes the place in /sys/devices, vendor and model from it.
    pub usb_handle: u64,
    /// Added after `usb_handle`, same rule: `KBLKF_*`.
    pub flags: u32,
}
/// `KBlkDesc::size` up to and including `model` (modules built before `usb_handle` existed).
pub const KBLK_DESC_V0_SIZE: usize = 120;
const _: () = assert!(core::mem::offset_of!(KBlkDesc, usb_handle) == KBLK_DESC_V0_SIZE);
/// A boot-firmware device (the Pi's boot FAT): opened by its explicit path only, never listed, its table never scanned.
pub const KBLKF_SPECIAL: u32 = 1;
/// The disk reports 512-byte sectors (its partition table counts in them) although the ops take `sector_size` units.
pub const KBLKF_LBS512: u32 = 2;
/// Read-only except through a write window of the VFS (`BlockDevice::window_writes`); the driver itself refuses what it must not write.
pub const KBLKF_WINDOW: u32 = 4;

impl KBlkDesc {
    pub const fn zeroed() -> KBlkDesc {
        KBlkDesc { size: core::mem::size_of::<KBlkDesc>() as u32, sector_size: 512, nsectors: 0, removable: 0,
                   read_only: 0, class: [0; 16], name: [0; 32], model: [0; 48], usb_handle: 0, flags: 0 }
    }
}

/// I/O errors returned by the ops: 0 = ok, otherwise -errno (-5 I/O, -34 range, -22 bad buffer, -19 gone).
pub type KBlkIo = extern "C" fn(ctx: usize, lba: u64, buf: *mut u8, nblk: u32) -> i32;
pub type KBlkFlush = extern "C" fn(ctx: usize) -> i32;
/// Requests in flight, written as (pid, start_ns) pairs into `out`; returns the pair count.
pub type KBlkInflight = extern "C" fn(ctx: usize, out: *mut u64, cap: usize) -> isize;
pub type KBlkWaitNs = extern "C" fn(ctx: usize, pid: u32) -> u64;
/// Zero-copy transfer of `npages` pinned 4096-byte pages (physical addresses in `pages`) at `lba`:
/// `write` non-zero = device reads them. Returns 0, -errno, or `KBLK_NOZC` (not supported here:
/// the caller bounces).
pub type KBlkPages = extern "C" fn(ctx: usize, write: u32, lba: u64, pages: *const u64, npages: u32) -> i32;
pub const KBLK_NOZC: i32 = -95;
/// Count of confirmed stops of the controller's DMA: the pages of a zero-copy transfer that ended with
/// -110 (no completion) are given back once it has grown.
pub type KBlkDmaEpoch = extern "C" fn(ctx: usize) -> u64;
/// Discard `nblk` sectors at `lba`: 0 or -errno, -95 = the device cannot.
pub type KBlkDiscard = extern "C" fn(ctx: usize, lba: u64, nblk: u32) -> i32;
/// Discard geometry in logical sectors: smallest unit (at least 1), first sector of the first whole unit, most sectors
/// in one command.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KBlkDiscardLimits { pub granularity: u32, pub alignment: u32, pub max: u32 }
/// Fill `out`: 0, or -95 = no discard.
pub type KBlkDiscardInfo = extern "C" fn(ctx: usize, out: *mut KBlkDiscardLimits) -> i32;
/// SCSI START STOP UNIT (`op`: 0 stop, 1 start, 2 eject, 3 load). Returns 1 when the medium has left, 0 when not, -errno
/// (-ENOTTY: the drive has no such command).
pub type KBlkStartStop = extern "C" fn(ctx: usize, op: u32) -> i32;
/// Write access of the disk, `KBLK_ACC_*`. Returns 1 when it is read-only now, 0 when it can be written, -errno when the
/// driver refuses (nothing changed). Whoever calls has checked who asks. No sleep: `KBLK_ACC_QUERY` runs before every write.
pub type KBlkSetAccess = extern "C" fn(ctx: usize, op: u32) -> i32;
pub const KBLK_ACC_RO: u32 = 0;
pub const KBLK_ACC_RW: u32 = 1;
/// The disk holds the booted root: the driver may let it be written by its own rule.
pub const KBLK_ACC_BOOT_ROOT: u32 = 2;
/// Change nothing.
pub const KBLK_ACC_QUERY: u32 = 3;
/// `KBlkOps::size` up to and including `wait_ns` (modules built before `rw_pages` existed).
pub const KBLK_OPS_V0_SIZE: usize = core::mem::offset_of!(KBlkOps, rw_pages);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KBlkOps {
    pub size: u32,
    pub read: KBlkIo,
    pub write: KBlkIo,
    /// Panic-path write: must not wait for a lock another CPU may hold. None = use `write`.
    pub try_write: Option<KBlkIo>,
    pub flush: KBlkFlush,
    pub inflight: Option<KBlkInflight>,
    pub wait_ns: Option<KBlkWaitNs>,
    /// Added after `wait_ns`: present only when `size` covers it.
    pub rw_pages: Option<KBlkPages>,
    /// Added after `rw_pages`. None: such pages stay pinned.
    pub dma_epoch: Option<KBlkDmaEpoch>,
    /// Added after `rw_pages`, same rule.
    pub discard: Option<KBlkDiscard>,
    /// Added after `discard`; without it nothing is discarded.
    pub discard_limits: Option<KBlkDiscardInfo>,
    /// Added after `discard_limits`; None: no such command.
    pub start_stop: Option<KBlkStartStop>,
    /// Added after `start_stop`; None: the disk stays as `KBlkDesc::read_only` says.
    pub set_access: Option<KBlkSetAccess>,
}

pub mod sys_blk {
    use super::*;
    use crate::KmodId;
    pub type BlkRegisterFn = unsafe extern "C" fn(KmodId, *const KBlkDesc, *const KBlkOps, usize) -> i64;
    pub type BlkRemoveFn = unsafe extern "C" fn(i64) -> i32;
    pub type BoolFn = unsafe extern "C" fn() -> bool;
    pub type VoidFn = unsafe extern "C" fn();
    pub type CpuIdFn = unsafe extern "C" fn() -> usize;
    pub type KickCpusFn = unsafe extern "C" fn(u64);
    extern "C" {
        pub fn kapi_blk_register(owner: KmodId, desc: *const KBlkDesc, ops: *const KBlkOps, ctx: usize) -> i64;
        pub fn kapi_blk_remove(idx: i64) -> i32;
        pub fn kapi_preempt_disabled() -> bool;
        pub fn kapi_preempt_enable_no_resched();
        pub fn kapi_softlockup_touch();
        pub fn kapi_cpu_id() -> usize;
        pub fn kapi_kick_cpus(mask: u64);
    }
}
