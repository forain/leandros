//! Namespace operations (lane xfsdir): create, mkdir, link, unlink, rmdir, rename and the
//! inactivation of an unlinked inode, each one transaction (inactivation: two, the way Linux does
//! it: blocks first while the inode is still on the unlinked list, then off the list and freed).
//!
//! Every operation first plans on in-core copies of the directories (`Dir`), so that a refusal
//! (name exists, directory not empty, a directory that outgrew the leaf form) happens before the
//! transaction dirties anything. Lock order: every AG the operation can touch (the AGs of the
//! directories' blocks and of the inodes) is taken in ascending order before any change.
//! Link counts follow Linux: a directory has 2 + its subdirectories, an unlinked inode goes onto the
//! AGI unlinked list in the transaction that drops its last link. Not done here (lane xfsattr): parent
//! pointers, so the operations refuse a filesystem that has the feature.
use crate::attr::{has_parent, parent_prep, parent_value, Prep};
use crate::dir::*;
use crate::*;
use alloc::vec::Vec;
use xfs_core::dir::*;
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::util::*;

pub type Now = (i64, u32);

pub(crate) const RES_BASE: u32 = 1 << 17;

pub(crate) fn res_for<D: LogDev>(xl: &XLog<D>, ino: u64, extra: usize) -> Result<u32> {
    let ip = xl.inode_view(ino)?;
    if ip[5] == FMT_EXTENTS || ip[5] == FMT_BTREE {
        fork_res(xl, ino, RES_BASE, extra)
    } else {
        Ok(RES_BASE)
    }
}

/// AGs a directory operation on `ino` may lock: its own and those of its mapped blocks. Sorted, each once: the list
/// is as long as the volume has AGs, not as the directory has extents.
pub(crate) fn ags_of<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<Vec<u32>> {
    let sb = &xl.sb;
    let mut v = Vec::new();
    let mut add = |ag: u32| match v.binary_search(&ag) {
        Ok(_) => Ok(()),
        Err(i) => try_insert(&mut v, i, ag),
    };
    add(sb.ino_agno(ino))?;
    let ip = xl.inode_view(ino)?;
    if ip[5] == FMT_EXTENTS || ip[5] == FMT_BTREE {
        let (fk, _) = load_ro(xl, ino)?;
        for b in &fk.bmbt {
            add(sb.fsb_agno(*b))?;
        }
        for e in &fk.exts {
            add(sb.fsb_agno(e.fsb))?;
            add(sb.fsb_agno(e.fsb + e.len as u64 - 1))?;
        }
    }
    Ok(v)
}

/// Take the AG locks of an operation; when that fails (an AG is busy) nothing is dirty yet: the
/// transaction is cancelled (its reservation and locks given back) and the error returned.
macro_rules! lock_or_cancel {
    ($xl:ident, $tp:ident, $a:ident, $ags:expr) => {
        if let Err(e) = lock_all(&mut $a, $ags) {
            drop($a);
            let _ = $xl.trans_cancel($tp);
            return Err(e);
        }
    };
}

pub(crate) fn lock_all<D: LogDev>(a: &mut Alloc<D>, mut ags: Vec<u32>) -> Result<()> {
    ags.sort();
    ags.dedup();
    for ag in ags {
        a.xl.lock_ag(a.tp, ag)?;
    }
    Ok(())
}

/// Put `t` into the time fields at `fields`. The format is a flag of the inode, not of the filesystem: on one that
/// got the bigtime feature later, an inode without the flag is converted first (all four times), as Linux does it
/// when it logs such an inode.
pub(crate) fn set_times(ip: &mut [u8], fs_big: bool, t: Now, fields: &[usize]) {
    let f2 = be64(ip, 120);
    let mut big = f2 & DIFLAG2_BIGTIME != 0;
    if fs_big && !big {
        for o in [32usize, 40, 48, 144] {
            let v = Timestamp::decode(be64(ip, o), false).encode(true);
            ip[o..o + 8].copy_from_slice(&v.to_be_bytes());
        }
        ip[120..128].copy_from_slice(&(f2 | DIFLAG2_BIGTIME).to_be_bytes());
        big = true;
    }
    let ts = Timestamp { sec: t.0, nsec: t.1 }.encode(big).to_be_bytes();
    for &o in fields {
        ip[o..o + 8].copy_from_slice(&ts);
    }
}

/// Set the given time fields (byte offsets of the inode core: 32 atime, 40 mtime, 48 ctime) and
/// bump the change count, and log the inode core.
pub(crate) fn stamp<D: LogDev>(a: &mut Alloc<D>, ino: u64, now: Now, fields: &[usize]) -> Result<()> {
    let big = a.xl.sb.features_incompat & INCOMPAT_BIGTIME != 0;
    let ip = a.xl.inode_mut(a.tp, ino)?;
    set_times(ip, big, now, fields);
    let cc = be64(ip, 104).wrapping_add(1);
    ip[104..112].copy_from_slice(&cc.to_be_bytes());
    a.xl.log_inode(a.tp, ino)
}

pub(crate) fn nlink_add<D: LogDev>(a: &mut Alloc<D>, ino: u64, delta: i64) -> Result<u32> {
    let ip = a.xl.inode_mut(a.tp, ino)?;
    let n = be32(ip, 16) as i64 + delta;
    if !(0..=u32::MAX as i64).contains(&n) {
        return Err(LogError::Corrupt("link count out of range"));
    }
    ip[16..20].copy_from_slice(&(n as u32).to_be_bytes());
    a.xl.log_inode(a.tp, ino)?;
    Ok(n as u32)
}

pub(crate) fn nlink_set<D: LogDev>(a: &mut Alloc<D>, ino: u64, n: u32) -> Result<()> {
    let ip = a.xl.inode_mut(a.tp, ino)?;
    ip[16..20].copy_from_slice(&n.to_be_bytes());
    a.xl.log_inode(a.tp, ino)
}

pub(crate) fn refuse_parent<D: LogDev>(xl: &XLog<D>) -> Result<()> {
    if crate::attr::has_parent(xl) && !xl.parent {
        return Err(LogError::Unsupported("parent pointers"));
    }
    // XFS_SB_VERSION_BORGBIT: ASCII case-insensitive names (the hashes and lookups differ)
    if xl.sb.versionnum & 0x4000 != 0 {
        return Err(LogError::Unsupported("ASCII case-insensitive filesystem"));
    }
    Ok(())
}

/// Changes of parent pointers that go into the transaction of a name (`attr::parent_prep`): the first may take blocks, those after it only
/// give some back. None on a volume without parent pointers.
type Parents<'v> = [Option<Prep<'v>>];

/// What they add to the reservation of the operation, and to the AGs it locks.
pub(crate) fn parents_need<D: LogDev>(xl: &XLog<D>, ps: &Parents) -> Result<(u32, u64, Vec<u32>)> {
    let (mut res, mut blocks, mut ags) = (0u32, 0, Vec::new());
    for p in ps.iter().flatten() {
        let n = p.need();
        res = res.saturating_add(n.0);
        blocks += n.1;
        p.ags(&xl.sb, &mut ags)?;
    }
    Ok((res, blocks, ags))
}

/// Do them, before anything else of the operation. An error in Some: nothing changed (see `parents_or_end!`).
pub(crate) fn parents_exec<D: LogDev, const N: usize>(a: &mut Alloc<D>, d: &mut Dfops, ps: [Option<Prep>; N], now: Now) -> Result<Option<LogError>> {
    for (i, p) in ps.into_iter().enumerate() {
        let Some(p) = p else { continue };
        if let Some(e) = p.exec(a, d, now)? {
            return if i == 0 { Ok(Some(e)) } else { Err(a.xl.shutdown("parent pointer: the promised space was not there")) };
        }
    }
    Ok(None)
}

/// Do the parent pointers `$ps`; when the space was not there after all, end the transaction, which changed nothing, and return that.
macro_rules! parents_or_end {
    ($xl:ident, $tp:ident, $a:ident, $d:ident, $ps:expr, $now:expr) => {
        if let Some(e) = parents_exec(&mut $a, &mut $d, $ps, $now)? {
            $a.finish(&mut $d)?;
            drop($a);
            $xl.trans_commit($tp)?;
            return Err(e);
        }
    };
}

pub(crate) use parents_or_end;

/// The first parent pointer of the new inode `ino`, whose data fork is in place: `name` in `dp`. (It stays in the inode; `parent_new_need`.)
pub(crate) fn parent_new<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, dp: u64, name: &[u8], ino: u64, now: Now) -> Result<()> {
    let v = parent_value(a.xl, dp)?;
    if let Some(p) = parent_prep(a.xl, ino, None, Some((name, &v)))? {
        if p.exec(a, d, now)?.is_some() {
            return Err(a.xl.shutdown("parent pointer: the promised space was not there"));
        }
    }
    Ok(())
}

/// Log bytes and blocks for `parent_new`.
pub(crate) fn parent_new_need<D: LogDev>(xl: &XLog<D>) -> Result<(u32, u64)> {
    if !has_parent(xl) {
        return Ok((0, 0));
    }
    Ok((32768 + 2 * xl.sb.blocksize, 1 + crate::resv::allocfree(xl, &xl.ag_levels()?, 1)))
}

/// A wide inode number: the planning of a new entry assumes the largest short-form entry.
pub(crate) const WIDE: u64 = 1 << 33;

pub fn readdir<D: LogDev>(xl: &XLog<D>, dp: u64) -> Result<Vec<DEnt>> {
    Dir::load(xl, dp)?.list(xl)
}

/// Create a regular file or directory `name` in `dp`; the new inode number. `agpref`: the AG the inode
/// is tried in first (None: the directory's).
pub fn create<D: LogDev>(xl: &mut XLog<D>, dp: u64, name: &[u8], mode: u16, uid: u32, gid: u32, agpref: Option<u32>, now: Now) -> Result<u64> {
    refuse_parent(xl)?;
    check_name(name)?;
    let kind = mode & S_IFMT;
    if kind != S_IFREG && kind != S_IFDIR {
        return Err(LogError::Unsupported("create: only regular files and directories"));
    }
    let is_dir = kind == S_IFDIR;
    let dir = Dir::load(xl, dp)?;
    let ft = ftype_of_mode(mode);
    dir.try_clone()?.add(xl, DEnt { name: name.to_vec(), ino: WIDE, ftype: ft })?;
    let pn = parent_new_need(xl)?;
    let mut tp = xl.trans_alloc_blocks(res_for(xl, dp, 6)?.saturating_add(pn.0), crate::resv::create(xl, dp)? + pn.1, Resv::Normal)?;
    let mut d = Dfops::new();
    let mut ags = ags_of(xl, dp)?;
    let agno = agpref.map_or(xl.sb.ino_agno(dp), |p| p % xl.sb.agcount);
    ags.push(agno);
    let mut a = Alloc::new(xl, &mut tp);
    lock_or_cancel!(xl, tp, a, ags);
    let ino = match a.ialloc(agno, mode, uid, gid, if is_dir { 2 } else { 1 }, now) {
        Ok(Some(i)) => i,
        Ok(None) => {
            drop(a);
            if tp.is_dirty() {
                // an AG was refused after its AGFL was brought to length: that change stands on its
                // own, and cancelling it would shut the filesystem down
                xl.trans_commit(tp)?;
            } else {
                xl.trans_cancel(tp)?;
            }
            return Err(LogError::NoSpace);
        }
        Err(e) => {
            // nothing of the transaction is dirty when the AG could not be locked; a dirty one is shut down
            drop(a);
            let _ = xl.trans_cancel(tp);
            return Err(e);
        }
    };
    let mut nd = dir.try_clone()?;
    nd.add(&*a.xl, DEnt { name: name.to_vec(), ino, ftype: ft })?;
    if is_dir {
        let empty = Dir::new_empty(a.xl, ino, dp)?;
        dir_store(&mut a, &mut d, &empty, &empty)?;
        if a.xl.dir_break != 4 {
            nlink_add(&mut a, dp, 1)?;
        }
    }
    parent_new(&mut a, &mut d, dp, name, ino, now)?;
    dir_store(&mut a, &mut d, &dir, &nd)?;
    stamp(&mut a, dp, now, &[40, 48])?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok(ino)
}

/// Add another name `name` in `dp` for the non-directory `ino`.
pub fn link<D: LogDev>(xl: &mut XLog<D>, dp: u64, name: &[u8], ino: u64, now: Now) -> Result<()> {
    refuse_parent(xl)?;
    check_name(name)?;
    let ip = xl.inode_view(ino)?;
    let mode = be16(&ip, 2);
    if mode & S_IFMT == S_IFDIR {
        return Err(LogError::IsDir);
    }
    if be32(&ip, 16) == 0 {
        return Err(LogError::NotFound);
    }
    let dir = Dir::load(xl, dp)?;
    let mut nd = dir.try_clone()?;
    nd.add(xl, DEnt { name: name.to_vec(), ino, ftype: ftype_of_mode(mode) })?;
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
    dir_store(&mut a, &mut d, &dir, &nd)?;
    nlink_add(&mut a, ino, 1)?;
    stamp(&mut a, ino, now, &[48])?;
    stamp(&mut a, dp, now, &[40, 48])?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok(())
}

/// Remove the non-directory `name` from `dp`. Returns the inode and whether it lost its last link
/// (it is then on the unlinked list, to be freed by `inactivate`).
pub fn unlink<D: LogDev>(xl: &mut XLog<D>, dp: u64, name: &[u8], now: Now) -> Result<(u64, bool)> {
    refuse_parent(xl)?;
    let dir = Dir::load(xl, dp)?;
    let e = dir.lookup(xl, name)?.ok_or(LogError::NotFound)?;
    if e.ftype == FT_DIR {
        return Err(LogError::IsDir);
    }
    let mut nd = dir.try_clone()?;
    nd.remove(xl, name)?;
    let v = parent_value(xl, dp)?;
    let ps = [parent_prep(xl, e.ino, Some((name, &v)), None)?];
    let pn = parents_need(xl, &ps)?;
    let mut tp = xl.trans_alloc_blocks(res_for(xl, dp, 6)?.saturating_add(pn.0), crate::resv::unlink(xl, dp)? + pn.1, Resv::Free)?;
    let mut d = Dfops::new();
    let mut ags = ags_of(xl, dp)?;
    ags.push(xl.sb.ino_agno(e.ino));
    ags.extend(pn.2);
    let mut a = Alloc::new(xl, &mut tp);
    lock_or_cancel!(xl, tp, a, ags);
    parents_or_end!(xl, tp, a, d, ps, now);
    dir_store(&mut a, &mut d, &dir, &nd)?;
    let left = nlink_add(&mut a, e.ino, -1)?;
    stamp(&mut a, e.ino, now, &[48])?;
    stamp(&mut a, dp, now, &[40, 48])?;
    if left == 0 && crate::ops_ns::ns_break() != crate::ops_ns::NS_BREAK_SKIP_UNLINKED {
        a.iunlink_insert(e.ino)?;
    }
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok((e.ino, left == 0))
}

/// Remove the empty directory `name` from `dp` (the directory goes onto the unlinked list).
pub fn rmdir<D: LogDev>(xl: &mut XLog<D>, dp: u64, name: &[u8], now: Now) -> Result<u64> {
    refuse_parent(xl)?;
    let dir = Dir::load(xl, dp)?;
    let e = dir.lookup(xl, name)?.ok_or(LogError::NotFound)?;
    if e.ftype != FT_DIR {
        return Err(LogError::NotDir);
    }
    if !Dir::load(xl, e.ino)?.is_empty(xl)? {
        return Err(LogError::NotEmpty);
    }
    let mut nd = dir.try_clone()?;
    nd.remove(xl, name)?;
    let v = parent_value(xl, dp)?;
    let ps = [parent_prep(xl, e.ino, Some((name, &v)), None)?];
    let pn = parents_need(xl, &ps)?;
    let mut tp = xl.trans_alloc_blocks(res_for(xl, dp, 6)?.saturating_add(pn.0), crate::resv::unlink(xl, dp)? + pn.1, Resv::Free)?;
    let mut d = Dfops::new();
    let mut ags = ags_of(xl, dp)?;
    ags.push(xl.sb.ino_agno(e.ino));
    ags.extend(pn.2);
    let mut a = Alloc::new(xl, &mut tp);
    lock_or_cancel!(xl, tp, a, ags);
    parents_or_end!(xl, tp, a, d, ps, now);
    dir_store(&mut a, &mut d, &dir, &nd)?;
    nlink_add(&mut a, dp, -1)?;
    nlink_set(&mut a, e.ino, 0)?;
    stamp(&mut a, e.ino, now, &[48])?;
    stamp(&mut a, dp, now, &[40, 48])?;
    a.iunlink_insert(e.ino)?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok(e.ino)
}

/// Rename `oname` of `odp` to `nname` of `ndp`, replacing an existing target unless `noreplace`.
pub fn rename<D: LogDev>(xl: &mut XLog<D>, odp: u64, oname: &[u8], ndp: u64, nname: &[u8], noreplace: bool, now: Now) -> Result<()> {
    refuse_parent(xl)?;
    check_name(oname)?;
    check_name(nname)?;
    let same = odp == ndp;
    let od = Dir::load(xl, odp)?;
    let src = od.lookup(xl, oname)?.ok_or(LogError::NotFound)?;
    let nd0 = if same { od.try_clone()? } else { Dir::load(xl, ndp)? };
    let dst = nd0.lookup(xl, nname)?;
    if same && oname == nname {
        return Ok(());
    }
    let src_dir = src.ftype == FT_DIR;
    if let Some(t) = &dst {
        if noreplace {
            return Err(LogError::Exists);
        }
        if t.ino == src.ino {
            return Ok(());
        }
        if src_dir {
            if t.ftype != FT_DIR {
                return Err(LogError::NotDir);
            }
            if !Dir::load(xl, t.ino)?.is_empty(xl)? {
                return Err(LogError::NotEmpty);
            }
        } else if t.ftype == FT_DIR {
            return Err(LogError::IsDir);
        }
    }
    if src_dir && !same {
        // a directory cannot move below itself (only ".." is read: an ancestor may have a form the writer
        // cannot change)
        let (mut cur, mut mark) = (ndp, ndp);
        let (mut steps, mut limit) = (0u64, 2u64);
        loop {
            if cur == src.ino {
                return Err(LogError::Invalid("rename into its own subtree"));
            }
            if cur == xl.sb.rootino {
                break;
            }
            cur = dir_parent(xl, cur)?;
            if cur == mark {
                // (Brent) damaged parent pointers that go round never reach the root
                return Err(LogError::Corrupt("dir: parent chain does not reach the root"));
            }
            steps += 1;
            if steps == limit {
                (mark, limit) = (cur, limit * 2);
            }
        }
    }
    // plan every directory before the transaction dirties anything
    let mut od1 = od.try_clone()?;
    od1.remove(xl, oname)?;
    let mut nd1 = if same { od1.try_clone()? } else { nd0.try_clone()? };
    if dst.is_some() {
        nd1.remove(xl, nname)?;
    }
    nd1.add(xl, DEnt { name: nname.to_vec(), ino: src.ino, ftype: src.ftype })?;
    let (ov, nv) = (parent_value(xl, odp)?, parent_value(xl, ndp)?);
    let ps = [
        parent_prep(xl, src.ino, Some((oname, &ov)), Some((nname, &nv)))?,
        match &dst {
            Some(t) => parent_prep(xl, t.ino, Some((nname, &nv)), None)?,
            None => None,
        },
    ];
    let moved = if src_dir && !same {
        let s0 = Dir::load(xl, src.ino)?;
        let mut s1 = s0.try_clone()?;
        if let Some(p) = &ps[0] {
            // the parent pointer goes first and can take room of the inode
            s1.set_fork_cap(p.data_cap(xl)?);
        }
        if xl.dir_break != 5 {
            s1.set_parent(xl, ndp)?;
        }
        Some((s0, s1))
    } else {
        None
    };
    let pn = parents_need(xl, &ps)?;
    let mut tp = xl.trans_alloc_blocks(res_for(xl, odp, 12)?.max(res_for(xl, ndp, 12)?).saturating_add(pn.0), crate::resv::rename(xl, odp, ndp)? + pn.1, Resv::Normal)?;
    let mut d = Dfops::new();
    let mut ags = ags_of(xl, odp)?;
    ags.extend(ags_of(xl, ndp)?);
    ags.push(xl.sb.ino_agno(src.ino));
    if let Some(t) = &dst {
        ags.push(xl.sb.ino_agno(t.ino));
    }
    if moved.is_some() {
        ags.extend(ags_of(xl, src.ino)?);
    }
    ags.extend(pn.2);
    let mut a = Alloc::new(xl, &mut tp);
    lock_or_cancel!(xl, tp, a, ags);
    parents_or_end!(xl, tp, a, d, ps, now);
    if same {
        dir_store(&mut a, &mut d, &od, &nd1)?;
    } else {
        dir_store(&mut a, &mut d, &od, &od1)?;
        dir_store(&mut a, &mut d, &nd0, &nd1)?;
    }
    if let Some((s0, s1)) = &moved {
        dir_store(&mut a, &mut d, s0, s1)?;
        nlink_add(&mut a, odp, -1)?;
        nlink_add(&mut a, ndp, 1)?;
    }
    if let Some(t) = &dst {
        if src_dir {
            nlink_add(&mut a, ndp, -1)?;
            nlink_set(&mut a, t.ino, 0)?;
            a.iunlink_insert(t.ino)?;
        } else if nlink_add(&mut a, t.ino, -1)? == 0 {
            a.iunlink_insert(t.ino)?;
        }
        stamp(&mut a, t.ino, now, &[48])?;
    }
    stamp(&mut a, src.ino, now, &[48])?;
    stamp(&mut a, odp, now, &[40, 48])?;
    if !same {
        stamp(&mut a, ndp, now, &[40, 48])?;
    }
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok(())
}

/// Most extents `inactivate` frees in one chain: every roll logs the intents of what is left again, so
/// what a chain writes to the log grows with the square of it.
const FREE_BATCH: usize = 256;

/// Free the blocks of an unlinked regular file from its end, `FREE_BATCH` extents per chain, until one
/// chain can take the rest. After a crash in between, the inode is still on the unlinked list, with the
/// extents that are left. The list is read once: nothing else changes the file between the chains.
fn shorten_fork<D: LogDev>(xl: &mut XLog<D>, ino: u64) -> Result<()> {
    let mut held: Option<Fork> = None;
    loop {
        let n = match &held {
            Some(fk) => fk.exts.len(),
            None => load_ro(xl, ino)?.0.exts.len(),
        };
        if n <= FREE_BATCH {
            return Ok(());
        }
        let list = (FREE_BATCH * 96) as u32;
        let res = match &held {
            Some(fk) => fork_res_of(xl, fk, RES_BASE, 8),
            None => res_for(xl, ino, 8)?,
        };
        // whole extents go from the end: the block map only shrinks, it needs no block
        let blocks = crate::resv::inactivate_blocks(xl, ino, FREE_BATCH as u64)?;
        let mut tp = xl.trans_alloc_blocks(res.saturating_add(list), blocks, Resv::Free)?;
        let mut d = Dfops::new();
        d.roll_bytes = 65536u32.saturating_add(list);
        let mut fk = match held.take() {
            Some(mut fk) => {
                xl.inode_mut(&mut tp, ino)?;
                fk.reserve(FORK_SLACK)?;
                fk
            }
            None => load(xl, &mut tp, ino)?,
        };
        let lo = fk.exts[n - FREE_BATCH].off;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[(lo, u64::MAX)])?;
        let removed = unmap_range(&mut a, &mut d, ino, &mut fk, lo, u64::MAX >> 1)?;
        store(&mut a, &mut d, ino, &mut fk, removed)?;
        a.finish(&mut d)?;
        drop(a);
        xl.trans_commit(tp)?;
        held = Some(fk);
    }
}

/// Free an inode that lost its last link (and is on the unlinked list): first its blocks (`shorten_fork`,
/// then a transaction of their own for the rest), then, in the next one, off the list and back to the
/// free inodes.
pub fn inactivate<D: LogDev>(xl: &mut XLog<D>, ino: u64) -> Result<()> {
    let ip = xl.inode_view(ino)?;
    if be32(&ip, 16) != 0 {
        return Err(LogError::Invalid("inactivate: the inode still has links"));
    }
    let mode = be16(&ip, 2) & S_IFMT;
    let sb = xl.sb.clone();
    let (bb, bs) = ((sb.blocksize / 512) as u32, sb.blocksize as u64);
    if ip[5] == FMT_EXTENTS || ip[5] == FMT_BTREE {
        if mode == S_IFREG && crate::reflink::is_reflink(xl, ino)? {
            crate::reflink::release(xl, ino, 0, u64::MAX >> 1)?;
        } else if mode == S_IFREG {
            shorten_fork(xl, ino)?;
        }
        let (fk0, _) = load_ro(xl, ino)?;
        if !fk0.exts.is_empty() {
            // the intents of the chain carry one EFI and one RUI record per extent, and every roll
            // logs those of what is left again (as in File::unmap)
            let gone = fk0.exts.len() as u32;
            let res = res_for(xl, ino, 8)?.saturating_add(gone.saturating_mul(96));
            let mut tp = xl.trans_alloc_blocks(res, crate::resv::inactivate_blocks(xl, ino, fk0.exts.len() as u64)?, Resv::Free)?;
            let mut d = Dfops::new();
            d.roll_bytes = 65536u32.saturating_add(gone.saturating_mul(96));
            let mut fk = load(xl, &mut tp, ino)?;
            let mut a = Alloc::new(xl, &mut tp);
            lock_fork_ags(&mut a, ino, &fk, &[(0, u64::MAX)])?;
            if mode != S_IFREG {
                if mode != S_IFLNK && sb.dirblklog != 0 {
                    return Err(LogError::Unsupported("directory blocks larger than one fs block"));
                }
                // directory and remote symlink blocks are logged metadata: their buffers die with them
                let (leaf, free) = (DIR2_LEAF_OFFSET / bs, DIR2_FREE_OFFSET / bs);
                for e in &fk.exts {
                    if mode == S_IFLNK {
                        // a remote symlink's buffers are logged per extent, as Linux does
                        a.xl.buf_inval(a.tp, sb.fsb_daddr(e.fsb), bb * e.len as u32, BLFT_SYMLINK)?;
                        continue;
                    }
                    for i in 0..e.len as u64 {
                        let tag = if e.off + i >= free {
                            BLFT_DIR_FREE
                        } else if e.off + i >= leaf {
                            BLFT_DIR_LEAF1
                        } else {
                            BLFT_DIR_DATA
                        };
                        a.xl.buf_inval(a.tp, sb.fsb_daddr(e.fsb + i), bb, tag)?;
                    }
                }
            }
            let removed = unmap_range(&mut a, &mut d, ino, &mut fk, 0, u64::MAX >> 1)?;
            store(&mut a, &mut d, ino, &mut fk, removed)?;
            a.finish(&mut d)?;
            drop(a);
            xl.trans_commit(tp)?;
        }
    }
    // the attribute fork's blocks, in transactions of their own
    let ip = xl.inode_view(ino)?;
    if ip[82] != 0 && (ip[83] == FMT_BTREE || (ip[83] == FMT_EXTENTS && crate::attr::anext(&ip) != 0)) {
        crate::attrnode::shorten(xl, ino)?;
        let fk = load_attr(xl, ino)?;
        // (every block is logged as cancelled)
        let blocks = fk.exts.iter().fold(fk.bmbt.len() as u32, |n, e| n.saturating_add(e.len));
        let res = res_for(xl, ino, 8)?.saturating_add(blocks.saturating_mul(128)).saturating_add((fk.exts.len() as u32).saturating_mul(96));
        let mut tp = xl.trans_alloc_blocks(res, crate::resv::inactivate_blocks(xl, ino, (fk.exts.len() + fk.bmbt.len()) as u64)?, Resv::Free)?;
        let mut d = Dfops::new();
        d.roll_bytes = 65536u32.saturating_add((fk.exts.len() as u32).saturating_mul(96));
        let mut a = Alloc::new(xl, &mut tp);
        if let Err(e) = lock_fork_ags(&mut a, ino, &fk, &[(0, u64::MAX)]) {
            drop(a);
            let _ = xl.trans_cancel(tp);
            return Err(e);
        }
        free_attr_fork(&mut a, &mut d, ino, &fk)?;
        a.finish(&mut d)?;
        drop(a);
        xl.trans_commit(tp)?;
    }
    // Safety net (a fork this code does not know): the inode stays on the unlinked list, which Linux
    // frees at its next log recovery; freeing it here would leak its blocks.
    if be64(&xl.inode_view(ino)?, 64) != 0 {
        return Err(LogError::Unsupported("inactivate: the inode still owns blocks"));
    }
    let mut tp = xl.trans_alloc_blocks(RES_BASE, crate::resv::inactivate_inode(xl)?, Resv::Free)?;
    let mut a = Alloc::new(xl, &mut tp);
    a.iunlink_remove(ino)?;
    a.ifree(ino)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok(())
}
