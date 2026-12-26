//! File-system class (lane kfsabi): `kapi_fs_register` wraps a module's type table in a `ModType`
//! (an `fscore::FsType`) and puts it in the kernel's type registry; `kapi_blk_raw_read` /
//! `kapi_blk_info` / `kapi_free_bytes` are the module's view of the block layer and memory.
//!
//! Gate rule (orch/designs/fskmod-plan.md): type-level entries (`get_tree`) run under the Upper gate
//! of the module generation; the operations of a live superblock (`kmod_fs::ModFs`) do not. A
//! superblock counts in `ModType::live` until after its `kill_sb`, and unload refuses while it is
//! non-zero (`busy_reason`), so module code stays reachable only while the module cannot go away.
//! A module never installs a `FastFs`: the generic serve-mount does.
use super::*;
use alloc::vec::Vec;
use fscore::{Fs, FsContext, FsParam, FsParamKind, FsType, FsTypeFlags, R};
use kmod_fs::abi::*;
use kmod_fs::{adapter::ModFs, KBlkInfo};

struct ModType {
    name: &'static str,
    flags: u32,
    params: &'static [FsParam],
    tops: KFsTypeOps,
    tctx: usize,
    gate: Arc<crate::kmod::gate::Gate>,
    /// Superblocks (until after their `kill_sb`) plus mounts in progress.
    live: Arc<AtomicU32>,
}

// `tops` holds module fn pointers (called only under the gate); its `params` pointer is nulled at register.
unsafe impl Send for ModType {}
unsafe impl Sync for ModType {}

/// Held by every `ModFs`: the module may unload only when no pin is left.
struct Pin(Arc<AtomicU32>);
impl Drop for Pin { fn drop(&mut self) { self.0.fetch_sub(1, Ordering::AcqRel); } }

impl FsType for ModType {
    fn name(&self) -> &'static str { self.name }
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(self.flags) }
    fn params(&self) -> &'static [FsParam] { self.params }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        use fscore::*;
        kmod_fs::adapter::reap_deferred();
        self.live.fetch_add(1, Ordering::AcqRel);
        let pin = Pin(self.live.clone()); // released on every early return below
        let kv: Vec<KFsKv> = ctx.params.iter().map(|(k, v)| KFsKv {
            key: k.as_ptr(), klen: k.len(),
            val: v.as_ref().map_or(core::ptr::null(), |s| s.as_ptr()), vlen: v.as_ref().map_or(0, |s| s.len()),
            has_val: v.is_some() as u32, _pad: 0,
        }).collect();
        let src = ctx.source.as_deref();
        let kc = KFsCtx {
            size: core::mem::size_of::<KFsCtx>() as u32,
            rdonly: ctx.rdonly as u32,
            ro_req: match ctx.ro_req { Some(true) => 1, Some(false) => 0, None => -1 },
            _pad: 0,
            dev: ctx.dev.map_or(-1, |d| d as i64),
            source: src.map_or(core::ptr::null(), |s| s.as_ptr()), source_len: src.map_or(0, |s| s.len()),
            params: kv.as_ptr(), nparams: kv.len(), log_ctx: 0, log: None,
        };
        let mut out = KSb { ops: core::ptr::null(), sb: 0 };
        let f = self.tops.get_tree;
        // Closed gate: the module is going away (or gone). Count raised inside the gated activation.
        let r = match self.gate.call(crate::kmod::gate::Class::Upper, || f(self.tctx, &kc, &mut out)) {
            Some(r) => r,
            None => return Err(ENODEV),
        };
        if r != 0 { return Err(Errno(if r < 0 && r > -4096 { (-r) as i32 } else { EIO.0 })); }
        let fs = ModFs::new(self.name, out, Some(Box::new(pin)))?;
        Ok(Arc::new(fs))
    }
}

struct Entry_ { handle: i64, owner: KmodId, name: &'static str, live: Arc<AtomicU32> }
static TYPES: spin::Mutex<Vec<Entry_>> = spin::Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);
static NAMES: spin::Mutex<Vec<&'static str>> = spin::Mutex::new(Vec::new());

/// A kernel-owned copy of `s`, interned once per name (a module type never points into module memory).
fn intern(s: &str) -> &'static str {
    let mut g = NAMES.lock();
    if let Some(x) = g.iter().find(|x| **x == s) { return x; }
    let l: &'static str = Box::leak(String::from(s).into_boxed_str());
    g.push(l);
    l
}

/// The mount-parameter table of a module type. A context of fsopen(2) keeps it beyond the module's life, so it is never freed;
/// a module that is loaded again gets the same one (no leak per load).
fn type_entry(name: &'static str, flags: u32, params: Vec<FsParam>) -> &'static fscore::mountapi::TypeEntry {
    static ENTRIES: spin::Mutex<Vec<&'static fscore::mountapi::TypeEntry>> = spin::Mutex::new(Vec::new());
    let mut g = ENTRIES.lock();
    let same = |e: &fscore::mountapi::TypeEntry| e.name == name && e.flags == flags && e.params.len() == params.len()
        && e.params.iter().zip(&params).all(|(a, b)| a.name == b.name && a.kind == b.kind);
    if let Some(e) = g.iter().find(|e| same(e)) { return e; }
    let e: &'static _ = Box::leak(Box::new(fscore::mountapi::TypeEntry { name, flags, params: Box::leak(params.into_boxed_slice()) }));
    g.push(e);
    e
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 15 && n.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

/// The module file-system ABI version of this kernel (`major << 16 | minor`).
#[no_mangle]
pub extern "C" fn kapi_fs_abi() -> u32 { KFS_ABI }

/// Register a file-system type. Returns a handle (> 0) or -errno (-71 ABI major mismatch).
#[no_mangle]
pub extern "C" fn kapi_fs_register(owner: KmodId, ops: *const KFsTypeOps, tctx: usize) -> i64 {
    // U7: callback depth is per task; a deferred `kill_sb` is reaped by the serve reaper worker.
    kmod_fs::adapter::set_task_hook(|| sched::current_pid() as usize);
    kmod_fs::adapter::set_defer_hook(crate::fsdetach::kick_reap);
    crate::fsdetach::start_reaper();
    // A table written before the `abi` field has a shorter `size` (it reads as 1.0): copy only what it declares.
    let min = core::mem::offset_of!(KFsTypeOps, get_tree) + core::mem::size_of::<KGetTreeFn>();
    if ops.is_null() || (unsafe { (*ops).size } as usize) < min { return -22; }
    // `get_tree` (a non-null fn pointer) lies inside the `min` bytes checked above, so the zero-filled rest is a valid value.
    let mut m = core::mem::MaybeUninit::<KFsTypeOps>::zeroed();
    let n = (unsafe { (*ops).size } as usize).min(core::mem::size_of::<KFsTypeOps>());
    unsafe { core::ptr::copy_nonoverlapping(ops as *const u8, m.as_mut_ptr() as *mut u8, n); }
    let mut t = unsafe { m.assume_init() };
    t.size = n as u32;
    let abi = kfs_abi_of(&t);
    if abi >> 16 != KFS_ABI_MAJOR {
        crate::kmod::log(&alloc::format!("[kmod] fs abi major {} != {}\n", abi >> 16, KFS_ABI_MAJOR));
        return -71;
    }
    t.abi = abi;
    let nb = &t.name[..t.name.iter().position(|&c| c == 0).unwrap_or(t.name.len())];
    let Ok(name) = core::str::from_utf8(nb) else { return -22 };
    if !valid_name(name) { return -22; }
    let owner = crate::kmod::gate::owner(owner);
    let Some(gate) = crate::kmod::gate::get(owner) else { return -19 };
    if abi < KFS_ABI {
        crate::kmod::log(&alloc::format!("[kmod] {}: built for file system interface {}.{}, this kernel has {}.{}\n", name, abi >> 16, abi & 0xffff, KFS_ABI >> 16, KFS_ABI & 0xffff));
    }
    let name = intern(name);
    let mut params: Vec<FsParam> = Vec::new();
    if !t.params.is_null() {
        for p in unsafe { core::slice::from_raw_parts(t.params, t.nparams.min(64)) } {
            let pn = &p.name[..p.name.iter().position(|&c| c == 0).unwrap_or(p.name.len())];
            let Ok(pn) = core::str::from_utf8(pn) else { return -22 };
            let kind = match p.kind {
                KFSP_FLAG => FsParamKind::Flag, KFSP_U64 => FsParamKind::U64, KFSP_SIZE => FsParamKind::Size, KFSP_MODE => FsParamKind::Mode,
                KFSP_UID => FsParamKind::Uid, KFSP_GID => FsParamKind::Gid, KFSP_STR => FsParamKind::Str, KFSP_PATH => FsParamKind::Path,
                KFSP_FD => FsParamKind::Fd, _ => return -22,
            };
            params.push(FsParam { name: intern(pn), kind });
        }
    }
    t.params = core::ptr::null();
    let live = Arc::new(AtomicU32::new(0));
    let flags = t.flags;
    let entry: &'static fscore::mountapi::TypeEntry = type_entry(name, flags & 0xff, params);
    let params = entry.params;
    let mt = Arc::new(ModType { name, flags, params, tops: t, tctx, gate, live: live.clone() });
    let def = crate::fstype::FsTypeDef {
        name,
        flags: if flags & KFST_REQUIRES_DEV != 0 { 0 } else { crate::fstype::NODEV },
        entry,
        // overlay stacks other mounts: the kernel resolves and stages its layers (`syscall::mount_overlay`), the module builds the OvlFs.
        mount: Some(if name == "overlay" { crate::syscall::mount_overlay } else { crate::syscall::mount_module }),
        umount: Some(if name == "overlay" { crate::syscall::umount_overlay } else { crate::fstype::umount_serve }),
        remount: Some(crate::fstype::remount_serve), reconf: None,
        module: Some(mt),
    };
    if let Err(e) = crate::fstype::register(def) { return e as i64; }
    let handle = NEXT.fetch_add(1, Ordering::Relaxed) as i64;
    TYPES.lock().push(Entry_ { handle, owner, name, live });
    crate::kmod::registry::note_registration(owner, RegKind::FSTYPE, handle as u64);
    crate::kmod::log(&alloc::format!("[kmod] fs type {} registered (handle {}) owner {}\n", name, handle, owner.0));
    handle
}

fn busy(e: &Entry_) -> bool { e.live.load(Ordering::Acquire) != 0 || crate::fstype::is_pinned(e.name) }

/// Unregister a type: -16 (EBUSY) while a superblock, mount or lookup of it is live.
#[no_mangle]
pub extern "C" fn kapi_fs_unregister(handle: i64) -> i32 {
    let (name, owner) = {
        let g = TYPES.lock();
        let Some(e) = g.iter().find(|e| e.handle == handle) else { return -2 };
        if busy(e) { return -16; }
        (e.name, e.owner)
    };
    // The registry refuses (EBUSY) too when a lookup pinned the type since the check above.
    if let Err(e) = crate::fstype::unregister(name) { return e as i32; }
    TYPES.lock().retain(|e| e.handle != handle);
    crate::kmod::registry::drop_registration(owner, RegKind::FSTYPE, handle as u64);
    0
}

/// Unload-time answer for `busy_reason`: some type of `owner` still has a superblock, mount or lookup.
pub fn fs_busy(owner: KmodId, handle: u64) -> bool {
    let _ = owner;
    // A last `Serve` reference a module's own kapi call held (U7) keeps the type live until it is reaped here, in kernel context.
    kmod_fs::adapter::reap_deferred();
    TYPES.lock().iter().find(|e| e.handle == handle as i64).map_or(false, busy)
}

/// Last step before the unload goes on: no lookup finds the type any more. False = in use after all.
/// Without it a mount that looks the type up now would make the module's own unregister fail with EBUSY.
pub fn fs_seal(handle: u64) -> bool {
    let name = match TYPES.lock().iter().find(|e| e.handle == handle as i64) { Some(e) => e.name, None => return true };
    crate::fstype::seal(name)
}

pub fn fs_unseal(handle: u64) {
    let name = match TYPES.lock().iter().find(|e| e.handle == handle as i64) { Some(e) => e.name, None => return };
    crate::fstype::unseal(name);
}

/// Failed init / forced release: take the type back (always possible once nothing is live).
pub fn fs_release(handle: u64) -> bool {
    let name = match TYPES.lock().iter().find(|e| e.handle == handle as i64) { Some(e) => e.name, None => return true };
    if crate::fstype::unregister(name).is_ok() {
        TYPES.lock().retain(|e| e.handle != handle as i64);
        true
    } else { false }
}

/// Read `len` bytes at byte offset `off` of block device `dev` (a registry index; sector aligned).
#[no_mangle]
pub extern "C" fn kapi_blk_raw_read(dev: u64, off: u64, buf: *mut u8, len: usize) -> i32 {
    if buf.is_null() || len == 0 { return -22; }
    if drivers::blkdev::describe(dev as usize).is_none() { return -6; }
    let b = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    if drivers::blkdev::raw_read(dev as usize, off, b) { 0 } else { -5 }
}

#[no_mangle]
pub extern "C" fn kapi_blk_info(dev: u64, out: *mut KBlkInfo) -> i32 {
    if out.is_null() { return -22; }
    let Some(d) = drivers::blkdev::describe(dev as usize) else { return -6 };
    unsafe { *out = KBlkInfo { sector_size: d.sector_size, read_only: d.read_only as u32, removable: d.removable as u32, _pad: 0, bytes: d.bytes }; }
    0
}

#[no_mangle]
pub extern "C" fn kapi_blk_path(dev: u64, out: *mut u8, cap: usize) -> isize {
    if out.is_null() { return -22; }
    if drivers::blkdev::describe(dev as usize).is_none() { return -6; }
    let p = drivers::blkdev::dev_path(dev as usize).as_bytes();
    unsafe { core::ptr::copy_nonoverlapping(p.as_ptr(), out, p.len().min(cap)); }
    p.len() as isize
}

/// Free physical memory in bytes.
#[no_mangle]
pub extern "C" fn kapi_free_bytes() -> u64 { (mm::buddy::free_pages() as u64).saturating_mul(4096) }

// ── writing: the owned fence of a mount, and memory for the time its lock is held ──

/// Fences that modules own: (id, owner). The id is the block layer's own, which never comes back.
static FENCES: spin::Mutex<Vec<(i64, Arc<drivers::blkdev::FenceOwner>)>> = spin::Mutex::new(Vec::new());
static FENCE_NEXT: AtomicU64 = AtomicU64::new(1);

/// Raise the write fence of `dev` for a module; see `kmod_fs::abi::sys_fs`.
#[no_mangle]
pub extern "C" fn kapi_blk_fence_own(dev: u64) -> i64 {
    let dev = dev as usize;
    if drivers::blkdev::raw_geometry(dev).is_none() { return -6; }
    if drivers::blkdev::read_only(dev) { return -30; }
    let o = Arc::new(drivers::blkdev::fence_owned(dev));
    let id = FENCE_NEXT.fetch_add(1, Ordering::Relaxed) as i64;
    let mut g = FENCES.lock();
    if g.try_reserve(1).is_err() {
        drop(g);
        drivers::blkdev::fence_release(&o);
        return -12;
    }
    g.push((id, o));
    id
}

/// Lift it; returns when the writes admitted before are complete.
#[no_mangle]
pub extern "C" fn kapi_blk_fence_release(id: i64) -> i32 {
    let o = { let mut g = FENCES.lock(); g.iter().position(|f| f.0 == id).map(|i| g.swap_remove(i).1) };
    match o { Some(o) => { drivers::blkdev::fence_release(&o); 0 } None => -2 }
}

#[no_mangle]
pub extern "C" fn kapi_blk_write(dev: u64, off: u64, buf: *const u8, len: usize, id: i64) -> i32 { kapi_blk_write_flags(dev, off, buf, len, 0, id) }

/// The fence `id` of a module.
fn fence_of(id: i64) -> Option<Arc<drivers::blkdev::FenceOwner>> { FENCES.lock().iter().find(|f| f.0 == id).map(|f| f.1.clone()) }

fn write_errno(e: drivers::blkdev::RawWriteErr) -> i32 {
    use drivers::blkdev::RawWriteErr;
    match e {
        RawWriteErr::Fenced | RawWriteErr::ReadOnly => -30,
        RawWriteErr::Unaligned | RawWriteErr::BadFlags => -22,
        _ => -5,
    }
}

#[no_mangle]
pub extern "C" fn kapi_blk_write_flags(dev: u64, off: u64, buf: *const u8, len: usize, flags: u32, id: i64) -> i32 {
    use drivers::blockdev::{WRITE_FUA, WRITE_PREFLUSH};
    if buf.is_null() || len == 0 || flags & !(KBW_FUA | KBW_PREFLUSH) != 0 { return -22; }
    let Some(o) = fence_of(id) else { return -30 };
    let fl = if flags & KBW_FUA != 0 { WRITE_FUA } else { 0 } | if flags & KBW_PREFLUSH != 0 { WRITE_PREFLUSH } else { 0 };
    drivers::blkdev::raw_write_flags(dev as usize, off, unsafe { core::slice::from_raw_parts(buf, len) }, fl, Some(&o)).map_or_else(write_errno, |()| 0)
}

#[no_mangle]
pub extern "C" fn kapi_blk_write_batch(dev: u64, reqs: *const KBlkReq, n: usize, id: i64, failed: *mut usize) -> i32 {
    use drivers::blkdev::RawWriteErr;
    if n == 0 { return 0; }
    if reqs.is_null() { return -22; }
    let say = |i: usize, e: i32| { if !failed.is_null() { unsafe { *failed = i; } } e };
    let reqs = unsafe { core::slice::from_raw_parts(reqs, n) };
    // Nothing is written then.
    if reqs.iter().any(|r| r.buf.is_null() || r.len == 0 || r.len % 4096 != 0 || r.off % 4096 != 0) { return say(0, -22); }
    let Some(o) = fence_of(id) else { return say(0, -30) };
    let it = reqs.iter().map(|r| (r.off / 4096, unsafe { core::slice::from_raw_parts(r.buf, r.len) }));
    match drivers::blkdev::raw_write_batch(dev as usize, it, &o) {
        Ok(()) => 0,
        Err((i, e)) => say(i, match e { RawWriteErr::OutOfRange => -22, RawWriteErr::NoDevice => -6, e => write_errno(e) }),
    }
}

#[no_mangle]
pub extern "C" fn kapi_blk_caps(dev: u64) -> u32 {
    let d = dev as usize;
    (if drivers::blkdev::queues(d) { KBC_QUEUES } else { 0 }) | (if drivers::blkdev::discard_info(d).is_some() { KBC_DISCARD } else { 0 })
}

#[no_mangle]
pub extern "C" fn kapi_blk_discard_info(dev: u64, out: *mut KBlkDiscard) -> i32 {
    if out.is_null() { return -22; }
    let Some([unit, first, max]) = drivers::blkdev::discard_info(dev as usize) else { return -95 };
    unsafe { *out = KBlkDiscard { unit, first, max }; }
    0
}

#[no_mangle]
pub extern "C" fn kapi_blk_discard(dev: u64, off: u64, len: u64, id: i64, ask: Option<KBlkDiscardAsk>, ctx: usize) -> i32 {
    use drivers::{blkdev::RawWriteErr, blockdev::BlkErr};
    let Some(o) = fence_of(id) else { return -30 };
    let no = core::cell::Cell::new(false);
    let ok = |at, n| { let y = ask.map_or(true, |f| unsafe { f(ctx, at, n) } != 0); no.set(!y); y };
    match drivers::blkdev::raw_discard_by(dev as usize, off, len, &ok, Some(&o)) {
        Ok(()) => 0,
        Err(RawWriteErr::Fenced) if no.get() => -13,
        Err(RawWriteErr::Io(BlkErr::Unsupported)) => -95,
        Err(RawWriteErr::OutOfRange) => -22,
        Err(RawWriteErr::NoDevice) => -6,
        Err(e) => write_errno(e),
    }
}

#[no_mangle]
pub extern "C" fn kapi_blk_flush(dev: u64) -> i32 { if drivers::blkdev::flush(dev as usize) { 0 } else { -5 } }

use mm::slab::nofail;

#[no_mangle]
pub extern "C" fn kapi_nofail_new(blocks: usize) -> usize {
    if blocks == 0 || blocks > 1024 { return 0; }
    nofail::Pool::new(blocks).map_or(0, |p| Box::into_raw(Box::new(p)) as usize)
}
#[no_mangle]
pub extern "C" fn kapi_nofail_free(pool: usize) { if pool != 0 { drop(unsafe { Box::from_raw(pool as *mut nofail::Pool) }) } }
#[no_mangle]
pub extern "C" fn kapi_nofail_refill(pool: usize) -> i32 {
    if pool == 0 { return -22; }
    if unsafe { &*(pool as *const nofail::Pool) }.refill().is_ok() { 0 } else { -12 }
}
#[no_mangle]
pub extern "C" fn kapi_nofail_coalesce(pool: usize, ms: u64) -> u64 { if pool == 0 { 0 } else { unsafe { &*(pool as *const nofail::Pool) }.coalesce(ms) } }
#[no_mangle]
pub extern "C" fn kapi_nofail_state() -> u32 {
    (if nofail::in_scope() { KNF_IN } else { 0 }) | (if nofail::can_scope() { KNF_CAN } else { 0 })
}
#[no_mangle]
pub extern "C" fn kapi_nofail_enter(pool: usize, min: usize, min_hi: usize) -> usize {
    if pool == 0 || kapi_nofail_state() != KNF_CAN { return 0; }
    nofail::scope_hi(unsafe { &*(pool as *const nofail::Pool) }, min, min_hi).map_or(0, |s| s.into_raw())
}
#[no_mangle]
pub extern "C" fn kapi_nofail_exit(token: usize) { nofail::exit_raw(token); }
