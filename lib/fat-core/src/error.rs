//! Errors returned by the parsers and readers.
use core::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The block device failed a read (or the read was outside the device).
    Io,
    /// Buffer or device shorter than the structure needs.
    Short,
    /// Signature or jump byte wrong: not this file system.
    BadMagic,
    /// A checksum (boot region, entry set, upcase table) did not match.
    BadChecksum,
    /// A field is out of range or inconsistent.
    BadField(&'static str),
    /// Known but unsupported (FAT32 version, exFAT major revision, ...).
    Unsupported(&'static str),
    /// A cluster number outside 2..count+2 was met (in a chain or in an entry).
    BadCluster(u32),
    /// A chain is longer than the volume has clusters: it loops.
    ChainLoop,
    /// A chain ends before the length that was asked for.
    ChainShort,
    /// A free FAT entry inside a chain.
    FreeInChain(u32),
    /// A bad-cluster mark inside a chain.
    BadInChain(u32),
    /// A directory or table above the size cap.
    TooLarge,
    /// A small allocation failed.
    NoMem,
    /// An offset outside the object.
    OutOfRange,
    /// Lookup found nothing.
    NotFound,
    /// No free cluster, or no free slot in a directory that cannot grow.
    NoSpace,
    /// The name exists already.
    Exists,
    /// The directory still has entries.
    NotEmpty,
    IsDir,
    NotDir,
    /// The format cannot store this name.
    BadName,
    NameTooLong,
    /// The size is above what the format can store.
    FileTooBig,
    /// The volume cannot be changed (any more): a failed metadata write, or damage found while freeing.
    ReadOnly,
    /// Internal: the operation depends on changes that must reach the device first. The writer commits and runs it again;
    /// callers never see it.
    NeedCommit,
}
pub type Result<T> = core::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadField(s) | Error::Unsupported(s) => write!(f, "{:?}: {}", self, s),
            _ => write!(f, "{:?}", self),
        }
    }
}
