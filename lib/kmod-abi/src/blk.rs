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
    /// `KBLKF_*`.
    pub flags: u32,
}
/// A boot-firmware device (the Pi's boot FAT): opened by its explicit path only, never listed, its table never scanned.
pub const KBLKF_SPECIAL: u32 = 1;
/// The disk reports 512-byte sectors (its partition table counts in them) although the ops take `sector_size` units.
pub const KBLKF_LBS512: u32 = 2;

impl KBlkDesc {
    pub const fn zeroed() -> KBlkDesc {
        KBlkDesc { size: core::mem::size_of::<KBlkDesc>() as u32, sector_size: 512, nsectors: 0, removable: 0,
                   read_only: 0, class: [0; 16], name: [0; 32], model: [0; 48], flags: 0 }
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
