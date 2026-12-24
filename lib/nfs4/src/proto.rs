//! Numbers and small types of NFS 4.2 (RFC 7863, RFC 8276).
use crate::env::errno;
use crate::xdr::{Bad, Dec, Enc, D};

macro_rules! consts { ($t:ty; $($n:ident = $v:expr),* $(,)?) => { $(pub const $n: $t = $v;)* } }
/// Operations.
pub mod op {
    consts! { u32;
        ACCESS = 3, CLOSE = 4, COMMIT = 5, CREATE = 6, DELEGRETURN = 8, GETATTR = 9, GETFH = 10, LINK = 11, LOCK = 12, LOCKT = 13, LOCKU = 14, LOOKUP = 15, OPEN = 18,
        PUTFH = 22, PUTROOTFH = 24, READ = 25, READDIR = 26, READLINK = 27, REMOVE = 28, RENAME = 29, RESTOREFH = 31, SAVEFH = 32,
        SETATTR = 34, WRITE = 38, EXCHANGE_ID = 42, CREATE_SESSION = 43, DESTROY_SESSION = 44, FREE_STATEID = 45, SEQUENCE = 53,
        TEST_STATEID = 55, DESTROY_CLIENTID = 57, RECLAIM_COMPLETE = 58, ALLOCATE = 59, COPY = 60, DEALLOCATE = 62, SEEK = 69, CLONE = 71,
        GETXATTR = 72, SETXATTR = 73, LISTXATTRS = 74, REMOVEXATTR = 75,
    }
}
/// `nfsstat4`.
pub mod st {
    consts! { u32;
        OK = 0, PERM = 1, NOENT = 2, IO = 5, NXIO = 6, ACCESS = 13, EXIST = 17, XDEV = 18, NOTDIR = 20, ISDIR = 21, INVAL = 22, FBIG = 27,
        NOSPC = 28, ROFS = 30, MLINK = 31, NAMETOOLONG = 63, NOTEMPTY = 66, DQUOT = 69, STALE = 70, BADHANDLE = 10001, BAD_COOKIE = 10003,
        NOTSUPP = 10004, TOOSMALL = 10005, BADTYPE = 10007, DELAY = 10008, DENIED = 10010, EXPIRED = 10011, LOCKED = 10012, GRACE = 10013,
        FHEXPIRED = 10014, SHARE_DENIED = 10015, WRONGSEC = 10016, CLID_INUSE = 10017, MOVED = 10019, MINOR_VERS_MISMATCH = 10021,
        STALE_CLIENTID = 10022, STALE_STATEID = 10023, OLD_STATEID = 10024, BAD_STATEID = 10025, NOT_SAME = 10027, LOCK_RANGE = 10028, SYMLINK = 10029,
        ATTRNOTSUPP = 10032, NO_GRACE = 10033, RECLAIM_BAD = 10034, RECLAIM_CONFLICT = 10035, BADXDR = 10036, LOCKS_HELD = 10037, OPENMODE = 10038,
        BADOWNER = 10039, BADCHAR = 10040, BADNAME = 10041, BAD_RANGE = 10042, LOCK_NOTSUPP = 10043, OP_ILLEGAL = 10044, DEADLOCK = 10045, FILE_OPEN = 10046, ADMIN_REVOKED = 10047, BADSESSION = 10052,
        BADSLOT = 10053, COMPLETE_ALREADY = 10054, CONN_NOT_BOUND = 10055, SEQ_MISORDERED = 10063, REQ_TOO_BIG = 10065,
        REP_TOO_BIG = 10066, RETRY_UNCACHED_REP = 10068, SEQ_FALSE_RETRY = 10076, BAD_HIGH_SLOT = 10077, DEADSESSION = 10078,
        WRONG_TYPE = 10083, DELEG_REVOKED = 10087, UNION_NOTSUPP = 10090, OFFLOAD_DENIED = 10091, NOXATTR = 10095, XATTR2BIG = 10096,
    }
}
/// `nfs_ftype4`.
pub mod ft { consts! { u32; REG = 1, DIR = 2, BLK = 3, CHR = 4, LNK = 5, SOCK = 6, FIFO = 7 } }
/// ACCESS bits.
pub mod acc { consts! { u32; READ = 1, LOOKUP = 2, MODIFY = 4, EXTEND = 8, DELETE = 16, EXECUTE = 32 } }
/// `sr_status_flags` that need the client to act.
pub mod seqf { consts! { u32; REVOKED = 0x8 | 0x10 | 0x20 | 0x40, RESTART_RECLAIM = 0x100 } }
pub const OPEN_READ: u32 = 1;
pub const OPEN_WRITE: u32 = 2;
pub const WANT_NO_DELEG: u32 = 0x400;
pub const RESULT_PRESERVE_UNLINKED: u32 = 8;
/// `nfs_lock_type4`; 3 and 4 are these two of a client that waits.
pub const READ_LT: u32 = 1;
pub const WRITE_LT: u32 = 2;
pub const WRITEW_LT: u32 = 4;
pub const UNSTABLE: u32 = 0;
pub const FILE_SYNC: u32 = 2;
/// Longest component name accepted in either direction.
pub const NAME_MAX: usize = 255;
pub const FHSIZE: usize = 128;

/// A failed operation: the server's status, or an errno of our own (connection given up, killed, no memory, malformed reply).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error { Nfs(u32), Os(i32) }
pub type Res<T> = Result<T, Error>;
impl From<Bad> for Error { fn from(_: Bad) -> Error { Error::Os(errno::EIO) } }

impl Error {
    pub const IO: Error = Error::Os(errno::EIO);
    pub const NOMEM: Error = Error::Os(errno::ENOMEM);
    /// The Linux errno user space sees.
    pub fn errno(self) -> i32 {
        let s = match self { Error::Os(e) => return e, Error::Nfs(s) => s };
        match s {
            st::PERM | st::NOENT | st::IO | st::NXIO | st::ACCESS | st::EXIST | st::XDEV | st::NOTDIR | st::ISDIR | st::INVAL
            | st::FBIG | st::NOSPC | st::ROFS | st::MLINK => s as i32,
            st::NAMETOOLONG => 36,
            st::NOTEMPTY => 39,
            st::DQUOT => 122,
            st::STALE | st::BADHANDLE | st::FHEXPIRED => 116,
            st::NOTSUPP | st::ATTRNOTSUPP | st::OP_ILLEGAL | st::UNION_NOTSUPP | st::OFFLOAD_DENIED => 95,
            st::DELAY | st::GRACE | st::LOCKED | st::DENIED => 11,
            // ENOLCK: a part of a lock cannot be changed, or no locks at all.
            st::LOCK_RANGE | st::LOCK_NOTSUPP => 37,
            st::DEADLOCK => 35,
            st::SHARE_DENIED => 13,
            st::WRONGSEC => 1,
            st::MOVED => 66,
            st::SYMLINK => 40,
            st::BADOWNER | st::BADCHAR | st::BADNAME | st::BADTYPE | st::WRONG_TYPE | st::BAD_RANGE => 22,
            st::OPENMODE => 9,
            st::FILE_OPEN => 16,
            st::MINOR_VERS_MISMATCH => errno::EPROTONOSUPPORT,
            st::NOXATTR => 61,
            st::XATTR2BIG => 7,
            _ => errno::EIO,
        }
    }
    /// The open state named by the request is gone or changed: regain it, then repeat.
    pub fn is_state(self) -> bool {
        matches!(self, Error::Nfs(st::STALE_STATEID | st::BAD_STATEID | st::OLD_STATEID | st::EXPIRED | st::ADMIN_REVOKED | st::DELEG_REVOKED))
    }
}

/// `nfs_fh4`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileHandle { n: u8, b: [u8; FHSIZE] }
impl FileHandle {
    pub fn new(s: &[u8]) -> Option<FileHandle> {
        if s.is_empty() || s.len() > FHSIZE { return None; }
        let mut f = FileHandle { n: s.len() as u8, b: [0; FHSIZE] };
        f.b[..s.len()].copy_from_slice(s);
        Some(f)
    }
    pub fn as_bytes(&self) -> &[u8] { &self.b[..self.n as usize] }
    pub fn dec(d: &mut Dec) -> D<FileHandle> { FileHandle::new(d.opaque(FHSIZE)?).ok_or(Bad) }
}
impl core::fmt::Debug for FileHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result { write!(f, "Fh{:02x?}", self.as_bytes()) }
}

/// `stateid4`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Stateid { pub seqid: u32, pub other: [u8; 12] }
impl Stateid {
    /// The anonymous stateid: no open behind the request.
    pub const ANON: Stateid = Stateid { seqid: 0, other: [0; 12] };
    pub fn enc(&self, e: &mut Enc) { e.u32(self.seqid); e.fixed(&self.other); }
    pub fn dec(d: &mut Dec) -> D<Stateid> {
        let seqid = d.u32()?;
        Ok(Stateid { seqid, other: d.fixed(12)?.try_into().map_err(|_| Bad)? })
    }
    /// The same open, "whatever its latest sequence number is".
    pub fn latest(&self) -> Stateid { Stateid { seqid: 0, ..*self } }
}

/// A name the server may be given or may give.
pub fn valid_name(n: &[u8]) -> bool { !n.is_empty() && n.len() <= NAME_MAX && !n.iter().any(|&b| b == b'/' || b == 0) && n != b"." && n != b".." }
