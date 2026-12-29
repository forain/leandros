//! `F2fsFs`: the f2fs volume as an `fscore` filesystem (lane f2fs1). Every mount's requests go through
//! `fscore::serve::Serve` (the old path walker in `lib.rs` is gone); this file maps trait calls onto
//! the existing inode-level code. Permission checks are `Serve`'s (the trait never re-checks);
//! what stays here are the f2fs-specific gates (chattr +i/+a, EOVERFLOW, orphans).
//!
//! The file handle (`Fh`) of an open file IS the mount-local open-file slot of `MountState`, so
//! every slot-keyed routine (page cache read, `write_at`, `dio_*`, `fsync_port`, `handle_close`,
//! `handle_fallocate`, ioctls) is reused unchanged.
use super::*;
use alloc::sync::Arc;
use alloc::vec::Vec;
use fscore::{
    sa, Attr, PostAttrs, Cx, DirKind, DirSink, Entry, Errno, Fh, FsFeatures, FsInfo, Gen, Ino, NewNode, OpenFlags,
    RenameFlags, SetAttr, StatFs, WritePolicy, XattrNs, R, TTL_FOREVER,
};

type E = Errno;
const X_EPERM: E = fscore::EPERM;
const X_ENOENT: E = fscore::ENOENT;
const X_EIO: E = fscore::EIO;
const X_EBADF: E = fscore::EBADF;
const X_EEXIST: E = fscore::EEXIST;
const X_ENOTDIR: E = fscore::ENOTDIR;
const X_EISDIR: E = fscore::EISDIR;
const X_EINVAL: E = fscore::EINVAL;
const X_ENOSPC: E = fscore::ENOSPC;
const X_EROFS: E = fscore::EROFS;
const X_ESTALE: E = fscore::ESTALE;
const X_ENOTEMPTY: E = fscore::ENOTEMPTY;
const X_ENODATA: E = fscore::ENODATA;
const X_EOPNOTSUPP: E = fscore::EOPNOTSUPP;
const X_ENAMETOOLONG: E = fscore::ENAMETOOLONG;
const X_EOVERFLOW: E = fscore::EOVERFLOW;
const X_EUCLEAN: E = Errno(-crate::EUCLEAN);
/// Not for a caller: a large directory was looked at in part, the request goes on where [`Seen`] says.
const X_MORE: E = Errno(4095);


pub(crate) struct F2fsFs {
    pub(crate) port: u32,
    ro: bool,
    /// Per open file (`Fh` = slot): the errseq sample taken at open (writeback errors seen since).
    since: Mutex<alloc::collections::BTreeMap<u64, u32>>,
    /// Some `since` entry was ever stored: while false, an absent entry (= sample 0) is all there is and open/close skip the lock.
    since_used: core::sync::atomic::AtomicBool,
    /// The device of the volume that ends with this object (`modfs`).
    #[cfg(feature = "module")]
    pub(crate) owns: Option<usize>,
    #[cfg(feature = "module")]
    pub(crate) ended: core::sync::atomic::AtomicBool,
}

impl F2fsFs {
    /// Remember the errseq sample of a new open file; sample 0 is the absent entry.
    fn note_since(&self, fh: u64, sample: u32) {
        if sample == 0 { return; }
        self.since_used.store(true, core::sync::atomic::Ordering::Release);
        self.since.lock().insert(fh, sample);
    }
    pub(crate) fn new(port: u32, ro: bool) -> F2fsFs {
        F2fsFs {
            port, ro, since: Mutex::new(alloc::collections::BTreeMap::new()), since_used: core::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "module")]
            owns: None,
            #[cfg(feature = "module")]
            ended: core::sync::atomic::AtomicBool::new(false),
        }
    }

    /// A read-only request: the mount lock, no write-back policy. EIO when a block it needed could not be read.
    fn rd<T>(&self, mut f: impl FnMut(&mut MountState) -> R<T>) -> R<T> {
        with_mount_e(self.port, |ms| f(ms)).unwrap_or_else(|e| Err(eneg(e)))
    }

    /// A request that may dirty the volume: caller credentials published, EROFS on a read-only mount,
    /// then the write-back policy (`dispatch_locked`'s). EIO, with nothing changed, when a block it needed could not
    /// be read: the check is `with_mount_st`'s, for every inode, node, NAT, SIT and directory block alike.
    fn wr<T>(&self, pid: u32, mut f: impl FnMut(&mut MountState) -> R<T>) -> R<T> {
        run_mutating_e(self.port, |ms| {
            ms.cred = vfs_server::cred_of(pid);
            ms.req_ino = 0;
            if ms.read_only { return Err(X_EROFS); }
            if crate::io_err(ms.dev) { return Err(X_EIO); } // fail-stop
            f(ms)
        }).unwrap_or_else(|e| Err(eneg(e)))
    }

    /// `wr` for a request that may have to find a directory empty: a large one takes several holds of the lock. The last of
    /// them, which changes something, has seen that no name was added since the first.
    fn wr_seen<T>(&self, pid: u32, mut f: impl FnMut(&mut MountState, &mut Seen) -> R<T>) -> R<T> {
        // Between two holds of the lock nothing else keeps a killed thread until fscore's guards (pins, `Changing`) are dropped.
        let _finish = sched::ksync::MustFinish::new();
        let mut seen = Seen::default();
        let r = loop {
            match self.wr(pid, |ms| f(ms, &mut seen)) { Err(X_MORE) => {} r => break r }
            if sched::signal::fatal_signal_pending() { break Err(Errno(4)); }
            if core::mem::take(&mut seen.full) { nap(1_000_000); } else { sched::kthread::cond_resched(); }
        };
        if seen.look != 0 {
            let _ = self.rd(|ms| {
                let l = &mut ms.dir_looks[seen.at];
                if l.n == seen.look { l.ino = 0; }
                Ok(())
            });
        }
        r
    }
}

/// A stacking mount creates with its caller's fsuid and fsgid and the mounter's other rights: there `Cx` has the ids and the
/// pid names the rights (Linux `ovl_setup_cred_for_create`).
fn create_ids(ms: &mut MountState, cx: &Cx) {
    if cx.pid >= fscore::types::CX_STACK_PID { ms.cred.euid = cx.fsuid; ms.cred.egid = cx.fsgid; }
}

fn i32_of(i: Ino) -> R<u32> { if i.0 == 0 || i.0 > u32::MAX as u64 { Err(X_ESTALE) } else { Ok(i.0 as u32) } }
/// An old-style negative errno.
fn eneg(e: i32) -> E { Errno(-e) }
/// Decode an old-style reply `Message` (negative = -errno).
fn mret(m: &Message) -> R<u64> {
    let v = arg(m, 0) as i64;
    if v < 0 { Err(Errno((-v) as i32)) } else { Ok(v as u64) }
}

fn ns_of(t: (i64, i64)) -> i64 { t.0.saturating_mul(1_000_000_000).saturating_add(t.1) }

fn dt_of_mode(mode: u16) -> u8 {
    match mode & S_IFMT {
        S_IFDIR => DT_DIR, S_IFLNK => DT_LNK, S_IFCHR => 2, S_IFBLK => 6, S_IFIFO => 1, S_IFSOCK => 12, _ => DT_REG,
    }
}
fn kind_of_dt(dt: u8) -> DirKind {
    match dt {
        1 => DirKind::Fifo, 2 => DirKind::Chr, 4 => DirKind::Dir, 6 => DirKind::Blk, 8 => DirKind::Reg,
        10 => DirKind::Lnk, 12 => DirKind::Sock, _ => DirKind::Unknown,
    }
}

fn attr_of(ms: &mut MountState, ino: u32) -> R<Attr> {
    let a = nat_lookup(ms, ino);
    if a == 0 { return Err(X_ESTALE); }
    let b = ms.cache.read(ms.dev, a as u64);
    if crate::inline_xattr_bad(b) { return Err(X_EUCLEAN); }
    let mode = inode_mode(b);
    let (at, mt, ct) = inode_times(b);
    let fmt = mode & S_IFMT;
    let rdev = if fmt == S_IFCHR || fmt == S_IFBLK { inode_get_rdev(b) as u64 } else { 0 };
    Ok(Attr {
        mode: mode as u32, nlink: inode_links(b), uid: inode_uid(b), gid: inode_gid(b), rdev,
        size: inode_size(b), blocks: inode_stat_blocks(b), blksize: BLOCK_SIZE as u32,
        atime_ns: ns_of(at), mtime_ns: ns_of(mt), ctime_ns: ns_of(ct), btime_ns: ns_of(ct),
        attributes: (if r32(b, I_XATTR_NID) == 0 && inline_xattr_bytes(b) == 0 { fscore::ATTR_NO_ACL } else { 0 })
            | (if r32(b, INO_FLAGS) & FS_IMMUTABLE_FL != 0 { fscore::ATTR_IMMUTABLE } else { 0 })
            | (if r32(b, INO_FLAGS) & FS_APPEND_FL != 0 { fscore::ATTR_APPEND } else { 0 }), gen: r32(b, 68),
    })
}

/// Is `ino` an inode, and still the one with generation `gen`? Its number may have been freed and given to another file, or to
/// a node block of one (only the footer tells that).
fn same_inode(ms: &mut MountState, ino: u32, gen: u32) -> bool {
    let a = nat_lookup(ms, ino);
    if a == 0 { return false; }
    let b = ms.cache.read(ms.dev, a as u64);
    footer_nid(b) == ino && footer_ino(b) == ino && r32(b, 68) == gen
}

/// A directory that was removed takes no new names, though its inode lives on while something holds it (Linux IS_DEADDIR).
fn dir_takes_names(ms: &mut MountState, dir: u32) -> R<()> {
    let a = nat_lookup(ms, dir);
    if a == 0 { return Err(X_ESTALE); }
    let (isd, links) = { let b = ms.cache.read(ms.dev, a as u64); (inode_is_dir(b), inode_links(b)) };
    if !isd { return Err(X_ENOTDIR); }
    if links == 0 && ms.orphans.contains(&dir) { return Err(X_ENOENT); }
    Ok(())
}

fn entry_of(ms: &mut MountState, ino: u32) -> R<Entry> {
    let attr = attr_of(ms, ino)?;
    Ok(Entry { ino: Ino(ino as u64), gen: Gen(attr.gen), attr, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER })
}

fn is_dir_ino(ms: &mut MountState, ino: u32) -> bool {
    let a = nat_lookup(ms, ino);
    a != 0 && inode_is_dir(ms.cache.read(ms.dev, a as u64))
}

/// Drop one name of `ino` (blocks reclaimed with the last name unless open; Linux orphan semantics).
fn drop_name(ms: &mut MountState, ino: u32, iblkaddr: u32) {
    let links = { let iblk = ms.cache.read(ms.dev, iblkaddr as u64); inode_links(iblk) };
    if links > 1 {
        let iblk = ms.cache.get_mut(ms.dev, iblkaddr as u64);
        w32(iblk, INO_LINKS, links - 1);
        nat_update(ms, ino, iblkaddr);
    } else if open_for_free(ms, ino) {
        let iblk = ms.cache.get_mut(ms.dev, iblkaddr as u64);
        w32(iblk, INO_LINKS, 0);
        nat_update(ms, ino, iblkaddr);
        crate::orphan_add(ms, ino);
    } else {
        free_inode_data_and_nodes(ms, ino);
        free_block(ms, iblkaddr);
        durable::node_freed(ms, ino);
    }
}

/// Entry creation shared by create/mkdir/mknod/symlink. Returns the new inode.
fn mk_node(ms: &mut MountState, parent: u32, name: &[u8], node: &NewNode<'_>, mode: u32) -> R<u32> {
    if matches!(node, NewNode::Tmpfile) { return Err(X_EOPNOTSUPP); }
    if name.is_empty() { return Err(X_EEXIST); }
    if name.len() > NAME_MAX { return Err(X_ENAMETOOLONG); }
    dir_takes_names(ms, parent)?;
    if dir_lookup(ms, parent, name) != 0 { return Err(X_EEXIST); }
    if iflags_of(ms, parent) & FS_IMMUTABLE_FL != 0 { return Err(X_EPERM); }
    let cred = ms.cred;
    if !cred.owner_mapped() { return Err(X_EOVERFLOW); }
    let (m, um) = xattr::unpack_create_mode(mode as u64);
    let (fmt, dt, is_dir, acls) = match node {
        NewNode::Reg => (S_IFREG, DT_REG, false, true),
        NewNode::Dir => (S_IFDIR, DT_DIR, true, true),
        NewNode::Symlink(_) => (S_IFLNK, DT_LNK, false, false),
        NewNode::Chr(_) | NewNode::Whiteout => (S_IFCHR, 2, false, true),
        NewNode::Blk(_) => (S_IFBLK, 6, false, true),
        NewNode::Fifo => (S_IFIFO, 1, false, true),
        NewNode::Sock => (S_IFSOCK, 12, false, true),
        NewNode::Tmpfile => return Err(X_EOPNOTSUPP),
    };
    let target: Option<Vec<u8>> = match node {
        NewNode::Symlink(t) => {
            if t.is_empty() { return Err(X_ENOENT); }
            if t.len() > LINK_MAX { return Err(X_ENAMETOOLONG); }
            Some(t.to_vec())
        }
        _ => None,
    };
    let created = inherit_create_mode(ms, parent, m, um, is_dir);
    let imode = if acls { fmt | (created.mode & 0o7777) } else { S_IFLNK | 0o777 };
    let (imode, igid) = sgid_create(ms, parent, imode, &cred);
    let (new_ino, _) = create_inode(ms, imode, cred.euid, igid, parent, name).ok_or(X_ENOSPC)?;
    match node {
        NewNode::Chr(d) | NewNode::Blk(d) => {
            let (major, minor) = vfs_server::dev_major_minor(*d);
            let a = nat_lookup(ms, new_ino);
            let b = ms.cache.get_mut(ms.dev, a as u64);
            inode_set_rdev(b, major, minor);
        }
        _ => {}
    }
    if let Some(t) = &target {
        if write_file_data(ms, new_ino, 0, t.as_ptr(), t.len()).0 != t.len() {
            discard_new_inode(ms, new_ino);
            return Err(X_ENOSPC);
        }
    }
    if acls { store_inherited_acls(ms, new_ino, parent, &created); }
    if !dir_add_entry(ms, parent, name, new_ino, dt) {
        discard_new_inode(ms, new_ino);
        return Err(X_ENOSPC);
    }
    if is_dir {
        dir_add_entry(ms, new_ino, b".", new_ino, DT_DIR);
        dir_add_entry(ms, new_ino, b"..", parent, DT_DIR);
        let a = nat_lookup(ms, new_ino);
        let b = ms.cache.get_mut(ms.dev, a as u64);
        w32(b, INO_LINKS, 2);
        dir_links_adj(ms, parent, 1);
    }
    namespace_changed(ms);
    Ok(new_ino)
}

/// Names of a directory, all in one arena (no allocation per entry).
#[derive(Default)]
struct Names {
    names: Vec<u8>,
    /// (name offset, name length, inode, type, cookie of the next entry)
    ents: Vec<(u32, u16, u32, u8, u64)>,
    /// The look at the directory stopped before its end: the cookie to go on with.
    more: Option<u64>,
}

/// Up to `room` names of directory `d` from `cookie` on, from at most `DIR_STEPS` places of its block map.
fn read_names(ms: &mut MountState, d: u32, cookie: u64, room: usize) -> R<Names> {
    let mut o = Names { names: Vec::with_capacity(room.min(128) * 12), ents: Vec::with_capacity(room.min(128)), more: None };
    let iblkaddr = nat_lookup(ms, d);
    if iblkaddr == 0 { return Err(X_ESTALE); }
    let iblk_copy = crate::read_block_copy(ms, iblkaddr);
    if !inode_is_dir(&iblk_copy) { return Err(X_ENOTDIR); }
    let inl = lx_inline_dir(&iblk_copy);
    let (ist, ien) = crate::inline_dir_area(ms.sb.flex(), &iblk_copy);
    let (inr, ibm, ieo, ino_) = inline_dentry_layout(ien - ist);
    let len = if inl { 1 } else { crate::dir_len(ms, &iblk_copy, d) };
    let per_blk = if inl { inr as u64 } else { NR_DENTRY_IN_BLK as u64 };
    if per_blk == 0 { return Ok(o); }
    let mut at = cookie / per_blk;
    let mut slot_idx = (cookie % per_blk) as usize;
    let mut steps = 0;
    while at < len && !ms.cache.poisoned() {
        if steps == crate::DIR_STEPS { o.more = Some(at * per_blk + slot_idx as u64); return Ok(o); }
        steps += 1;
        let phys = if inl { 1 } else {
            let (raw, span) = crate::slot_span(ms, d, at);
            let phys = data_addr(raw);
            if phys == 0 { at += if raw == 0 { span } else { 1 }; slot_idx = 0; continue; }
            phys
        };
        let blk_base = at * per_blk;
        let dblk: &[u8; BLOCK_SIZE] = if inl { &iblk_copy } else { ms.cache.read(ms.dev, phys as u64) };
        let (bm_base, ent_base, nm_base, nbm) = if inl { (ist, ist + ieo, ist + ino_, ibm) }
            else { (0, DENTRY_ENTRIES_OFF, DENTRY_NAMES_OFF, DENTRY_BITMAP_SIZE) };
        while (slot_idx as u64) < per_blk {
            let (byte, bit) = (slot_idx / 8, slot_idx % 8);
            if byte >= nbm { break; }
            if (dblk[bm_base + byte] & (1 << bit)) == 0 { slot_idx += 1; continue; }
            let e_off = ent_base + slot_idx * DENTRY_ENTRY_SIZE;
            let child = r32(dblk, e_off + 4);
            let name_len = r16(dblk, e_off + 8) as usize;
            let ftype = ft_to_dt(dblk[e_off + 10]);
            let n_off = nm_base + slot_idx * DENTRY_SLOT_LEN;
            if name_len == 0 { slot_idx += 1; continue; }
            let used = name_len.div_ceil(DENTRY_SLOT_LEN);
            if name_len > crate::sane::NAME_LEN || (slot_idx + used) as u64 > per_blk {
                // No name (Linux f2fs_fill_dentries). The names before it are good; the next call starts here.
                if o.ents.is_empty() { ms.cache.damaged(); }
                return Ok(o);
            }
            o.ents.push((o.names.len() as u32, name_len as u16, child, ftype, blk_base + (slot_idx + used) as u64));
            o.names.extend_from_slice(&dblk[n_off..n_off + name_len]);
            slot_idx += used;
            if o.ents.len() >= room { return Ok(o); }
        }
        at += 1;
        slot_idx = 0;
    }
    Ok(o)
}

/// How far a directory was found empty: its inode, the entry of `MountState::dir_looks` with its number, the next block. `full`: no
/// entry was free.
#[derive(Default)]
struct Seen { ino: u32, at: usize, look: u64, next: u64, full: bool }

/// An entry nobody continued for so long belongs to nobody (`wr_seen` frees its own).
const LOOK_LOST_NS: u64 = 10_000_000_000;

/// ENOTEMPTY unless directory `ino` is empty; `X_MORE` after a part of it.
fn dir_empty(ms: &mut MountState, ino: u32, seen: &mut Seen) -> R<()> {
    let l = ms.dir_looks[seen.at];
    let goes_on = seen.look != 0 && (l.ino, l.n) == (ino, seen.look) && seen.ino == ino;
    match dir_scan(ms, ino, if goes_on { seen.next } else { 0 }) {
        DirScan::Name => Err(X_ENOTEMPTY),
        DirScan::Empty => Ok(()),
        DirScan::More(next) => {
            if ms.cache.poisoned() { return Err(X_MORE); }
            let now = sched::monotonic_ns();
            if !goes_on {
                // No free entry: no step forward now, but the looks that have one end some time.
                let free = ms.dir_looks.iter().position(|l| l.ino == 0 || now.saturating_sub(l.at_ns) > LOOK_LOST_NS);
                seen.full = free.is_none();
                let Some(at) = free else { return Err(X_MORE) };
                ms.dir_look_n += 1;
                ms.dir_looks[at] = crate::DirLook { ino, n: ms.dir_look_n, at_ns: now };
                *seen = Seen { ino, at, look: ms.dir_look_n, next, full: false };
            }
            ms.dir_looks[seen.at].at_ns = now;
            seen.next = next;
            Err(X_MORE)
        }
    }
}

fn unlink_core(ms: &mut MountState, parent: u32, name: &[u8], rmdir: bool, seen: &mut Seen) -> R<()> {
    let ino = dir_lookup(ms, parent, name);
    if ino == 0 { return Err(X_ENOENT); }
    let iblkaddr = nat_lookup(ms, ino);
    let isd = { let b = ms.cache.read(ms.dev, iblkaddr as u64); inode_is_dir(b) };
    if rmdir && !isd { return Err(X_ENOTDIR); }
    if !rmdir && isd { return Err(X_EISDIR); }
    // Linux may_delete: an immutable directory, an append-only directory and an immutable/append-only victim.
    if iflags_of(ms, parent) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 { return Err(X_EPERM); }
    check_not_frozen(ms, ino).map_err(eneg)?;
    if rmdir { dir_empty(ms, ino, seen)?; }
    if !dir_remove_entry(ms, parent, name) { return Err(X_ENOENT); }
    durable::ns_note(ms, ino, false);
    if rmdir {
        dir_links_adj(ms, parent, -1);
        if !open_for_free(ms, ino) {
            free_inode_data_and_nodes(ms, ino);
            free_block(ms, iblkaddr);
            durable::node_freed(ms, ino);
        } else {
            let b = ms.cache.get_mut(ms.dev, iblkaddr as u64);
            w32(b, INO_LINKS, 0);
            crate::orphan_add(ms, ino);
        }
    } else {
        drop_name(ms, ino, iblkaddr);
    }
    namespace_changed(ms);
    Ok(())
}

/// Record in inode `ino` the name it now has (`i_pino`, `i_name`).
fn note_name(ms: &mut MountState, ino: u32, dir: u32, name: &[u8]) {
    let a = nat_lookup(ms, ino);
    if a == 0 { return; }
    let b = ms.cache.get_mut(ms.dev, a as u64);
    let nl = name.len().min(255);
    w32(b, 84, dir);
    w32(b, INO_NAMELEN, nl as u32);
    b[INO_NAME..INO_NAME + 255].fill(0);
    b[INO_NAME..INO_NAME + nl].copy_from_slice(&name[..nl]);
}

/// The renameat2 flags this file system has: NOREPLACE or EXCHANGE.
fn flags_ok(f: RenameFlags) -> bool { matches!(f.0, 0 | RenameFlags::NOREPLACE | RenameFlags::EXCHANGE) }

fn rename_core(ms: &mut MountState, op: u32, on: &[u8], np: u32, nn: &[u8], seen: &mut Seen) -> R<()> {
    if nn.len() > NAME_MAX { return Err(X_ENAMETOOLONG); }
    let ino = dir_lookup(ms, op, on);
    if ino == 0 { return Err(X_ENOENT); }
    let iblkaddr = nat_lookup(ms, ino);
    let is_dir = { let b = ms.cache.read(ms.dev, iblkaddr as u64); inode_is_dir(b) };
    if iflags_of(ms, op) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 { return Err(X_EPERM); }
    check_not_frozen(ms, ino).map_err(eneg)?;
    dir_takes_names(ms, np)?;
    if iflags_of(ms, np) & FS_IMMUTABLE_FL != 0 { return Err(X_EPERM); }
    let dst_ino = dir_lookup(ms, np, nn);
    if dst_ino != 0 {
        if dst_ino == ino { return Ok(()); }
        if iflags_of(ms, np) & FS_APPEND_FL != 0 { return Err(X_EPERM); }
        check_not_frozen(ms, dst_ino).map_err(eneg)?;
        let dia = nat_lookup(ms, dst_ino);
        let dd = { let b = ms.cache.read(ms.dev, dia as u64); inode_is_dir(b) };
        if is_dir && !dd { return Err(X_ENOTDIR); }
        if !is_dir && dd { return Err(X_EISDIR); }
        if dd { dir_empty(ms, dst_ino, seen)?; }
        if !dir_remove_entry(ms, np, nn) { return Err(X_ENOENT); }
        durable::ns_note(ms, dst_ino, false);
        if dd {
            dir_links_adj(ms, np, -1);
            if !open_for_free(ms, dst_ino) {
                free_inode_data_and_nodes(ms, dst_ino);
                free_block(ms, dia);
                durable::node_freed(ms, dst_ino);
            } else {
                // Still open: an orphan until its last holder is gone, as in `unlink_core`.
                let b = ms.cache.get_mut(ms.dev, dia as u64);
                w32(b, INO_LINKS, 0);
                crate::orphan_add(ms, dst_ino);
                crate::orphan_note(ms, dst_ino);
            }
        } else {
            drop_name(ms, dst_ino, dia);
        }
    }
    let ftype = { let m = { let b = ms.cache.read(ms.dev, iblkaddr as u64); inode_mode(b) }; dt_of_mode(m) };
    if !dir_add_entry(ms, np, nn, ino, ftype) { return Err(X_ENOSPC); }
    dir_remove_entry(ms, op, on);
    note_name(ms, ino, np, nn);
    if is_dir && np != op {
        dir_remove_entry(ms, ino, b"..");
        dir_add_entry(ms, ino, b"..", np, DT_DIR);
        dir_links_adj(ms, op, -1);
        dir_links_adj(ms, np, 1);
    }
    durable::ns_note(ms, ino, false);
    namespace_changed(ms);
    Ok(())
}

/// Is directory `dir` the directory `top`, or somewhere below it? (`..` up to the root.)
fn is_under(ms: &mut MountState, dir: u32, top: u32) -> R<bool> {
    let mut d = dir;
    for _ in 0..PATH_DEPTH_MAX {
        if d == top { return Ok(true); }
        if d == ms.sb.root_ino { return Ok(false); }
        d = dir_lookup(ms, d, b"..");
        if d == 0 { break; }
    }
    Err(X_EIO) // no way up to the root: a damaged tree
}
/// More components than a path of any use has; a loop in a damaged tree ends here.
const PATH_DEPTH_MAX: usize = 1 << 16;

/// RENAME_EXCHANGE (Linux `f2fs_cross_rename`): `op/on` and `np/nn` name each other's inode afterwards. All of it is done
/// under the mount lock and so is in one checkpoint: after a crash either both names have changed or none. The entries are
/// changed where they are, which takes no block and works on a full volume.
fn exchange_core(ms: &mut MountState, op: u32, on: &[u8], np: u32, nn: &[u8]) -> R<()> {
    let (a, b) = (dir_lookup(ms, op, on), dir_lookup(ms, np, nn));
    if a == 0 || b == 0 { return Err(X_ENOENT); }
    if a == b { return Ok(()); } // two names of one file
    if (iflags_of(ms, op) | iflags_of(ms, np)) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 { return Err(X_EPERM); }
    check_not_frozen(ms, a).map_err(eneg)?;
    check_not_frozen(ms, b).map_err(eneg)?;
    let (adt, bdt) = (dt_of_ino(ms, a)?, dt_of_ino(ms, b)?);
    let (adir, bdir) = (adt == DT_DIR, bdt == DT_DIR);
    let across = op != np;
    // What can fail comes first: nothing is undone below.
    if across {
        if adir && is_under(ms, np, a)? || bdir && is_under(ms, op, b)? { return Err(X_EINVAL); }
        if adir && dir_lookup(ms, a, b"..") == 0 || bdir && dir_lookup(ms, b, b"..") == 0 { return Err(X_EIO); }
    }
    if !dir_set_entry(ms, op, on, b, bdt) { return Err(X_EIO); }
    if !dir_set_entry(ms, np, nn, a, adt) {
        dir_set_entry(ms, op, on, a, adt);
        return Err(X_EIO);
    }
    note_name(ms, a, np, nn);
    note_name(ms, b, op, on);
    if across {
        if adir { dir_set_entry(ms, a, b"..", np, DT_DIR); }
        if bdir { dir_set_entry(ms, b, b"..", op, DT_DIR); }
        // A directory for a directory leaves both counts as they are.
        if adir != bdir {
            let (less, more) = if adir { (op, np) } else { (np, op) };
            dir_links_adj(ms, less, -1);
            dir_links_adj(ms, more, 1);
        }
    }
    durable::ns_note(ms, a, false);
    durable::ns_note(ms, b, false);
    namespace_changed(ms);
    Ok(())
}
fn dt_of_ino(ms: &mut MountState, ino: u32) -> R<u8> {
    let a = nat_lookup(ms, ino);
    if a == 0 { return Err(X_EIO); }
    Ok(dt_of_mode(inode_mode(ms.cache.read(ms.dev, a as u64))))
}

/// ftruncate/O_TRUNC/truncate(2) core by inode (the descriptor checks are `Serve`'s).
fn truncate_ino(ms: &mut MountState, ino: u32, length: u64) -> R<()> {
    if is_dir_ino(ms, ino) { return Err(X_EISDIR); }
    check_not_frozen(ms, ino).map_err(eneg)?;
    if iflags_of(ms, ino) & FS_COMPR_FL != 0 { return Err(X_EOPNOTSUPP); }
    kill_setid(ms, ino);
    let iblkaddr = nat_lookup(ms, ino);
    if iblkaddr == 0 { return Err(X_ESTALE); }
    let old_size = { let b = ms.cache.read(ms.dev, iblkaddr as u64); inode_size(b) };
    if length < old_size {
        if !dio_quiesce(ms, ino) { return Err(X_EIO); }
        truncate_to(ms, ino, length);
        let iblkaddr = nat_lookup(ms, ino);
        let b = ms.cache.get_mut(ms.dev, iblkaddr as u64);
        inode_touch_mtime(b);
        nat_update(ms, ino, iblkaddr);
    } else {
        // Inline data has no room for more than a part of a block (Linux converts here too).
        let over = { let b = ms.cache.read(ms.dev, iblkaddr as u64); b[INO_INLINE] & F2FS_INLINE_DATA != 0 && { let (st, en) = inline_area(b); length > (en - st) as u64 } };
        if over && !lx_convert_inline(ms, ino) { return Err(X_ENOSPC); }
        let iblkaddr = nat_lookup(ms, ino);
        let b = ms.cache.get_mut(ms.dev, iblkaddr as u64);
        inline_tail_zero(b, old_size);
        w64(b, INO_SIZE, length);
        inode_touch_mtime(b);
        nat_update(ms, ino, iblkaddr);
        if !ms.cache.poisoned() {
            let key = page_cache_key(ms.port, ino);
            mm::pagecache::extend(key, old_size, length);
            mm::pagecache::note_size(key, length);
        }
    }
    maybe_flush(ms);
    Ok(())
}

/// The (idx, suffix) of a trait xattr name.
fn xname<'a>(ns: XattrNs, name: &'a [u8]) -> R<(u8, &'a [u8])> {
    Ok(match ns {
        XattrNs::User => (xattr::IDX_USER, name),
        XattrNs::Trusted => (xattr::IDX_TRUSTED, name),
        XattrNs::Security => (xattr::IDX_SECURITY, name),
        XattrNs::System => match name {
            b"posix_acl_access" => (xattr::IDX_ACL_ACCESS, &b""[..]),
            b"posix_acl_default" => (xattr::IDX_ACL_DEFAULT, &b""[..]),
            _ => return Err(X_EOPNOTSUPP),
        },
    })
}

impl fscore::SuperOps for F2fsFs {
    fn info(&self) -> FsInfo {
        let mut f = FsFeatures::XATTR | FsFeatures::ACL | FsFeatures::EXPORT;
        if self.ro { f |= FsFeatures::RDONLY; }
        // Reads come through the open handle: O_DIRECT and the access time go by it.
        if cfg!(feature = "module") { f |= FsFeatures::HANDLE_READ; }
        FsInfo {
            magic: vfs_server::F2FS_MAGIC as u32, name: "f2fs", features: FsFeatures(f),
            wpolicy: WritePolicy::Through, blksize: BLOCK_SIZE as u32, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: 255,
        }
    }
    fn root(&self) -> Ino { with_mount(self.port, |ms| ms.sb.root_ino).map(|i| Ino(i as u64)).unwrap_or(Ino(0)) }
    fn statfs(&self) -> R<StatFs> {
        self.rd(|ms| {
            let bps = ms.sb.blocks_per_seg as u64;
            let total = ms.sb.block_count.saturating_sub(ms.sb.segment0_blkaddr as u64);
            let total = if total == 0 { (ms.sb.seg_cnt_main as u64 * bps).max(1) } else { total };
            let free = user_block_cap(ms).saturating_sub(ms.valid_blocks + ms.reserved_blocks);
            let nodes = (ms.sb.seg_cnt_nat as u64 / 2) * bps * NAT_ENTRY_PER_BLK as u64;
            Ok(StatFs {
                magic: vfs_server::F2FS_MAGIC as u32, bsize: BLOCK_SIZE as u32, blocks: total, bfree: free, bavail: free,
                files: nodes, ffree: nodes.min(free), namelen: 255, frsize: BLOCK_SIZE as u32, flags: 0,
            })
        })
    }
    fn sync_fs(&self, _wait: bool) -> R<()> { sync_volume(self.port, sched::current_pid(), FSYNC_KIND_SYNC, None).map(|_| ()) }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let i = i32_of(ino)?;
        self.rd(|ms| {
            let a = attr_of(ms, i)?;
            if a.gen != gen.0 || a.nlink == 0 { return Err(X_ESTALE); }
            Ok(a)
        })
    }
    fn trait_mutations(&self) -> bool { true }

    /// Messages `Serve` does not route to the traits (ioctls, FS_IOC_*, INO_PATH, ...): the old handlers,
    /// with descriptor ids translated to open-file slots.
    fn has_ioctl(&self) -> bool { true }
    #[cfg(feature = "module")]
    fn bind_kernel_serve(&self, sb: usize) { if !kenv::serve::bind(self.port, sb) { kenv::sched::conline::puts("[F2FS] no room for one more volume\n"); } }
    #[cfg(feature = "module")]
    fn finish(&self) -> R<()> { self.mod_finish() }
    #[cfg(feature = "module")]
    fn reconfigure(&self, ctx: &fscore::FsContext) -> R<()> { self.mod_reconfigure(ctx) }
    #[cfg(feature = "module")]
    fn shutdown(&self) { self.mod_end(); }
}

impl fscore::InodeOps for F2fsFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let d = i32_of(dir)?;
        self.rd(|ms| {
            if nat_lookup(ms, d) == 0 { return Err(X_ESTALE); }
            if !is_dir_ino(ms, d) { return Err(X_ENOTDIR); }
            let c = dir_lookup(ms, d, name);
            if c == 0 { return Err(X_ENOENT); }
            entry_of(ms, c)
        })
    }
    fn getattr_acl(&self, ino: Ino) -> Option<R<(Attr, u64, Option<Vec<u8>>)>> {
        let i = match i32_of(ino) { Ok(i) => i, Err(e) => return Some(Err(e)) };
        let (idx, suf) = match xname(XattrNs::System, b"posix_acl_access") { Ok(x) => x, Err(e) => return Some(Err(e)) };
        Some(self.rd(|ms| {
            let attr = attr_of(ms, i)?;
            if attr.kind() == S_IFLNK as u32 { return Ok((attr, TTL_FOREVER, None)); }
            let (_meta, xnid) = load_meta_xnid(ms, i);
            if xnid == 0 { return Ok((attr, TTL_FOREVER, None)); }
            let blk = read_xattr_arena(ms, i, xnid);
            let acl = xattr::find(&blk[..XBUF_LEN], idx, suf).map(|v| v.to_vec());
            Ok((attr, TTL_FOREVER, acl))
        }))
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        let i = i32_of(ino)?;
        self.rd(|ms| attr_of(ms, i))
    }
    /// The pin comes first, then the look at the inode: a free that was decided before the pin shows as another generation
    /// (or no inode), and one decided after it finds the pin and makes an orphan (`open_for_free`).
    fn pin_inode(&self, ino: Ino, gen: Gen) -> R<bool> {
        let i = i32_of(ino)?;
        pin_delay(self, ino);
        if !crate::try_pin_inode(self.port, i) { return Err(fscore::ENOMEM); }
        let r = self.rd(|ms| if same_inode(ms, i, gen.0) { Ok(true) } else { Err(X_ESTALE) });
        if r.is_err() { crate::unpin_inode(self.port, i); }
        r
    }
    /// An inode that lost its last name meanwhile is on the orphan list; the committer's next round frees it.
    fn unpin_inode(&self, ino: Ino) { crate::unpin_inode(self.port, ino.0 as u32); }
    fn setattr(&self, ino: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> {
        let i = i32_of(ino)?;
        let mut s = *s;
        self.wr(cx.pid, |ms| {
            if nat_lookup(ms, i) == 0 { return Err(X_ESTALE); }
            if s.mask & sa::IF_SAME != 0 {
                let a = attr_of(ms, i)?;
                if !s.same(a.uid, a.gid, a.mode) { return Err(fscore::EAGAIN); }
                s.mask &= !sa::IF_SAME;
            }
            // The set-id kill of a write (`CX_KILLPRIV`, only `Serve::kill_priv_g` sets it) is the kernel's own
            // change: no owner check, and only S_ISUID/S_ISGID of the live mode are ever cleared.
            if cx._rsvd & fscore::types::CX_KILLPRIV != 0 && s.mask == sa::MODE {
                mret(&kill_setid_req(ms, i, s.mode))?;
                return attr_of(ms, i);
            }
            let cred = ms.cred;
            if s.mask & (sa::UID | sa::GID) != 0 {
                let u = if s.mask & sa::UID != 0 { s.uid } else { u32::MAX };
                let g = if s.mask & sa::GID != 0 { s.gid } else { u32::MAX };
                mret(&chown_inode(ms, i, u, g, &cred))?;
            }
            if s.mask & sa::MODE != 0 { mret(&chmod_inode(ms, i, s.mode & 0o7777, &cred))?; }
            if s.mask & sa::SIZE != 0 { truncate_ino(ms, i, s.size)?; }
            if s.mask & (sa::ATIME | sa::MTIME) != 0 {
                let omit = (0i64, vfs_server::UTIME_OMIT);
                let split = |ns: i64| (ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000));
                let now = sched::clock_ts(); // one time for both
                let at = if s.mask & sa::ATIME_NOW != 0 { now } else if s.mask & sa::ATIME != 0 { split(s.atime_ns) } else { omit };
                let mt = if s.mask & sa::MTIME_NOW != 0 { now } else if s.mask & sa::MTIME != 0 { split(s.mtime_ns) } else { omit };
                mret(&utimens_inode(ms, i, at, mt, false, &cred))?;
            }
            attr_of(ms, i)
        })
    }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let d = i32_of(dir)?;
        let room = sink.room().clamp(1, 1024);
        let mut at = cookie;
        loop {
            let ((r, wrong), bad) = with_mount_st(self.port, |ms| { let r = read_names(ms, d, at, room); (r, ms.cache.corrupt) }).ok_or(X_EIO)?;
            // A directory block that cannot be read ends the list there; the next call, which starts at it, gets the error.
            let n = match r {
                Ok(n) if !bad || !n.ents.is_empty() => n,
                _ if bad => return Err(if wrong { X_EUCLEAN } else { X_EIO }),
                r => r?,
            };
            for &(off, len, child, dt, next) in &n.ents {
                if !sink.push(&n.names[off as usize..off as usize + len as usize], Ino(child as u64), kind_of_dt(dt), next, None) { break; }
            }
            if !n.ents.is_empty() { return Ok(()); }
            match n.more { Some(next) => at = next, None => return Ok(()) }
            // Only holes and empty blocks so far: the other requests get the lock before it goes on.
            if sched::signal::fatal_signal_pending() { return Err(Errno(4)); }
            sched::kthread::cond_resched();
        }
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> { self.link_text(ino, None, out) }
    fn readlink_gen(&self, ino: Ino, gen: u32, out: &mut Vec<u8>) -> R<()> { self.link_text(ino, Some(gen), out) }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> {
        self.create_x(dir, name, n, mode, cx).map(|r| r.0)
    }
    fn create_x(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<(Entry, PostAttrs)> {
        let d = i32_of(dir)?;
        self.wr(cx.pid, |ms| {
            create_ids(ms, cx);
            let ino = mk_node(ms, d, name, &n, mode)?;
            let e = entry_of(ms, ino)?;
            Ok((e, PostAttrs { dir: attr_of(ms, d).ok(), ..PostAttrs::NONE }))
        })
    }
    /// create + open under one mount-lock hold (O_CREAT opens).
    fn create_open(&self, dir: Ino, name: &[u8], mode: u32, flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>)> {
        self.create_open_x(dir, name, mode, flags, cx).map(|(e, h, _)| (e, h))
    }
    fn create_open_x(&self, dir: Ino, name: &[u8], mode: u32, flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>, PostAttrs)> {
        let d = i32_of(dir)?;
        let fl = (flags & !(O_CREAT as u32 | O_EXCL as u32)) as u64;
        let pid = cx.pid;
        let (e, slot, pa) = self.wr(pid, |ms| {
            create_ids(ms, cx);
            let ino = mk_node(ms, d, name, &NewNode::Reg, mode)?;
            let e = entry_of(ms, ino)?;
            let slot = open_slot(ms, ino, fl, None, false)?;
            Ok((e, slot, PostAttrs { dir: attr_of(ms, d).ok(), ..PostAttrs::NONE }))
        })?;
        let sample = maps_of(self.port).peek(e.ino).map_or(0, |m| m.err.sample());
        self.note_since(slot as u64, sample);
        Ok((e, Some((Fh(slot as u64), OpenFlags(0))), pa))
    }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        self.link_x(ino, dir, name, cx).map(|r| r.0)
    }
    fn link_x(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<(Entry, PostAttrs)> {
        let (s, d) = (i32_of(ino)?, i32_of(dir)?);
        self.wr(cx.pid, |ms| {
            if name.len() > NAME_MAX { return Err(X_ENAMETOOLONG); }
            let addr = nat_lookup(ms, s);
            if addr == 0 { return Err(X_ESTALE); }
            let (mode, links) = { let b = ms.cache.read(ms.dev, addr as u64); (inode_mode(b), inode_links(b)) };
            if mode & S_IFMT == S_IFDIR { return Err(X_EPERM); }
            check_not_frozen(ms, s).map_err(eneg)?;
            if links == 0 { return Err(X_ENOENT); } // (its last name went after the walk found it)
            dir_takes_names(ms, d)?;
            if dir_lookup(ms, d, name) != 0 { return Err(X_EEXIST); }
            if iflags_of(ms, d) & FS_IMMUTABLE_FL != 0 { return Err(X_EPERM); }
            if !ms.cred.owner_mapped() { return Err(X_EOVERFLOW); }
            if !dir_add_entry(ms, d, name, s, dt_of_mode(mode)) { return Err(X_ENOSPC); }
            let b = ms.cache.get_mut(ms.dev, addr as u64);
            w32(b, INO_LINKS, links + 1);
            nat_update(ms, s, addr);
            durable::ns_note(ms, s, false);
            namespace_changed(ms);
            let e = entry_of(ms, s)?;
            Ok((e, PostAttrs { dir: attr_of(ms, d).ok(), ..PostAttrs::NONE }))
        })
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<()> {
        let d = i32_of(dir)?;
        self.wr_seen(cx.pid, |ms, seen| unlink_core(ms, d, name, rmdir, seen))
    }
    fn unlink_x(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<PostAttrs> {
        let d = i32_of(dir)?;
        self.wr_seen(cx.pid, |ms, seen| {
            unlink_core(ms, d, name, rmdir, seen)?;
            Ok(PostAttrs { dir: attr_of(ms, d).ok(), ..PostAttrs::NONE })
        })
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> {
        if !flags_ok(f) { return Err(X_EINVAL); }
        let (o, n) = (i32_of(od)?, i32_of(nd)?);
        self.wr_seen(cx.pid, |ms, seen| {
            if f.has(RenameFlags::NOREPLACE) && dir_lookup(ms, n, nn) != 0 { return Err(X_EEXIST); }
            if f.has(RenameFlags::EXCHANGE) { exchange_core(ms, o, on, n, nn) } else { rename_core(ms, o, on, n, nn, seen) }
        })
    }
    fn rename_x(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<PostAttrs> {
        if !flags_ok(f) { return Err(X_EINVAL); }
        let (o, n) = (i32_of(od)?, i32_of(nd)?);
        self.wr_seen(cx.pid, |ms, seen| {
            if f.has(RenameFlags::NOREPLACE) && dir_lookup(ms, n, nn) != 0 { return Err(X_EEXIST); }
            if f.has(RenameFlags::EXCHANGE) { exchange_core(ms, o, on, n, nn)?; } else { rename_core(ms, o, on, n, nn, seen)?; }
            Ok(PostAttrs { dir: attr_of(ms, o).ok(), dir2: if n != o { attr_of(ms, n).ok() } else { None }, victim: None })
        })
    }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let i = i32_of(ino)?;
        let (idx, suf) = xname(ns, name)?;
        let v: Vec<u8> = self.rd(|ms| {
            let (_meta, xnid) = load_meta_xnid(ms, i);
            if xnid == 0 { return Err(X_ENODATA); }
            let blk = read_xattr_arena(ms, i, xnid);
            xattr::find(&blk[..XBUF_LEN], idx, suf).map(|v| v.to_vec()).ok_or(X_ENODATA)
        })?;
        out.extend_from_slice(&v);
        Ok(v.len())
    }
    fn xattr_set(&self, ino: Ino, ns: XattrNs, name: &[u8], val: &[u8], flags: u32) -> R<()> {
        self.xattr_change(ino, ns, name, Some(val), flags, &SetAttr::default())
    }
    fn xattr_change(&self, ino: Ino, ns: XattrNs, name: &[u8], val: Option<&[u8]>, flags: u32, seen: &SetAttr) -> R<()> {
        let i = i32_of(ino)?;
        let (idx, suf) = xname(ns, name)?;
        self.wr(sched::current_pid(), |ms| {
            if seen.mask & sa::IF_SAME != 0 {
                let a = attr_of(ms, i)?;
                if !seen.same(a.uid, a.gid, a.mode) { return Err(fscore::EAGAIN); }
            }
            check_not_frozen(ms, i).map_err(eneg)?;
            let (_meta, xnid) = load_meta_xnid(ms, i);
            let Some(val) = val else {
                if xnid == 0 { return Err(X_ENODATA); }
                let mut blk = read_xattr_arena(ms, i, xnid);
                xattr::remove(&mut blk[..XBUF_LEN], idx, suf).map_err(Errno)?;
                persist_xattr_block(ms, i, xnid, &blk);
                maybe_flush(ms);
                return Ok(());
            };
            let mut blk = if xnid != 0 { read_xattr_arena(ms, i, xnid) } else { [0u8; XBUF_LEN] };
            if idx == xattr::IDX_ACL_ACCESS || idx == xattr::IDX_ACL_DEFAULT {
                let summary = xattr::acl_validate(val).map_err(|_| X_EINVAL)?;
                if idx == xattr::IDX_ACL_ACCESS {
                    let perm = xattr::acl_mode_bits(&summary);
                    if xattr::acl_is_trivial(&summary) {
                        set_inode_perm_bits(ms, i, perm, seen.acl_drops() as u16);
                        if xnid != 0 {
                            let _ = xattr::remove(&mut blk[..XBUF_LEN], xattr::IDX_ACL_ACCESS, b"");
                            persist_xattr_block(ms, i, xnid, &blk);
                        }
                        maybe_flush(ms);
                        return Ok(());
                    }
                    xattr::set(&mut blk[..XBUF_LEN], idx, suf, val, flags).map_err(Errno)?;
                    if persist_xattr_block(ms, i, xnid, &blk) == 0 { return Err(X_ENOSPC); }
                    set_inode_perm_bits(ms, i, perm, seen.acl_drops() as u16);
                    maybe_flush(ms);
                    return Ok(());
                }
            }
            xattr::set(&mut blk[..XBUF_LEN], idx, suf, val, flags).map_err(Errno)?;
            if persist_xattr_block(ms, i, xnid, &blk) == 0 { return Err(X_ENOSPC); }
            maybe_flush(ms);
            Ok(())
        })
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let i = i32_of(ino)?;
        let v: Vec<u8> = self.rd(|ms| {
            let (_m, xnid) = load_meta_xnid(ms, i);
            if xnid == 0 { return Ok(Vec::new()); }
            let blk = read_xattr_arena(ms, i, xnid);
            let arena = &blk[..XBUF_LEN];
            let n = xattr::list(arena, &mut [], true).map_err(Errno)?;
            let mut buf = alloc::vec![0u8; n];
            let n2 = xattr::list(arena, &mut buf, true).map_err(Errno)?;
            buf.truncate(n2);
            Ok(buf)
        })?;
        out.extend_from_slice(&v);
        Ok(())
    }
    fn xattr_remove(&self, ino: Ino, ns: XattrNs, name: &[u8]) -> R<()> {
        self.xattr_change(ino, ns, name, None, 0, &SetAttr::default())
    }
}

impl fscore::FileOps for F2fsFs {
    /// FS_IOC_GETFLAGS / SETFLAGS / FIEMAP on open file `fh` (the argument is the caller's user pointer).
    fn ioctl(&self, _ino: Ino, fh: Fh, cmd: u32, arg: &mut fscore::IoctlArg) -> R<i64> {
        let pid = arg.pid;
        let user = arg.user;
        if cmd == crate::trim::FITRIM {
            let r = crate::trim::fitrim(self.port, pid, user as usize);
            return if r < 0 { Err(eneg(r as i32)) } else { Ok(0) };
        }
        let m = run_mutating(self.port, |ms| {
            act_code(ms, VFS_IOCTL);
            ms.cred = vfs_server::cred_of(pid);
            let cred = ms.cred;
            let slot = fh.0 as usize;
            ms.req_ino = of_ino(ms, slot).map_or(0, |x| x.0);
            handle_ioctl(ms, fh.0, cmd as u64, user, &cred)
        }).ok_or(X_EIO)?;
        mret(&m).map(|v| v as i64)
    }
    fn open_window(&self) { open_delay(); }
    fn open(&self, ino: Ino, flags: u32, cx: &Cx) -> R<(Fh, OpenFlags)> { self.open_gen(ino, flags, None, cx) }
    fn open_gen(&self, ino: Ino, flags: u32, gen: Option<u32>, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        let i = i32_of(ino)?;
        let fl = flags as u64;
        let port = self.port;
        // Only an open that can write is throttled (the old path's `open_w`): a reader, above all a no-sleep caller
        // such as request_firmware under a spin lock, must never run or wait out a checkpoint.
        let can_write = fl & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC) != 0;
        // Only a plain read-only open may take a slot from the magazine (lane f2fsmag, `f2fs.fastopen=3`).
        let mag = !can_write && fl & O_DIRECT == 0 && crate::mag_enabled();
        let r = if can_write { run_mutating(port, |ms| open_slot(ms, i, fl, gen, false)) } else { with_mount_ok(port, |ms| open_slot(ms, i, fl, gen, mag)) }
            .unwrap_or(Err(X_EIO))?;
        let sample = maps_of(self.port).peek(ino).map_or(0, |m| m.err.sample());
        self.note_since(r as u64, sample);
        let sb = maps_of(self.port).sb.sample();
        if sb != 0 { SB_SINCE.lock().insert((self.port, r as u64), sb); SB_SINCE_USED.store(true, atomic::Ordering::Release); }
        Ok((Fh(r as u64), OpenFlags(0)))
    }
    /// close(2): a writeback error nobody has seen on this open file is reported once.
    fn flush(&self, ino: Ino, fh: Fh) -> R<()> {
        let Some(m) = maps_of(self.port).peek(ino) else { return Ok(()) };
        self.since_used.store(true, core::sync::atomic::Ordering::Release);
        let mut g = self.since.lock();
        let since = g.entry(fh.0).or_insert(0);
        m.err.check(since)
    }
    fn release(&self, ino: Ino, fh: Fh) {
        if self.since_used.load(core::sync::atomic::Ordering::Acquire) { self.since.lock().remove(&fh.0); }
        if SB_SINCE_USED.load(atomic::Ordering::Acquire) { SB_SINCE.lock().remove(&(self.port, fh.0)); }
        // A mapping that never recorded an error is dropped with a release (an errored one is kept until the sweeper
        // sees it reported, with no opener and no dirty pages; or until the inode is freed).
        // `forget_if` checks under the map lock that no writeback holds the mapping, so no error is lost in between.
        maps_of(self.port).forget_if(ino, |m| m.err.raw() == 0);
        if let Some(ino) = crate::mag_release(self.port, fh.0 as usize) {
            crate::mag_closed(self.port, ino);
        } else if crate::fast_close(self.port, fh.0 as usize) {
        } else if sched::irqctx::can_sleep() {
            // The reclaim of an unlinked inode that cannot be read takes the close back with it: close the slot alone
            // then (`reap_orphans` keeps trying).
            if with_mount_ok(self.port, |ms| handle_close(ms, fh.0)).is_none() { close_slot_raw(self.port, fh.0); }
        } else {
            close_slot_raw(self.port, fh.0);
        }
    }
    /// fsync(2): the file's dirty pages (mapped ones too) through `AddressSpaceOps::writepages`, then
    /// the commit (`Commit`), then the errseq check of this open file (an error is reported once).
    fn fsync(&self, ino: Ino, fh: Fh, datasync: bool) -> R<()> {
        i32_of(ino)?;
        let aops = F2fsAs { port: self.port };
        let fm = fm_of(self.port, &aops, WritePolicy::Back);
        let mut since = self.since.lock().get(&fh.0).copied().unwrap_or(0);
        let r = fscore::filemap::fsync(&fm, ino, Some((&Commit { port: self.port }, fh)), &mut since, datasync);
        self.since_used.store(true, core::sync::atomic::Ordering::Release);
        self.since.lock().insert(fh.0, since);
        r
    }
    fn fallocate_fh(&self, _ino: Ino, fh: Fh, mode: u32, off: u64, len: u64, cx: &Cx) -> R<()> {
        self.wr(cx.pid, |ms| mret(&handle_fallocate(ms, fh.0, mode as u64, off, len)).map(|_| ()))
    }
    fn seek_data_hole(&self, ino: Ino, _fh: Fh, off: u64, whence: u32, _size: u64, _cx: &Cx) -> R<u64> {
        let i = i32_of(ino)?;
        self.rd(|ms| seek_data_hole(ms, i, off, whence as u64).map_err(|e| Errno((-e) as i32)))
    }
    fn read_file(&self, _ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, _cx: &Cx) -> R<usize> {
        let port = self.port;
        let slot = fh.0 as usize;
        let i = match slot_fast(port, slot) { Some(s) => s.ino.load(atomic::Ordering::Acquire), None => 0 };
        if i == 0 { return Err(X_EBADF); }
        let r = if by_slot(port, slot) { dio_read(port, slot, i, off, dst, len) } else {
            let r = pc_read(port, i, off, dst, len, PcMode::Read);
            if r > 0 { crate::fd_atime(port, slot, i); }
            r
        };
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) }
    }
    #[cfg(feature = "module")]
    fn read_file_odirect(&self, _ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, _cx: &Cx) -> R<usize> {
        let slot = fh.0 as usize;
        let i = slot_fast(self.port, slot).map_or(0, |s| s.ino.load(atomic::Ordering::Acquire));
        if i == 0 { return Err(X_EBADF); }
        let r = dio_read(self.port, slot, i, off, dst, len);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) }
    }
    #[cfg(feature = "module")]
    fn write_file_odirect(&self, _ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        let slot = fh.0 as usize;
        if slot_fast(self.port, slot).map_or(0, |s| s.ino.load(atomic::Ordering::Acquire)) == 0 { return Err(X_EBADF); }
        let (r, _) = dio_write(self.port, slot, src as u64, len, WritePos::At(off), cx.pid);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) }
    }
    fn read_user(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let i = i32_of(ino)?;
        let r = pc_read(self.port, i, off, dst, len, PcMode::Read);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) }
    }
    fn write_file(&self, _ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        let (r, _) = self.wr_at(fh, src, len, WritePos::At(off), cx.pid);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) }
    }
    fn write_append(&self, _ino: Ino, fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        let (r, end) = self.wr_at(fh, src, len, WritePos::Append, cx.pid);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok((r as usize, end.saturating_sub(r as u64))) }
    }
}

/// Does the open-file slot say O_DIRECT? The kernel tells a module with each request (`read_file_odirect`), and a slot of it does not
/// learn of a later F_SETFL.
#[inline(always)]
fn by_slot(port: u32, slot: usize) -> bool { !cfg!(feature = "module") && slot_is_dio(port, slot) }

fn write_slot(port: u32, fh: Fh, src: *const u8, len: usize, at: WritePos, pid: u32) -> (isize, u64) {
    let slot = fh.0 as usize;
    if slot_fast(port, slot).map_or(0, |s| s.ino.load(atomic::Ordering::Acquire)) == 0 { return (-9, 0); }
    if by_slot(port, slot) { dio_write(port, slot, src as u64, len, at, pid) }
    else { write_at(port, slot, src as u64, len, at, pid) }
}

impl F2fsFs {
    /// The target of link `ino`; with `gen`, ESTALE when the number is another file's by now.
    fn link_text(&self, ino: Ino, gen: Option<u32>, out: &mut Vec<u8>) -> R<()> {
        let i = i32_of(ino)?;
        let t = self.rd(|ms| {
            let a = nat_lookup(ms, i);
            if a == 0 { return Err(X_ESTALE); }
            let b = ms.cache.read(ms.dev, a as u64);
            let (mode, now) = (inode_mode(b), r32(b, 68));
            if ms.cache.read_failed { return Err(X_EIO); }
            if gen.is_some_and(|g| g != now) { return Err(X_ESTALE); }
            if mode & S_IFMT != S_IFLNK { return Err(X_EINVAL); }
            let t = read_link_target(ms, i);
            // The target is file data: a failed read stops nothing, but it is not an empty target either.
            if ms.cache.read_failed { return Err(X_EIO); }
            Ok(t)
        })?;
        out.extend_from_slice(&t);
        Ok(())
    }
    fn wr_at(&self, fh: Fh, src: *const u8, len: usize, at: WritePos, pid: u32) -> (isize, u64) {
        write_slot(self.port, fh, src, len, at, pid)
    }
}

/// remount(2) ro<->rw: `Serve`'s cached read-only state follows the volume's.
pub(crate) fn remounted(port: u32, ro: bool) {
    if let Some(sv) = kenv::serve::get(port) { sv.set_ro(ro); }
}

/// The volume is about to go read-only: from here on no page of it becomes dirty through a mapping. A write fault asks whether the
/// mount is read-only and marks the page dirty in one hold of its address space, so one that asked before this call has dirtied its
/// page once every address space was visited, and the write-back that follows finds it. No lock held.
pub(crate) fn stop_stores(port: u32) {
    remounted(port, true);
    fscore::filemap::PageStore::settle_faults(kenv::page_store());
}

/// An inode changed behind `Serve`'s back (atime on read): its cached attributes are dropped.
pub(crate) fn inode_changed(port: u32, ino: u32) {
    if let Some(sv) = kenv::serve::get(port) { sv.drop_inode(ino as u64); }
}

/// pwrite(2) of the `fscore::fast` path on a `Serve` descriptor: set-id bits dropped first, the
/// cached attributes (size, mtime) dropped after. -EBADF if the mount is not on `Serve`.
pub(crate) fn fast_pwrite(port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool, pid: u32) -> isize {
    let Some(sv) = kenv::serve::get(port) else { return -9 };
    let Some((ino, dir, fh, _, flags)) = sv.file_info(file_id) else { return -9 };
    if dir { return -21; }
    if flags & 3 == 0 { return -9; }
    let c = vfs_server::cred_of(pid);
    if len > 0 {
        let mut cx = Cx { pid, fsuid: c.euid, fsgid: c.egid, caps: c.caps, userns: c.view.ns as u32, ..Cx::default() };
        cx.set_groups(c.groups());
        if let Err(e) = sv.kill_priv_at_w(ino, &c, &cx, sched::monotonic_ns(), append || flags & 0o2000 != 0, pos) { return e.neg() as isize; }
    }
    let at = if append { WritePos::Append } else { WritePos::At(pos) };
    let (r, _) = write_slot(port, fh, src, len, at, pid);
    sv.drop_inode(ino);
    r
}

/// The commit half of fsync: what `FileOps::fsync` of `F2fsFs` runs after the filemap wrote the pages.
struct Commit { port: u32 }
impl fscore::FileOps for Commit {
    fn fsync(&self, _ino: Ino, fh: Fh, datasync: bool) -> R<()> {
        let kind = if datasync { FSYNC_KIND_DATA } else { FSYNC_KIND_FILE };
        mret(&fsync_port(self.port, sched::current_pid(), fh.0, kind)).map(|_| ())
    }
}

/// Per-mount error sequences (one `Mappings` per port, leaked: a mount's lifetime is the boot's).
static MAPS: Mutex<alloc::collections::BTreeMap<u32, &'static fscore::filemap::Mappings>> = Mutex::new(alloc::collections::BTreeMap::new());
// One-entry lock-free cache: the read hot path asks for the same mount over and over.
static LAST_PORT: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static LAST_MAP: atomic::AtomicPtr<fscore::filemap::Mappings> = atomic::AtomicPtr::new(core::ptr::null_mut());

/// Drop the mapping of a freed inode (its errseq dies with it, as Linux's with the inode).
pub(crate) fn forget_map(port: u32, ino: u32) {
    if LAST_PORT.load(atomic::Ordering::Acquire) == port && port != 0 {
        let p = LAST_MAP.load(atomic::Ordering::Acquire);
        if !p.is_null() && LAST_PORT.load(atomic::Ordering::Acquire) == port { unsafe { &*p }.forget(Ino(ino as u64)); return; }
    }
    let m = MAPS.lock().get(&port).copied();
    if let Some(m) = m { m.forget(Ino(ino as u64)); }
}

/// Periodic sweep (the `pc_sweep_orphans` cadence), one mount lock for the whole pass: forget the mappings whose error
/// (if any) was reported, that have no opener and no dirty pages; then enforce the cap on unreported errors by
/// dropping the lowest not-open inodes' (Linux loses them with the evicted inode; the sb errseq stays).
/// Unreported errors of open or recent files stay for the next fsync.
pub(crate) fn sweep_maps(port: u32) {
    let m = MAPS.lock().get(&port).copied();
    let Some(m) = m else { return };
    if m.len() == 0 { return; }
    let capped = crate::with_mount(port, |ms| {
        let mut pending = 0usize;
        for ino in m.inos() {
            if crate::ino_is_open(ms, ino as u32) { if m.peek(Ino(ino)).map_or(false, |x| x.err.pending()) { pending += 1; } continue; }
            let key = crate::page_cache_key(port, ino as u32);
            if key != 0 && mm::pagecache::dirty_in(key, key) != 0 { if m.peek(Ino(ino)).map_or(false, |x| x.err.pending()) { pending += 1; } continue; }
            if m.forget_if(Ino(ino), |x| !x.err.pending()) { continue; }
            if m.peek(Ino(ino)).map_or(false, |x| x.err.pending()) { pending += 1; }
        }
        let mut dropped = false;
        if pending > fscore::filemap::MAP_CAP {
            for ino in m.inos() {
                if pending <= fscore::filemap::MAP_CAP { break; }
                if crate::ino_is_open(ms, ino as u32) { continue; }
                if m.forget_if(Ino(ino), |x| x.err.pending()) { pending -= 1; dropped = true; }
            }
        }
        dropped
    }).unwrap_or(false);
    if capped { crate::dbg_str("[f2fs] errseq: mapping cap hit, oldest unreported error dropped\n"); }
}

fn maps_of(port: u32) -> &'static fscore::filemap::Mappings {
    if port != 0 && LAST_PORT.load(atomic::Ordering::Acquire) == port {
        let p = LAST_MAP.load(atomic::Ordering::Acquire);
        // Re-check the port: a writer zeroes it before swapping the map.
        if !p.is_null() && LAST_PORT.load(atomic::Ordering::Acquire) == port { return unsafe { &*p }; }
    }
    let mut g = MAPS.lock();
    if let Some(m) = g.get(&port) {
        // Publish map first, then port; a racing reader that sees the new port but the old map
        // re-checks nothing, so write port=0 first to invalidate.
        LAST_PORT.store(0, atomic::Ordering::Release);
        LAST_MAP.store(*m as *const _ as *mut _, atomic::Ordering::Release);
        LAST_PORT.store(port, atomic::Ordering::Release);
        return m;
    }
    #[cfg(not(feature = "module"))]
    let new = fscore::filemap::Mappings::counted();
    #[cfg(feature = "module")] // the kernel's counter is out of reach
    let new = fscore::filemap::Mappings::new();
    let m: &'static fscore::filemap::Mappings = alloc::boxed::Box::leak(alloc::boxed::Box::new(new));
    g.insert(port, m);
    m
}

fn fm_of<'a>(port: u32, aops: &'a F2fsAs, policy: WritePolicy) -> fscore::filemap::Fm<'a> {
    fscore::filemap::Fm {
        store: kenv::page_store(), aops, maps: maps_of(port),
        sb: kenv::fast::sb_bound(port).unwrap_or(fscore::SbId(u32::MAX)), policy,
    }
}

/// The filemap's view of the volume: fills read the blocks (holes and NEW_ADDR as zeros), write-back
/// goes through the ordinary locked write core.
pub(crate) struct F2fsAs { port: u32 }

impl fscore::AddressSpaceOps for F2fsAs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let i = i32_of(ino)?;
        let r = read_unlocked(self.port, buf.as_mut_ptr(), buf.len(), &|_| Ok((i, off)), None);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) }
    }
    fn write_through(&self, ino: Ino, off: u64, src: &[u8]) -> R<usize> {
        let i = i32_of(ino)?;
        run_mutating(self.port, |ms| {
            act_code(ms, VFS_WRITE);
            if ms.read_only { return Err(X_EROFS); }
            if crate::io_err(ms.dev) { return Err(X_EIO); } // fail-stop
            ms.req_ino = i;
            match write_file_data(ms, i, off, src.as_ptr(), src.len()) {
                (0, e) if e != 0 => Err(Errno(-e)),
                (n, _) => Ok(n),
            }
        }).unwrap_or(Err(X_EIO))
    }
    /// Dirty pages of mappings: each page is one locked write of its (size-clipped) bytes. A file freed
    /// meanwhile has nothing to write.
    fn writepages(&self, ino: Ino, pages: &[fscore::DirtyPage]) -> R<()> {
        let i = i32_of(ino)?;
        for p in pages {
            let start = p.pgoff * BLOCK_SIZE as u64;
            let key = page_cache_key(self.port, i);
            let phys = mm::virt_to_phys(p.frame_va);
            let mut len = p.len as usize;
            let r = run_mutating(self.port, |ms| {
                act_code(ms, VFS_WRITE);
                if nat_lookup(ms, i) == 0 { return len; }
                // A truncate (or a freed inode) that ran between the filemap's check and this lock dropped or
                // clipped the page: writing it now would re-extend the file. Both are decided under this lock.
                if !mm::pagecache::still_dirty(key, p.pgoff, phys) { return len; }
                match mm::pagecache::file_size(key) {
                    Some(sz) if sz > start => len = len.min((sz - start) as usize),
                    _ => return len,
                }
                // Fail-stop, or stored through a mapping after the volume went read-only: the bytes cannot be kept, so
                // the error is recorded (the next fsync reports it) instead of calling the page written.
                if ms.read_only || crate::io_err(ms.dev) { return usize::MAX; }
                if crate::durable::is_test_volume(ms.dev)
                    && (mm::failinj::fail(mm::failinj::F2FS_WBIO) || p.pgoff == 5 && mm::failinj::fail(mm::failinj::F2FS_WBPAGE)) { return usize::MAX; }
                ms.req_ino = i;
                write_file_data(ms, i, start, p.frame_va as *const u8, len).0
            });
            // The write-back changed size/blocks/mtime behind `Serve`'s cached attributes.
            inode_changed(self.port, i);
            if r == Some(usize::MAX) || r.is_none() { return Err(X_EIO); }
            if r != Some(len) { return Err(X_ENOSPC); }
        }
        Ok(())
    }
    /// The inode block's size, under the mount lock every size change runs under.
    fn cur_size(&self, ino: Ino) -> Option<R<u64>> {
        let i = match i32_of(ino) { Ok(i) => i, Err(e) => return Some(Err(e)) };
        Some(with_mount(self.port, |ms| {
            act_code(ms, VFS_READ);
            match nat_lookup(ms, i) { 0 => None, a => Some(inode_size(ms.cache.read(ms.dev, a as u64))) }
        }).flatten().ok_or(X_ESTALE))
    }
}

impl fscore::AddressSpaceOps for F2fsFs {
    #[cfg(not(feature = "module"))]
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { F2fsAs { port: self.port }.read_run(ino, off, buf) }
    /// The kernel calls this slot for a fault of a mapping (`Serve::read_at`), and a shared one maps the frames of the page
    /// cache: through the cache, as `fault_page` of the built-in version. The cache's own fills use `F2fsAs`.
    #[cfg(feature = "module")]
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let r = pc_read(self.port, i32_of(ino)?, off, buf.as_mut_ptr(), buf.len(), PcMode::Fault);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) }
    }
    fn write_through(&self, ino: Ino, off: u64, src: &[u8]) -> R<usize> { F2fsAs { port: self.port }.write_through(ino, off, src) }
    fn writepages(&self, ino: Ino, pages: &[fscore::DirtyPage]) -> R<()> { F2fsAs { port: self.port }.writepages(ino, pages) }
    fn cur_size(&self, ino: Ino) -> Option<R<u64>> { F2fsAs { port: self.port }.cur_size(ino) }
}

/// Read through the shared filemap (every mount is on `Serve`; -EBADF if it is not attached).
pub(crate) fn fm_read(port: u32, ino: u32, pos: u64, dst: *mut u8, len: usize, fault: bool) -> isize {
    if !kenv::serve::has(port) { return -9; }
    let key = page_cache_key(port, ino);
    let size = match mm::pagecache::file_size(key) {
        Some(s) => s,
        None => match pc_learn(port, ino, key) {
            Some((true, s)) => s,
            Some((false, _)) => return pc_uncached(port, ino, pos, dst, len),
            None => return -9,
        },
    };
    let aops = F2fsAs { port };
    let fm = fm_of(port, &aops, WritePolicy::Through);
    fscore::filemap::read_ex(&fm, Ino(ino as u64), size, pos, dst, len, fault)
}

/// msync(MS_SYNC) of one file's shared mappings: pages written through `writepages`, an error recorded
/// during this call returned. -EBADF if the mount is not on `Serve`.
pub(crate) fn fm_msync(port: u32, ino: u32) -> isize {
    if !kenv::serve::has(port) { return -9; }
    let aops = F2fsAs { port };
    let fm = fm_of(port, &aops, WritePolicy::Back);
    let mut since = maps_of(port).get(Ino(ino as u64)).err.sample();
    match fscore::filemap::msync(&fm, Ino(ino as u64), &mut since) { Ok(()) => 0, Err(e) => e.neg() as isize }
}

/// Write back every dirty page of the file with cache key `key` (mapped too) through `writepages`; true if none failed.
pub(crate) fn fm_writeback_key(port: u32, key: u64) -> bool {
    let aops = F2fsAs { port };
    let fm = fm_of(port, &aops, WritePolicy::Back);
    let p = fscore::filemap::writeback_pass(&fm, key, key, usize::MAX, true);
    p.failed == 0 && p.deferred == 0
}

/// Per open file (port, `Fh`): the superblock errseq sample (sample 0 = the absent entry).
static SB_SINCE: Mutex<alloc::collections::BTreeMap<(u32, u64), u32>> = Mutex::new(alloc::collections::BTreeMap::new());
static SB_SINCE_USED: atomic::AtomicBool = atomic::AtomicBool::new(false);

/// Background writeback of one mount (Linux's flusher): at most `max` pages, `mapped` also the pages a shared mapping
/// holds. A failed page is marked clean with the error recorded in the mapping and superblock errseqs.
/// Returns the pages written.
pub(crate) fn flush_bg(port: u32, mapped: bool, max: usize) -> usize {
    let Some((lo, hi)) = kenv::fast::key_range_of_port(port) else { return 0 };
    let aops = F2fsAs { port };
    let fm = fm_of(port, &aops, WritePolicy::Back);
    // One pass: what was dirty at entry, never a process that keeps dirtying a shared mapping.
    fscore::filemap::writeback_pass(&fm, lo, hi, max, mapped).written
}

/// Write back every dirty page of the mount (mapped ones too) through `writepages`. Takes `run_mutating`, so it must
/// never run with the volume locked (umount calls it before taking the lock). Err: the first error of a page that was dirty
/// at the call and could not be written (it is clean now and its data is lost, as on Linux; the file's and the volume's error
/// sequences have the error, too), EIO for pages that are still dirty. Ok says nothing about pages dirtied since: a caller that is
/// about to refuse writes asks [`has_dirty`].
pub(crate) fn flush_all(port: u32) -> R<()> {
    let p = write_out(port);
    match p.err { Some(e) => Err(e), None if p.deferred != 0 => Err(X_EIO), None => Ok(()) }
}

/// [`flush_all`], with what became of the pages.
pub(crate) fn write_out(port: u32) -> fscore::filemap::Pass {
    let Some((lo, hi)) = kenv::fast::key_range_of_port(port) else { return Default::default() };
    let aops = F2fsAs { port };
    fscore::filemap::writeback_all_pass(&fm_of(port, &aops, WritePolicy::Back), lo, hi, false, true)
}

/// The log line for pages that `p` could not write.
pub(crate) fn log_lost(what: &str, p: &fscore::filemap::Pass) {
    let Some(e) = p.err else { return };
    crate::dbg_str("[F2FS] "); crate::dbg_str(what); crate::dbg_str(": "); crate::dbg_dec(p.failed);
    crate::dbg_str(" pages could not be written, their data is lost: errno "); crate::dbg_dec(e.0 as usize);
    crate::dbg_str(", the first in inode "); crate::dbg_dec(p.ino as usize); crate::dbg_str("\n");
}

/// [`flush_all`] for a volume that goes away. False: pages are still dirty, the volume has to stay. Pages that could not be written
/// do not keep it, as on Linux: they are lost either way, and nobody may be left whose fsync could say so. The log does.
pub(crate) fn flush_to_unmount(port: u32) -> bool {
    let p = write_out(port);
    log_lost("umount", &p);
    p.deferred == 0
}

pub(crate) fn has_dirty(port: u32) -> bool {
    kenv::fast::key_range_of_port(port).map_or(false, |(lo, hi)| mm::pagecache::dirty_in(lo, hi) != 0)
}

/// sync(2) / syncfs(2) of one mount: every dirty page (mapped too) through `writepages`, the commit, then for syncfs
/// the superblock errseq of the open file `fh` (an error is reported once per open file). Err carries the errno; Ok
/// the commit's reply.
fn sync_volume(port: u32, pid: u32, kind: u64, fh: Option<u64>) -> R<Message> {
    // The commit runs either way (it must still save what it has); pages left behind are an error, never Ok.
    let data = flush_all(port);
    let rep = fsync_port(port, pid, 0, kind);
    let commit = mret(&rep).map(|_| ()).and(data);
    if kind != FSYNC_KIND_SYNCFS { commit?; return Ok(rep); }
    let mut since = fh.and_then(|h| SB_SINCE.lock().get(&(port, h)).copied()).unwrap_or(0);
    let r = maps_of(port).sb.check(&mut since);
    if let Some(h) = fh { SB_SINCE_USED.store(true, atomic::Ordering::Release); SB_SINCE.lock().insert((port, h), since); }
    commit.and(r)?;
    Ok(rep)
}

/// Build the `Serve` of a mount and register it for its port.
pub(crate) fn attach(room: kenv::serve::Room, port: u32, mount_point: &'static str, ro: bool) {
    let _ = maps_of(port); // created now: write-back, which may run without memory, only looks it up
    let s = kenv::serve::Serve::in_room(room, Arc::new(F2fsFs::new(port, ro)), mount_point);
    // Plain `Serve::handle` behind the port (`route` only special-cases fsync/setdirect): the VFS may open/close directly.
    s.set_direct(true);
    kenv::serve::register(port, s);
}

/// First half of the unmount's detach, run BEFORE F2FS_MOUNTS is taken: the mount leaves the fscore registry.
/// An open in flight (`with_direct_open` -> `Serve::open_direct` -> `FileOps::open` -> `with_mount`) waits for F2FS_MOUNTS.
/// It once held the registry's read lock meanwhile, and `unregister` (a writer) under F2FS_MOUNTS deadlocked against it. It
/// holds only an Arc now; the order stays, so that no new open finds the mount once its teardown starts.
pub(crate) fn unregister_early(port: u32) -> Option<kenv::serve::Handle> {
    let sv = kenv::serve::get(port)?;
    kenv::serve::unregister(port);
    Some(sv)
}

/// Second half, under F2FS_MOUNTS: `sv` is what `unregister_early` returned.
pub(crate) fn detach(port: u32, sv: Option<kenv::serve::Handle>) {
    if let Some(sv) = sv {
        sv.no_more_opens();
        sv.shutdown();
    }
    // The open files of the mount are gone: drop their syncfs samples (a reused (port, fh) must not inherit one).
    SB_SINCE.lock().retain(|k, _| k.0 != port);
    // The mount's error sequences go with it: a reused port must not inherit them. Invalidate the cache first.
    let mut g = MAPS.lock();
    if LAST_PORT.load(atomic::Ordering::Acquire) == port {
        LAST_PORT.store(0, atomic::Ordering::Release);
        LAST_MAP.store(core::ptr::null_mut(), atomic::Ordering::Release);
    }
    // The table itself stays (a reader may still hold the reference), what it held goes.
    if let Some(m) = g.remove(&port) { m.clear(); }
}

/// The open-file slot (`Fh`) behind a `Serve` descriptor id; the id itself when the mount is not on `Serve`.
pub(crate) fn xl(port: u32, id: u64) -> Option<u64> {
    match kenv::serve::get(port) {
        Some(sv) => sv.file_info(id).map(|f| f.2 .0),
        None => Some(id),
    }
}

/// Route one request through `Serve` when the mount is on it; None = the old path handles it.
pub(crate) fn route(msg: &Message, caller_pid: u32, port: u32) -> Option<Message> {
    let sv = kenv::serve::get(port)?;
    match msg.tag {
        // sync(2) / syncfs(2): writeback of the whole mount, the commit, and (syncfs) the per-mount errseq.
        VFS_FSYNC if arg(msg, 1) != FSYNC_KIND_FILE && arg(msg, 1) != FSYNC_KIND_DATA => {
            let fh = if arg(msg, 1) == FSYNC_KIND_SYNCFS { sv.file_info(arg(msg, 0)).map(|f| f.2 .0) } else { None };
            return Some(match sync_volume(port, caller_pid, arg(msg, 1), fh) {
                Ok(m) => m,
                Err(e) => err_reply(e.neg() as i32),
            });
        }
        VFS_SETDIRECT => {
            // The O_DIRECT latch lives in the open-file slot too (the data path reads it there).
            if let Some((_, _, fh, ..)) = sv.file_info(arg(msg, 0)) {
                if let Some(s) = slot_fast(port, fh.0 as usize) { s.dio.store(arg(msg, 1) != 0, atomic::Ordering::Relaxed); }
            }
        }
        _ => {}
    }
    Some(sv.handle(&vfs_server::FSCORE_HOST, msg, caller_pid))
}

/// The open of `i` with flags `fl` under the mount lock: slot allocation, log, fast slot.
/// `f2fs.opendelay_us=N` (test only, default off): every open parks N microseconds before it takes the mount, widening
/// the window between fscore's lookup and the locked open so a test can race an unlink + reuse into it.
fn open_delay() {
    static US: atomic::AtomicU32 = atomic::AtomicU32::new(u32::MAX);
    let mut us = US.load(atomic::Ordering::Relaxed);
    if us == u32::MAX {
        us = drivers::nvidia_probe::cmdline_opt("f2fs.opendelay_us").unwrap_or(0).min(10_000_000) as u32;
        US.store(us, atomic::Ordering::Relaxed);
    }
    if us != 0 { nap(us as u64 * 1000); }
}

/// `f2fs.pindelay_us=N` (test only, default off): the same for a change by path of anything but a directory.
fn pin_delay(fs: &F2fsFs, ino: Ino) {
    static US: atomic::AtomicU32 = atomic::AtomicU32::new(u32::MAX);
    let mut us = US.load(atomic::Ordering::Relaxed);
    if us == u32::MAX {
        us = drivers::nvidia_probe::cmdline_opt("f2fs.pindelay_us").unwrap_or(0).min(10_000_000) as u32;
        US.store(us, atomic::Ordering::Relaxed);
    }
    if us != 0 && fscore::InodeOps::getattr(fs, ino).is_ok_and(|a| !a.is_dir()) { nap(us as u64 * 1000); }
}

fn open_slot(ms: &mut MountState, i: u32, fl: u64, gen: Option<u32>, mag: bool) -> R<usize> {
    let writable = fl & (O_WRONLY | O_RDWR) != 0;
    let trunc = fl & O_TRUNC != 0;
    if ms.read_only && (writable || trunc) { return Err(X_EROFS); }
    if crate::io_err(ms.dev) && (writable || trunc) { return Err(X_EIO); } // fail-stop
    let a = nat_lookup(ms, i);
    if a == 0 { return Err(X_ESTALE); }
    // The generic layer resolved (ino, gen); the nid may since have been freed and reused by another file.
    if let Some(g) = gen { if !same_inode(ms, i, g) { return Err(X_ESTALE); } }
    let b = ms.cache.read(ms.dev, a as u64);
    if crate::inline_xattr_bad(b) { return Err(X_EUCLEAN); }
    let fmt = inode_mode(b) & S_IFMT;
    if fmt == S_IFREG {
        let f = iflags_of(ms, i);
        // Linux `f2fs_file_open` without the feature.
        if f & FS_COMPR_FL != 0 { return Err(X_EOPNOTSUPP); }
        if f & FS_IMMUTABLE_FL != 0 && (writable || trunc) { return Err(X_EPERM); }
        if f & FS_APPEND_FL != 0 && (trunc || (writable && fl & O_APPEND == 0)) { return Err(X_EPERM); }
        if (writable || trunc) && !lx_convert_inline(ms, i) { return Err(X_ENOSPC); }
    }
    if mag && fmt == S_IFREG {
        // The magazine's slot is already `in_use, parked` in `open_files`: only SLOT_FAST changes, and only when the
        // run is kept (`mag_post`), so a doomed round has nothing to undo.
        ms.mag_want = true; // topped up after the run is kept, when the magazine is short
        if let Some(s) = crate::mag_peek(ms) {
            if slot_fast_ensure(ms.port, s) {
                ms.mag_claim = crate::MagClaim { slot: s as u32 + 1, ino: i, dio: false, convert: false };
                return Ok(s);
            }
        }
    }
    let mut convert = false;
    let slot = match ms.open_files.iter().position(|f| !f.in_use) {
        Some(s) => s,
        None => {
            let n = ms.open_files.len();
            if n >= MAX_OPEN_FILES {
                // The table cannot grow: a parked slot of the magazine is an open slot nobody uses, so it is
                // converted instead of reporting ENFILE (taken out of the magazine when the run is kept).
                match crate::mag_peek(ms) {
                    Some(s) => { convert = true; s }
                    None => { report_open_files_full(); return Err(fscore::Errno(23)); }
                }
            } else {
                if !slot_fast_ensure(ms.port, n)
                    || ms.open_files.try_reserve_exact(OF_CHUNK).is_err()
                {
                    report_open_files_full();
                    return Err(fscore::Errno(23));
                }
                ms.open_files.resize(n + OF_CHUNK, OpenFile::empty());
                n
            }
        }
    };
    if !of_log(ms, slot) { return Err(X_EIO); }
    ms.open_files[slot] = OpenFile { inode: i, writable, in_use: true, parked: false };
    if convert {
        ms.mag_claim = crate::MagClaim { slot: slot as u32 + 1, ino: i, dio: fl & O_DIRECT != 0, convert: true };
    } else if !ms.cache.poisoned() {
        slot_opened(ms.port, slot, i, fl & O_DIRECT != 0);
    }
    Ok(slot)
}

