//! `fattr4`: the attributes the client asks for, sets and understands.
use alloc::string::String;
use core::fmt::Write;

use crate::proto::{ft, FileHandle};
use crate::xdr::{Bad, Dec, Enc, D};

macro_rules! bits { ($($n:ident = $v:expr),* $(,)?) => { $(pub const $n: u32 = $v;)* } }
/// Attribute numbers.
pub mod at {
    bits! {
        SUPPORTED = 0, TYPE = 1, CHANGE = 3, SIZE = 4, FSID = 8, LEASE_TIME = 10, RDATTR_ERROR = 11, FILEHANDLE = 19, FILEID = 20,
        FILES_AVAIL = 21, FILES_FREE = 22, FILES_TOTAL = 23, MAXNAME = 29, MAXREAD = 30, MAXWRITE = 31, MODE = 33, NUMLINKS = 35, OWNER = 36,
        OWNER_GROUP = 37, RAWDEV = 41, SPACE_AVAIL = 42, SPACE_FREE = 43, SPACE_TOTAL = 44, SPACE_USED = 45, TIME_ACCESS = 47,
        TIME_ACCESS_SET = 48, TIME_CREATE = 50, TIME_METADATA = 52, TIME_MODIFY = 53, TIME_MODIFY_SET = 54, MOUNTED_ON_FILEID = 55,
        XATTR_SUPPORT = 82,
    }
}

pub type Mask = [u32; 3];
const fn mask(v: &[u32]) -> Mask {
    let mut m = [0u32; 3];
    let mut i = 0;
    while i < v.len() { m[(v[i] / 32) as usize] |= 1 << (v[i] % 32); i += 1; }
    m
}
/// What a `stat` needs.
pub const STAT: Mask = mask(&[at::TYPE, at::CHANGE, at::SIZE, at::FSID, at::FILEID, at::MODE, at::NUMLINKS, at::OWNER, at::OWNER_GROUP, at::RAWDEV,
    at::SPACE_USED, at::TIME_ACCESS, at::TIME_CREATE, at::TIME_METADATA, at::TIME_MODIFY]);
/// A directory listing that also fills the caches.
pub const LIST: Mask = {
    let m = mask(&[at::RDATTR_ERROR, at::FILEHANDLE, at::MOUNTED_ON_FILEID]);
    [STAT[0] | m[0], STAT[1] | m[1], STAT[2] | m[2]]
};
pub const CHANGE: Mask = mask(&[at::CHANGE]);
/// Asked once at mount.
pub const LIMITS: Mask = mask(&[at::LEASE_TIME, at::MAXNAME, at::MAXREAD, at::MAXWRITE, at::XATTR_SUPPORT]);
pub const STATFS: Mask = mask(&[at::FILES_AVAIL, at::FILES_FREE, at::FILES_TOTAL, at::SPACE_AVAIL, at::SPACE_FREE, at::SPACE_TOTAL]);

pub fn has(m: &Mask, bit: u32) -> bool { m[(bit / 32) as usize] >> (bit % 32) & 1 != 0 }

/// Decoded attributes; a field is meaningful only if `mask` has its bit (the default otherwise).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Attrs {
    pub mask: Mask,
    pub ftype: u32, pub change: u64, pub size: u64, pub fsid: (u64, u64), pub lease_s: u32, pub rdattr_error: u32,
    pub fh: Option<FileHandle>, pub fileid: u64, pub files_avail: u64, pub files_free: u64, pub files_total: u64,
    pub maxname: u32, pub maxread: u64, pub maxwrite: u64, pub mode: u32, pub nlink: u32, pub uid: u32, pub gid: u32,
    pub rawdev: (u32, u32), pub space_avail: u64, pub space_free: u64, pub space_total: u64, pub space_used: u64,
    pub atime_ns: i64, pub btime_ns: i64, pub ctime_ns: i64, pub mtime_ns: i64, pub mounted_on: u64, pub xattr: bool,
}

const NOBODY: u32 = 65534;
/// `nfstime4` to nanoseconds, saturating.
fn time(d: &mut Dec) -> D<i64> {
    let (s, n) = (d.i64()?, d.u32()?);
    if n >= 1_000_000_000 { return Err(Bad); }
    Ok(s.saturating_mul(1_000_000_000).saturating_add(n as i64))
}
/// Owner string to an id: a plain number (what Linux servers send for sec=sys; -1 is no id), else `root[@domain]`, else nobody.
fn owner(s: &[u8]) -> u32 {
    let Ok(s) = core::str::from_utf8(s) else { return NOBODY };
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) { return s.parse().ok().filter(|u| *u != u32::MAX).unwrap_or(NOBODY); }
    if s == "root" || s.starts_with("root@") { 0 } else { NOBODY }
}

impl Attrs {
    pub fn has(&self, bit: u32) -> bool { has(&self.mask, bit) }
    /// Everything a file needs to be shown at all.
    pub fn usable(&self) -> bool { self.has(at::TYPE) && self.has(at::CHANGE) && self.has(at::SIZE) && (ft::REG..=ft::FIFO).contains(&self.ftype) }

    pub fn dec(d: &mut Dec) -> D<Attrs> {
        let m = d.bitmap()?;
        let body = d.opaque(1 << 16)?;
        let mut v = Dec::new(body);
        let mut a = Attrs { mask: m, nlink: 1, uid: NOBODY, gid: NOBODY, ..Attrs::default() };
        for bit in 0..96 {
            if !has(&m, bit) { continue; }
            match bit {
                at::SUPPORTED => { v.bitmap()?; }
                at::TYPE => a.ftype = v.u32()?,
                at::CHANGE => a.change = v.u64()?,
                at::SIZE => a.size = v.u64()?.min(i64::MAX as u64),
                at::FSID => a.fsid = (v.u64()?, v.u64()?),
                at::LEASE_TIME => a.lease_s = v.u32()?,
                at::RDATTR_ERROR => a.rdattr_error = v.u32()?,
                at::FILEHANDLE => a.fh = Some(FileHandle::dec(&mut v)?),
                at::FILEID => a.fileid = v.u64()?,
                at::FILES_AVAIL => a.files_avail = v.u64()?,
                at::FILES_FREE => a.files_free = v.u64()?,
                at::FILES_TOTAL => a.files_total = v.u64()?,
                at::MAXNAME => a.maxname = v.u32()?,
                at::MAXREAD => a.maxread = v.u64()?,
                at::MAXWRITE => a.maxwrite = v.u64()?,
                at::MODE => a.mode = v.u32()? & 0o7777,
                at::NUMLINKS => a.nlink = v.u32()?,
                at::OWNER => a.uid = owner(v.opaque(1024)?),
                at::OWNER_GROUP => a.gid = owner(v.opaque(1024)?),
                at::RAWDEV => a.rawdev = (v.u32()?, v.u32()?),
                at::SPACE_AVAIL => a.space_avail = v.u64()?,
                at::SPACE_FREE => a.space_free = v.u64()?,
                at::SPACE_TOTAL => a.space_total = v.u64()?,
                at::SPACE_USED => a.space_used = v.u64()?,
                at::TIME_ACCESS => a.atime_ns = time(&mut v)?,
                at::TIME_CREATE => a.btime_ns = time(&mut v)?,
                at::TIME_METADATA => a.ctime_ns = time(&mut v)?,
                at::TIME_MODIFY => a.mtime_ns = time(&mut v)?,
                at::MOUNTED_ON_FILEID => a.mounted_on = v.u64()?,
                at::XATTR_SUPPORT => a.xattr = v.bool()?,
                _ => return Err(Bad), // never asked for: its length is unknown
            }
        }
        if v.left() != 0 { return Err(Bad); }
        Ok(a)
    }
}

/// A time to set: the server's clock or a given one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetTime { Now, At(i64) }

/// Attributes to set (SETATTR, CREATE, OPEN with create).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetAttrs { pub mode: Option<u32>, pub uid: Option<u32>, pub gid: Option<u32>, pub size: Option<u64>, pub atime: Option<SetTime>, pub mtime: Option<SetTime> }

impl SetAttrs {
    pub fn mode(m: u32) -> SetAttrs { SetAttrs { mode: Some(m & 0o7777), ..SetAttrs::default() } }
    pub fn enc(&self, e: &mut Enc) {
        let mut l = [0u32; 6];
        let mut n = 0;
        for (on, bit) in [(self.size.is_some(), at::SIZE), (self.mode.is_some(), at::MODE), (self.uid.is_some(), at::OWNER), (self.gid.is_some(), at::OWNER_GROUP),
                          (self.atime.is_some(), at::TIME_ACCESS_SET), (self.mtime.is_some(), at::TIME_MODIFY_SET)] {
            if on { l[n] = bit; n += 1; }
        }
        e.bitmap(&mask(&l[..n]));
        let at = e.len();
        e.u32(0);
        if let Some(s) = self.size { e.u64(s); }
        if let Some(m) = self.mode { e.u32(m); }
        for id in [self.uid, self.gid].into_iter().flatten() {
            let mut s = String::new();
            let _ = write!(s, "{}", id);
            e.opaque(s.as_bytes());
        }
        for t in [self.atime, self.mtime].into_iter().flatten() {
            match t {
                SetTime::Now => e.u32(0),
                SetTime::At(ns) => { e.u32(1); e.i64(ns.div_euclid(1_000_000_000)); e.u32(ns.rem_euclid(1_000_000_000) as u32); }
            }
        }
        e.patch(at, (e.len() - at - 4) as u32);
    }
}
