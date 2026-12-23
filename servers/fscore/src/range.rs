//! Range operations shared by every filesystem (fscommon.md sec. 3/4, lane fsrange): the Linux
//! `vfs_fallocate` / `generic_copy_file_checks` / `vfs_clone_file_range` validation as pure
//! functions, the SEEK_DATA/SEEK_HOLE generic fallback and the copy plan chooser.
//!
//! Pure on purpose: no inode or lock is touched here; the caller (the VFS, a filesystem
//! server) gathers the facts into the small structs below and acts on the verdict.
use crate::errno::*;

pub const FALLOC_FL_KEEP_SIZE: u32 = 0x01;
pub const FALLOC_FL_PUNCH_HOLE: u32 = 0x02;
pub const FALLOC_FL_NO_HIDE_STALE: u32 = 0x04;
pub const FALLOC_FL_COLLAPSE_RANGE: u32 = 0x08;
pub const FALLOC_FL_ZERO_RANGE: u32 = 0x10;
pub const FALLOC_FL_INSERT_RANGE: u32 = 0x20;
pub const FALLOC_FL_UNSHARE_RANGE: u32 = 0x40;
/// Every mode bit Linux's `vfs_fallocate` accepts (NO_HIDE_STALE is not among them).
pub const FALLOC_SUPPORTED: u32 = FALLOC_FL_KEEP_SIZE | FALLOC_FL_PUNCH_HOLE | FALLOC_FL_COLLAPSE_RANGE
    | FALLOC_FL_ZERO_RANGE | FALLOC_FL_INSERT_RANGE | FALLOC_FL_UNSHARE_RANGE;

pub const FS_IMMUTABLE_FL: u32 = 0x10;
pub const FS_APPEND_FL: u32 = 0x20;

/// Facts about the file a range operation targets.
#[derive(Clone, Copy, Default, Debug)]
pub struct Target {
    /// Opened for writing.
    pub writable: bool,
    pub is_dir: bool,
    pub is_regular: bool,
    /// `FS_IMMUTABLE_FL` / `FS_APPEND_FL` bits of the inode.
    pub iflags: u32,
    /// An active swap file.
    pub swapfile: bool,
}

/// Linux `vfs_fallocate` order of checks. `modes` is what the filesystem implements (mask of
/// `FALLOC_FL_*`); anything else answers EOPNOTSUPP.
pub fn falloc_validate(mode: u32, offset: i64, len: i64, t: &Target, modes: u32) -> R<()> {
    if !t.writable { return Err(EBADF); }
    // Immutable files accept nothing; append-only files only a pure (KEEP_SIZE) extension.
    if t.iflags & FS_IMMUTABLE_FL != 0 { return Err(EPERM); }
    if t.iflags & FS_APPEND_FL != 0 && mode & !FALLOC_FL_KEEP_SIZE != 0 { return Err(EPERM); }
    if t.swapfile { return Err(ETXTBSY); }
    if mode & !FALLOC_SUPPORTED != 0 { return Err(EOPNOTSUPP); }
    let both = FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE;
    if mode & both == both { return Err(EOPNOTSUPP); }
    if mode & FALLOC_FL_PUNCH_HOLE != 0 && mode & FALLOC_FL_KEEP_SIZE == 0 { return Err(EOPNOTSUPP); }
    if mode & FALLOC_FL_COLLAPSE_RANGE != 0 && mode & !FALLOC_FL_COLLAPSE_RANGE != 0 { return Err(EINVAL); }
    if mode & FALLOC_FL_INSERT_RANGE != 0 && mode & !FALLOC_FL_INSERT_RANGE != 0 { return Err(EINVAL); }
    if mode & FALLOC_FL_UNSHARE_RANGE != 0 && mode & !(FALLOC_FL_UNSHARE_RANGE | FALLOC_FL_KEEP_SIZE) != 0 {
        return Err(EINVAL);
    }
    if offset < 0 || len <= 0 { return Err(EINVAL); }
    if t.is_dir { return Err(EISDIR); }
    if !t.is_regular { return Err(ENODEV); }
    if (offset as u64).checked_add(len as u64).map_or(true, |e| e > i64::MAX as u64) { return Err(EFBIG); }
    if mode & !modes != 0 { return Err(EOPNOTSUPP); }
    Ok(())
}

/// How much of `at..end` one request of a fallocate to a file system covers: 8 MiB, so that the volume's lock is not held for the
/// whole range, and an end on a 4 KiB boundary, so that the next piece starts aligned. Collapse and insert move everything behind
/// the range: cut in pieces each would move what the one before it left there, so they go as one.
pub fn falloc_step(mode: u32, at: u64, end: u64) -> u64 {
    const PIECE: u64 = 8 << 20;
    if mode & (FALLOC_FL_COLLAPSE_RANGE | FALLOC_FL_INSERT_RANGE) != 0 { return end - at; }
    ((at + PIECE) & !4095).min(end) - at
}

pub const ETXTBSY: Errno = Errno(26);

/// What `copy_file_range(2)` does for one pair of files.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CopyPlan {
    /// Same superblock, filesystem can clone, offsets and length block-aligned (or reaching EOF).
    Remap,
    /// The filesystem copies on its own (`RemapOps::copy_range`; FUSE, 9p).
    FsCopy,
    /// Page-cache to page-cache copy, holes skipped.
    Generic,
}

#[derive(Clone, Copy, Debug)]
pub struct CopySide {
    pub is_regular: bool,
    pub is_dir: bool,
    pub readable: bool,
    pub writable: bool,
    pub append: bool, // O_APPEND on the description
    pub iflags: u32,
    pub swapfile: bool,
    pub size: u64,
    /// Same superblock identifier (mount sb), only compared between the two sides.
    pub sb: u64,
    pub ino: u64,
}

/// Linux `generic_copy_file_checks` + `vfs_copy_file_range` preliminaries. Returns the number of
/// bytes the copy may move: `len` clamped to the source's size beyond `off_in` (0 at/after EOF).
pub fn cfr_validate(i: &CopySide, off_in: i64, o: &CopySide, off_out: i64, len: u64, flags: u32) -> R<u64> {
    if flags != 0 { return Err(EINVAL); }
    if !i.readable || !o.writable { return Err(EBADF); }
    if o.append { return Err(EBADF); }
    if i.is_dir || o.is_dir { return Err(EISDIR); }
    if !i.is_regular || !o.is_regular { return Err(EINVAL); }
    if o.iflags & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 { return Err(EPERM); }
    if o.swapfile || i.swapfile { return Err(ETXTBSY); }
    if off_in < 0 || off_out < 0 { return Err(EINVAL); }
    // Positions and length must not wrap or exceed the signed range.
    let (oi, oo) = (off_in as u64, off_out as u64);
    if oi.checked_add(len).map_or(true, |e| e > i64::MAX as u64) { return Err(EOVERFLOW); }
    if oo.checked_add(len).map_or(true, |e| e > i64::MAX as u64) { return Err(EFBIG); }
    // Overlap within one file is EINVAL (checked on the requested range, before the EOF clamp).
    if i.sb == o.sb && i.ino == o.ino && len > 0 && oi < oo + len && oo < oi + len { return Err(EINVAL); }
    if oi >= i.size { return Ok(0); }
    Ok(len.min(i.size - oi))
}

/// Pick the copy strategy (fscommon.md sec. 4). Cross-mount copies are allowed (Linux >= 5.19);
/// `block` is the destination's block size.
pub fn cfr_plan(i: &CopySide, off_in: u64, o: &CopySide, off_out: u64, len: u64, block: u64,
                can_remap: bool, can_fs_copy: bool) -> CopyPlan {
    let same_sb = i.sb == o.sb;
    let aligned = block != 0 && off_in % block == 0 && off_out % block == 0
        && (len % block == 0 || off_in + len >= i.size);
    if same_sb && can_remap && aligned { return CopyPlan::Remap; }
    if same_sb && can_fs_copy { return CopyPlan::FsCopy; }
    CopyPlan::Generic
}

/// FICLONE / FICLONERANGE / FIDEDUPERANGE dispatch verdict: `remap` = the filesystem implements
/// `RemapOps`. Cross-superblock is EXDEV, an fs without the op EOPNOTSUPP.
pub fn clone_dispatch(src_sb: u64, dst_sb: u64, remap: bool, dst_writable: bool, src_dir: bool, dst_dir: bool) -> R<()> {
    if !dst_writable { return Err(EBADF); }
    if src_dir || dst_dir { return Err(EISDIR); }
    if src_sb != dst_sb { return Err(EXDEV); }
    if !remap { return Err(EOPNOTSUPP); }
    Ok(())
}

pub const SEEK_DATA: u32 = 3;
pub const SEEK_HOLE: u32 = 4;

/// Generic SEEK_DATA / SEEK_HOLE for a filesystem that cannot report holes: the whole file is
/// data, EOF is the only hole. ENXIO at or past EOF (and for SEEK_DATA nothing else).
pub fn seek_data_hole_generic(size: u64, off: i64, whence: u32) -> R<u64> {
    if off < 0 { return Err(ENXIO); }
    let off = off as u64;
    if off >= size { return Err(ENXIO); }
    match whence { SEEK_DATA => Ok(off), SEEK_HOLE => Ok(size), _ => Err(EINVAL) }
}

/// Seek over a sorted list of data extents `[start, end)` (bytes, non-overlapping), as a
/// filesystem's hole map reports them. `size` is the file size.
pub fn seek_data_hole_extents(exts: &[(u64, u64)], size: u64, off: i64, whence: u32) -> R<u64> {
    if off < 0 { return Err(ENXIO); }
    let off = off as u64;
    if off >= size { return Err(ENXIO); }
    match whence {
        SEEK_DATA => {
            for &(s, e) in exts {
                if e <= off { continue; }
                return Ok(s.max(off));
            }
            Err(ENXIO)
        }
        SEEK_HOLE => {
            let mut at = off;
            for &(s, e) in exts {
                if e <= at { continue; }
                if s > at { return Ok(at); }
                at = e;
            }
            Ok(at.min(size))
        }
        _ => Err(EINVAL),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falloc_pieces() {
        let pieces = |mode, mut at: u64, end| { let mut v = Vec::new(); while at < end { let n = falloc_step(mode, at, end); v.push((at, n)); at += n; } v };
        const M: u64 = 1 << 20;
        assert_eq!(pieces(0, 100, 200), [(100, 100)]);
        assert_eq!(pieces(FALLOC_FL_KEEP_SIZE, 100, 9 * M), [(100, 8 * M - 100), (8 * M, M)]);
        assert_eq!(pieces(FALLOC_FL_COLLAPSE_RANGE, 4096, 40 * M), [(4096, 40 * M - 4096)]);
        assert_eq!(pieces(FALLOC_FL_INSERT_RANGE, 0, 40 * M), [(0, 40 * M)]);
    }

    fn tgt() -> Target { Target { writable: true, is_regular: true, ..Default::default() } }
    const ALL: u32 = FALLOC_FL_KEEP_SIZE | FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE;

    #[test]
    fn falloc_modes() {
        assert_eq!(falloc_validate(0, 0, 10, &tgt(), ALL), Ok(()));
        assert_eq!(falloc_validate(0x80, 0, 10, &tgt(), ALL), Err(EOPNOTSUPP));
        assert_eq!(falloc_validate(FALLOC_FL_NO_HIDE_STALE, 0, 10, &tgt(), ALL), Err(EOPNOTSUPP));
        assert_eq!(falloc_validate(FALLOC_FL_PUNCH_HOLE, 0, 10, &tgt(), ALL), Err(EOPNOTSUPP));
        assert_eq!(falloc_validate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE | 1, 0, 10, &tgt(), ALL), Err(EOPNOTSUPP));
        assert_eq!(falloc_validate(FALLOC_FL_COLLAPSE_RANGE | 1, 0, 10, &tgt(), ALL), Err(EINVAL));
        assert_eq!(falloc_validate(FALLOC_FL_COLLAPSE_RANGE, 0, 10, &tgt(), ALL), Err(EOPNOTSUPP));
        assert_eq!(falloc_validate(0, -1, 10, &tgt(), ALL), Err(EINVAL));
        assert_eq!(falloc_validate(0, 0, 0, &tgt(), ALL), Err(EINVAL));
        assert_eq!(falloc_validate(0, i64::MAX, 1, &tgt(), ALL), Err(EFBIG));
    }

    #[test]
    fn falloc_inode_state() {
        let mut t = tgt();
        t.writable = false;
        assert_eq!(falloc_validate(0, 0, 1, &t, ALL), Err(EBADF));
        let mut t = tgt();
        t.iflags = FS_IMMUTABLE_FL;
        assert_eq!(falloc_validate(FALLOC_FL_KEEP_SIZE, 0, 1, &t, ALL), Err(EPERM));
        t.iflags = FS_APPEND_FL;
        assert_eq!(falloc_validate(FALLOC_FL_KEEP_SIZE, 0, 1, &t, ALL), Ok(()));
        assert_eq!(falloc_validate(0, 0, 1, &t, ALL), Ok(()));
        assert_eq!(falloc_validate(FALLOC_FL_ZERO_RANGE, 0, 1, &t, ALL), Err(EPERM));
        assert_eq!(falloc_validate(FALLOC_FL_PUNCH_HOLE | 1, 0, 1, &t, ALL), Err(EPERM));
        let mut t = tgt();
        t.swapfile = true;
        assert_eq!(falloc_validate(0, 0, 1, &t, ALL), Err(ETXTBSY));
        let mut t = tgt();
        t.is_dir = true;
        t.is_regular = false;
        assert_eq!(falloc_validate(0, 0, 1, &t, ALL), Err(EISDIR));
    }

    fn side(sb: u64, ino: u64, size: u64) -> CopySide {
        CopySide { is_regular: true, is_dir: false, readable: true, writable: true, append: false,
                   iflags: 0, swapfile: false, size, sb, ino }
    }

    #[test]
    fn cfr_checks() {
        let (a, b) = (side(1, 1, 1000), side(1, 2, 0));
        assert_eq!(cfr_validate(&a, 0, &b, 0, 4096, 0), Ok(1000));
        assert_eq!(cfr_validate(&a, 1000, &b, 0, 10, 0), Ok(0));
        assert_eq!(cfr_validate(&a, 0, &b, 0, 10, 1), Err(EINVAL));
        // same file overlap
        assert_eq!(cfr_validate(&a, 0, &a, 5, 10, 0), Err(EINVAL));
        assert_eq!(cfr_validate(&a, 0, &a, 10, 10, 0), Ok(10));
        // cross sb is fine
        assert_eq!(cfr_validate(&a, 0, &side(2, 1, 0), 0, 10, 0), Ok(10));
        assert_eq!(cfr_validate(&a, i64::MAX, &b, 0, 10, 0), Err(EOVERFLOW));
        assert_eq!(cfr_validate(&a, 0, &b, i64::MAX, 10, 0), Err(EFBIG));
        assert_eq!(cfr_validate(&a, -1, &b, 0, 10, 0), Err(EINVAL));
        let mut ap = b; ap.append = true;
        assert_eq!(cfr_validate(&a, 0, &ap, 0, 1, 0), Err(EBADF));
        let mut imm = b; imm.iflags = FS_IMMUTABLE_FL;
        assert_eq!(cfr_validate(&a, 0, &imm, 0, 1, 0), Err(EPERM));
    }

    #[test]
    fn cfr_plans() {
        let (a, b) = (side(1, 1, 8192), side(1, 2, 0));
        assert_eq!(cfr_plan(&a, 0, &b, 0, 4096, 4096, true, false), CopyPlan::Remap);
        assert_eq!(cfr_plan(&a, 1, &b, 0, 4096, 4096, true, true), CopyPlan::FsCopy);
        assert_eq!(cfr_plan(&a, 1, &b, 0, 4096, 4096, true, false), CopyPlan::Generic);
        assert_eq!(cfr_plan(&a, 0, &side(2, 2, 0), 0, 4096, 4096, true, true), CopyPlan::Generic);
        // unaligned length is fine when it reaches EOF
        assert_eq!(cfr_plan(&a, 4096, &b, 0, 4096, 4096, true, false), CopyPlan::Remap);
    }

    #[test]
    fn clone_verdicts() {
        assert_eq!(clone_dispatch(1, 2, true, true, false, false), Err(EXDEV));
        assert_eq!(clone_dispatch(1, 1, false, true, false, false), Err(EOPNOTSUPP));
        assert_eq!(clone_dispatch(1, 1, true, true, false, false), Ok(()));
        assert_eq!(clone_dispatch(1, 1, true, false, false, false), Err(EBADF));
    }

    #[test]
    fn seek() {
        assert_eq!(seek_data_hole_generic(100, 10, SEEK_DATA), Ok(10));
        assert_eq!(seek_data_hole_generic(100, 10, SEEK_HOLE), Ok(100));
        assert_eq!(seek_data_hole_generic(100, 100, SEEK_DATA), Err(ENXIO));
        let ex = [(4096, 8192), (16384, 20000)];
        assert_eq!(seek_data_hole_extents(&ex, 20000, 0, SEEK_DATA), Ok(4096));
        assert_eq!(seek_data_hole_extents(&ex, 20000, 0, SEEK_HOLE), Ok(0));
        assert_eq!(seek_data_hole_extents(&ex, 20000, 5000, SEEK_HOLE), Ok(8192));
        assert_eq!(seek_data_hole_extents(&ex, 20000, 8192, SEEK_DATA), Ok(16384));
        assert_eq!(seek_data_hole_extents(&ex, 20000, 17000, SEEK_HOLE), Ok(20000));
        assert_eq!(seek_data_hole_extents(&ex[..1], 20000, 9000, SEEK_DATA), Err(ENXIO));
    }
}
