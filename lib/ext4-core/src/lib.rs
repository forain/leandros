//! ext2/ext3/ext4. [`rw::RwFs`] changes ext4 volumes. [`fs::Fs`] opens a volume on a [`BlockDev`] (which can only read) and answers lookups,
//! listings, attributes, extended attributes and file reads. Every byte of the volume is untrusted: a damaged image gives
//! an [`Error`], never a panic, an endless loop or an unbounded allocation.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod crc;
pub mod dir;
pub mod error;
mod fastcommit;
pub mod fs;
pub mod hash;
pub mod inode;
pub mod journal;
pub mod map;
pub mod rw;
pub mod sb;
pub(crate) mod util;
pub mod xattr;

pub use error::{Error, Result};

/// The volume: byte-addressed reads. There is no write method on purpose: a read-only mount cannot write.
pub trait BlockDev {
    fn len_bytes(&self) -> u64;
    /// Fill `buf` from byte offset `off`; an error when any part cannot be read.
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()>;
}

/// The volume of a read-write mount. Offsets and lengths of writes are multiples of the block size of the file system.
pub trait BlockDevMut: BlockDev {
    /// Returns when the device has taken the data (it may still be in the device's cache).
    fn write_at(&self, off: u64, buf: &[u8]) -> Result<()>;
    /// Everything written so far is durable when this returns.
    fn flush(&self) -> Result<()>;
}
