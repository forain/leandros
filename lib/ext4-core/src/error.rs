use core::fmt;

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The device failed.
    Io,
    NoMem,
    /// No ext2/3/4 superblock.
    NotExt,
    /// A structure that cannot be right.
    Corrupt(&'static str),
    BadCrc(&'static str),
    /// A valid volume or object this reader does not handle.
    Unsupported(&'static str),
    /// Incompatible feature bits this reader does not know or handle.
    Incompat(u32),
    NotFound,
    /// The inode number names no live inode.
    Stale,
    /// Encrypted content, no key.
    NoKey,
    NotDir,
    Invalid,
    // only from the write side
    IsDir,
    Exists,
    NotEmpty,
    NoSpace,
    NameTooLong,
    FileTooBig,
    TooManyLinks,
    /// Immutable or append-only.
    Perm,
    /// No such attribute.
    NoData,
    /// The volume takes no changes (any more).
    ReadOnly,
    /// Inside the writer: the transaction must be committed before this operation fits.
    TxFull,
    /// The inode is not as the caller saw it: look again.
    Again,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io => f.write_str("I/O error"),
            Error::NoMem => f.write_str("out of memory"),
            Error::NotExt => f.write_str("no ext2/3/4 superblock"),
            Error::Corrupt(s) => write!(f, "damaged: {}", s),
            Error::BadCrc(s) => write!(f, "wrong checksum: {}", s),
            Error::Unsupported(s) => write!(f, "not supported: {}", s),
            Error::Incompat(b) => write!(f, "unsupported incompatible features {:#x}", b),
            Error::NotFound => f.write_str("not found"),
            Error::Stale => f.write_str("no such inode"),
            Error::NoKey => f.write_str("encrypted, no key"),
            Error::NotDir => f.write_str("not a directory"),
            Error::Invalid => f.write_str("invalid argument"),
            Error::IsDir => f.write_str("is a directory"),
            Error::Exists => f.write_str("name exists"),
            Error::NotEmpty => f.write_str("directory not empty"),
            Error::NoSpace => f.write_str("no space left"),
            Error::NameTooLong => f.write_str("name too long"),
            Error::FileTooBig => f.write_str("file too large"),
            Error::TooManyLinks => f.write_str("too many links"),
            Error::Perm => f.write_str("not permitted"),
            Error::Again => f.write_str("changed meanwhile"),
            Error::NoData => f.write_str("no such attribute"),
            Error::ReadOnly => f.write_str("the volume takes no changes"),
            Error::TxFull => f.write_str("transaction full"),
        }
    }
}
