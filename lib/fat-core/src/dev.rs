//! The block device seen by the library: byte-granular reads at any offset.
use crate::error::{Error, Result};
use alloc::vec::Vec;

pub trait BlockDev {
    /// Size of the device (or partition) in bytes.
    fn len_bytes(&self) -> u64;
    /// Fill `buf` from byte offset `off`. A read that is not entirely inside the device is an error.
    /// Implementations should cache sectors: the library reads 2-32 bytes at a time.
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()>;
}

/// A device that can be written (read-write mounts, `rw.rs`). `&self`: an implementation that needs state locks it itself.
pub trait BlockDevMut: BlockDev {
    /// Write `buf` at byte offset `off`; both are multiples of the volume's sector size. When it returns the data may
    /// still sit in the device's volatile cache.
    fn write_at(&self, off: u64, buf: &[u8]) -> Result<()>;
    /// Everything written before this call is on stable storage when it returns.
    fn flush(&self) -> Result<()>;
}

impl BlockDev for [u8] {
    fn len_bytes(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        let end = off.checked_add(buf.len() as u64).ok_or(Error::Io)?;
        if end > self.len() as u64 {
            return Err(Error::Io);
        }
        let src = self.get(off as usize..end as usize).ok_or(Error::Io)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}
impl BlockDev for Vec<u8> {
    fn len_bytes(&self) -> u64 {
        self.as_slice().len_bytes()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.as_slice().read_at(off, buf)
    }
}
impl<T: BlockDev + ?Sized> BlockDev for &T {
    fn len_bytes(&self) -> u64 {
        (**self).len_bytes()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_at(off, buf)
    }
}
