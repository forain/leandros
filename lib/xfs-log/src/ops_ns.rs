//! The operation layer for names (lane xfsw6): what the server calls for create, mkdir, mknod,
//! symlink, O_TMPFILE, link, unlink, rmdir, rename, setattr, extended attributes and POSIX ACLs.
//!
//! One rule: every refusal comes before the first change. An operation checks the volume (read-only,
//! features), the names, the types, the limits (link count, name and target length, directory and
//! attribute forms the writer cannot grow) and the permissions that are the filesystem's business
//! (immutable and append-only inodes, project id inheritance) on in-core copies, and only then asks
//! for its transaction. The errno Linux gives is `errno(&err)` of what comes back; `LogError::Invalid`
//! carries the errno's name for the cases the other variants do not name.
//!
//! Done in the layer above (the VFS does them for Linux too); nothing here looks at the caller's identity:
//!  - write and search permission, ownership (chmod, utimes, ACLs, project flags), sticky directories (unlink,
//!    rmdir, rename, and `user.` attributes of a sticky directory), protected_hardlinks/symlinks, CAP_MKNOD,
//!    CAP_SYS_ADMIN for `trusted.`, CAP_SETFCAP for `security.capability`, the limits of the mount (EXDEV across mounts);
//!  - set-uid and set-gid: every chown of a non-directory passes `kill_suid`, whoever calls; a caller that is not in
//!    the group and has no CAP_FSETID also loses set-gid on chown, on chmod (clear it in `mode`), on create in a
//!    set-gid directory (clear it in `mode` when group execute is set) and after setting an access ACL (a `setattr`);
//!  - write, truncate and fallocate clear set-uid/set-gid (`setattr`), and those and chown remove
//!    `security.capability` (`xattr_remove`) before they change anything. Nothing in this library does it;
//!  - an unlinked file that was not opened with O_TMPFILE (or with O_EXCL) must not reach `link_tmpfile` (ENOENT).
//! The umask is applied here only because a default ACL replaces it.
//!
//! Lock order and memory follow ns.rs: every AG an operation can touch is locked in ascending order
//! before the first change, and nothing is kept across calls.
use crate::attr::*;
use crate::dir::*;
use crate::ns::*;
use crate::*;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use xfs_core::crc::update_cksum;
use xfs_core::dir::*;
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::util::*;

/// Deliberately broken variants for the negative controls of the tests (0: none).
static NS_BREAK: AtomicU32 = AtomicU32::new(0);
/// A last link goes without the unlinked list: the inode leaks.
pub const NS_BREAK_SKIP_UNLINKED: u32 = 1;
/// The link-count limit of mkdir is checked after the directory exists.
pub const NS_BREAK_LATE_REFUSAL: u32 = 2;
/// Not a broken variant but a fault: an unlinked inode cannot be freed.
pub const NS_BREAK_NO_FREE: u32 = 3;
/// The same, and the ACLs of a new inode find no space.
pub const NS_BREAK_NO_ACL: u32 = 4;
/// An unlinked inode cannot be freed at the first attempt.
pub const NS_BREAK_NO_FREE_ONCE: u32 = 5;
pub fn ns_break() -> u32 {
    NS_BREAK.load(Ordering::Relaxed)
}
pub fn set_ns_break(v: u32) {
    NS_BREAK.store(v, Ordering::Relaxed)
}

/// Most links an inode can have (XFS_MAXLINK).
pub const MAXLINK: u32 = (1u32 << 31) - 1;
const SYMLINK_MAX: usize = 1024;
const DIFLAG_IMMUTABLE: u16 = 1 << 3;
const DIFLAG_APPEND: u16 = 1 << 4;
/// Flags a new file or directory takes from its directory: sync, noatime, nodump, nodefrag, filestream
/// (measured on Linux with its default fs.xfs.inherit_* settings).
const DIFLAG_INHERIT: u16 = 1 << 5 | 1 << 6 | 1 << 7 | 1 << 13 | 1 << 14;
const DIFLAG_PROJINHERIT: u16 = 1 << 9;
const DIFLAG_EXTSIZE: u16 = 1 << 11;
const DIFLAG_EXTSZINHERIT: u16 = 1 << 12;
const S_ISGID: u16 = 0o2000;

pub const RENAME_NOREPLACE: u32 = 1;
pub const RENAME_EXCHANGE: u32 = 2;
pub const RENAME_WHITEOUT: u32 = 4;
pub const XATTR_CREATE: u32 = 1;
pub const XATTR_REPLACE: u32 = 2;

/// The attribute names Linux stores POSIX ACLs under (root namespace).
pub const ACL_ACCESS_ATTR: &[u8] = b"SGI_ACL_FILE";
pub const ACL_DEFAULT_ATTR: &[u8] = b"SGI_ACL_DEFAULT";

/// Mount state the operations need.
#[derive(Clone, Copy, Debug, Default)]
pub struct NsCfg {
    pub read_only: bool,
}

/// Who creates: owner, group and the umask (a default ACL of the directory replaces the umask).
#[derive(Clone, Copy, Debug)]
pub struct Creds {
    pub uid: u32,
    pub gid: u32,
    pub umask: u16,
}

// ---- errno ----

/// The errno Linux gives for an error of the layer (positive).
pub fn errno(e: &LogError) -> i32 {
    match e {
        LogError::NoSpace | LogError::LogFull => 28,
        LogError::Exists => 17,
        LogError::NotFound => 2,
        LogError::NotEmpty => 39,
        LogError::NotDir => 20,
        LogError::IsDir => 21,
        LogError::NoMemory | LogError::LimitExceeded(_) => 12,
        LogError::Unsupported(_) => 95,
        LogError::Busy => 11,
        LogError::Io | LogError::Shutdown(_) | LogError::LockOrder => 5,
        LogError::Invalid(s) => match *s {
            "ENOENT" => 2,
            "EPERM" => 1,
            "EACCES" => 13,
            "EBUSY" => 16,
            "EXDEV" => 18,
            "EINVAL" => 22,
            "EMLINK" => 31,
            "EROFS" => 30,
            "ENAMETOOLONG" => 36,
            "ENODATA" => 61,
            "ERANGE" => 34,
            "E2BIG" => 7,
            "ENOSPC" => 28,
            "ESTALE" => 116,
            "EOPNOTSUPP" => 95,
            _ => 22,
        },
        // EFSCORRUPTED (EUCLEAN): the on-disk data is bad
        _ => 117,
    }
}

fn inv(s: &'static str) -> LogError {
    LogError::Invalid(s)
}

/// A directory plan that outgrew what the writer can lay out is a full disk for the caller.
fn add_err(e: LogError) -> LogError {
    match e {
        LogError::Unsupported(_) => inv("ENOSPC"),
        e => e,
    }
}

fn ro(cfg: &NsCfg) -> Result<()> {
    if cfg.read_only {
        return Err(inv("EROFS"));
    }
    Ok(())
}

/// A name for a new entry or a lookup: empty is ENOENT, too long ENAMETOOLONG, '/' and NUL EINVAL.
fn nm(name: &[u8]) -> Result<()> {
    if name.is_empty() {
        return Err(inv("ENOENT"));
    }
    if name.len() > 255 {
        return Err(inv("ENAMETOOLONG"));
    }
    if name.iter().any(|&c| c == b'/' || c == 0) {
        return Err(inv("EINVAL"));
    }
    Ok(())
}

fn dotted(name: &[u8]) -> bool {
    name == b"." || name == b".."
}

fn flags_of(ip: &[u8]) -> u16 {
    be16(ip, 90)
}

fn refuse<D: LogDev>(xl: &XLog<D>) -> Result<()> {
    refuse_parent(xl).map_err(|_| inv("EOPNOTSUPP"))
}

/// The directory `dp` for a change: exists, is a directory, was not removed, readable by the writer.
fn dir_pre<D: LogDev>(xl: &XLog<D>, cfg: &NsCfg, dp: u64) -> Result<(Dir, Vec<u8>)> {
    ro(cfg)?;
    refuse(xl)?;
    let ip = xl.inode_view(dp)?;
    if be16(&ip, 2) & S_IFMT != S_IFDIR {
        return Err(LogError::NotDir);
    }
    if be32(&ip, 16) == 0 {
        return Err(inv("ENOENT"));
    }
    Ok((Dir::load(xl, dp)?, ip))
}

/// Immutable or append-only: no name of it may go or change.
fn immutable(ip: &[u8]) -> bool {
    flags_of(ip) & (DIFLAG_IMMUTABLE | DIFLAG_APPEND) != 0
}
/// Immutable: no entry may be added to it (an append-only directory takes new entries).
fn frozen(ip: &[u8]) -> bool {
    flags_of(ip) & DIFLAG_IMMUTABLE != 0
}

fn put_time<D: LogDev>(xl: &mut XLog<D>, tp: &mut Txn, ino: u64, off: usize, t: Now) -> Result<()> {
    let big = xl.sb.features_incompat & INCOMPAT_BIGTIME != 0;
    crate::ns::set_times(xl.inode_mut(tp, ino)?, big, t, &[off]);
    Ok(())
}

/// The inode a directory entry names, before the entry changes: what the entry says about it must be true, or the
/// damage would only show (as a shutdown) after the transaction changed something.
fn child<D: LogDev>(xl: &XLog<D>, e: &DEnt) -> Result<Vec<u8>> {
    let ip = xl.inode_view(e.ino)?;
    if ftype_of_mode(be16(&ip, 2)) != e.ftype || be32(&ip, 16) == 0 {
        return Err(LogError::Corrupt("dir: the entry's type or the link count of its inode is wrong"));
    }
    Ok(ip)
}

macro_rules! lock_or_cancel {
    ($xl:ident, $tp:ident, $a:ident, $ags:expr) => {
        let mut __ags: Vec<u32> = $ags;
        __ags.sort();
        __ags.dedup();
        for ag in __ags {
            if let Err(e) = $a.xl.lock_ag($a.tp, ag) {
                drop($a);
                let _ = $xl.trans_cancel($tp);
                return Err(e);
            }
        }
    };
}

// ---- new inodes ----

#[derive(Clone, Copy, PartialEq, Debug)]
enum Spec<'a> {
    Reg,
    Dir,
    /// A device, fifo or socket: the type bits and the encoded device number.
    Special(u16, u32),
    Symlink(&'a [u8]),
    /// O_TMPFILE: a regular file with no name, on the unlinked list.
    Tmp,
}

/// Device number as XFS stores it: 14 bits of major, 18 of minor.
pub fn encode_dev(major: u32, minor: u32) -> Result<u32> {
    if major >= 1 << 14 || minor >= 1 << 18 {
        return Err(inv("EINVAL"));
    }
    Ok((major << 18) | minor)
}

fn rmt_hdr_len() -> usize {
    56
}

fn symlink_blocks(bs: usize, len: usize) -> usize {
    len.div_ceil(bs - rmt_hdr_len())
}

fn render_symlink_block(bs: usize, daddr: u64, ino: u64, uuid: &[u8; 16], off: u32, part: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; bs];
    b[0..4].copy_from_slice(&xfs_core::attr::SYMLINK_RMT_MAGIC.to_be_bytes());
    b[4..8].copy_from_slice(&off.to_be_bytes());
    b[8..12].copy_from_slice(&(part.len() as u32).to_be_bytes());
    b[16..32].copy_from_slice(uuid);
    b[32..40].copy_from_slice(&ino.to_be_bytes());
    b[40..48].copy_from_slice(&daddr.to_be_bytes());
    b[48..56].fill(0xff);
    b[56..56 + part.len()].copy_from_slice(part);
    update_cksum(&mut b, 12);
    b
}

/// The ACL a new inode starts with and its mode, from the parent's default ACL (None: no default ACL,
/// the umask applies). Returns (mode, access ACL to store, default ACL to store).
fn inherit<D: LogDev>(xl: &XLog<D>, dp: u64, mode: u16, umask: u16, is_dir: bool) -> Result<(u16, Option<Vec<AclEnt>>, Option<Vec<AclEnt>>)> {
    let def = match attr_get(xl, dp, NS_ROOT, ACL_DEFAULT_ATTR)? {
        Some(v) => acl_from_disk(&v)?,
        None => return Ok((mode & !umask, None, None)),
    };
    let mut acl = def.clone();
    let has_mask = acl.iter().any(|e| e.tag == ACL_MASK);
    for e in acl.iter_mut() {
        match e.tag {
            ACL_USER_OBJ => e.perm &= (mode >> 6) & 7,
            ACL_MASK => e.perm &= (mode >> 3) & 7,
            ACL_GROUP_OBJ if !has_mask => e.perm &= (mode >> 3) & 7,
            ACL_OTHER => e.perm &= mode & 7,
            _ => {}
        }
    }
    let (nm_, store) = mode_of_acl(&acl, mode);
    Ok((nm_, if store { Some(acl) } else { None }, if is_dir { Some(def) } else { None }))
}

/// Create the inode and its name (`tmp`: no name). All refusals first; `Spec::Tmp` ignores `name`.
#[allow(clippy::too_many_arguments)]
fn new_node<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], spec: Spec, mode: u16, cr: &Creds, agpref: Option<u32>, now: Now) -> Result<u64> {
    let tmp = spec == Spec::Tmp;
    let (dir, dip) = dir_pre(xl, cfg, dp)?;
    if !tmp {
        if dotted(name) {
            return Err(LogError::Exists);
        }
        nm(name)?;
    }
    if frozen(&dip) {
        return Err(inv("EPERM"));
    }
    let is_dir = spec == Spec::Dir;
    if let Spec::Symlink(t) = spec {
        if t.is_empty() {
            return Err(inv("ENOENT"));
        }
        if t.len() >= SYMLINK_MAX {
            return Err(inv("ENAMETOOLONG"));
        }
    }
    if let Spec::Special(t, _) = spec {
        if !matches!(t, S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK) {
            return Err(inv("EINVAL"));
        }
    }
    let ft = ftype_of_mode(mode);
    if !tmp {
        if dir.lookup(xl, name)?.is_some() {
            return Err(LogError::Exists);
        }
        dir.try_clone()?.add(xl, DEnt { name: name.to_vec(), ino: WIDE, ftype: ft }).map_err(add_err)?;
    }
    if is_dir && be32(&dip, 16) >= MAXLINK && ns_break() != NS_BREAK_LATE_REFUSAL {
        return Err(inv("EMLINK"));
    }
    let bs = xl.sb.blocksize as usize;
    // (a parent pointer lives next to the target)
    let isz = xl.sb.inodesize as usize - DINODE_CORE_SIZE - if has_parent(xl) { crate::attr::parent_fork(name) } else { 0 };
    let remote = matches!(spec, Spec::Symlink(t) if t.len() > isz);
    let rblocks = if let Spec::Symlink(t) = spec { if remote { symlink_blocks(bs, t.len()) } else { 0 } } else { 0 };
    let lv = xl.ag_levels()?;
    let blocks = if tmp { crate::resv::ialloc(xl, &lv) } else { crate::resv::create(xl, dp)? }
        + if remote { rblocks as u64 + crate::resv::bmbt_grow(xl, 0, rblocks as u64) + crate::resv::allocfree(xl, &lv, rblocks as u64) } else { 0 };
    let pn = if tmp { (0, 0) } else { crate::ns::parent_new_need(xl)? };
    let blocks = blocks + pn.1;
    let res = res_for(xl, dp, 6)?.saturating_add(if remote { (rblocks * bs) as u32 } else { 0 }).saturating_add(pn.0);
    // what the new inode inherits from the directory
    let (mut gid, mut mode) = (cr.gid, mode);
    if be16(&dip, 2) & S_ISGID != 0 {
        gid = be32(&dip, 12);
        if is_dir {
            mode |= S_ISGID;
        }
    }
    let pflags = flags_of(&dip);
    let (mut nflags, mut projid, mut extsize) = (0u16, 0u32, 0u32);
    if matches!(spec, Spec::Reg | Spec::Dir | Spec::Tmp) {
        nflags |= pflags & DIFLAG_INHERIT;
    }
    if pflags & DIFLAG_PROJINHERIT != 0 {
        projid = (be16(&dip, 22) as u32) << 16 | be16(&dip, 20) as u32;
        if is_dir {
            nflags |= DIFLAG_PROJINHERIT;
        }
    }
    if pflags & DIFLAG_EXTSZINHERIT != 0 && matches!(spec, Spec::Reg | Spec::Dir | Spec::Tmp) {
        extsize = be32(&dip, 72);
        nflags |= if is_dir { DIFLAG_EXTSZINHERIT } else { DIFLAG_EXTSIZE };
    }
    // a default ACL replaces the umask (files, directories, devices; not symlinks)
    let acls = if matches!(spec, Spec::Symlink(_)) { (mode, None, None) } else { inherit(xl, dp, mode & 0o7777, cr.umask, is_dir)? };
    let mode = (mode & S_IFMT) | acls.0 & 0o7777;
    let mode = if matches!(spec, Spec::Symlink(_)) { (mode & S_IFMT) | 0o777 } else { mode };
    let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Normal)?;
    let mut d = Dfops::new();
    let agno = agpref.map_or(xl.sb.ino_agno(dp), |p| p % xl.sb.agcount);
    let mut ags = ags_of(xl, dp)?;
    ags.push(agno);
    if remote {
        ags = (0..xl.sb.agcount).collect();
    }
    let mut a = Alloc::new(xl, &mut tp);
    lock_or_cancel!(xl, tp, a, ags);
    let nlink = if is_dir { 2 } else if tmp { 0 } else { 1 };
    let ino = match a.ialloc(agno, mode, cr.uid, gid, nlink, now) {
        Ok(Some(i)) => i,
        Ok(None) => {
            drop(a);
            if tp.is_dirty() {
                // an AGFL was brought to length before its AG was refused: that stands on its own (see ns::create)
                xl.trans_commit(tp)?;
            } else {
                xl.trans_cancel(tp)?;
            }
            return Err(LogError::NoSpace);
        }
        Err(e) => {
            drop(a);
            let _ = xl.trans_cancel(tp);
            return Err(e);
        }
    };
    {
        let ip = a.xl.inode_mut(a.tp, ino)?;
        ip[90..92].copy_from_slice(&nflags.to_be_bytes());
        ip[20..22].copy_from_slice(&(projid as u16).to_be_bytes());
        ip[22..24].copy_from_slice(&((projid >> 16) as u16).to_be_bytes());
        ip[72..76].copy_from_slice(&extsize.to_be_bytes());
    }
    match spec {
        Spec::Special(_, dev) => {
            let ip = a.xl.inode_mut(a.tp, ino)?;
            ip[5] = FMT_DEV;
            ip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + 4].copy_from_slice(&dev.to_be_bytes());
            a.xl.log_inode_local(a.tp, ino)?;
        }
        Spec::Symlink(t) if !remote => {
            let ip = a.xl.inode_mut(a.tp, ino)?;
            ip[5] = FMT_LOCAL;
            ip[56..64].copy_from_slice(&(t.len() as u64).to_be_bytes());
            ip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + t.len()].copy_from_slice(t);
            a.xl.log_inode_local(a.tp, ino)?;
        }
        Spec::Symlink(t) => {
            let mut fk = Fork::default();
            let (added, partial) = alloc_range_p(&mut a, &mut d, ino, &mut fk, 0, rblocks as u64, false)?;
            if partial || added == 0 {
                // promised space cannot run out: this is a bug, and the transaction is dirty
                return Err(a.xl.shutdown("symlink blocks: the promised space was not there"));
            }
            store(&mut a, &mut d, ino, &mut fk, added)?;
            a.xl.inode_mut(a.tp, ino)?[56..64].copy_from_slice(&(t.len() as u64).to_be_bytes());
            a.xl.log_inode_fork(a.tp, ino)?;
            let (sbk, uuid) = (a.xl.sb.clone(), a.xl.sb.block_uuid());
            let bb = (bs / 512) as u32;
            let pl = bs - rmt_hdr_len();
            for k in 0..rblocks {
                let e = fk.lookup(k as u64).ok_or(LogError::Corrupt("symlink: block not mapped"))?;
                let daddr = sbk.fsb_daddr(e.fsb + (k as u64 - e.off));
                let part = &t[k * pl..((k + 1) * pl).min(t.len())];
                let img = render_symlink_block(bs, daddr, ino, &uuid, (k * pl) as u32, part);
                let b = a.xl.buf_get_new(a.tp, daddr, bb, BLFT_SYMLINK)?;
                b.copy_from_slice(&img);
                a.xl.log_buf(a.tp, daddr, 0, bs)?;
            }
        }
        _ => {}
    }
    if tmp {
        if let Err(e) = a.iunlink_insert(ino) {
            return Err(e);
        }
    } else {
        if is_dir {
            let empty = Dir::new_empty(a.xl, ino, dp)?;
            dir_store(&mut a, &mut d, &empty, &empty)?;
            nlink_add(&mut a, dp, 1)?;
        }
        crate::ns::parent_new(&mut a, &mut d, dp, name, ino, now)?;
        let mut nd = dir.try_clone()?;
        nd.add(&*a.xl, DEnt { name: name.to_vec(), ino, ftype: ft })?;
        dir_store(&mut a, &mut d, &dir, &nd)?;
        crate::ns::stamp(&mut a, dp, now, &[40, 48])?;
    }
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    if ns_break() == NS_BREAK_LATE_REFUSAL && is_dir && be32(&xl.inode_view(dp)?, 16) > MAXLINK {
        return Err(inv("EMLINK"));
    }
    // the ACLs, as Linux does it, in transactions of their own after the inode exists
    let r = (|| -> Result<()> {
        if ns_break() == NS_BREAK_NO_ACL {
            return Err(LogError::NoSpace);
        }
        if let Some(acl) = &acls.1 {
            attr_set(xl, ino, NS_ROOT, ACL_ACCESS_ATTR, &acl_to_disk(acl), SetMode::Any, now)?;
        }
        if let Some(def) = &acls.2 {
            attr_set(xl, ino, NS_ROOT, ACL_DEFAULT_ATTR, &acl_to_disk(def), SetMode::Any, now)?;
        }
        Ok(())
    })();
    if let Err(e) = r {
        // undo: the name goes, the inode is freed (when that fails too, it is the caller's to free)
        let gone = tmp || if is_dir { rmdir(xl, cfg, dp, name, now).is_ok() } else { unlink(xl, cfg, dp, name, now).is_ok() };
        if gone && free(xl, ino).is_err() {
            xl.unfreed = Some(ino);
        }
        return Err(e);
    }
    Ok(ino)
}

/// Free an unlinked inode.
fn free<D: LogDev>(xl: &mut XLog<D>, ino: u64) -> Result<()> {
    let once = NS_BREAK.compare_exchange(NS_BREAK_NO_FREE_ONCE, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok();
    if once || matches!(ns_break(), NS_BREAK_NO_FREE | NS_BREAK_NO_ACL) {
        return Err(LogError::NoMemory);
    }
    inactivate(xl, ino)
}

/// A regular file. `mode`: permission bits (the type is added).
pub fn create_file<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], mode: u16, cr: &Creds, agpref: Option<u32>, now: Now) -> Result<u64> {
    new_node(xl, cfg, dp, name, Spec::Reg, S_IFREG | (mode & 0o7777), cr, agpref, now)
}

pub fn mkdir<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], mode: u16, cr: &Creds, agpref: Option<u32>, now: Now) -> Result<u64> {
    new_node(xl, cfg, dp, name, Spec::Dir, S_IFDIR | (mode & 0o7777), cr, agpref, now)
}

/// mknod: `mode` carries the type (S_IFREG creates a regular file, S_IFCHR/S_IFBLK a device with
/// (major, minor; the whiteout device 0:0 too), S_IFIFO, S_IFSOCK); S_IFDIR is EPERM and S_IFLNK EINVAL, as for Linux.
pub fn mknod<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], mode: u16, dev: (u32, u32), cr: &Creds, now: Now) -> Result<u64> {
    let t = mode & S_IFMT;
    match t {
        0 | S_IFREG => new_node(xl, cfg, dp, name, Spec::Reg, S_IFREG | (mode & 0o7777), cr, None, now),
        S_IFCHR | S_IFBLK => {
            new_node(xl, cfg, dp, name, Spec::Special(t, encode_dev(dev.0, dev.1)?), mode, cr, None, now)
        }
        S_IFIFO | S_IFSOCK => new_node(xl, cfg, dp, name, Spec::Special(t, 0), mode, cr, None, now),
        S_IFDIR => Err(inv("EPERM")),
        _ => Err(inv("EINVAL")),
    }
}

/// A symbolic link (mode 0777; inline when the target fits the inode, else in blocks).
pub fn symlink<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], target: &[u8], cr: &Creds, now: Now) -> Result<u64> {
    new_node(xl, cfg, dp, name, Spec::Symlink(target), S_IFLNK | 0o777, cr, None, now)
}

/// The target of the symbolic link `ino` as the log sees it: a target in blocks may not be home yet.
pub fn readlink<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<Vec<u8>> {
    let ip = xl.inode_view(ino)?;
    if be16(&ip, 2) & S_IFMT != S_IFLNK {
        return Err(inv("EINVAL"));
    }
    let size = be64(&ip, 56) as usize;
    if size == 0 || size > SYMLINK_MAX {
        return Err(LogError::Corrupt("symlink size"));
    }
    if ip[5] == FMT_LOCAL {
        let cap = if ip[82] != 0 { ip[82] as usize * 8 } else { ip.len() - DINODE_CORE_SIZE };
        if size > cap {
            return Err(LogError::Corrupt("local symlink size"));
        }
        let t = ip.get(DINODE_CORE_SIZE..DINODE_CORE_SIZE + size).ok_or(LogError::Corrupt("local symlink size"))?;
        return try_bytes(t);
    }
    let bs = xl.sb.blocksize as usize;
    let (fk, _) = load_ro(xl, ino)?;
    let mut out = try_with_cap(size)?;
    let mut buf = try_with_cap(bs)?;
    buf.resize(bs, 0u8);
    for k in 0..symlink_blocks(bs, size) as u64 {
        let e = fk.lookup(k).ok_or(LogError::Corrupt("symlink: block not mapped"))?;
        let daddr = xl.sb.fsb_daddr(e.fsb + (k - e.off));
        xl.read_cached(daddr, &mut buf)?;
        let h = xfs_core::attr::RmtHdr::parse(&xl.sb, xfs_core::attr::SYMLINK_RMT_MAGIC, daddr, ino, &buf)?;
        let part = h.payload(&buf);
        if h.offset as usize != out.len() || out.len() + part.len() > size {
            return Err(LogError::Corrupt("symlink block offset"));
        }
        out.extend_from_slice(part);
    }
    if out.len() != size {
        return Err(LogError::Corrupt("symlink length"));
    }
    Ok(out)
}

/// Is `ino` an allocated inode, as the log sees the inode btree? For numbers from outside (file handles).
pub fn inode_allocated<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<bool> {
    use xfs_core::btree::{BtKind, SBlock};
    let sb = &xl.sb;
    let agno = sb.ino_agno(ino);
    if agno >= sb.agcount || sb.ino_agbno(ino) >= sb.ag_blocks(agno) {
        return Ok(false);
    }
    let agino = sb.ino_agino(ino);
    let mut agi = [0u8; 512];
    xl.read_cached(sb.agb_daddr(agno, 0) + 2, &mut agi)?;
    let (mut bno, mut level) = (be32(&agi, 20), be32(&agi, 24));
    let bs = sb.blocksize as usize;
    let mut buf = try_with_cap(bs)?;
    buf.resize(bs, 0u8);
    if level == 0 || level > 16 {
        return Err(LogError::Corrupt("inobt level"));
    }
    loop {
        if bno == 0 || bno >= sb.ag_blocks(agno) {
            return Err(LogError::Corrupt("inobt block number"));
        }
        // the cache verified the block when it was read; a changed one has no checksum yet
        xl.read_cached(sb.agb_daddr(agno, bno), &mut buf)?;
        update_cksum(&mut buf, 52);
        let b = SBlock::parse(sb, BtKind::Ino, agno, bno, &buf)?;
        if b.hdr.level as u32 != level - 1 {
            return Err(LogError::Corrupt("inobt block level"));
        }
        // the last record (or key) that starts at or before the inode
        let key = |i: usize| if b.is_leaf() { b.inobt_rec(i).startino } else { be32(b.node_key(i), 0) };
        let (mut lo, mut hi) = (0, b.numrecs());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if key(mid) <= agino { lo = mid + 1 } else { hi = mid }
        }
        if lo == 0 {
            return Ok(false);
        }
        if b.is_leaf() {
            let r = b.inobt_rec(lo - 1);
            let slot = agino - r.startino;
            return Ok(slot < 64 && r.slot_present(slot) && !r.slot_free(slot));
        }
        bno = b.node_ptr(lo - 1);
        level -= 1;
    }
}

/// O_TMPFILE: an unnamed regular file with link count 0 on the unlinked list (a crash frees it).
/// `dp` is the directory it was opened in (its group, project and default ACL apply).
pub fn tmpfile<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, mode: u16, cr: &Creds, now: Now) -> Result<u64> {
    new_node(xl, cfg, dp, b"", Spec::Tmp, S_IFREG | (mode & 0o7777), cr, None, now)
}

// ---- link, unlink, rmdir, rename ----

/// May `ip` get a name in `dip` under the project rules? Devices, fifos and sockets without a project may, as for
/// Linux (project setup skips them).
fn same_project(dip: &[u8], ip: &[u8]) -> bool {
    let (dp, p) = ((be16(dip, 20), be16(dip, 22)), (be16(ip, 20), be16(ip, 22)));
    let special = matches!(be16(ip, 2) & S_IFMT, S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK);
    flags_of(dip) & DIFLAG_PROJINHERIT == 0 || dp == p || (special && p == (0, 0))
}

fn link_impl<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], ino: u64, tmp: bool, now: Now) -> Result<()> {
    let (dir, dip) = dir_pre(xl, cfg, dp)?;
    if dotted(name) {
        return Err(LogError::Exists);
    }
    nm(name)?;
    let ip = xl.inode_view(ino)?;
    let mode = be16(&ip, 2);
    if mode & S_IFMT == S_IFDIR {
        return Err(inv("EPERM"));
    }
    if immutable(&ip) || frozen(&dip) {
        return Err(inv("EPERM"));
    }
    if tmp {
        if be32(&ip, 16) != 0 {
            return Err(inv("EINVAL"));
        }
    } else if be32(&ip, 16) == 0 {
        return Err(inv("ENOENT"));
    }
    if be32(&ip, 16) >= MAXLINK {
        return Err(inv("EMLINK"));
    }
    if !same_project(&dip, &ip) {
        return Err(inv("EXDEV"));
    }
    if dir.lookup(xl, name)?.is_some() {
        return Err(LogError::Exists);
    }
    if !tmp {
        let mut nd = dir.try_clone()?;
        nd.add(xl, DEnt { name: name.to_vec(), ino: WIDE, ftype: ftype_of_mode(mode) }).map_err(add_err)?;
        return crate::ns::link(xl, dp, name, ino, now);
    }
    let mut nd = dir.try_clone()?;
    nd.add(xl, DEnt { name: name.to_vec(), ino, ftype: ftype_of_mode(mode) }).map_err(add_err)?;
    let v = parent_value(xl, dp)?;
    let ps = [parent_prep(xl, ino, None, Some((name, &v)))?];
    let pn = parents_need(xl, &ps)?;
    let mut tp = xl.trans_alloc_blocks(res_for(xl, dp, 6)?.saturating_add(pn.0), crate::resv::link(xl, dp)? + pn.1, Resv::Normal)?;
    let mut d = Dfops::new();
    let mut ags = ags_of(xl, dp)?;
    ags.push(xl.sb.ino_agno(ino));
    ags.extend(pn.2);
    let mut a = Alloc::new(xl, &mut tp);
    lock_or_cancel!(xl, tp, a, ags);
    parents_or_end!(xl, tp, a, d, ps, now);
    a.iunlink_remove(ino)?;
    dir_store(&mut a, &mut d, &dir, &nd)?;
    nlink_set(&mut a, ino, 1)?;
    crate::ns::stamp(&mut a, ino, now, &[48])?;
    crate::ns::stamp(&mut a, dp, now, &[40, 48])?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)
}

/// link(2): another name for the non-directory `ino`.
pub fn link<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], ino: u64, now: Now) -> Result<()> {
    link_impl(xl, cfg, dp, name, ino, false, now)
}

/// linkat of an O_TMPFILE (link count 0, on the unlinked list): the first name; the inode leaves the list.
pub fn link_tmpfile<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], ino: u64, now: Now) -> Result<()> {
    link_impl(xl, cfg, dp, name, ino, true, now)
}

/// unlink(2). Returns (inode, whether it lost its last link: it is then on the unlinked list and
/// the server calls `inactivate` when the last open file closes).
pub fn unlink<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], now: Now) -> Result<(u64, bool)> {
    let (dir, dip) = dir_pre(xl, cfg, dp)?;
    if dotted(name) {
        return Err(LogError::IsDir);
    }
    nm(name)?;
    let e = dir.lookup(xl, name)?.ok_or(LogError::NotFound)?;
    if e.ftype == FT_DIR {
        return Err(LogError::IsDir);
    }
    if immutable(&child(xl, &e)?) || immutable(&dip) {
        return Err(inv("EPERM"));
    }
    crate::ns::unlink(xl, dp, name, now)
}

/// rmdir(2).
pub fn rmdir<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, dp: u64, name: &[u8], now: Now) -> Result<u64> {
    let (dir, dip) = dir_pre(xl, cfg, dp)?;
    if immutable(&dip) {
        return Err(inv("EPERM"));
    }
    if name == b"." {
        return Err(inv("EINVAL"));
    }
    if name == b".." {
        return Err(LogError::NotEmpty);
    }
    nm(name)?;
    let e = dir.lookup(xl, name)?.ok_or(LogError::NotFound)?;
    if e.ftype != FT_DIR {
        return Err(LogError::NotDir);
    }
    if immutable(&child(xl, &e)?) {
        return Err(inv("EPERM"));
    }
    crate::ns::rmdir(xl, dp, name, now)
}

/// rename(2) with `flags` (RENAME_NOREPLACE; RENAME_EXCHANGE and RENAME_WHITEOUT are EINVAL in v1).
pub fn rename<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, odp: u64, oname: &[u8], ndp: u64, nname: &[u8], flags: u32, now: Now) -> Result<()> {
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT) != 0 || flags & (RENAME_EXCHANGE | RENAME_WHITEOUT) != 0 {
        return Err(inv("EINVAL"));
    }
    let (od, odip) = dir_pre(xl, cfg, odp)?;
    let (nd, ndip) = if odp == ndp { (od.try_clone()?, xl.inode_view(ndp)?) } else { dir_pre(xl, cfg, ndp)? };
    if dotted(oname) || dotted(nname) {
        return Err(inv("EBUSY"));
    }
    nm(oname)?;
    nm(nname)?;
    let src = od.lookup(xl, oname)?.ok_or(LogError::NotFound)?;
    let sip = child(xl, &src)?;
    let dst = nd.lookup(xl, nname)?;
    if let Some(t) = &dst {
        if flags & RENAME_NOREPLACE != 0 {
            return Err(LogError::Exists);
        }
        if t.ino == src.ino {
            return Ok(());
        }
    }
    if immutable(&sip) || immutable(&odip) || frozen(&ndip) {
        return Err(inv("EPERM"));
    }
    // (Linux applies the rule within one directory too)
    if !same_project(&ndip, &sip) {
        return Err(inv("EXDEV"));
    }
    if let Some(t) = &dst {
        // an append-only directory takes new names but gives none up
        if immutable(&child(xl, t)?) || immutable(&ndip) {
            return Err(inv("EPERM"));
        }
    }
    if src.ftype == FT_DIR && odp != ndp && dst.is_none() && be32(&ndip, 16) >= MAXLINK {
        return Err(inv("EMLINK"));
    }
    if dst.is_none() {
        // a directory that cannot take the name is a full disk (design 2.2)
        let mut plan = nd;
        if odp == ndp {
            plan.remove(xl, oname)?;
        }
        plan.add(xl, DEnt { name: nname.to_vec(), ino: src.ino, ftype: src.ftype }).map_err(add_err)?;
    }
    // Linux answers EEXIST, not ENOTEMPTY, for a target directory that has entries
    crate::ns::rename(xl, odp, oname, ndp, nname, flags & RENAME_NOREPLACE != 0, now).map_err(|e| if e == LogError::NotEmpty { LogError::Exists } else { e })
}

/// The last close of an unlinked inode: free its blocks and the inode.
pub fn release<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, ino: u64) -> Result<()> {
    ro(cfg)?;
    free(xl, ino)
}

/// Free every inode on the unlinked lists of the AGIs (what Linux does at mount): the files that
/// were open, and the O_TMPFILEs, when the machine stopped. Returns how many.
pub fn reclaim_unlinked<D: LogDev>(xl: &mut XLog<D>) -> Result<u32> {
    let mut n = 0;
    for ag in 0..xl.sb.agcount {
        for k in 0..xfs_core::ag::AGI_UNLINKED_BUCKETS {
            let mut last = u32::MAX;
            loop {
                let mut b = [0u8; 512];
                xl.read_cached(xl.sb.agb_daddr(ag, 0) + 2, &mut b)?;
                let head = be32(&b, 40 + 4 * k);
                if head == u32::MAX {
                    break;
                }
                if head == last {
                    return Err(LogError::Unsupported("reclaim: an inode did not leave the unlinked list"));
                }
                last = head;
                let ino = xl.sb.make_ino(ag, head);
                inactivate(xl, ino)?;
                n += 1;
            }
        }
    }
    Ok(n)
}

// ---- setattr ----

/// What setattr changes. `mode` is the permission bits (07777); the type stays.
#[derive(Clone, Copy, Debug, Default)]
pub struct SetAttr {
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub atime: Option<Now>,
    pub mtime: Option<Now>,
    /// Set or clear project inheritance of a directory (the project id itself is not changeable in v1).
    pub projinherit: Option<bool>,
    pub projid: Option<u32>,
    /// Clear set-uid, and set-gid on a file with group execute (not on a directory). Linux does it on every
    /// chown, also by root and also to the same owner.
    pub kill_suid: bool,
}

/// Change attributes. A new mode also goes into the access ACL, when there is one (its owner, mask and other
/// entries, as Linux's posix_acl_chmod): the ACL first, in a transaction of its own, because only that step can be
/// refused for space. On an append-only file the times may only be set to `now`.
pub fn setattr<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, ino: u64, sa: &SetAttr, now: Now) -> Result<()> {
    ro(cfg)?;
    let ip = xl.inode_view(ino)?;
    let mode0 = be16(&ip, 2);
    for t in [sa.atime, sa.mtime].into_iter().flatten() {
        if t.1 >= 1_000_000_000 {
            return Err(inv("EINVAL"));
        }
    }
    if let Some(p) = sa.projid {
        if p != ((be16(&ip, 22) as u32) << 16 | be16(&ip, 20) as u32) {
            return Err(inv("EOPNOTSUPP"));
        }
    }
    // (Linux accepts the flag on a file and does not act on it)
    let sa = &SetAttr { projinherit: if mode0 & S_IFMT == S_IFDIR { sa.projinherit } else { None }, ..*sa };
    let touch = sa.mode.is_none() && sa.uid.is_none() && sa.gid.is_none() && sa.projinherit.is_none() && [sa.atime, sa.mtime].into_iter().flatten().all(|t| t == now);
    if if touch { frozen(&ip) } else { immutable(&ip) } {
        return Err(inv("EPERM"));
    }
    let kill = sa.kill_suid && mode0 & S_IFMT != S_IFDIR;
    let any = (kill && mode0 & 0o6000 != 0) || sa.mode.is_some() || sa.uid.is_some() || sa.gid.is_some() || sa.atime.is_some() || sa.mtime.is_some() || sa.projinherit.is_some();
    if !any {
        return Ok(());
    }
    let mut mode = mode0;
    if let Some(m) = sa.mode {
        mode = (mode0 & S_IFMT) | (m & 0o7777);
        acl_chmod(xl, ino, mode, now)?;
    }
    let mut tp = xl.trans_alloc(8192)?;
    if kill {
        mode &= !0o4000;
        if mode & 0o010 != 0 {
            mode &= !S_ISGID;
        }
    }
    {
        let ipm = xl.inode_mut(&mut tp, ino)?;
        ipm[2..4].copy_from_slice(&mode.to_be_bytes());
        if let Some(u) = sa.uid {
            ipm[8..12].copy_from_slice(&u.to_be_bytes());
        }
        if let Some(g) = sa.gid {
            ipm[12..16].copy_from_slice(&g.to_be_bytes());
        }
        if let Some(p) = sa.projinherit {
            let f = be16(ipm, 90);
            let f = if p { f | DIFLAG_PROJINHERIT } else { f & !DIFLAG_PROJINHERIT };
            ipm[90..92].copy_from_slice(&f.to_be_bytes());
        }
        let cc = be64(ipm, 104).wrapping_add(1);
        ipm[104..112].copy_from_slice(&cc.to_be_bytes());
    }
    if let Some(t) = sa.atime {
        put_time(xl, &mut tp, ino, 32, t)?;
    }
    if let Some(t) = sa.mtime {
        put_time(xl, &mut tp, ino, 40, t)?;
    }
    put_time(xl, &mut tp, ino, 48, now)?;
    xl.log_inode(&mut tp, ino)?;
    xl.trans_commit(tp)
}

// ---- extended attributes ----

enum XName<'a> {
    Plain(u8, &'a [u8]),
    AclAccess,
    AclDefault,
}

fn xname(full: &[u8]) -> Result<XName<'_>> {
    if full.is_empty() || full.len() > 255 {
        return Err(inv("ERANGE"));
    }
    if let Some(n) = full.strip_prefix(b"user.") {
        return if n.is_empty() { Err(inv("EINVAL")) } else { Ok(XName::Plain(NS_USER, n)) };
    }
    if let Some(n) = full.strip_prefix(b"trusted.") {
        return if n.is_empty() { Err(inv("EINVAL")) } else { Ok(XName::Plain(NS_ROOT, n)) };
    }
    if let Some(n) = full.strip_prefix(b"security.") {
        return if n.is_empty() { Err(inv("EINVAL")) } else { Ok(XName::Plain(NS_SECURE, n)) };
    }
    match full {
        b"system.posix_acl_access" => Ok(XName::AclAccess),
        b"system.posix_acl_default" => Ok(XName::AclDefault),
        _ => Err(inv("EOPNOTSUPP")),
    }
}

/// An attribute change on an inode whose attribute fork the writer cannot edit is EOPNOTSUPP, one
/// that would make a fork it cannot write is ENOSPC (a form limit, design 2.2).
fn attr_pre<D: LogDev>(xl: &XLog<D>, cfg: &NsCfg, ino: u64) -> Result<Vec<u8>> {
    ro(cfg)?;
    refuse(xl)?;
    attr_check(xl, ino).map_err(|e| match e {
        LogError::Unsupported(_) => inv("EOPNOTSUPP"),
        e => e,
    })?;
    xl.inode_view(ino)
}

fn set_err(e: LogError) -> LogError {
    match e {
        LogError::Unsupported(_) => inv("ENOSPC"),
        e => e,
    }
}

/// setxattr(2): `full` is the whole name ("user.x"). The `system.posix_acl_*` names take the Linux
/// user-space ACL format.
pub fn xattr_set<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, ino: u64, full: &[u8], value: &[u8], flags: u32, now: Now) -> Result<()> {
    if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 || flags == XATTR_CREATE | XATTR_REPLACE {
        return Err(inv("EINVAL"));
    }
    let nm_ = xname(full)?;
    if value.len() > MAX_VALUE {
        return Err(inv("E2BIG"));
    }
    let ip = attr_pre(xl, cfg, ino)?;
    if immutable(&ip) {
        return Err(inv("EPERM"));
    }
    let mode = if flags == XATTR_CREATE { SetMode::Create } else if flags == XATTR_REPLACE { SetMode::Replace } else { SetMode::Any };
    match nm_ {
        XName::Plain(fl, n) => {
            if fl == NS_USER && !matches!(be16(&ip, 2) & S_IFMT, S_IFREG | S_IFDIR) {
                return Err(inv("EPERM"));
            }
            attr_set(xl, ino, fl, n, value, mode, now).map_err(set_err).map_err(|e| if e == LogError::NotFound { inv("ENODATA") } else { e })
        }
        XName::AclAccess | XName::AclDefault => {
            let def = matches!(nm_, XName::AclDefault);
            let acl = acl_from_user(value)?;
            acl_set(xl, cfg, ino, def, if acl.is_empty() { None } else { Some(&acl) }, now)
        }
    }
}

/// getxattr(2); ENODATA when there is none.
pub fn xattr_get<D: LogDev>(xl: &XLog<D>, ino: u64, full: &[u8]) -> Result<Vec<u8>> {
    let r = match xname(full)? {
        XName::Plain(fl, n) => attr_get(xl, ino, fl, n)?,
        XName::AclAccess => acl_get(xl, ino, false)?.map(|a| acl_to_user(&a)),
        XName::AclDefault => acl_get(xl, ino, true)?.map(|a| acl_to_user(&a)),
    };
    r.ok_or(inv("ENODATA"))
}

/// listxattr(2): the full names (the attributes of the root namespace are listed for `all`, which
/// the caller sets for CAP_SYS_ADMIN; the ACLs are listed as `system.posix_acl_*`).
pub fn xattr_list<D: LogDev>(xl: &XLog<D>, ino: u64, all: bool) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    attr_names(xl, ino, &mut |flags, name| {
        let (pre, hide): (&[u8], bool) = match flags {
            NS_USER => (b"user.", false),
            NS_SECURE => (b"security.", false),
            _ => {
                // Linux lists the ACLs twice: as their system name and as the raw root attribute
                if name == ACL_ACCESS_ATTR {
                    out.push(b"system.posix_acl_access".to_vec());
                }
                if name == ACL_DEFAULT_ATTR {
                    out.push(b"system.posix_acl_default".to_vec());
                }
                (b"trusted.", !all)
            }
        };
        if !hide {
            let mut n = pre.to_vec();
            n.extend_from_slice(name);
            out.push(n);
        }
        Ok(())
    })?;
    Ok(out)
}

/// removexattr(2); ENODATA when there is none.
pub fn xattr_remove<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, ino: u64, full: &[u8], now: Now) -> Result<()> {
    let nm_ = xname(full)?;
    let ip = attr_pre(xl, cfg, ino)?;
    if immutable(&ip) {
        return Err(inv("EPERM"));
    }
    match nm_ {
        XName::Plain(fl, n) => {
            if fl == NS_USER && !matches!(be16(&ip, 2) & S_IFMT, S_IFREG | S_IFDIR) {
                return Err(inv("EPERM"));
            }
            attr_remove(xl, ino, fl, n, now).map_err(|e| if e == LogError::NotFound { inv("ENODATA") } else { e })
        }
        XName::AclAccess | XName::AclDefault => {
            let def = matches!(nm_, XName::AclDefault);
            if attr_get(xl, ino, NS_ROOT, if def { ACL_DEFAULT_ATTR } else { ACL_ACCESS_ATTR })?.is_none() {
                // as Linux: removing an ACL that is not there is not an error
                return Ok(());
            }
            acl_set(xl, cfg, ino, def, None, now)
        }
    }
}

// ---- POSIX ACLs ----

pub const ACL_USER_OBJ: u16 = 1;
pub const ACL_USER: u16 = 2;
pub const ACL_GROUP_OBJ: u16 = 4;
pub const ACL_GROUP: u16 = 8;
pub const ACL_MASK: u16 = 0x10;
pub const ACL_OTHER: u16 = 0x20;
const ACL_MAX: usize = (MAX_VALUE - 4) / 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclEnt {
    pub tag: u16,
    pub perm: u16,
    /// uid or gid for ACL_USER and ACL_GROUP, else 0.
    pub id: u32,
}

/// The on-disk form: a big-endian count, then 12 bytes per entry (tag, id (all ones when unused), perm, pad).
pub fn acl_to_disk(acl: &[AclEnt]) -> Vec<u8> {
    let mut v = (acl.len() as u32).to_be_bytes().to_vec();
    for e in acl {
        v.extend_from_slice(&(e.tag as u32).to_be_bytes());
        let id = if matches!(e.tag, ACL_USER | ACL_GROUP) { e.id } else { u32::MAX };
        v.extend_from_slice(&id.to_be_bytes());
        v.extend_from_slice(&e.perm.to_be_bytes());
        v.extend_from_slice(&[0, 0]);
    }
    v
}

/// Anyone with CAP_SYS_ADMIN can write the raw attribute, so the contents are checked like a user's.
pub fn acl_from_disk(v: &[u8]) -> Result<Vec<AclEnt>> {
    let n = be32(v, 0) as usize;
    if v.len() < 4 || n > ACL_MAX || v.len() != 4 + 12 * n {
        return Err(LogError::Corrupt("acl size"));
    }
    let acl: Vec<AclEnt> = (0..n)
        .map(|i| {
            let o = 4 + 12 * i;
            let tag = be32(v, o);
            if !matches!(tag, 1 | 2 | 4 | 8 | 0x10 | 0x20) {
                return Err(LogError::Corrupt("acl tag"));
            }
            Ok(AclEnt { tag: tag as u16, id: if matches!(tag, 2 | 8) { be32(v, o + 4) } else { 0 }, perm: be16(v, o + 8) })
        })
        .collect::<Result<_>>()?;
    acl_valid(&acl).map_err(|_| LogError::Corrupt("acl entries"))?;
    Ok(acl)
}

/// Linux's user-space form (the value of the `system.posix_acl_*` xattrs): version 2 (le32), then
/// 8 bytes per entry (le16 tag, le16 perm, le32 id).
pub fn acl_to_user(acl: &[AclEnt]) -> Vec<u8> {
    let mut v = 2u32.to_le_bytes().to_vec();
    for e in acl {
        v.extend_from_slice(&e.tag.to_le_bytes());
        v.extend_from_slice(&e.perm.to_le_bytes());
        v.extend_from_slice(&(if matches!(e.tag, ACL_USER | ACL_GROUP) { e.id } else { u32::MAX }).to_le_bytes());
    }
    v
}

pub fn acl_from_user(v: &[u8]) -> Result<Vec<AclEnt>> {
    if v.is_empty() {
        return Ok(Vec::new());
    }
    if v.len() < 4 {
        return Err(inv("EINVAL"));
    }
    if u32::from_le_bytes([v[0], v[1], v[2], v[3]]) != 2 {
        return Err(inv("EOPNOTSUPP"));
    }
    if (v.len() - 4) % 8 != 0 {
        return Err(inv("EINVAL"));
    }
    Ok(v[4..]
        .chunks(8)
        .map(|c| AclEnt { tag: u16::from_le_bytes([c[0], c[1]]), perm: u16::from_le_bytes([c[2], c[3]]), id: u32::from_le_bytes([c[4], c[5], c[6], c[7]]) })
        .collect())
}

/// As Linux checks it: owner, named users, group, named groups, mask, other, in this order (its permission check
/// relies on the order), one mask at most and one when there are named entries, permission bits within 7.
fn acl_valid(acl: &[AclEnt]) -> Result<()> {
    if acl.len() > ACL_MAX {
        return Err(inv("EINVAL"));
    }
    // what may come next: ACL_USER_OBJ, then ACL_USER or ACL_GROUP_OBJ, ... ; 0 at the end
    let (mut state, mut named) = (ACL_USER_OBJ, false);
    for e in acl {
        let ok = e.perm & !7 == 0
            && match e.tag {
                ACL_USER_OBJ => state == ACL_USER_OBJ,
                ACL_USER | ACL_GROUP_OBJ => state == ACL_USER,
                ACL_GROUP | ACL_MASK => state == ACL_GROUP,
                ACL_OTHER => state == ACL_OTHER || (state == ACL_GROUP && !named),
                _ => false,
            };
        if !ok || (matches!(e.tag, ACL_USER | ACL_GROUP) && e.id == u32::MAX) {
            return Err(inv("EINVAL"));
        }
        state = match e.tag {
            ACL_USER_OBJ | ACL_USER => ACL_USER,
            ACL_GROUP_OBJ | ACL_GROUP => ACL_GROUP,
            ACL_MASK => ACL_OTHER,
            _ => 0,
        };
        named |= matches!(e.tag, ACL_USER | ACL_GROUP);
    }
    if state != 0 {
        return Err(inv("EINVAL"));
    }
    Ok(())
}

/// Bring the access ACL of `ino` (if there is one) in line with a new mode.
fn acl_chmod<D: LogDev>(xl: &mut XLog<D>, ino: u64, mode: u16, now: Now) -> Result<()> {
    let Some(old) = acl_get(xl, ino, false)? else { return Ok(()) };
    let has_mask = old.iter().any(|e| e.tag == ACL_MASK);
    let mut acl = old.clone();
    for e in acl.iter_mut() {
        match e.tag {
            ACL_USER_OBJ => e.perm = (mode >> 6) & 7,
            ACL_MASK => e.perm = (mode >> 3) & 7,
            ACL_GROUP_OBJ if !has_mask => e.perm = (mode >> 3) & 7,
            ACL_OTHER => e.perm = mode & 7,
            _ => {}
        }
    }
    if acl == old {
        return Ok(());
    }
    attr_set(xl, ino, NS_ROOT, ACL_ACCESS_ATTR, &acl_to_disk(&acl), SetMode::Any, now).map_err(set_err)
}

/// The mode an access ACL gives (group bits from the mask when there is one) and whether the ACL is
/// more than the mode (it must be stored).
fn mode_of_acl(acl: &[AclEnt], mode: u16) -> (u16, bool) {
    let p = |t: u16| acl.iter().find(|e| e.tag == t).map(|e| e.perm);
    let (u, o) = (p(ACL_USER_OBJ).unwrap_or(0), p(ACL_OTHER).unwrap_or(0));
    let g = p(ACL_MASK).or(p(ACL_GROUP_OBJ)).unwrap_or(0);
    let extended = acl.iter().any(|e| matches!(e.tag, ACL_USER | ACL_GROUP | ACL_MASK));
    ((mode & !0o777) | (u << 6) | (g << 3) | o, extended)
}

/// The ACL of `ino` (`def`: the default ACL), None when there is none.
pub fn acl_get<D: LogDev>(xl: &XLog<D>, ino: u64, def: bool) -> Result<Option<Vec<AclEnt>>> {
    match attr_get(xl, ino, NS_ROOT, if def { ACL_DEFAULT_ATTR } else { ACL_ACCESS_ATTR })? {
        Some(v) => Ok(Some(acl_from_disk(&v)?)),
        None => Ok(None),
    }
}

/// Set (Some) or remove (None) the access or default ACL. An access ACL that equals the mode bits
/// only changes the mode and removes the attribute; otherwise the mode's group bits become the mask.
/// As Linux: the attribute first, then the mode, each in a transaction of its own, so that an attribute
/// refused for space leaves the mode alone. A default ACL on a non-directory is EACCES.
pub fn acl_set<D: LogDev>(xl: &mut XLog<D>, cfg: &NsCfg, ino: u64, def: bool, acl: Option<&[AclEnt]>, now: Now) -> Result<()> {
    let ip = attr_pre(xl, cfg, ino)?;
    if immutable(&ip) {
        return Err(inv("EPERM"));
    }
    let mode = be16(&ip, 2);
    if mode & S_IFMT == S_IFLNK {
        return Err(inv("EOPNOTSUPP"));
    }
    if def && mode & S_IFMT != S_IFDIR {
        return if acl.is_some() { Err(inv("EACCES")) } else { Ok(()) };
    }
    if let Some(a) = acl {
        acl_valid(a)?;
        // Linux stores an entry named twice, and xfs_repair then removes the whole ACL: not written here
        let mut ids: Vec<(u16, u32)> = a.iter().filter(|e| matches!(e.tag, ACL_USER | ACL_GROUP)).map(|e| (e.tag, e.id)).collect();
        ids.sort_unstable();
        if ids.windows(2).any(|w| w[0] == w[1]) {
            return Err(inv("EINVAL"));
        }
    }
    let name = if def { ACL_DEFAULT_ATTR } else { ACL_ACCESS_ATTR };
    let (nmode, store) = match acl {
        Some(a) if !def => {
            let (m, extended) = mode_of_acl(a, mode);
            (m, extended.then_some(a))
        }
        a => (mode, a),
    };
    match store {
        Some(a) => attr_set(xl, ino, NS_ROOT, name, &acl_to_disk(a), SetMode::Any, now).map_err(set_err)?,
        None => match attr_remove(xl, ino, NS_ROOT, name, now) {
            Ok(()) | Err(LogError::NotFound) => {}
            Err(e) => return Err(e),
        },
    }
    if nmode != mode {
        setattr(xl, cfg, ino, &SetAttr { mode: Some(nmode & 0o7777), ..Default::default() }, now)?;
    }
    Ok(())
}
