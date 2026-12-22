//! FAT12/16/32 (`vfat`) and exFAT file system server, read-only (lane fatread, design orch/designs/fatfs.md lanes 2 and 3).
//!
//! The on-disk parsing is `fat-core` (both formats behind one `Fs` trait). This crate adds the `fscore` traits
//! ([`fsimpl`]), a sector cache for the library's tiny reads ([`blk`]), the Linux mount options ([`opts`]) and the two
//! file system types `vfat` and `exfat` ([`FatType`]). The kernel owns the mount, the page cache, the dcache and the
//! fast path; the type is `RDONLY_ONLY`, so a read-write mount request is refused with EROFS (mount(8) then falls back
//! to read-only) and the block layer fences the device against every other writer while it is mounted. There is no
//! write, flush or discard call in this crate (`kenv.rs` has none): nothing is ever written to the device, not even the
//! dirty flag.
//!
//! Images and sticks are untrusted: every error is a value (EIO, EINVAL), no allocation is sized by an on-disk field
//! without a cap, and the library never panics on any image.
#![no_std]

extern crate alloc;

mod blk;
mod fsimpl;
mod kenv;
mod opts;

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
        FsTypeFlags(FsTypeFlags::RDONLY_ONLY | FsTypeFlags::REQUIRES_DEV)
    }
    fn params(&self) -> &'static [FsParam] {
        if self.exfat { fscore::mountapi::EXFAT } else { fscore::mountapi::VFAT }
    }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        let dev = ctx.dev.ok_or(ENODEV)?;
        get_tree(dev, ctx, self.exfat)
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
