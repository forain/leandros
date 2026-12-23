//! ext4, ext3 and ext2 file system server, read-only.
//!
//! The on-disk parsing and the in-memory log replay are `ext4-core`. This crate adds the `fscore` traits ([`fsimpl`]), a
//! sector cache for metadata ([`blk`]), the Linux mount options ([`opts`]) and the three file system types ([`ExtType`]).
//! The kernel owns the mount, the page cache, the dcache and the fast path; the types are `RDONLY_ONLY`, so a read-write
//! mount request is refused with EROFS (mount(8) then falls back to read-only) and the block layer fences the device against
//! every writer while it is mounted. There is no write, flush or discard call in this crate (`kenv.rs` has none): a log that
//! needs recovery stays on the disk as it is, for the next Linux mount.
//!
//! Disks are untrusted: every error is a value (EUCLEAN for damage), no allocation is sized by an on-disk field without a
//! cap, and the library never panics on any image.
#![no_std]

extern crate alloc;

mod blk;
mod fsimpl;
mod kenv;
mod opts;

use alloc::sync::Arc;
use ext4_core::sb::Kind;
use ext4_core::Error;
use fscore::{Errno, Fs, FsContext, FsParam, FsType, FsTypeFlags, EINVAL, EIO, ENODEV, ENOMEM, ENXIO, R};

/// Metadata cache per mount.
const CACHE_BYTES: usize = 4 << 20;
/// "Structure needs cleaning": what Linux answers for a damaged volume.
pub(crate) const EUCLEAN: Errno = Errno(117);

/// The `ext4`, `ext3` and `ext2` file system types.
pub struct ExtType(Kind);

impl ExtType {
    pub const EXT4: ExtType = ExtType(Kind::Ext4);
    pub const EXT3: ExtType = ExtType(Kind::Ext3);
    pub const EXT2: ExtType = ExtType(Kind::Ext2);
}

pub(crate) fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Ext4 => "ext4",
        Kind::Ext3 => "ext3",
        Kind::Ext2 => "ext2",
    }
}

impl FsType for ExtType {
    fn name(&self) -> &'static str {
        kind_name(self.0)
    }
    fn flags(&self) -> FsTypeFlags {
        FsTypeFlags(FsTypeFlags::RDONLY_ONLY | FsTypeFlags::REQUIRES_DEV)
    }
    fn params(&self) -> &'static [FsParam] {
        fscore::mountapi::EXT4
    }
    /// Err: EINVAL (no ext volume, not this type, features or options not known), EUCLEAN (damaged), EIO, ENOMEM, ENXIO.
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        let dev = ctx.dev.ok_or(ENODEV)?;
        let o = opts::Opts::parse(&ctx.params)?;
        let (ss, bytes) = kenv::blk_geometry(dev).ok_or(ENXIO)?;
        let blk = Arc::new(blk::Blk::new(dev, ss, bytes, CACHE_BYTES)?);
        let fs = fsimpl::ExtFs::open(blk, o, self.0).map_err(|e| {
            kenv::log(&alloc::format!("[EXT4] {} mount refused: {}\n", self.name(), e));
            match e {
                Error::Io => EIO,
                Error::NoMem => ENOMEM,
                Error::Corrupt(_) | Error::BadCrc(_) | Error::Stale => EUCLEAN,
                _ => EINVAL,
            }
        })?;
        Ok(Arc::new(fs))
    }
}
