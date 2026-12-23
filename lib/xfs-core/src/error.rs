//! Errors returned by the parsers and verifiers.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Buffer shorter than the structure needs.
    Short,
    /// The block device failed a read.
    Io,
    BadMagic,
    BadCrc,
    BadUuid,
    /// Block number / inode number stamped in the block does not match where it was read.
    BadLocation,
    BadOwner,
    /// A field is out of range or inconsistent.
    BadField(&'static str),
    /// Unknown bits in features_incompat (must not mount at all).
    UnknownIncompat(u32),
    /// Unknown bits in features_log_incompat (must not recover the log).
    UnknownLogIncompat(u32),
    /// Known but unsupported feature or format (V4, METADIR, ZONED, NEEDSREPAIR, ...).
    Unsupported(&'static str),
    /// An allocation sized by the volume failed.
    NoMemory,
}
pub type Result<T> = core::result::Result<T, Error>;
