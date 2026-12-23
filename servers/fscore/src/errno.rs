//! `Errno` (positive Linux errno value) and the Linux constants fscore uses.
use core::fmt;

/// A positive Linux errno. Wire replies carry `-errno`; see [`Errno::neg`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Errno(pub i32);

impl Errno {
    /// The reply encoding: `-errno`.
    #[inline]
    pub const fn neg(self) -> i64 { -(self.0 as i64) }
    /// Decode a `-errno` reply.
    #[inline]
    pub const fn from_neg(v: i64) -> Errno { Errno((-v) as i32) }
}

impl fmt::Debug for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "Errno({})", self.0) }
}

/// `Result` with an errno error.
pub type R<T> = Result<T, Errno>;

macro_rules! errnos { ($($n:ident = $v:expr),* $(,)?) => { $(pub const $n: Errno = Errno($v);)* } }
errnos! {
    EPERM = 1, ENOENT = 2, ESRCH = 3, EINTR = 4, EIO = 5, ENXIO = 6, E2BIG = 7, EBADF = 9, EAGAIN = 11, ENOMEM = 12,
    EACCES = 13, EFAULT = 14, EBUSY = 16, EEXIST = 17, EXDEV = 18, ENODEV = 19, ENOTDIR = 20, EISDIR = 21,
    EINVAL = 22, EFBIG = 27, ENOSPC = 28, ESPIPE = 29, EROFS = 30, EMLINK = 31, ERANGE = 34,
    ENAMETOOLONG = 36, ENOSYS = 38, ENOTEMPTY = 39, ELOOP = 40, ENODATA = 61, EOVERFLOW = 75,
    EOPNOTSUPP = 95, ESTALE = 116, ENOTCONN = 107, ENOTTY = 25, EDQUOT = 122,
}

/// poll(2) bits used by `FileOps::poll` defaults.
pub const POLLIN: u32 = 0x0001;
pub const POLLOUT: u32 = 0x0004;
