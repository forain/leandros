//! Kernel side: `ModFs`, an `fscore::Fs` rebuilt from a module's `KFsOps` table.
//!
//! The table is copied into kernel memory (only the `size` bytes the module's layout has, the rest
//! is empty). Calls do not take the module gate: the superblock is counted against its module
//! (`pin`, dropped after `kill_sb`), so the module cannot unload while this object lives.
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use fscore::*;

use crate::abi::*;

/// Superblock handle -> the kernel's `Serve` of the mount (a `fscore::serve::Serve` behind `Any`):
/// what the `kapi_serve_*` callbacks of a module resolve.
static BOUND: spin::Mutex<Vec<(usize, alloc::sync::Weak<dyn Any + Send + Sync>, bool)>> = spin::Mutex::new(Vec::new());

/// The live mount's `Serve` for module superblock `sb` (downcast it to `fscore::serve::Serve`).
pub fn bound_serve(sb: usize) -> Option<Arc<dyn Any + Send + Sync>> {
    BOUND.lock().iter().find(|b| b.0 == sb).and_then(|b| b.1.upgrade())
}

/// Drop the gate bits an `Entry` a module hands the kernel (`kapi_serve_seed`/`iview`) carries unless the module declared
/// `KFSI_GATE` (same rule as everything else it returns).
pub fn scrub_entry(sb: usize, e: &mut Entry) {
    if !gate_declared(sb) { e.attr.attributes &= !(ATTR_GATED | ATTR_GATE_WR); }
}
/// Whether the module bound to `sb` declared `KFSI_GATE` (one BOUND lock; batches read it once).
pub fn gate_declared(sb: usize) -> bool { BOUND.lock().iter().find(|b| b.0 == sb).map_or(false, |b| b.2) }
/// A `kapi_serve_seed_fill_v` batch is well formed: every entry has the right size word and no null `ent`/`name`.
/// Checked for ALL entries before the first one is seeded (a bad entry mid-batch seeds nothing).
pub fn seed_batch_valid(list: &[crate::abi::KSeedEnt]) -> bool {
    let want = core::mem::size_of::<crate::abi::KSeedEnt>();
    list.iter().all(|k| k.size as usize == want && !k.ent.is_null() && !(k.name.is_null() && k.nlen != 0))
}
/// `scrub_entry` with the gate flag already read.
pub fn scrub_entry_with(gate: bool, e: &mut Entry) {
    if !gate { e.attr.attributes &= !(ATTR_GATED | ATTR_GATE_WR); }
}

/// Task identity for the per-task callback depth (the kernel registers `sched::current_pid`; unset, every caller is task 0).
static TASK_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Called (never sleeping) when a `kill_sb` was deferred, so the kernel can reap it promptly from a worker.
static DEFER_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub fn set_task_hook(f: fn() -> usize) { TASK_HOOK.store(f as usize, core::sync::atomic::Ordering::Release); }
pub fn set_defer_hook(f: fn()) { DEFER_HOOK.store(f as usize, core::sync::atomic::Ordering::Release); }
fn task_id() -> usize {
    let h = TASK_HOOK.load(core::sync::atomic::Ordering::Acquire);
    if h == 0 { 0 } else { (unsafe { core::mem::transmute::<usize, fn() -> usize>(h) })() }
}

/// Tasks currently inside a module-initiated `kapi_serve_*` call, with their nesting depth (rule U7).
static IN_CALLBACK: spin::Mutex<Vec<(usize, u32)>> = spin::Mutex::new(Vec::new());

/// Raised for the duration of a module-initiated callback on this task; while it lives, `ModFs::drop` defers `kill_sb`.
pub struct CallbackGuard(usize);
/// Mark this task as inside a module's own call into the kernel.
pub fn enter_callback() -> CallbackGuard {
    let t = task_id();
    let mut g = IN_CALLBACK.lock();
    match g.iter_mut().find(|e| e.0 == t) { Some(e) => e.1 += 1, None => g.push((t, 1)) }
    CallbackGuard(t)
}
impl Drop for CallbackGuard {
    fn drop(&mut self) {
        let mut g = IN_CALLBACK.lock();
        if let Some(i) = g.iter().position(|e| e.0 == self.0) {
            if g[i].1 <= 1 { g.swap_remove(i); } else { g[i].1 -= 1; }
        }
    }
}
/// This task is inside a module-initiated callback.
pub fn in_callback() -> bool { let t = task_id(); IN_CALLBACK.lock().iter().any(|e| e.0 == t) }

/// A `kill_sb` that a module-initiated callback could not run on its own stack (the mount went away while the module's
/// `kapi_serve_*` call used it): the module would keep using freed superblock state. Run by `reap_deferred`.
struct Deferred { kill: Option<extern "C" fn(usize)>, sb: usize, pin: Option<Box<dyn Any + Send + Sync>> }
impl Drop for Deferred {
    fn drop(&mut self) {
        if let Some(f) = self.kill { f(self.sb); }
        drop(self.pin.take());
    }
}
static DEFERRED: spin::Mutex<Vec<Deferred>> = spin::Mutex::new(Vec::new());

/// Number of deferred `kill_sb` calls waiting for `reap_deferred`.
pub fn deferred_pending() -> usize { DEFERRED.lock().len() }

/// Run the deferred `kill_sb` calls. Kernel-side callers only (end of umount, the reaper worker, mount, unload check);
/// does nothing inside a module-initiated callback.
pub fn reap_deferred() {
    if in_callback() { return; }
    let v = core::mem::take(&mut *DEFERRED.lock());
    drop(v);
}

pub struct ModFs {
    ops: KFsOps,
    sb: usize,
    info: FsInfo,
    flags: u32,
    /// The table has a `gate` slot: only then may an `Attr` carry `ATTR_GATED`.
    has_gate: bool,
    /// The module set `KFSI_MKWRITE` and has a `page_mkwrite` slot.
    has_mkwrite: bool,
    /// Dropped after `kill_sb` returned: the kernel's count of live superblocks of the module.
    _pin: Option<Box<dyn Any + Send + Sync>>,
}
unsafe impl Send for ModFs {}
unsafe impl Sync for ModFs {}

/// Copy a module's table into `KFsOps` (slots past its `size` stay empty).
pub fn copy_ops(p: *const KFsOps) -> KFsOps {
    let mut o = KFsOps::EMPTY;
    let n = (unsafe { (*p).size } as usize).min(core::mem::size_of::<KFsOps>());
    unsafe { core::ptr::copy_nonoverlapping(p as *const u8, &mut o as *mut KFsOps as *mut u8, n); }
    o.size = n as u32;
    o
}

impl ModFs {
    /// Wrap the superblock `ksb` a type's `get_tree` produced. `name` is the type's kernel-owned name.
    /// On failure the superblock is released (`kill_sb`) and the pin is dropped.
    pub fn new(name: &'static str, ksb: KSb, pin: Option<Box<dyn Any + Send + Sync>>) -> Result<ModFs, Errno> {
        if ksb.ops.is_null() { return Err(EIO); }
        let ops = copy_ops(ksb.ops);
        let mut fs = ModFs {
            has_gate: false, has_mkwrite: false, ops, sb: ksb.sb, flags: 0, _pin: pin,
            info: FsInfo { magic: 0, name, features: FsFeatures(0), wpolicy: WritePolicy::Through, blksize: 4096, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: 255 },
        };
        // Dropping `fs` on the early return calls kill_sb.
        let Some(f) = fs.ops.info else { return Err(EIO) };
        let mut k = KFsInfo::default();
        f(fs.sb, &mut k);
        fs.flags = k.flags;
        fs.has_gate = fs.ops.gate.is_some() && k.flags & KFSI_GATE != 0;
        fs.has_mkwrite = fs.ops.page_mkwrite.is_some() && k.flags & KFSI_MKWRITE != 0;
        fs.info = FsInfo {
            magic: k.magic, name, features: FsFeatures(k.features),
            wpolicy: match k.wpolicy { 1 => WritePolicy::Back, 2 => WritePolicy::Memory, _ => WritePolicy::Through },
            blksize: k.blksize, max_file: k.max_file, time_gran_ns: k.time_gran_ns, name_max: k.name_max,
        };
        Ok(fs)
    }

    /// `KFSI_DIRECT`: the generic serve mount may use the direct open/stat/close path.
    pub fn direct(&self) -> bool { self.flags & KFSI_DIRECT != 0 }
    /// `KFSI_FLUSH_BACK`: the generic flusher writes this mount back.
    pub fn flush_back(&self) -> bool { self.flags & KFSI_FLUSH_BACK != 0 }
    /// The `writeback` slot (None: use `sync_fs(false)`).
    pub fn writeback(&self, nr: u64, reason: u32) -> R<i64> {
        match self.ops.writeback { None => self.sync_fs(false).map(|_| 0), Some(f) => match f(self.sb, nr, reason) { r if r >= 0 => Ok(r), r => Err(Errno((-r) as i32)) } }
    }

    /// A module without a `gate` slot cannot vouch for a gated node: the bits are dropped from what it returns.
    #[inline]
    fn sa(&self, mut a: Attr) -> Attr {
        if !self.has_gate { a.attributes &= !(ATTR_GATED | ATTR_GATE_WR); }
        a
    }
    /// EAGAIN unless the inode is as in `s` now.
    fn same_now(&self, ino: Ino, s: &SetAttr) -> R<()> {
        if s.mask & sa::IF_SAME == 0 { return Ok(()); }
        let a = self.getattr(ino)?;
        if s.same(a.uid, a.gid, a.mode) { Ok(()) } else { Err(EAGAIN) }
    }
    /// `s` for the module. One built before `xattr_change` does not know `sa::IF_SAME`: the comparison is made here, just before.
    fn for_module(&self, ino: Ino, s: &SetAttr) -> R<SetAttr> {
        if self.ops.xattr_change.is_some() { return Ok(*s); }
        self.same_now(ino, s)?;
        Ok(SetAttr { mask: s.mask & !sa::IF_SAME, ..*s })
    }
    #[inline]
    fn se(&self, mut e: Entry) -> Entry { e.attr = self.sa(e.attr); e }
    fn sp(&self, k: &KPostAttrs) -> PostAttrs {
        let ok = |bit: u32, need: usize| k.valid & bit != 0 && (k.size as usize) >= need;
        let asz = core::mem::size_of::<Attr>();
        PostAttrs {
            dir: if ok(KPA_DIR, core::mem::offset_of!(KPostAttrs, dir) + asz) { Some(self.sa(k.dir)) } else { None },
            dir2: if ok(KPA_DIR2, core::mem::offset_of!(KPostAttrs, dir2) + asz) { Some(self.sa(k.dir2)) } else { None },
            victim: if ok(KPA_VICTIM, core::mem::offset_of!(KPostAttrs, victim) + asz) { Some((k.victim_ino, self.sa(k.victim))) } else { None },
        }
    }
}

fn post_new() -> KPostAttrs {
    KPostAttrs { size: core::mem::size_of::<KPostAttrs>() as u32, valid: 0, victim_ino: 0, dir: Attr::default(), dir2: Attr::default(), victim: Attr::default() }
}

/// Wraps a directory sink to drop gate bits from READDIRPLUS entries of a module with no `gate` slot.
struct ScrubSink<'a>(&'a mut dyn DirSink);
impl DirSink for ScrubSink<'_> {
    fn push(&mut self, name: &[u8], ino: Ino, kind: DirKind, next: u64, plus: Option<Entry>) -> bool {
        let plus = plus.map(|mut e| { e.attr.attributes &= !(ATTR_GATED | ATTR_GATE_WR); e });
        self.0.push(name, ino, kind, next, plus)
    }
}

impl Drop for ModFs {
    fn drop(&mut self) {
        BOUND.lock().retain(|b| b.0 != self.sb);
        if in_callback() {
            DEFERRED.lock().push(Deferred { kill: self.ops.kill_sb, sb: self.sb, pin: self._pin.take() });
            let h = DEFER_HOOK.load(core::sync::atomic::Ordering::Acquire);
            if h != 0 { (unsafe { core::mem::transmute::<usize, fn()>(h) })(); }
            return;
        }
        if let Some(f) = self.ops.kill_sb { f(self.sb); }
    }
}

#[inline]
fn e(r: i32) -> Errno { Errno(if r < 0 { -r } else { EIO.0 }) }

extern "C" fn vec_push(ctx: usize, data: *const u8, len: usize) -> i32 {
    let v = unsafe { &mut *(ctx as *mut Vec<u8>) };
    v.extend_from_slice(unsafe { core::slice::from_raw_parts(data, len) });
    0
}
fn with_sink<T>(out: &mut Vec<u8>, f: impl FnOnce(&KSink) -> T) -> T {
    let s = KSink { ctx: out as *mut Vec<u8> as usize, push: vec_push };
    f(&s)
}

extern "C" fn dir_push(ctx: usize, name: *const u8, nlen: usize, ino: u64, kind: u32, next: u64, plus: *const Entry) -> i32 {
    let sink = unsafe { &mut *(ctx as *mut &mut dyn DirSink) };
    let k = match kind { 1 => DirKind::Fifo, 2 => DirKind::Chr, 4 => DirKind::Dir, 6 => DirKind::Blk, 8 => DirKind::Reg, 10 => DirKind::Lnk, 12 => DirKind::Sock, _ => DirKind::Unknown };
    let n = if nlen == 0 { &[][..] } else { unsafe { core::slice::from_raw_parts(name, nlen) } };
    let p = if plus.is_null() { None } else { Some(unsafe { *plus }) };
    sink.push(n, Ino(ino), k, next, p) as i32
}

fn ns_num(ns: XattrNs) -> u32 { match ns { XattrNs::User => 0, XattrNs::Trusted => 1, XattrNs::Security => 2, XattrNs::System => 3 } }

impl SuperOps for ModFs {
    fn info(&self) -> FsInfo { self.info }
    fn root(&self) -> Ino { Ino(self.ops.root.map_or(1, |f| f(self.sb))) }
    fn statfs(&self) -> R<StatFs> {
        let f = self.ops.statfs.ok_or(EOPNOTSUPP)?;
        let mut o = StatFs::default();
        match f(self.sb, &mut o) { 0 => Ok(o), r => Err(e(r)) }
    }
    fn sync_fs(&self, wait: bool) -> R<()> {
        match self.ops.sync_fs { None => Ok(()), Some(f) => match f(self.sb, wait as u32) { 0 => Ok(()), r => Err(e(r)) } }
    }
    /// Only the wanted mode crosses: no mount options, no device.
    fn reconfigure(&self, ctx: &FsContext) -> R<()> {
        let f = self.ops.reconfigure.ok_or(EINVAL)?;
        let kc = KFsCtx {
            size: core::mem::size_of::<KFsCtx>() as u32, rdonly: ctx.rdonly as u32,
            ro_req: match ctx.ro_req { Some(true) => 1, Some(false) => 0, None => -1 }, _pad: 0, dev: -1,
            source: core::ptr::null(), source_len: 0, params: core::ptr::null(), nparams: 0, log_ctx: 0, log: None,
        };
        match f(self.sb, &kc) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let f = self.ops.iget.ok_or(EOPNOTSUPP)?;
        let mut a = Attr::default();
        match f(self.sb, ino.0, gen.0, &mut a) { 0 => Ok(self.sa(a)), r => Err(e(r)) }
    }
    fn evict(&self, ino: Ino, n: u64) { if let Some(f) = self.ops.evict { f(self.sb, ino.0, n) } }
    fn drop_caches(&self, level: u32) { if let Some(f) = self.ops.drop_caches { f(self.sb, level) } }
    fn drop_block_caches(&self) { if let Some(f) = self.ops.drop_block_caches { f(self.sb) } }
    fn drop_block_caches_counted(&self) -> (usize, usize) {
        let Some(f) = self.ops.drop_block_caches_counted else { self.drop_block_caches(); return (0, 0) };
        let (mut d, mut k) = (0u64, 0u64);
        f(self.sb, &mut d, &mut k);
        (d as usize, k as usize)
    }
    fn trait_mutations(&self) -> bool { self.flags & KFSI_TRAIT_MUT != 0 }
    fn atomic_trunc(&self) -> bool { self.flags & KFSI_ATOMIC_TRUNC != 0 }
    fn has_ioctl(&self) -> bool { self.flags & KFSI_HAS_IOCTL != 0 }
    fn has_gate(&self) -> bool { self.has_gate }
    fn direct_open(&self) -> bool { self.direct() }
    fn shutdown(&self) { if let Some(f) = self.ops.shutdown { f(self.sb) } }
    fn umount_begin(&self) { if let Some(f) = self.ops.umount_begin { f(self.sb) } }
    fn finish(&self) -> R<()> { match self.ops.finish { None => Ok(()), Some(f) => match f(self.sb) { 0 => Ok(()), r => Err(e(r)) } } }
    fn stat_ino(&self, ino: Ino) -> u64 { self.ops.stat_ino.map_or(ino.0, |f| f(self.sb, ino.0)) }
    fn bind_serve(&self, serve: alloc::sync::Weak<dyn Any + Send + Sync>) {
        let mut g = BOUND.lock();
        g.retain(|b| b.0 != self.sb);
        g.push((self.sb, serve, self.has_gate));
        drop(g);
        if let Some(f) = self.ops.serve_bound { f(self.sb) }
    }
}

impl InodeOps for ModFs {
    fn getattr_ttl(&self, ino: Ino) -> R<(Attr, u64)> {
        let Some(f) = self.ops.getattr_ttl else { return self.getattr(ino).map(|a| (a, TTL_FOREVER)) };
        let (mut a, mut ttl) = (Attr::default(), TTL_FOREVER);
        match f(self.sb, ino.0, &mut a, &mut ttl) { 0 => Ok((self.sa(a), ttl)), r => Err(e(r)) }
    }
    fn getattr_acl(&self, ino: Ino) -> Option<R<(Attr, u64, Option<Vec<u8>>)>> {
        let f = self.ops.getattr_acl?;
        let (mut a, mut ttl) = (Attr::default(), TTL_FOREVER);
        let mut acl = Vec::new();
        let r = with_sink(&mut acl, |s| f(self.sb, ino.0, &mut a, &mut ttl, s));
        match r { 1 => None, 0 => Some(Ok((self.sa(a), ttl, None))), 2 => Some(Ok((self.sa(a), ttl, Some(acl)))), r => Some(Err(e(r))) }
    }
    fn gate(&self, ino: Ino, a: Access, cx: &Cx) -> R<()> {
        let Some(f) = self.ops.gate else { return Ok(()) };
        if !self.has_gate { return Ok(()); }
        let (k, fl) = match a { Access::Open(fl) => (KACC_OPEN, fl), Access::Search => (KACC_SEARCH, 0), Access::Readlink => (KACC_READLINK, 0), Access::Follow => (KACC_FOLLOW, 0) };
        match f(self.sb, ino.0, k, fl, cx) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn lookup2(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Lookup> {
        let Some(f) = self.ops.lookup2 else {
            return match self.lookup(dir, name, cx) { Ok(x) => Ok(Lookup::Pos(x)), Err(x) if x == ENOENT => Ok(Lookup::Neg(None)), Err(x) => Err(x) };
        };
        let mut o = core::mem::MaybeUninit::<Entry>::zeroed();
        let mut n = KNegTtl::default();
        match f(self.sb, dir.0, name.as_ptr(), name.len(), cx, o.as_mut_ptr(), &mut n) {
            0 => Ok(Lookup::Pos(self.se(unsafe { o.assume_init() }))),
            1 => Ok(Lookup::Neg(if n.has_ttl != 0 { Some(n.ttl_ns) } else { None })),
            r => Err(e(r)),
        }
    }
    fn create_open(&self, dir: Ino, name: &[u8], mode: u32, flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>)> {
        let Some(f) = self.ops.create_open else { return self.create(dir, name, NewNode::Reg, mode, cx).map(|x| (x, None)) };
        let mut o = core::mem::MaybeUninit::<Entry>::zeroed();
        let mut c = KCreateOpen::default();
        match f(self.sb, dir.0, name.as_ptr(), name.len(), mode, flags, cx, o.as_mut_ptr(), &mut c) {
            0 => Ok((self.se(unsafe { o.assume_init() }), if c.has_open != 0 { Some((Fh(c.fh), OpenFlags(c.open_flags))) } else { None })),
            r => Err(e(r)),
        }
    }
    fn lookup(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        let f = self.ops.lookup.ok_or(ENOENT)?;
        let mut o = core::mem::MaybeUninit::<Entry>::zeroed();
        match f(self.sb, dir.0, name.as_ptr(), name.len(), cx, o.as_mut_ptr()) { 0 => Ok(self.se(unsafe { o.assume_init() })), r => Err(e(r)) }
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        let f = self.ops.getattr.ok_or(EOPNOTSUPP)?;
        let mut a = Attr::default();
        match f(self.sb, ino.0, &mut a) { 0 => Ok(self.sa(a)), r => Err(e(r)) }
    }
    fn setattr(&self, ino: Ino, sa: &SetAttr, cx: &Cx) -> R<Attr> {
        let f = self.ops.setattr.ok_or(EROFS)?;
        let sa = &self.for_module(ino, sa)?;
        let mut a = Attr::default();
        match f(self.sb, ino.0, sa, cx, &mut a) { 0 => Ok(self.sa(a)), r => Err(e(r)) }
    }
    fn setattr_fh(&self, ino: Ino, fh: Fh, sa: &SetAttr, cx: &Cx) -> R<Attr> {
        let Some(f) = self.ops.setattr_fh else { return self.setattr(ino, sa, cx) };
        let sa = &self.for_module(ino, sa)?;
        let mut a = Attr::default();
        match f(self.sb, ino.0, fh.0, sa, cx, &mut a) { 0 => Ok(self.sa(a)), r => Err(e(r)) }
    }
    fn getattr_fh(&self, ino: Ino, fh: Fh) -> R<(Attr, u64)> {
        let Some(f) = self.ops.getattr_fh else { return self.getattr_ttl(ino) };
        let (mut a, mut t) = (Attr::default(), 0u64);
        match f(self.sb, ino.0, fh.0, &mut a, &mut t) { 0 => Ok((self.sa(a), t)), r => Err(e(r)) }
    }
    fn readdir(&self, dir: Ino, cookie: u64, plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let f = self.ops.readdir.ok_or(ENOTDIR)?;
        let mut scrub = ScrubSink(sink);
        let mut s: &mut dyn DirSink = if self.has_gate { scrub.0 } else { &mut scrub };
        let k = KDirSink { ctx: &mut s as *mut &mut dyn DirSink as usize, push: dir_push };
        match f(self.sb, dir.0, cookie, plus as u32, &k) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let f = self.ops.readlink.ok_or(EINVAL)?;
        match with_sink(out, |s| f(self.sb, ino.0, s)) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> {
        let f = self.ops.create.ok_or(EROFS)?;
        let (kind, rdev, t): (u32, u64, &[u8]) = match n {
            NewNode::Reg => (KNN_REG, 0, &[]), NewNode::Dir => (KNN_DIR, 0, &[]), NewNode::Symlink(t) => (KNN_SYMLINK, 0, t),
            NewNode::Chr(d) => (KNN_CHR, d, &[]), NewNode::Blk(d) => (KNN_BLK, d, &[]), NewNode::Fifo => (KNN_FIFO, 0, &[]),
            NewNode::Sock => (KNN_SOCK, 0, &[]), NewNode::Whiteout => (KNN_WHITEOUT, 0, &[]), NewNode::Tmpfile => (KNN_TMPFILE, 0, &[]),
        };
        let kn = KNewNode { kind, _pad: 0, rdev, target: t.as_ptr(), tlen: t.len() };
        let mut o = core::mem::MaybeUninit::<Entry>::zeroed();
        match f(self.sb, dir.0, name.as_ptr(), name.len(), &kn, mode, cx, o.as_mut_ptr()) { 0 => Ok(self.se(unsafe { o.assume_init() })), r => Err(e(r)) }
    }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        let f = self.ops.link.ok_or(EROFS)?;
        let mut o = core::mem::MaybeUninit::<Entry>::zeroed();
        match f(self.sb, ino.0, dir.0, name.as_ptr(), name.len(), cx, o.as_mut_ptr()) { 0 => Ok(self.se(unsafe { o.assume_init() })), r => Err(e(r)) }
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<()> {
        let f = self.ops.unlink.ok_or(EROFS)?;
        match f(self.sb, dir.0, name.as_ptr(), name.len(), rmdir as u32, cx) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], fl: RenameFlags, cx: &Cx) -> R<()> {
        let f = self.ops.rename.ok_or(EROFS)?;
        match f(self.sb, od.0, on.as_ptr(), on.len(), nd.0, nn.as_ptr(), nn.len(), fl.0, cx) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn create_x(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<(Entry, PostAttrs)> {
        let Some(f) = self.ops.create_x else { return self.create(dir, name, n, mode, cx).map(|x| (x, PostAttrs::NONE)) };
        let (kind, rdev, t): (u32, u64, &[u8]) = match n {
            NewNode::Reg => (KNN_REG, 0, &[]), NewNode::Dir => (KNN_DIR, 0, &[]), NewNode::Symlink(t) => (KNN_SYMLINK, 0, t),
            NewNode::Chr(d) => (KNN_CHR, d, &[]), NewNode::Blk(d) => (KNN_BLK, d, &[]), NewNode::Fifo => (KNN_FIFO, 0, &[]),
            NewNode::Sock => (KNN_SOCK, 0, &[]), NewNode::Whiteout => (KNN_WHITEOUT, 0, &[]), NewNode::Tmpfile => (KNN_TMPFILE, 0, &[]),
        };
        let kn = KNewNode { kind, _pad: 0, rdev, target: t.as_ptr(), tlen: t.len() };
        let mut o = core::mem::MaybeUninit::<Entry>::zeroed();
        let mut p = post_new();
        match f(self.sb, dir.0, name.as_ptr(), name.len(), &kn, mode, cx, o.as_mut_ptr(), &mut p) {
            0 => Ok((self.se(unsafe { o.assume_init() }), self.sp(&p))),
            r => Err(e(r)),
        }
    }
    fn create_open_x(&self, dir: Ino, name: &[u8], mode: u32, flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>, PostAttrs)> {
        let Some(f) = self.ops.create_open_x else { return self.create_open(dir, name, mode, flags, cx).map(|(x, h)| (x, h, PostAttrs::NONE)) };
        let mut o = core::mem::MaybeUninit::<Entry>::zeroed();
        let mut c = KCreateOpen::default();
        let mut p = post_new();
        match f(self.sb, dir.0, name.as_ptr(), name.len(), mode, flags, cx, o.as_mut_ptr(), &mut c, &mut p) {
            0 => Ok((self.se(unsafe { o.assume_init() }), if c.has_open != 0 { Some((Fh(c.fh), OpenFlags(c.open_flags))) } else { None }, self.sp(&p))),
            r => Err(e(r)),
        }
    }
    fn pin_inode(&self, ino: Ino, gen: Gen) -> R<bool> {
        // without the other half a pin would never end
        match (self.ops.pin_inode, self.ops.unpin_inode) { (Some(f), Some(_)) => match f(self.sb, ino.0, gen.0) { r if r < 0 => Err(e(r)), r => Ok(r != 0) }, _ => Ok(false) }
    }
    fn unpin_inode(&self, ino: Ino) { if let Some(f) = self.ops.unpin_inode { f(self.sb, ino.0) } }
    fn link_x(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<(Entry, PostAttrs)> {
        let Some(f) = self.ops.link_x else { return self.link(ino, dir, name, cx).map(|x| (x, PostAttrs::NONE)) };
        let mut o = core::mem::MaybeUninit::<Entry>::zeroed();
        let mut p = post_new();
        match f(self.sb, ino.0, dir.0, name.as_ptr(), name.len(), cx, o.as_mut_ptr(), &mut p) {
            0 => Ok((self.se(unsafe { o.assume_init() }), self.sp(&p))),
            r => Err(e(r)),
        }
    }
    fn unlink_x(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<PostAttrs> {
        let Some(f) = self.ops.unlink_x else { return self.unlink(dir, name, rmdir, cx).map(|_| PostAttrs::NONE) };
        let mut p = post_new();
        match f(self.sb, dir.0, name.as_ptr(), name.len(), rmdir as u32, cx, &mut p) { 0 => Ok(self.sp(&p)), r => Err(e(r)) }
    }
    fn rename_x(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], fl: RenameFlags, cx: &Cx) -> R<PostAttrs> {
        let Some(f) = self.ops.rename_x else { return self.rename(od, on, nd, nn, fl, cx).map(|_| PostAttrs::NONE) };
        let mut p = post_new();
        match f(self.sb, od.0, on.as_ptr(), on.len(), nd.0, nn.as_ptr(), nn.len(), fl.0, cx, &mut p) { 0 => Ok(self.sp(&p)), r => Err(e(r)) }
    }
    fn xattr_set(&self, ino: Ino, ns: XattrNs, name: &[u8], v: &[u8], flags: u32) -> R<()> {
        let f = self.ops.xattr_set.ok_or(EOPNOTSUPP)?;
        match f(self.sb, ino.0, ns_num(ns), name.as_ptr(), name.len(), v.as_ptr(), v.len(), flags) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn xattr_remove(&self, ino: Ino, ns: XattrNs, name: &[u8]) -> R<()> {
        let f = self.ops.xattr_remove.ok_or(EOPNOTSUPP)?;
        match f(self.sb, ino.0, ns_num(ns), name.as_ptr(), name.len()) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn xattr_change(&self, ino: Ino, ns: XattrNs, name: &[u8], v: Option<&[u8]>, flags: u32, seen: &SetAttr) -> R<()> {
        let Some(f) = self.ops.xattr_change else {
            self.same_now(ino, seen)?;
            return match v { Some(v) => self.xattr_set(ino, ns, name, v, flags), None => self.xattr_remove(ino, ns, name) };
        };
        let (b, flags) = match v { Some(v) => (v, flags & !KXA_REMOVE), None => (&[][..], KXA_REMOVE) };
        match f(self.sb, ino.0, ns_num(ns), name.as_ptr(), name.len(), b.as_ptr(), b.len(), flags, seen) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn remote_access(&self, ino: Ino, mask: u32, cx: &Cx) -> R<()> {
        match self.ops.remote_access { None => Ok(()), Some(f) => match f(self.sb, ino.0, mask, cx) { 0 => Ok(()), r => Err(e(r)) } }
    }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let f = self.ops.xattr_get.ok_or(EOPNOTSUPP)?;
        let n = ns_num(ns);
        match with_sink(out, |s| f(self.sb, ino.0, n, name.as_ptr(), name.len(), s)) {
            r if r >= 0 => Ok(r as usize),
            r => Err(Errno((-r) as i32)),
        }
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let Some(f) = self.ops.xattr_list else { return Ok(()) };
        match with_sink(out, |s| f(self.sb, ino.0, s)) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn acl_codec(&self) -> AclCodec {
        match self.ops.acl_codec.map_or(0, |f| f(self.sb)) { 1 => AclCodec::F2fsCompact, 2 => AclCodec::SgiAcl, _ => AclCodec::LinuxXattr }
    }
}

impl FileOps for ModFs {
    fn open(&self, ino: Ino, flags: u32, cx: &Cx) -> R<(Fh, OpenFlags)> {
        let Some(f) = self.ops.open else { return Ok(Default::default()) };
        let (mut fh, mut of) = (0u64, 0u32);
        match f(self.sb, ino.0, flags, cx, &mut fh, &mut of) { 0 => Ok((Fh(fh), OpenFlags(of))), r => Err(e(r)) }
    }
    fn flush(&self, ino: Ino, fh: Fh) -> R<()> {
        match self.ops.flush { None => Ok(()), Some(f) => match f(self.sb, ino.0, fh.0) { 0 => Ok(()), r => Err(e(r)) } }
    }
    fn release(&self, ino: Ino, fh: Fh) { if let Some(f) = self.ops.release { f(self.sb, ino.0, fh.0) } }
    fn fsync(&self, ino: Ino, fh: Fh, datasync: bool) -> R<()> {
        match self.ops.fsync { None => Ok(()), Some(f) => match f(self.sb, ino.0, fh.0, datasync as u32) { 0 => Ok(()), r => Err(e(r)) } }
    }
    fn fallocate(&self, ino: Ino, mode: u32, off: u64, len: u64) -> R<()> {
        let f = self.ops.fallocate.ok_or(EOPNOTSUPP)?;
        match f(self.sb, ino.0, mode, off, len) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn fallocate_fh(&self, ino: Ino, fh: Fh, mode: u32, off: u64, len: u64, cx: &Cx) -> R<()> {
        let Some(f) = self.ops.fallocate_fh else { return self.fallocate(ino, mode, off, len) };
        match f(self.sb, ino.0, fh.0, mode, off, len, cx) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn read_file(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> {
        let f = self.ops.read_file.ok_or(EOPNOTSUPP)?;
        match f(self.sb, ino.0, fh.0, off, dst, len, cx) { r if r >= 0 => Ok(r as usize), r => Err(Errno((-r) as i32)) }
    }
    fn read_file_odirect(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> {
        match self.ops.read_file_odirect {
            None => self.read_file(ino, fh, off, dst, len, cx),
            Some(f) => match f(self.sb, ino.0, fh.0, off, dst, len, cx) { r if r >= 0 => Ok(r as usize), r => Err(Errno((-r) as i32)) },
        }
    }
    fn write_file_odirect(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        match self.ops.write_file_odirect {
            None => self.write_file(ino, fh, off, src, len, cx),
            Some(f) => match f(self.sb, ino.0, fh.0, off, src, len, cx) { r if r >= 0 => Ok(r as usize), r => Err(Errno((-r) as i32)) },
        }
    }
    fn read_fault(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> {
        match self.ops.read_fault {
            None => self.read_file(ino, fh, off, dst, len, cx),
            Some(f) => match f(self.sb, ino.0, fh.0, off, dst, len, cx) { r if r >= 0 => Ok(r as usize), r => Err(Errno((-r) as i32)) },
        }
    }
    fn flush_pages(&self, ino: Ino) { if let Some(f) = self.ops.flush_pages { f(self.sb, ino.0); } }
    fn late_sample(&self, ino: Ino) -> u32 { self.ops.late_sample.map_or(0, |f| f(self.sb, ino.0)) }
    fn late_error(&self, ino: Ino, since: &mut u32) -> R<()> {
        match self.ops.late_error.map_or(0, |f| f(self.sb, ino.0, since)) { r if r < 0 => Err(e(r)), _ => Ok(()) }
    }
    fn map_direct(&self, ino: Ino) { if let Some(f) = self.ops.map_direct { f(self.sb, ino.0); } }
    fn write_file(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        let f = self.ops.write_file.ok_or(EROFS)?;
        match f(self.sb, ino.0, fh.0, off, src, len, cx) { r if r >= 0 => Ok(r as usize), r => Err(Errno((-r) as i32)) }
    }
    fn ioctl(&self, ino: Ino, fh: Fh, cmd: u32, arg: &mut IoctlArg) -> R<i64> {
        let f = self.ops.ioctl.ok_or(ENOTTY)?;
        let len = arg.data.len();
        let cap = len.max(4096).min(1 << 20);
        arg.data.resize(cap, 0);
        let mut k = KIoctlArg { data: arg.data.as_mut_ptr(), len, cap, user: arg.user, pid: arg.pid, _pad: 0 };
        let r = f(self.sb, ino.0, fh.0, cmd, &mut k);
        arg.data.truncate(k.len.min(cap));
        if r >= 0 { Ok(r) } else { Err(Errno((-r) as i32)) }
    }
    fn poll_seq(&self) -> u64 { self.ops.poll_seq.map_or(0, |f| f(self.sb)) }
    fn copy_file_range(&self, s: Ino, sfh: Fh, so: u64, d: Ino, dfh: Fh, doff: u64, len: u64, cx: &Cx) -> R<u64> {
        let f = self.ops.copy_file_range.ok_or(EOPNOTSUPP)?;
        match f(self.sb, s.0, sfh.0, so, d.0, dfh.0, doff, len, cx) { r if r >= 0 => Ok(r as u64), r => Err(Errno((-r) as i32)) }
    }
    /// A stacking fs's uncached read (a redirected shared mapping makes the overlay read through the real layer):
    /// the module's `read_run` fills `dst` (which may be user memory; the module runs in the caller's context).
    fn read_user(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let f = self.ops.read_run.ok_or(EOPNOTSUPP)?;
        match f(self.sb, ino.0, off, dst, len) { r if r >= 0 => Ok(r as usize), r => Err(Errno((-r) as i32)) }
    }
    fn backing_fd(&self, fh: Fh) -> Option<(u32, usize)> {
        let (mut pid, mut fd) = (0, 0);
        (self.ops.backing_fd?(self.sb, fh.0, &mut pid, &mut fd) == 1).then_some((pid, fd as usize))
    }
    fn map_target(&self, ino: Ino, fh: Fh, shared: bool) -> R<Option<stack::RealTarget>> {
        // A v4 module has no slot: no target, and the kernel keeps its old answer (ENODEV for a shared map).
        let Some(f) = self.ops.map_target else { return Ok(None) };
        let mut t = KRealTarget { size: core::mem::size_of::<KRealTarget>() as u32, ..Default::default() };
        match f(self.sb, ino.0, fh.0, shared as u32, &mut t) {
            0 if t.kind == KRT_INO => Ok(Some(stack::RealTarget::Ino { port: t.port, sb: SbId(t.sb), ino: t.ino })),
            0 => Err(EIO),
            1 => Ok(None),
            r => Err(Errno((-r) as i32)),
        }
    }
    fn poll(&self, ino: Ino, fh: Fh, ev: u32) -> R<u32> {
        match self.ops.poll {
            None => Ok(ev & (POLLIN | POLLOUT)),
            Some(f) => match f(self.sb, ino.0, fh.0, ev) { r if r >= 0 => Ok(r as u32), r => Err(Errno((-r) as i32)) },
        }
    }
    fn seek_data_hole(&self, ino: Ino, fh: Fh, off: u64, whence: u32, size: u64, cx: &Cx) -> R<u64> {
        let Some(f) = self.ops.seek_data_hole else {
            if off >= size { return Err(ENXIO); }
            return Ok(if whence == 3 { off } else { size });
        };
        let mut o = 0u64;
        match f(self.sb, ino.0, fh.0, off, whence, size, cx, &mut o) { 0 => Ok(o), r => Err(e(r)) }
    }
    fn read_direct(&self, ino: Ino, fh: Fh, off: u64, dst: &mut [u8]) -> R<usize> {
        let f = self.ops.read_direct.ok_or(EOPNOTSUPP)?;
        match f(self.sb, ino.0, fh.0, off, dst.as_mut_ptr(), dst.len()) { r if r >= 0 => Ok(r as usize), r => Err(Errno((-r) as i32)) }
    }
    fn write_direct(&self, ino: Ino, fh: Fh, off: u64, src: &[u8]) -> R<usize> {
        let f = self.ops.write_direct.ok_or(EOPNOTSUPP)?;
        match f(self.sb, ino.0, fh.0, off, src.as_ptr(), src.len()) { r if r >= 0 => Ok(r as usize), r => Err(Errno((-r) as i32)) }
    }
    fn write_append(&self, ino: Ino, fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        let f = self.ops.write_append.ok_or(EOPNOTSUPP)?;
        let mut off = 0u64;
        match f(self.sb, ino.0, fh.0, src, len, cx, &mut off) { r if r >= 0 => Ok((r as usize, off)), r => Err(Errno((-r) as i32)) }
    }
}

impl AddressSpaceOps for ModFs {
    fn cur_size(&self, ino: Ino) -> Option<R<u64>> { Some(self.getattr(ino).map(|a| a.size)) }
    fn wants_page_mkwrite(&self) -> bool { self.has_mkwrite }
    fn page_mkwrite(&self, ino: Ino, pgoff: u64, _cx: &Cx) -> R<()> {
        match self.ops.page_mkwrite { Some(f) if self.has_mkwrite => match f(self.sb, ino.0, pgoff) { 0 => Ok(()), r => Err(e(r)) }, _ => Ok(()) }
    }
    fn invalidate(&self, ino: Ino, off: u64, len: u64) { if let Some(f) = self.ops.invalidate { f(self.sb, ino.0, off, len) } }
    fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
        let f = self.ops.writepages.ok_or(EOPNOTSUPP)?;
        // One layout (asserted beside `KDirtyPage`).
        match f(self.sb, ino.0, pages.as_ptr() as *const KDirtyPage, pages.len()) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let f = self.ops.read_run.ok_or(EOPNOTSUPP)?;
        match f(self.sb, ino.0, off, buf.as_mut_ptr(), buf.len()) {
            r if r >= 0 => Ok(r as usize),
            r => Err(Errno((-r) as i32)),
        }
    }
}

/// Convenience for the kernel: the adapter as the object `Serve` holds.
pub fn into_fs(m: ModFs) -> Arc<dyn Fs> { Arc::new(m) }
