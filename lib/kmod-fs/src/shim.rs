//! Module side: turn a Rust file system (`fscore::FsType` + `Arc<dyn Fs>`) into the C-ABI tables.
//!
//! One static `KFsOps` serves every type: a superblock handle is a leaked `Box<Arc<dyn Fs>>`, so the
//! thunks are not generic. `export_type` builds the `KFsTypeOps` the module hands to
//! `kapi_fs_register` (`register` in the module-side wrapper `kmod_kapi`-free: it only needs the
//! `sys_fs` import).
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use fscore::*;

use crate::abi::*;

type Sb = Arc<dyn Fs>;

#[inline]
fn fs<'a>(sb: usize) -> &'a dyn Fs { unsafe { &**(sb as *const Sb) } }
#[inline]
fn bytes<'a>(p: *const u8, n: usize) -> &'a [u8] { if n == 0 || p.is_null() { &[] } else { unsafe { core::slice::from_raw_parts(p, n) } } }
#[inline]
fn rv<T>(r: R<T>, f: impl FnOnce(T)) -> i32 { match r { Ok(v) => { f(v); 0 } Err(e) => -e.0 } }

fn push_all(s: *const KSink, v: &[u8]) -> i32 {
    if v.is_empty() { return 0; }
    let s = unsafe { &*s };
    (s.push)(s.ctx, v.as_ptr(), v.len())
}

extern "C" fn t_kill_sb(sb: usize) { drop(unsafe { Box::from_raw(sb as *mut Sb) }); }
extern "C" fn t_info(sb: usize, out: *mut KFsInfo) {
    let i = fs(sb).info();
    let mut flags = 0;
    let f = fs(sb);
    if f.trait_mutations() { flags |= KFSI_TRAIT_MUT; }
    if f.atomic_trunc() { flags |= KFSI_ATOMIC_TRUNC; }
    if f.has_ioctl() { flags |= KFSI_HAS_IOCTL; }
    if f.has_gate() { flags |= KFSI_GATE; }
    if f.wants_page_mkwrite() { flags |= KFSI_MKWRITE; }
    if f.direct_open() { flags |= KFSI_DIRECT; }
    unsafe {
        *out = KFsInfo {
            magic: i.magic, features: i.features.0,
            wpolicy: match i.wpolicy { WritePolicy::Through => 0, WritePolicy::Back => 1, WritePolicy::Memory => 2 },
            blksize: i.blksize, max_file: i.max_file, time_gran_ns: i.time_gran_ns, name_max: i.name_max, flags, _rsvd: 0,
        };
    }
}
extern "C" fn t_root(sb: usize) -> u64 { fs(sb).root().0 }
extern "C" fn t_statfs(sb: usize, out: *mut StatFs) -> i32 { rv(fs(sb).statfs(), |v| unsafe { *out = v }) }
extern "C" fn t_sync_fs(sb: usize, wait: u32) -> i32 { rv(fs(sb).sync_fs(wait != 0), |_| ()) }
extern "C" fn t_reconfigure(sb: usize, c: *const KFsCtx) -> i32 {
    let ctx = ctx_from(unsafe { &*c }, "");
    rv(fs(sb).reconfigure(&ctx), |_| ())
}
extern "C" fn t_iget(sb: usize, ino: u64, gen: u32, out: *mut Attr) -> i32 { rv(fs(sb).iget(Ino(ino), Gen(gen)), |a| unsafe { *out = a }) }
extern "C" fn t_evict(sb: usize, ino: u64, n: u64) { fs(sb).evict(Ino(ino), n) }
extern "C" fn t_drop_caches(sb: usize, level: u32) { fs(sb).drop_caches(level) }
extern "C" fn t_drop_block_caches(sb: usize) { fs(sb).drop_block_caches() }
extern "C" fn t_lookup(sb: usize, dir: u64, name: *const u8, nlen: usize, cx: *const Cx, out: *mut Entry) -> i32 {
    rv(fs(sb).lookup(Ino(dir), bytes(name, nlen), unsafe { &*cx }), |e| unsafe { *out = e })
}
extern "C" fn t_getattr(sb: usize, ino: u64, out: *mut Attr) -> i32 { rv(fs(sb).getattr(Ino(ino)), |a| unsafe { *out = a }) }

struct DSink(*const KDirSink);
impl DirSink for DSink {
    fn push(&mut self, name: &[u8], ino: Ino, kind: DirKind, next: u64, plus: Option<Entry>) -> bool {
        let s = unsafe { &*self.0 };
        let p = match &plus { Some(e) => e as *const Entry, None => core::ptr::null() };
        (s.push)(s.ctx, name.as_ptr(), name.len(), ino.0, kind as u32, next, p) != 0
    }
}
extern "C" fn t_readdir(sb: usize, dir: u64, cookie: u64, plus: u32, sink: *const KDirSink) -> i32 {
    rv(fs(sb).readdir(Ino(dir), cookie, plus != 0, &mut DSink(sink)), |_| ())
}
extern "C" fn t_readlink(sb: usize, ino: u64, sink: *const KSink) -> i32 {
    let mut v = Vec::new();
    match fs(sb).readlink(Ino(ino), &mut v) { Ok(()) => push_all(sink, &v), Err(e) => -e.0 }
}
fn ns_of(n: u32) -> XattrNs { match n { 0 => XattrNs::User, 1 => XattrNs::Trusted, 2 => XattrNs::Security, _ => XattrNs::System } }
extern "C" fn t_xattr_get(sb: usize, ino: u64, ns: u32, name: *const u8, nlen: usize, sink: *const KSink) -> i64 {
    let mut v = Vec::new();
    match fs(sb).xattr_get(Ino(ino), ns_of(ns), bytes(name, nlen), &mut v) {
        Ok(n) => { let r = push_all(sink, &v); if r < 0 { r as i64 } else { n as i64 } }
        Err(e) => -(e.0 as i64),
    }
}
extern "C" fn t_xattr_list(sb: usize, ino: u64, sink: *const KSink) -> i32 {
    let mut v = Vec::new();
    match fs(sb).xattr_list(Ino(ino), &mut v) { Ok(()) => push_all(sink, &v), Err(e) => -e.0 }
}
extern "C" fn t_acl_codec(sb: usize) -> u32 { match fs(sb).acl_codec() { AclCodec::LinuxXattr => 0, AclCodec::F2fsCompact => 1, AclCodec::SgiAcl => 2 } }
extern "C" fn t_open(sb: usize, ino: u64, flags: u32, cx: *const Cx, fh: *mut u64, of: *mut u32) -> i32 {
    rv(fs(sb).open(Ino(ino), flags, unsafe { &*cx }), |(h, o)| unsafe { *fh = h.0; *of = o.0 })
}
extern "C" fn t_flush(sb: usize, ino: u64, fh: u64) -> i32 { rv(fs(sb).flush(Ino(ino), Fh(fh)), |_| ()) }
extern "C" fn t_release(sb: usize, ino: u64, fh: u64) { fs(sb).release(Ino(ino), Fh(fh)) }
extern "C" fn t_fsync(sb: usize, ino: u64, fh: u64, ds: u32) -> i32 { rv(fs(sb).fsync(Ino(ino), Fh(fh), ds != 0), |_| ()) }
extern "C" fn t_read_run(sb: usize, ino: u64, off: u64, buf: *mut u8, len: usize) -> i64 {
    let b = if len == 0 { &mut [][..] } else { unsafe { core::slice::from_raw_parts_mut(buf, len) } };
    match fs(sb).read_run(Ino(ino), off, b) { Ok(n) => n as i64, Err(e) => -(e.0 as i64) }
}

extern "C" fn t_shutdown(sb: usize) { fs(sb).shutdown() }
extern "C" fn t_setattr(sb: usize, ino: u64, sa: *const SetAttr, cx: *const Cx, out: *mut Attr) -> i32 {
    rv(fs(sb).setattr(Ino(ino), unsafe { &*sa }, unsafe { &*cx }), |a| unsafe { *out = a })
}
fn node_of<'a>(k: &'a KNewNode) -> Option<NewNode<'a>> {
    Some(match k.kind {
        KNN_REG => NewNode::Reg, KNN_DIR => NewNode::Dir, KNN_SYMLINK => NewNode::Symlink(bytes(k.target, k.tlen)),
        KNN_CHR => NewNode::Chr(k.rdev), KNN_BLK => NewNode::Blk(k.rdev), KNN_FIFO => NewNode::Fifo, KNN_SOCK => NewNode::Sock,
        KNN_WHITEOUT => NewNode::Whiteout, KNN_TMPFILE => NewNode::Tmpfile, _ => return None,
    })
}
extern "C" fn t_create(sb: usize, dir: u64, name: *const u8, nlen: usize, nn: *const KNewNode, mode: u32, cx: *const Cx, out: *mut Entry) -> i32 {
    let Some(n) = node_of(unsafe { &*nn }) else { return -22 };
    rv(fs(sb).create(Ino(dir), bytes(name, nlen), n, mode, unsafe { &*cx }), |e| unsafe { *out = e })
}
extern "C" fn t_link(sb: usize, ino: u64, dir: u64, name: *const u8, nlen: usize, cx: *const Cx, out: *mut Entry) -> i32 {
    rv(fs(sb).link(Ino(ino), Ino(dir), bytes(name, nlen), unsafe { &*cx }), |e| unsafe { *out = e })
}
extern "C" fn t_unlink(sb: usize, dir: u64, name: *const u8, nlen: usize, rmdir: u32, cx: *const Cx) -> i32 {
    rv(fs(sb).unlink(Ino(dir), bytes(name, nlen), rmdir != 0, unsafe { &*cx }), |_| ())
}
extern "C" fn t_rename(sb: usize, od: u64, on: *const u8, onl: usize, nd: u64, nn: *const u8, nnl: usize, flags: u32, cx: *const Cx) -> i32 {
    rv(fs(sb).rename(Ino(od), bytes(on, onl), Ino(nd), bytes(nn, nnl), RenameFlags(flags), unsafe { &*cx }), |_| ())
}
extern "C" fn t_xattr_set(sb: usize, ino: u64, ns: u32, name: *const u8, nlen: usize, v: *const u8, vlen: usize, flags: u32) -> i32 {
    rv(fs(sb).xattr_set(Ino(ino), ns_of(ns), bytes(name, nlen), bytes(v, vlen), flags), |_| ())
}
extern "C" fn t_xattr_change(sb: usize, ino: u64, ns: u32, name: *const u8, nlen: usize, v: *const u8, vlen: usize, flags: u32, seen: *const SetAttr) -> i32 {
    let v = if flags & KXA_REMOVE != 0 { None } else { Some(bytes(v, vlen)) };
    rv(fs(sb).xattr_change(Ino(ino), ns_of(ns), bytes(name, nlen), v, flags & !KXA_REMOVE, unsafe { &*seen }), |_| ())
}
extern "C" fn t_xattr_remove(sb: usize, ino: u64, ns: u32, name: *const u8, nlen: usize) -> i32 {
    rv(fs(sb).xattr_remove(Ino(ino), ns_of(ns), bytes(name, nlen)), |_| ())
}
extern "C" fn t_fallocate(sb: usize, ino: u64, mode: u32, off: u64, len: u64) -> i32 { rv(fs(sb).fallocate(Ino(ino), mode, off, len), |_| ()) }
extern "C" fn t_remote_access(sb: usize, ino: u64, mask: u32, cx: *const Cx) -> i32 { rv(fs(sb).remote_access(Ino(ino), mask, unsafe { &*cx }), |_| ()) }
extern "C" fn t_read_file(sb: usize, ino: u64, fh: u64, off: u64, dst: *mut u8, len: usize, cx: *const Cx) -> i64 {
    match fs(sb).read_file(Ino(ino), Fh(fh), off, dst, len, unsafe { &*cx }) { Ok(n) => n as i64, Err(e) => -(e.0 as i64) }
}
extern "C" fn t_flush_pages(sb: usize, ino: u64) { fs(sb).flush_pages(Ino(ino)) }
extern "C" fn t_late_sample(sb: usize, ino: u64) -> u32 { fs(sb).late_sample(Ino(ino)) }
extern "C" fn t_late_error(sb: usize, ino: u64, since: *mut u32) -> i32 { rv(fs(sb).late_error(Ino(ino), unsafe { &mut *since }), |_| ()) }
extern "C" fn t_map_direct(sb: usize, ino: u64) { fs(sb).map_direct(Ino(ino)) }
extern "C" fn t_umount_begin(sb: usize) { fs(sb).umount_begin() }
extern "C" fn t_stat_ino(sb: usize, ino: u64) -> u64 { fs(sb).stat_ino(Ino(ino)) }
extern "C" fn t_finish(sb: usize) -> i32 { rv(fs(sb).finish(), |_| ()) }
extern "C" fn t_pin_inode(sb: usize, ino: u64, gen: u32) -> i32 { match fs(sb).pin_inode(Ino(ino), Gen(gen)) { Ok(p) => p as i32, Err(e) => -e.0 } }
extern "C" fn t_backing_fd(sb: usize, fh: u64, pid: *mut u32, fd: *mut u64) -> i32 {
    match fs(sb).backing_fd(Fh(fh)) { Some((p, f)) => { unsafe { *pid = p; *fd = f as u64; } 1 } None => 0 }
}
extern "C" fn t_unpin_inode(sb: usize, ino: u64) { fs(sb).unpin_inode(Ino(ino)) }
extern "C" fn t_page_mkwrite(sb: usize, ino: u64, pgoff: u64) -> i32 { rv(fs(sb).page_mkwrite(Ino(ino), pgoff, &Cx::root()), |_| ()) }
extern "C" fn t_read_fault(sb: usize, ino: u64, fh: u64, off: u64, dst: *mut u8, len: usize, cx: *const Cx) -> i64 {
    match fs(sb).read_fault(Ino(ino), Fh(fh), off, dst, len, unsafe { &*cx }) { Ok(n) => n as i64, Err(e) => -(e.0 as i64) }
}
extern "C" fn t_write_file(sb: usize, ino: u64, fh: u64, off: u64, src: *const u8, len: usize, cx: *const Cx) -> i64 {
    match fs(sb).write_file(Ino(ino), Fh(fh), off, src, len, unsafe { &*cx }) { Ok(n) => n as i64, Err(e) => -(e.0 as i64) }
}
extern "C" fn t_read_file_odirect(sb: usize, ino: u64, fh: u64, off: u64, dst: *mut u8, len: usize, cx: *const Cx) -> i64 {
    match fs(sb).read_file_odirect(Ino(ino), Fh(fh), off, dst, len, unsafe { &*cx }) { Ok(n) => n as i64, Err(e) => -(e.0 as i64) }
}
extern "C" fn t_write_file_odirect(sb: usize, ino: u64, fh: u64, off: u64, src: *const u8, len: usize, cx: *const Cx) -> i64 {
    match fs(sb).write_file_odirect(Ino(ino), Fh(fh), off, src, len, unsafe { &*cx }) { Ok(n) => n as i64, Err(e) => -(e.0 as i64) }
}
extern "C" fn t_write_append(sb: usize, ino: u64, fh: u64, src: *const u8, len: usize, cx: *const Cx, off: *mut u64) -> i64 {
    match fs(sb).write_append(Ino(ino), Fh(fh), src, len, unsafe { &*cx }) { Ok((n, o)) => { unsafe { *off = o; } n as i64 } Err(e) => -(e.0 as i64) }
}

extern "C" fn t_create_open(sb: usize, dir: u64, name: *const u8, nlen: usize, mode: u32, flags: u32, cx: *const Cx, out: *mut Entry, ret: *mut KCreateOpen) -> i32 {
    rv(fs(sb).create_open(Ino(dir), bytes(name, nlen), mode, flags, unsafe { &*cx }), |(en, o)| unsafe {
        *out = en;
        *ret = match o { Some((h, f)) => KCreateOpen { fh: h.0, open_flags: f.0, has_open: 1 }, None => KCreateOpen::default() };
    })
}
extern "C" fn t_setattr_fh(sb: usize, ino: u64, fh: u64, sa: *const SetAttr, cx: *const Cx, out: *mut Attr) -> i32 {
    rv(fs(sb).setattr_fh(Ino(ino), Fh(fh), unsafe { &*sa }, unsafe { &*cx }), |a| unsafe { *out = a })
}
extern "C" fn t_getattr_fh(sb: usize, ino: u64, fh: u64, out: *mut Attr, ttl: *mut u64) -> i32 {
    rv(fs(sb).getattr_fh(Ino(ino), Fh(fh)), |(a, t)| unsafe { *out = a; *ttl = t })
}
extern "C" fn t_copy_file_range(sb: usize, s: u64, sfh: u64, so: u64, d: u64, dfh: u64, doff: u64, len: u64, cx: *const Cx) -> i64 {
    match fs(sb).copy_file_range(Ino(s), Fh(sfh), so, Ino(d), Fh(dfh), doff, len, unsafe { &*cx }) { Ok(n) => n as i64, Err(e) => -(e.0 as i64) }
}
extern "C" fn t_map_target(sb: usize, ino: u64, fh: u64, shared: u32, out: *mut KRealTarget) -> i32 {
    match fs(sb).map_target(Ino(ino), Fh(fh), shared != 0) {
        Ok(Some(stack::RealTarget::Ino { port, sb, ino })) => {
            // Size handshake: write only the caller's declared size.
            let n = unsafe { (*out).size } as usize;
            let n = if n == 0 { core::mem::size_of::<KRealTarget>() } else { n.min(core::mem::size_of::<KRealTarget>()) };
            let full = KRealTarget { size: n as u32, kind: KRT_INO, port, sb: sb.0, ino };
            unsafe { core::ptr::copy_nonoverlapping(&full as *const _ as *const u8, out as *mut u8, n); }
            0
        }
        Ok(None) => 1,
        Err(e) => -e.0,
    }
}
extern "C" fn t_poll_seq(sb: usize) -> u64 { fs(sb).poll_seq() }
extern "C" fn t_poll(sb: usize, ino: u64, fh: u64, ev: u32) -> i64 { match fs(sb).poll(Ino(ino), Fh(fh), ev) { Ok(m) => m as i64, Err(e) => -(e.0 as i64) } }
extern "C" fn t_ioctl(sb: usize, ino: u64, fh: u64, cmd: u32, a: *mut KIoctlArg) -> i64 {
    let k = unsafe { &mut *a };
    let mut arg = IoctlArg { data: bytes(k.data, k.len).to_vec(), user: k.user, pid: k.pid };
    let r = fs(sb).ioctl(Ino(ino), Fh(fh), cmd, &mut arg);
    let n = arg.data.len().min(k.cap);
    if n != 0 { unsafe { core::ptr::copy_nonoverlapping(arg.data.as_ptr(), k.data, n); } }
    k.len = n;
    match r { Ok(v) => v, Err(e) => -(e.0 as i64) }
}
extern "C" fn t_seek_data_hole(sb: usize, ino: u64, fh: u64, off: u64, whence: u32, size: u64, cx: *const Cx, out: *mut u64) -> i32 {
    rv(fs(sb).seek_data_hole(Ino(ino), Fh(fh), off, whence, size, unsafe { &*cx }), |v| unsafe { *out = v })
}
extern "C" fn t_read_direct(sb: usize, ino: u64, fh: u64, off: u64, dst: *mut u8, len: usize) -> i64 {
    let b = if len == 0 { &mut [][..] } else { unsafe { core::slice::from_raw_parts_mut(dst, len) } };
    match fs(sb).read_direct(Ino(ino), Fh(fh), off, b) { Ok(n) => n as i64, Err(e) => -(e.0 as i64) }
}
extern "C" fn t_write_direct(sb: usize, ino: u64, fh: u64, off: u64, src: *const u8, len: usize) -> i64 {
    match fs(sb).write_direct(Ino(ino), Fh(fh), off, bytes(src, len)) { Ok(n) => n as i64, Err(e) => -(e.0 as i64) }
}
extern "C" fn t_writepages(sb: usize, ino: u64, p: *const KDirtyPage, n: usize) -> i32 {
    // SAFETY: one layout (asserted beside `KDirtyPage`).
    let v: &[DirtyPage] = if n == 0 { &[] } else { unsafe { core::slice::from_raw_parts(p as *const DirtyPage, n) } };
    rv(fs(sb).writepages(Ino(ino), v), |_| ())
}
extern "C" fn t_getattr_ttl(sb: usize, ino: u64, a: *mut Attr, ttl: *mut u64) -> i32 {
    rv(fs(sb).getattr_ttl(Ino(ino)), |(x, t)| unsafe { *a = x; *ttl = t })
}
extern "C" fn t_lookup2(sb: usize, dir: u64, name: *const u8, nlen: usize, cx: *const Cx, out: *mut Entry, neg: *mut KNegTtl) -> i32 {
    match fs(sb).lookup2(Ino(dir), bytes(name, nlen), unsafe { &*cx }) {
        Ok(Lookup::Pos(e)) => { unsafe { *out = e; } 0 }
        Ok(Lookup::Neg(t)) => { unsafe { *neg = KNegTtl { ttl_ns: t.unwrap_or(0), has_ttl: t.is_some() as u32, _pad: 0 }; } 1 }
        Err(e) => -e.0,
    }
}

// ---- ABI v6 ----
/// Write `pa` into the caller's `KPostAttrs`: only `min(caller size, ours)` bytes, `valid` only for the parts that fit.
fn write_post(out: *mut KPostAttrs, pa: &PostAttrs) {
    if out.is_null() { return; }
    let full = core::mem::size_of::<KPostAttrs>();
    let req = unsafe { (*out).size } as usize;
    let n = if req == 0 { full } else { req.min(full) };
    let asz = core::mem::size_of::<Attr>();
    let mut k = KPostAttrs { size: n as u32, valid: 0, victim_ino: 0, dir: Attr::default(), dir2: Attr::default(), victim: Attr::default() };
    if let Some(a) = pa.dir { if n >= core::mem::offset_of!(KPostAttrs, dir) + asz { k.dir = a; k.valid |= KPA_DIR; } }
    if let Some(a) = pa.dir2 { if n >= core::mem::offset_of!(KPostAttrs, dir2) + asz { k.dir2 = a; k.valid |= KPA_DIR2; } }
    if let Some((i, a)) = pa.victim {
        if n >= core::mem::offset_of!(KPostAttrs, victim) + asz { k.victim = a; k.victim_ino = i; k.valid |= KPA_VICTIM; }
    }
    unsafe { core::ptr::copy_nonoverlapping(&k as *const _ as *const u8, out as *mut u8, n); }
}
extern "C" fn t_create_x(sb: usize, dir: u64, name: *const u8, nlen: usize, nn: *const KNewNode, mode: u32, cx: *const Cx, out: *mut Entry, post: *mut KPostAttrs) -> i32 {
    let Some(n) = node_of(unsafe { &*nn }) else { return -22 };
    rv(fs(sb).create_x(Ino(dir), bytes(name, nlen), n, mode, unsafe { &*cx }), |(e, pa)| { unsafe { *out = e; } write_post(post, &pa); })
}
extern "C" fn t_create_open_x(sb: usize, dir: u64, name: *const u8, nlen: usize, mode: u32, flags: u32, cx: *const Cx, out: *mut Entry, ret: *mut KCreateOpen, post: *mut KPostAttrs) -> i32 {
    rv(fs(sb).create_open_x(Ino(dir), bytes(name, nlen), mode, flags, unsafe { &*cx }), |(en, o, pa)| {
        unsafe {
            *out = en;
            *ret = match o { Some((h, f)) => KCreateOpen { fh: h.0, open_flags: f.0, has_open: 1 }, None => KCreateOpen::default() };
        }
        write_post(post, &pa);
    })
}
extern "C" fn t_link_x(sb: usize, ino: u64, dir: u64, name: *const u8, nlen: usize, cx: *const Cx, out: *mut Entry, post: *mut KPostAttrs) -> i32 {
    rv(fs(sb).link_x(Ino(ino), Ino(dir), bytes(name, nlen), unsafe { &*cx }), |(e, pa)| { unsafe { *out = e; } write_post(post, &pa); })
}
extern "C" fn t_unlink_x(sb: usize, dir: u64, name: *const u8, nlen: usize, rmdir: u32, cx: *const Cx, post: *mut KPostAttrs) -> i32 {
    rv(fs(sb).unlink_x(Ino(dir), bytes(name, nlen), rmdir != 0, unsafe { &*cx }), |pa| write_post(post, &pa))
}
extern "C" fn t_rename_x(sb: usize, od: u64, on: *const u8, onl: usize, nd: u64, nn: *const u8, nnl: usize, flags: u32, cx: *const Cx, post: *mut KPostAttrs) -> i32 {
    rv(fs(sb).rename_x(Ino(od), bytes(on, onl), Ino(nd), bytes(nn, nnl), RenameFlags(flags), unsafe { &*cx }), |pa| write_post(post, &pa))
}
extern "C" fn t_fallocate_fh(sb: usize, ino: u64, fh: u64, mode: u32, off: u64, len: u64, cx: *const Cx) -> i32 {
    rv(fs(sb).fallocate_fh(Ino(ino), Fh(fh), mode, off, len, unsafe { &*cx }), |_| ())
}
extern "C" fn t_invalidate(sb: usize, ino: u64, off: u64, len: u64) { fs(sb).invalidate(Ino(ino), off, len) }
extern "C" fn t_getattr_acl(sb: usize, ino: u64, a: *mut Attr, ttl: *mut u64, sink: *const KSink) -> i32 {
    match fs(sb).getattr_acl(Ino(ino)) {
        None => 1,
        Some(Err(e)) => -e.0,
        Some(Ok((x, t, acl))) => {
            unsafe { *a = x; *ttl = t; }
            match acl { None => 0, Some(v) => { let r = push_all(sink, &v); if r < 0 { r } else { 2 } } }
        }
    }
}
extern "C" fn t_gate(sb: usize, ino: u64, kind: u32, flags: u32, cx: *const Cx) -> i32 {
    let acc = match kind { KACC_OPEN => Access::Open(flags), KACC_SEARCH => Access::Search, KACC_READLINK => Access::Readlink, KACC_FOLLOW => Access::Follow, _ => return -22 };
    rv(fs(sb).gate(Ino(ino), acc, unsafe { &*cx }), |_| ())
}
extern "C" fn t_drop_block_caches_counted(sb: usize, dropped: *mut u64, kept: *mut u64) {
    let (d, k) = fs(sb).drop_block_caches_counted();
    unsafe { *dropped = d as u64; *kept = k as u64; }
}
extern "C" fn t_writeback(sb: usize, _nr: u64, _reason: u32) -> i64 { match fs(sb).sync_fs(false) { Ok(()) => 0, Err(e) => -(e.0 as i64) } }

extern "C" fn t_serve_bound(sb: usize) { fs(sb).bind_kernel_serve(sb) }

/// The ops table of every module superblock.
pub static OPS: KFsOps = KFsOps {
    kill_sb: Some(t_kill_sb), info: Some(t_info), root: Some(t_root), statfs: Some(t_statfs), sync_fs: Some(t_sync_fs),
    reconfigure: Some(t_reconfigure), iget: Some(t_iget), evict: Some(t_evict), drop_caches: Some(t_drop_caches),
    drop_block_caches: Some(t_drop_block_caches), lookup: Some(t_lookup), getattr: Some(t_getattr),
    readdir: Some(t_readdir), readlink: Some(t_readlink), xattr_get: Some(t_xattr_get), xattr_list: Some(t_xattr_list),
    acl_codec: Some(t_acl_codec), open: Some(t_open), flush: Some(t_flush), release: Some(t_release),
    fsync: Some(t_fsync), read_run: Some(t_read_run),
    shutdown: Some(t_shutdown), setattr: Some(t_setattr), create: Some(t_create), link: Some(t_link), unlink: Some(t_unlink),
    rename: Some(t_rename), xattr_set: Some(t_xattr_set), xattr_remove: Some(t_xattr_remove), fallocate: Some(t_fallocate),
    remote_access: Some(t_remote_access), read_file: Some(t_read_file), write_file: Some(t_write_file), write_append: Some(t_write_append),
    create_open: Some(t_create_open), poll: Some(t_poll), ioctl: Some(t_ioctl), seek_data_hole: Some(t_seek_data_hole),
    read_direct: Some(t_read_direct), write_direct: Some(t_write_direct), writepages: Some(t_writepages),
    getattr_ttl: Some(t_getattr_ttl), lookup2: Some(t_lookup2), serve_bound: Some(t_serve_bound),
    setattr_fh: Some(t_setattr_fh), getattr_fh: Some(t_getattr_fh), copy_file_range: Some(t_copy_file_range), poll_seq: Some(t_poll_seq),
    map_target: Some(t_map_target), read_fault: Some(t_read_fault),
    create_x: Some(t_create_x), create_open_x: Some(t_create_open_x), link_x: Some(t_link_x), unlink_x: Some(t_unlink_x),
    rename_x: Some(t_rename_x), fallocate_fh: Some(t_fallocate_fh), invalidate: Some(t_invalidate), getattr_acl: Some(t_getattr_acl),
    gate: Some(t_gate), drop_block_caches_counted: Some(t_drop_block_caches_counted), writeback: Some(t_writeback),
    flush_pages: Some(t_flush_pages), finish: Some(t_finish), page_mkwrite: Some(t_page_mkwrite), umount_begin: Some(t_umount_begin), stat_ino: Some(t_stat_ino),
    pin_inode: Some(t_pin_inode), unpin_inode: Some(t_unpin_inode),
    xattr_change: Some(t_xattr_change), map_direct: Some(t_map_direct), late_sample: Some(t_late_sample), late_error: Some(t_late_error),
    backing_fd: Some(t_backing_fd),
    read_file_odirect: Some(t_read_file_odirect), write_file_odirect: Some(t_write_file_odirect),
    ..KFsOps::EMPTY
};

/// Rebuild an `FsContext` from the kernel's flat view.
pub fn ctx_from(c: &KFsCtx, fstype: &str) -> FsContext {
    let mut x = FsContext::default();
    x.fstype = String::from(fstype);
    x.rdonly = c.rdonly != 0;
    x.ro_req = match c.ro_req { 1 => Some(true), 0 => Some(false), _ => None };
    x.dev = if c.dev >= 0 { Some(c.dev as usize) } else { None };
    if !c.source.is_null() { x.source = Some(String::from_utf8_lossy(bytes(c.source, c.source_len)).into_owned()); }
    if !c.params.is_null() {
        for kv in unsafe { core::slice::from_raw_parts(c.params, c.nparams) } {
            let k = String::from_utf8_lossy(bytes(kv.key, kv.klen)).into_owned();
            let v = if kv.has_val != 0 { Some(String::from_utf8_lossy(bytes(kv.val, kv.vlen)).into_owned()) } else { None };
            x.params.push((k, v));
        }
    }
    x
}

extern "C" fn t_get_tree(tctx: usize, c: *const KFsCtx, out: *mut KSb) -> i64 {
    let ty: &'static dyn FsType = unsafe { *(tctx as *const &'static dyn FsType) };
    let ctx = ctx_from(unsafe { &*c }, ty.name());
    match ty.get_tree(&ctx) {
        Ok(f) => {
            let sb = Box::into_raw(Box::new(f)) as usize;
            unsafe { *out = KSb { ops: &OPS, sb }; }
            0
        }
        Err(e) => -(e.0 as i64),
    }
}

/// A registered type: the handle `kapi_fs_unregister` takes, and the `tctx` allocation to free after it.
pub struct Registration { pub handle: i64, tctx: *mut &'static dyn FsType }
unsafe impl Send for Registration {}
unsafe impl Sync for Registration {}

/// The `KFsTypeOps` for `ty` (params copied into `params_out`, which must outlive the register call).
pub fn export_type(ty: &'static dyn FsType, params_out: &mut Vec<KFsParam>) -> KFsTypeOps {
    params_out.clear();
    for p in ty.params() {
        let mut n = [0u8; 24];
        let b = p.name.as_bytes();
        let l = b.len().min(23);
        n[..l].copy_from_slice(&b[..l]);
        let kind = match p.kind {
            FsParamKind::Flag => KFSP_FLAG, FsParamKind::U64 => KFSP_U64, FsParamKind::Size => KFSP_SIZE,
            FsParamKind::Mode => KFSP_MODE, FsParamKind::Uid => KFSP_UID, FsParamKind::Gid => KFSP_GID,
            FsParamKind::Path => KFSP_PATH, FsParamKind::Fd => KFSP_FD, FsParamKind::Str | FsParamKind::Enum(_) => KFSP_STR,
        };
        params_out.push(KFsParam { name: n, kind, _pad: 0 });
    }
    let mut name = [0u8; 16];
    let nb = ty.name().as_bytes();
    let l = nb.len().min(15);
    name[..l].copy_from_slice(&nb[..l]);
    KFsTypeOps {
        size: core::mem::size_of::<KFsTypeOps>() as u32,
        flags: ty.flags().0,
        name,
        params: params_out.as_ptr(),
        nparams: params_out.len(),
        get_tree: t_get_tree,
        abi: KFS_ABI,
        _pad: 0,
    }
}

/// Register `ty` with the kernel (module init). `owner` is `kmod_rt::owner()`.
pub fn register(owner: kmod_abi::KmodId, ty: &'static dyn FsType) -> Result<Registration, i32> {
    let mut params = Vec::new();
    let ops = export_type(ty, &mut params);
    let tctx = Box::into_raw(Box::new(ty));
    let h = unsafe { sys_fs::kapi_fs_register(owner, &ops, tctx as usize) };
    if h <= 0 {
        drop(unsafe { Box::from_raw(tctx) });
        return Err(if h == 0 { -22 } else { h as i32 });
    }
    Ok(Registration { handle: h, tctx })
}

/// Unregister (module exit). Err(-16) while a superblock of the type is live.
pub fn unregister(r: Registration) -> Result<(), (i32, Registration)> {
    match unsafe { sys_fs::kapi_fs_unregister(r.handle) } {
        0 | -2 => { drop(unsafe { Box::from_raw(r.tctx) }); Ok(()) }
        e => Err((e, r)),
    }
}
