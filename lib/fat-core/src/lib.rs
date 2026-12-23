//! FAT12/16/32 and exFAT on-disk formats: a reader for each and one writer (`rw`) for both. no_std + alloc, no unsafe.
//!
//! Source of truth: the public Microsoft FAT and exFAT specifications plus behaviour observed on images from
//! mkfs.vfat, mkfs.exfat and mtools (black-box oracles). No Linux or dosfstools source was consulted.
//!
//! Untrusted data rules: every field is range checked before use, every chain walk is bounded by the
//! volume's cluster count, directories are capped (FAT 2 MiB, exFAT 256 MiB), nothing is allocated from a
//! size on disk without a cap, and no function panics on any image. Errors are values (`Error`).
//!
//! Shape: a `BlockDev` (byte reads), a volume (`FatVolume` / `ExfatVolume`) that opens and checks the
//! volume, `Stream`s (a file, a directory, the fixed FAT12/16 root) and `DirEntry` iteration. The `Fs` trait
//! gives both volumes one interface.
#![no_std]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

extern crate alloc;

pub mod dev;
pub mod dirmap;
pub mod entry;
pub mod error;
pub mod exfat;
pub mod fat;
pub mod freemap;
pub mod name;
pub mod rw;
pub mod shortname;
pub mod stage;
pub mod stream;
pub mod table;
pub mod time;
pub mod util;

pub use dev::{BlockDev, BlockDevMut};
pub use entry::DirEntry;
pub use error::{Error, Result};
pub use stream::{Hint, Storage, Stream, Volume};

/// One interface over both formats.
pub trait Fs {
    type Iter<'a>: Iterator<Item = Result<DirEntry>>
    where
        Self: 'a;
    fn root(&self) -> Stream;
    fn read_dir(&self, dir: &Stream) -> Self::Iter<'_>;
    fn dir_stream(&self, e: &DirEntry) -> Result<Stream>;
    fn file_stream(&self, e: &DirEntry) -> Stream;
    /// Bytes at `off` (bytes beyond an exFAT valid data length read as zero).
    fn read(&self, s: &Stream, off: u64, buf: &mut [u8]) -> Result<usize>;
    fn lookup(&self, dir: &Stream, name: &[u16]) -> Result<Option<DirEntry>>;
    /// `read` with a position hint: sequential reads of a fragmented file do not walk its chain again.
    fn read_hint(&self, s: &Stream, off: u64, buf: &mut [u8], hint: &mut Hint) -> Result<usize>;
}

impl<D: BlockDev> Fs for fat::FatVolume<D> {
    type Iter<'a> = fat::FatDirIter<'a, D> where Self: 'a;
    fn root(&self) -> Stream {
        fat::FatVolume::root(self)
    }
    fn read_dir(&self, dir: &Stream) -> Self::Iter<'_> {
        fat::FatVolume::read_dir(self, dir)
    }
    fn dir_stream(&self, e: &DirEntry) -> Result<Stream> {
        fat::FatVolume::dir_stream(self, e)
    }
    fn file_stream(&self, e: &DirEntry) -> Stream {
        fat::FatVolume::file_stream(self, e)
    }
    fn read(&self, s: &Stream, off: u64, buf: &mut [u8]) -> Result<usize> {
        fat::FatVolume::read(self, s, off, buf)
    }
    fn lookup(&self, dir: &Stream, name: &[u16]) -> Result<Option<DirEntry>> {
        fat::FatVolume::lookup(self, dir, name)
    }
    fn read_hint(&self, s: &Stream, off: u64, buf: &mut [u8], hint: &mut Hint) -> Result<usize> {
        fat::FatVolume::read_hint(self, s, off, buf, hint)
    }
}

impl<D: BlockDev> Fs for exfat::ExfatVolume<D> {
    type Iter<'a> = exfat::ExfatDirIter<'a, D> where Self: 'a;
    fn root(&self) -> Stream {
        exfat::ExfatVolume::root(self)
    }
    fn read_dir(&self, dir: &Stream) -> Self::Iter<'_> {
        exfat::ExfatVolume::read_dir(self, dir)
    }
    fn dir_stream(&self, e: &DirEntry) -> Result<Stream> {
        exfat::ExfatVolume::dir_stream(self, e)
    }
    fn file_stream(&self, e: &DirEntry) -> Stream {
        exfat::ExfatVolume::file_stream(self, e)
    }
    fn read(&self, s: &Stream, off: u64, buf: &mut [u8]) -> Result<usize> {
        exfat::ExfatVolume::read(self, s, off, buf)
    }
    fn lookup(&self, dir: &Stream, name: &[u16]) -> Result<Option<DirEntry>> {
        exfat::ExfatVolume::lookup(self, dir, name)
    }
    fn read_hint(&self, s: &Stream, off: u64, buf: &mut [u8], hint: &mut Hint) -> Result<usize> {
        exfat::ExfatVolume::read_hint(self, s, off, buf, hint)
    }
}
