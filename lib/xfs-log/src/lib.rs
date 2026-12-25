//! XFS V5 log reader and in-memory replay (stage G2 groundwork). no_std + alloc, no unsafe.
//!
//! Source: the public XFS book (journaling_log chapter) plus black-box observation of
//! `xfs_logprint` / `xfs_db` and of Linux's mount-time replay on our own images. Where the
//! book gives no value the constant is marked `derived:` and says how it was observed.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
#[cfg(feature = "dbg")]
extern crate std;

pub mod bmap;
pub mod defer;
pub mod ialloc;
pub mod file;
pub mod items;
pub mod log;
pub mod replay;
pub mod space;
pub mod write;
pub mod da;
pub mod dir;
mod dirnode;
pub mod ns;
pub mod ops_ns;
pub mod attr;
mod attrnode;
pub mod resv;
pub mod ops_data;
pub mod reflink;
pub mod rwgate;
pub mod recover;

pub use items::*;
pub use log::*;
pub use replay::*;
pub use space::*;
pub use defer::*;
pub use ialloc::*;
pub use bmap::*;
pub use file::*;
pub use dir::*;
pub use ns::*;
pub use attrnode::shorten_step;
pub use attr::*;
pub use write::*;

use xfs_core::Error as CoreError;

/// Everything the log layer can refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogError {
    /// The block device failed.
    Io,
    Core(CoreError),
    /// Header magic/length/version inconsistent.
    BadRecord(&'static str),
    /// A record before the head fails its CRC (a torn tail record is not an error: it ends the log).
    BadCrc { blk: u32 },
    /// Op / transaction stream inconsistent.
    Corrupt(&'static str),
    /// Valid but not handled (external log, stripe-unit log, quota, realtime, owner change, ...).
    Unsupported(&'static str),
    /// A log item type we do not know: recovery must stop, never skip it.
    UnknownItem(u16),
    /// features_log_incompat has bits we do not know.
    UnknownLogIncompat(u32),
    /// The log is out of space for this reservation even after pushing the CIL and the AIL.
    LogFull,
    /// A consistency check of the allocator's structures failed.
    Check(alloc::string::String),
    /// An allocation found no free space.
    NoSpace,
    /// The AG lock is held by another transaction (a sleeping lock would block here).
    Busy,
    /// A lock request out of AG order (it could deadlock).
    LockOrder,
    /// An allocation sized from on-disk data failed.
    NoMemory,
    /// A bound on replay work or memory was hit; the log is refused (hostile or enormous).
    LimitExceeded(&'static str),
    /// The write side stopped after an error; nothing more is written (the log on disk stays
    /// recoverable).
    Shutdown(&'static str),
    /// Namespace errors (lane xfsdir): EEXIST, ENOENT, ENOTEMPTY, ENOTDIR, EISDIR, EINVAL / ENAMETOOLONG.
    Exists,
    NotFound,
    NotEmpty,
    NotDir,
    IsDir,
    Invalid(&'static str),
}

impl From<CoreError> for LogError {
    fn from(e: CoreError) -> Self {
        match e {
            CoreError::UnknownLogIncompat(b) => LogError::UnknownLogIncompat(b),
            CoreError::NoMemory => LogError::NoMemory,
            e => LogError::Core(e),
        }
    }
}
pub type Result<T> = core::result::Result<T, LogError>;

/// Read-only block device addressed in 512-byte basic blocks (daddr), whole device.
pub trait BlockDev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()>;
}

pub(crate) fn rd16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}
pub(crate) fn rd32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
pub(crate) fn rd64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    })
}

/// Fallible allocation helpers: a failed allocation before the point of no return is ENOMEM with nothing
/// changed (the infallible `push`/`vec!`/`to_vec` abort the process).
pub(crate) fn try_push<T>(v: &mut alloc::vec::Vec<T>, t: T) -> Result<()> {
    v.try_reserve(1).map_err(|_| LogError::NoMemory)?;
    v.push(t);
    Ok(())
}
pub(crate) fn try_insert<T>(v: &mut alloc::vec::Vec<T>, i: usize, t: T) -> Result<()> {
    v.try_reserve(1).map_err(|_| LogError::NoMemory)?;
    v.insert(i, t);
    Ok(())
}
pub(crate) fn try_bytes(s: &[u8]) -> Result<alloc::vec::Vec<u8>> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(s.len()).map_err(|_| LogError::NoMemory)?;
    v.extend_from_slice(s);
    Ok(v)
}
pub(crate) fn try_zeroed(n: usize) -> Result<alloc::vec::Vec<u8>> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(n).map_err(|_| LogError::NoMemory)?;
    v.resize(n, 0);
    Ok(v)
}
pub(crate) fn try_words(n: usize) -> Result<alloc::vec::Vec<u32>> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(n).map_err(|_| LogError::NoMemory)?;
    v.resize(n, 0);
    Ok(v)
}
/// Move `src` to the end of `v`.
pub(crate) fn try_append<T>(v: &mut alloc::vec::Vec<T>, src: alloc::vec::Vec<T>) -> Result<()> {
    v.try_reserve(src.len()).map_err(|_| LogError::NoMemory)?;
    v.extend(src);
    Ok(())
}
/// A one-element list.
pub(crate) fn try_one<T>(t: T) -> Result<alloc::vec::Vec<T>> {
    let mut v = try_with_cap(1)?;
    v.push(t);
    Ok(v)
}
pub(crate) fn try_with_cap<T>(n: usize) -> Result<alloc::vec::Vec<T>> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(n).map_err(|_| LogError::NoMemory)?;
    Ok(v)
}
