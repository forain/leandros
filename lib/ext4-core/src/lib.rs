//! ext2/ext3/ext4, read side. [`fs::Fs`] opens a volume on a [`BlockDev`] (which can only read) and answers lookups,
//! listings, attributes, extended attributes and file reads. Every byte of the volume is untrusted: a damaged image gives
//! an [`Error`], never a panic, an endless loop or an unbounded allocation.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod crc;
pub mod dir;
pub mod error;
pub mod fs;
pub mod hash;
pub mod inode;
pub mod journal;
pub mod map;
pub mod sb;
pub(crate) mod util;
pub mod xattr;

pub use error::{Error, Result};

/// The volume: byte-addressed reads. There is no write method on purpose.
pub trait BlockDev {
    fn len_bytes(&self) -> u64;
    /// Fill `buf` from byte offset `off`; an error when any part cannot be read.
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()>;
}
