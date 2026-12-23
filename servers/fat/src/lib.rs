//! FAT12/16/32 (`vfat`) and exFAT file system server (design orch/designs/fatfs.md).
//!
//! The on-disk formats are `fat-core`. This crate adds the `fscore` traits ([`fsimpl`] for a read-only mount), a sector cache
//! for the library's tiny reads ([`blk`]), the Linux mount options ([`opts`]) and the two file system types `vfat` and `exfat`
//! ([`FatType`]). The kernel owns the mount, the page cache, the dcache and the fast path.
//!
//! A read-only mount never writes the device, not even the dirty flag, and the block layer fences it against every other writer.
//! A read-write mount ([`get_tree_rw`], `rwfs.rs`) is off unless the kernel command line says `fat.rw=1`; else the request gets
//! EROFS, on which mount(8) falls back to read-only. The kernel decides that, for the built-in server and for `modules/fat`.
//!
//! Images and sticks are untrusted: every error is a value (EIO, EINVAL), no allocation is sized by an on-disk field
//! without a cap, and the library never panics on any image.
#![no_std]

extern crate alloc;

mod blk;
mod fsimpl;
mod kenv;
mod opts;
mod rwfs;
pub use rwfs::get_tree_rw;

use alloc::sync::Arc;
use fscore::{Errno, Fs, FsContext, FsParam, FsType, FsTypeFlags, ENODEV, ENXIO, R};

/// Metadata cache per mount (the library reads 2 to 32 bytes at a time).
const CACHE_BYTES: usize = 4 << 20;

/// The `vfat` and `exfat` file system types.
pub struct FatType {
    pub exfat: bool,
}

impl FatType {
    pub const VFAT: FatType = FatType { exfat: false };
    pub const EXFAT: FatType = FatType { exfat: true };
}

/// Does block device `dev` start with a boot sector (signature 0xAA55)? A cheap check for the generic mount; the
/// exact format is decided by [`FatType::get_tree`].
pub fn probe(dev: usize) -> bool {
    let Some((ss, bytes)) = kenv::blk_geometry(dev) else { return false };
    let ss = ss as usize;
    if !(512..=4096).contains(&ss) || bytes < ss as u64 {
        return false;
    }
    let mut v = alloc::vec![0u8; ss];
    kenv::blk_read(dev, 0, &mut v) && v[510] == 0x55 && v[511] == 0xaa
}

impl FsType for FatType {
    fn name(&self) -> &'static str {
        if self.exfat { "exfat" } else { "vfat" }
    }
    fn flags(&self) -> FsTypeFlags {
        FsTypeFlags(FsTypeFlags::RDONLY_ONLY | FsTypeFlags::REQUIRES_DEV | FsTypeFlags::RW)
    }
    fn params(&self) -> &'static [FsParam] {
        if self.exfat { fscore::mountapi::EXFAT } else { fscore::mountapi::VFAT }
    }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        let dev = ctx.dev.ok_or(ENODEV)?;
        // read-write is asked for only where it is allowed (`FsTypeFlags::RW`)
        if ctx.rdonly { get_tree(dev, ctx, self.exfat) } else { get_tree_rw(dev, ctx, self.exfat) }
    }
}

/// Open the volume on block device `dev` as an `fscore` file system. Err: EINVAL (not this format, unknown option,
/// sector size below the device's), EIO, ENOMEM, ENXIO (no such device).
pub fn get_tree(dev: usize, ctx: &FsContext, exfat: bool) -> Result<Arc<dyn Fs>, Errno> {
    let o = opts::Opts::parse(&ctx.params, exfat)?;
    let (ss, bytes) = kenv::blk_geometry(dev).ok_or(ENXIO)?;
    let blk = blk::Blk::new(dev, ss, bytes, CACHE_BYTES)?;
    let fs = fsimpl::FatFs::open(Arc::new(blk), o, exfat).map_err(|e| {
        kenv::log(if exfat { "[FAT] exfat mount refused: " } else { "[FAT] vfat mount refused: " });
        kenv::log(&alloc::format!("{}\n", e.0));
        e.1
    })?;
    Ok(Arc::new(fs))
}
