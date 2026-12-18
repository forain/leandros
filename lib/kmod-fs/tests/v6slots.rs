//! ABI v6: the `_x` slots and the `KPostAttrs` size handshake (through the shim over RamFs), fallbacks of a v5-sized table,
//! `ATTR_GATED` scrub, `gate` / `fallocate_fh` / `invalidate` / `getattr_acl` / `drop_block_caches_counted` marshalling,
//! the version word and the deferred last reference (rule U7).
use fscore::testfs::RamFs;
use fscore::*;
use kmod_fs::abi::*;
use kmod_fs::adapter::{copy_ops, enter_callback, reap_deferred, set_task_hook, ModFs};
use kmod_fs::shim::{export_type, OPS};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::Arc;

fn ram_modfs(name: &'static str) -> ModFs {
    let ram: Arc<dyn Fs> = RamFs::new();
    let sb = Box::into_raw(Box::new(ram)) as usize;
    ModFs::new(name, KSb { ops: &OPS, sb }, None).unwrap()
}

#[test]
fn post_attrs_flow_through_the_shim() {
    let fs = ram_modfs("v6ram");
    let cx = Cx::root();
    let (e, pa) = fs.create_x(Ino(1), b"d", NewNode::Dir, 0o755, &cx).unwrap();
    assert!(pa.dir.is_some() && pa.dir2.is_none() && pa.victim.is_none());
    let d = e.ino;
    let (_, pa) = fs.create_x(Ino(1), b"f", NewNode::Reg, 0o644, &cx).unwrap();
    assert!(pa.dir.unwrap().is_dir());
    let (_, _, pa) = fs.create_open_x(Ino(1), b"g", 0o644, 0, &cx).unwrap();
    assert!(pa.dir.is_none(), "RamFs has no create_open_x: the default, no post attributes");
    let (_, pa) = fs.link_x(e.ino, Ino(1), b"dl", &cx).map_or_else(|_| (e, PostAttrs::NONE), |x| x);
    let _ = pa;
    let pa = fs.rename_x(Ino(1), b"f", d, b"f2", RenameFlags(0), &cx).unwrap();
    assert!(pa.dir.is_some() && pa.dir2.is_some());
    let pa = fs.unlink_x(d, b"f2", false, &cx).unwrap();
    assert!(pa.dir.is_some());
    assert_eq!(fs.unlink_x(d, b"nope", false, &cx).unwrap_err(), ENOENT);
}

#[repr(C, align(16))]
struct Buf([u8; 512]);

#[test]
fn kpostattrs_size_handshake() {
    let fs_sb = Box::into_raw(Box::new(RamFs::new() as Arc<dyn Fs>)) as usize;
    let cx = Cx::root();
    let (asz, full) = (core::mem::size_of::<Attr>(), core::mem::size_of::<KPostAttrs>());
    let dir_end = core::mem::offset_of!(KPostAttrs, dir) + asz;
    let name = b"a";
    let kn = KNewNode { kind: KNN_DIR, _pad: 0, rdev: 0, target: std::ptr::null(), tlen: 0 };
    let mut ent = unsafe { std::mem::zeroed::<Entry>() };
    // a caller that knows only `dir`: dir valid, dir2/victim parts untouched
    let mut buf = Buf([0xA5u8; 512]);
    assert!(full < buf.0.len());
    let p = buf.0.as_mut_ptr() as *mut KPostAttrs;
    unsafe { (*p).size = dir_end as u32; (*p).valid = 0; }
    assert_eq!((OPS.create_x.unwrap())(fs_sb, 1, name.as_ptr(), 1, &kn, 0o755, &cx, &mut ent, p), 0);
    unsafe { assert_eq!((*p).size as usize, dir_end); assert_eq!((*p).valid, KPA_DIR); }
    assert!(buf.0[dir_end..full].iter().all(|&b| b == 0xA5), "bytes past the caller's size were written");
    // a caller that stops before `dir`: nothing valid
    let mut buf = Buf([0xA5u8; 512]);
    let p = buf.0.as_mut_ptr() as *mut KPostAttrs;
    unsafe { (*p).size = 16; (*p).valid = 0; }
    assert_eq!((OPS.unlink_x.unwrap())(fs_sb, 1, name.as_ptr(), 1, 1, &cx, p), 0);
    unsafe { assert_eq!((*p).valid, 0); }
    assert!(buf.0[16..full].iter().all(|&b| b == 0xA5));
    // a caller with the full layout gets everything the filesystem has
    let mut k = unsafe { std::mem::zeroed::<KPostAttrs>() };
    k.size = full as u32;
    assert_eq!((OPS.create_x.unwrap())(fs_sb, 1, name.as_ptr(), 1, &kn, 0o755, &cx, &mut ent, &mut k), 0);
    assert_eq!(k.valid & KPA_DIR, KPA_DIR);
}

extern "C" fn info(_sb: usize, out: *mut KFsInfo) { unsafe { *out = KFsInfo::default(); } }
extern "C" fn info_gate(_sb: usize, out: *mut KFsInfo) { unsafe { *out = KFsInfo { flags: KFSI_GATE, ..KFsInfo::default() }; } }
extern "C" fn kill(_sb: usize) {}
extern "C" fn getattr_gated(_sb: usize, _i: u64, a: *mut Attr) -> i32 { unsafe { (*a).attributes = ATTR_GATED | ATTR_GATE_WR | ATTR_NO_ACL; } 0 }
extern "C" fn lookup_gated(_sb: usize, _d: u64, _n: *const u8, _l: usize, _cx: *const Cx, out: *mut Entry) -> i32 {
    unsafe { let mut e = std::mem::zeroed::<Entry>(); e.attr.attributes = ATTR_GATED | ATTR_NO_ACL; *out = e; } 0
}
extern "C" fn gate(_sb: usize, ino: u64, kind: u32, flags: u32, _cx: *const Cx) -> i32 { if ino == 9 { -13 } else { (kind * 100 + flags) as i32 * 0 } }
extern "C" fn falloc(_sb: usize, _i: u64, mode: u32, _o: u64, _l: u64) -> i32 { -(mode as i32) }
extern "C" fn falloc_fh(_sb: usize, _i: u64, fh: u64, _m: u32, _o: u64, _l: u64, _cx: *const Cx) -> i32 { -(fh as i32) }
static INVAL: AtomicU32 = AtomicU32::new(0);
extern "C" fn inval(_sb: usize, ino: u64, off: u64, len: u64) { INVAL.store((ino + off + len) as u32, SeqCst); }
extern "C" fn gacl(_sb: usize, ino: u64, a: *mut Attr, ttl: *mut u64, sink: *const KSink) -> i32 {
    unsafe { (*a).size = ino; *ttl = 5; }
    match ino { 1 => 1, 2 => 0, 3 => { let s = unsafe { &*sink }; (s.push)(s.ctx, b"acl".as_ptr(), 3); 2 } _ => -5 }
}
extern "C" fn dbcc(_sb: usize, d: *mut u64, k: *mut u64) { unsafe { *d = 3; *k = 4; } }

fn table(gate_slot: bool) -> KFsOps {
    let mut o = KFsOps::EMPTY;
    o.info = Some(if gate_slot { info_gate } else { info }); o.kill_sb = Some(kill); o.getattr = Some(getattr_gated); o.lookup = Some(lookup_gated);
    o.fallocate = Some(falloc);
    if gate_slot { o.gate = Some(gate); }
    o
}

#[test]
fn gated_bits_need_a_gate_slot() {
    let ops = Box::leak(Box::new(table(false)));
    let fs = ModFs::new("v6g0", KSb { ops, sb: 0x6000 }, None).unwrap();
    let a = fs.getattr(Ino(1)).unwrap();
    assert_eq!(a.attributes, ATTR_NO_ACL, "ATTR_GATED/GATE_WR scrubbed, the rest kept");
    assert_eq!(fs.lookup(Ino(1), b"x", &Cx::root()).unwrap().attr.attributes, ATTR_NO_ACL);
    assert!(fs.gate(Ino(9), Access::Search, &Cx::root()).is_ok(), "no slot: allowed");

    let ops = Box::leak(Box::new(table(true)));
    let fs = ModFs::new("v6g1", KSb { ops, sb: 0x6001 }, None).unwrap();
    assert_eq!(fs.getattr(Ino(1)).unwrap().attributes, ATTR_GATED | ATTR_GATE_WR | ATTR_NO_ACL);
    assert_eq!(fs.gate(Ino(9), Access::Open(3), &Cx::root()).unwrap_err(), EACCES);
    assert!(fs.gate(Ino(8), Access::Follow, &Cx::root()).is_ok());
}

#[test]
fn v5_sized_table_keeps_the_defaults() {
    let mut t = table(true);
    t.size = core::mem::offset_of!(KFsOps, create_x) as u32;
    let ops = Box::leak(Box::new(copy_ops(&t)));
    let fs = ModFs::new("v5old", KSb { ops, sb: 0x6002 }, None).unwrap();
    let cx = Cx::root();
    assert!(fs.gate(Ino(9), Access::Search, &cx).is_ok(), "gate slot beyond size: empty");
    assert_eq!(fs.getattr(Ino(1)).unwrap().attributes, ATTR_NO_ACL, "and so scrubbed");
    assert!(fs.getattr_acl(Ino(1)).is_none());
    assert_eq!(fs.drop_block_caches_counted(), (0, 0));
    assert_eq!(fs.fallocate_fh(Ino(1), Fh(7), 2, 0, 1, &cx).unwrap_err(), Errno(2), "falls back to fallocate (no handle)");
    assert_eq!(fs.create_x(Ino(1), b"x", NewNode::Reg, 0o644, &cx).unwrap_err(), EROFS, "falls back to create (empty here)");
    assert_eq!(fs.unlink_x(Ino(1), b"x", false, &cx).unwrap_err(), EROFS);
    assert_eq!(fs.rename_x(Ino(1), b"x", Ino(1), b"y", RenameFlags(0), &cx).unwrap_err(), EROFS);
    fs.invalidate(Ino(1), 0, 0);
    assert!(!fs.direct() && !fs.flush_back());
}

#[test]
fn v6_slots_marshal() {
    let mut t = table(true);
    t.fallocate_fh = Some(falloc_fh); t.invalidate = Some(inval); t.getattr_acl = Some(gacl); t.drop_block_caches_counted = Some(dbcc);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v6t", KSb { ops, sb: 0x6003 }, None).unwrap();
    let cx = Cx::root();
    assert_eq!(fs.fallocate_fh(Ino(1), Fh(11), 0, 0, 1, &cx).unwrap_err(), Errno(11));
    fs.invalidate(Ino(10), 20, 30);
    assert_eq!(INVAL.load(SeqCst), 60);
    assert!(fs.getattr_acl(Ino(1)).is_none());
    let (a, ttl, acl) = fs.getattr_acl(Ino(2)).unwrap().unwrap();
    assert_eq!((a.size, ttl, acl), (2, 5, None));
    let (a, _, acl) = fs.getattr_acl(Ino(3)).unwrap().unwrap();
    assert_eq!((a.size, acl.as_deref()), (3, Some(&b"acl"[..])));
    assert_eq!(fs.getattr_acl(Ino(4)).unwrap().unwrap_err(), EIO);
    assert_eq!(fs.drop_block_caches_counted(), (3, 4));
}

#[test]
fn version_word() {
    let mut p = vec![];
    struct T;
    impl FsType for T {
        fn name(&self) -> &'static str { "v6v" }
        fn flags(&self) -> FsTypeFlags { FsTypeFlags(0) }
        fn params(&self) -> &'static [FsParam] { &[] }
        fn get_tree(&self, _c: &FsContext) -> R<Arc<dyn Fs>> { Err(EINVAL) }
    }
    static TY: T = T;
    let mut t = export_type(&TY, &mut p);
    assert_eq!(kfs_abi_of(&t), KFS_ABI);
    assert_eq!(KFS_ABI >> 16, KFS_ABI_MAJOR);
    assert_eq!(KFS_ABI & 0xffff, KfsSlots::count());
    // a table that stops before `abi` reads as 1.0
    t.size = core::mem::offset_of!(KFsTypeOps, abi) as u32;
    t.abi = 0x7777_0000;
    assert_eq!(kfs_abi_of(&t), 1 << 16);
}
struct KfsSlots;
impl KfsSlots { fn count() -> u32 { KFsOps::SLOT_NAMES.len() as u32 } }

thread_local! { static TID: std::cell::Cell<usize> = std::cell::Cell::new(0); }
static NEXT_TID: AtomicU32 = AtomicU32::new(1);
fn tid() -> usize {
    TID.with(|t| { if t.get() == 0 { t.set(NEXT_TID.fetch_add(1, SeqCst) as usize); } t.get() })
}
static KILLS: AtomicU32 = AtomicU32::new(0);
static KILLED_IN_CB: AtomicU32 = AtomicU32::new(0);
extern "C" fn kill_counting(_sb: usize) {
    KILLS.fetch_add(1, SeqCst);
    if kmod_fs::adapter::in_callback() { KILLED_IN_CB.fetch_add(1, SeqCst); }
}

/// U7: another thread unmounts (drops its reference) while a module callback holds the last-but-one; the callback's own
/// release is the last one. `kill_sb` must not run inside the callback; it runs from `reap_deferred`.
#[test]
fn kill_sb_never_runs_inside_a_module_callback() {
    set_task_hook(tid);
    KILLS.store(0, SeqCst); KILLED_IN_CB.store(0, SeqCst);
    let mut t = table(false);
    t.kill_sb = Some(kill_counting);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v6u7", KSb { ops, sb: 0x6700 }, None).unwrap();
    let holder: Arc<dyn Fs> = Arc::new(fs);
    let cb_ref = holder.clone();
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let t1 = std::thread::spawn(move || {
        let _g = enter_callback();   // the module is inside kapi_serve_*
        held_tx.send(()).unwrap();
        go_rx.recv().unwrap();       // the unmount happens now
        drop(cb_ref);                // last reference, dropped under the callback
        assert_eq!(KILLS.load(SeqCst), 0, "kill_sb ran nested in the module callback");
    });
    held_rx.recv().unwrap();
    std::thread::spawn(move || drop(holder)).join().unwrap(); // umount's reference
    assert_eq!(KILLS.load(SeqCst), 0);
    go_tx.send(()).unwrap();
    t1.join().unwrap();
    assert_eq!(KILLS.load(SeqCst), 0, "still deferred after the callback returned");
    assert_eq!(kmod_fs::adapter::deferred_pending(), 1);
    reap_deferred();
    assert_eq!(KILLS.load(SeqCst), 1);
    assert_eq!(KILLED_IN_CB.load(SeqCst), 0);
}

#[test]
fn bound_entry_removed_when_the_superblock_goes() {
    use kmod_fs::adapter::bound_serve;
    let ops = Box::leak(Box::new(table(false)));
    let fs = ModFs::new("v6b", KSb { ops, sb: 0x6100 }, None).unwrap();
    let live: Arc<dyn std::any::Any + Send + Sync> = Arc::new(1u32);
    fs.bind_serve(Arc::downgrade(&live));
    assert!(bound_serve(0x6100).is_some());
    drop(fs);
    assert!(bound_serve(0x6100).is_none(), "a stale sb must not resolve while the Serve is still alive");
    // a later mount at the same address starts clean
    let ops = Box::leak(Box::new(table(false)));
    let fs2 = ModFs::new("v6b2", KSb { ops, sb: 0x6100 }, None).unwrap();
    assert!(bound_serve(0x6100).is_none());
    drop(fs2);
}

extern "C" fn getattr_gate_wr(_sb: usize, _i: u64, a: *mut Attr) -> i32 { unsafe { (*a).attributes = ATTR_GATE_WR; } 0 }

/// A shim module that does not declare KFSI_GATE cannot make the kernel skip the write-mode check via ATTR_GATE_WR.
#[test]
fn gate_is_opt_in_through_the_shim() {
    // Shim over RamFs: has_gate() is false, so the flag is absent and gate bits are scrubbed.
    let fs = ram_modfs("v6optin");
    let mut k = KFsInfo::default();
    (OPS.info.unwrap())(Box::into_raw(Box::new(RamFs::new() as Arc<dyn Fs>)) as usize, &mut k);
    assert_eq!(k.flags & KFSI_GATE, 0);
    // A table with a gate slot but no KFSI_GATE returns ATTR_GATE_WR: scrubbed, so the check applies.
    let mut t = table(true);
    t.info = Some(info);
    t.getattr = Some(getattr_gate_wr);
    let ops = Box::leak(Box::new(t));
    let g = ModFs::new("v6optin2", KSb { ops, sb: 0x6800 }, None).unwrap();
    assert_eq!(g.getattr(Ino(1)).unwrap().attributes & (ATTR_GATED | ATTR_GATE_WR), 0);
    assert!(g.gate(Ino(9), Access::Search, &Cx::root()).is_ok(), "no flag: the gate slot is not consulted");
    // With the flag the bit survives.
    let mut t = table(true);
    t.getattr = Some(getattr_gate_wr);
    let ops = Box::leak(Box::new(t));
    let g = ModFs::new("v6optin3", KSb { ops, sb: 0x6801 }, None).unwrap();
    assert_eq!(g.getattr(Ino(1)).unwrap().attributes, ATTR_GATE_WR);
    drop(fs);
}
