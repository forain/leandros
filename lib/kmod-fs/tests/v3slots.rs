//! ABI v3 slots: a hand-built module table fills only the v3 slots; the adapter marshals each one
//! and a v2-sized table leaves them at the trait defaults. Also the serve-binding registry.
use fscore::*;
use kmod_fs::abi::*;
use kmod_fs::adapter::{bound_serve, ModFs};
use std::sync::Arc;

extern "C" fn info(_sb: usize, out: *mut KFsInfo) { unsafe { *out = KFsInfo::default(); } }
extern "C" fn kill(_sb: usize) {}
extern "C" fn create_open(_sb: usize, dir: u64, _n: *const u8, nlen: usize, mode: u32, flags: u32, _cx: *const Cx, out: *mut Entry, ret: *mut KCreateOpen) -> i32 {
    if nlen == 0 { return -17; }
    unsafe { let mut e = unsafe { std::mem::zeroed::<Entry>() }; e.ino = Ino(dir + 100); e.attr.mode = mode; *out = e; *ret = KCreateOpen { fh: 77, open_flags: flags, has_open: (nlen == 1) as u32 }; }
    0
}
extern "C" fn poll(_sb: usize, ino: u64, fh: u64, ev: u32) -> i64 { if ino == 0 { -5 } else { (ev & 1) as i64 + fh as i64 } }
extern "C" fn ioctl(_sb: usize, _i: u64, _f: u64, cmd: u32, a: *mut KIoctlArg) -> i64 {
    let a = unsafe { &mut *a };
    assert!(a.cap >= a.len && a.cap >= 4);
    let d = unsafe { std::slice::from_raw_parts_mut(a.data, a.cap) };
    for b in d[..a.len].iter_mut() { *b ^= 0xff; }
    d[a.len] = 9; a.len += 1;
    if cmd == 1 { -25 } else { a.user as i64 }
}
extern "C" fn seek(_sb: usize, _i: u64, _f: u64, off: u64, whence: u32, size: u64, _cx: *const Cx, out: *mut u64) -> i32 {
    if off >= size { return -6; }
    unsafe { *out = off + whence as u64; } 0
}
extern "C" fn rdirect(_sb: usize, _i: u64, _f: u64, off: u64, dst: *mut u8, len: usize) -> i64 { unsafe { std::ptr::write_bytes(dst, off as u8, len); } len as i64 }
extern "C" fn wdirect(_sb: usize, _i: u64, _f: u64, _off: u64, _src: *const u8, len: usize) -> i64 { len as i64 - 1 }
extern "C" fn wpages(_sb: usize, _i: u64, p: *const KDirtyPage, n: usize) -> i32 {
    let v = unsafe { std::slice::from_raw_parts(p, n) };
    if n == 2 && v[1].pgoff == 5 && v[1].len == 4096 { 0 } else { -5 }
}
extern "C" fn gattr(_sb: usize, ino: u64, a: *mut Attr, ttl: *mut u64) -> i32 { unsafe { (*a).size = ino; *ttl = 1234; } 0 }
extern "C" fn look2(_sb: usize, dir: u64, _n: *const u8, nlen: usize, _cx: *const Cx, out: *mut Entry, neg: *mut KNegTtl) -> i32 {
    match nlen {
        0 => { unsafe { let mut e = unsafe { std::mem::zeroed::<Entry>() }; e.ino = Ino(dir); *out = e; } 0 }
        1 => { unsafe { *neg = KNegTtl { ttl_ns: 42, has_ttl: 1, _pad: 0 }; } 1 }
        2 => { unsafe { *neg = KNegTtl::default(); } 1 }
        _ => -13,
    }
}

static BOUND_SB: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
extern "C" fn bound(sb: usize) { BOUND_SB.store(sb, std::sync::atomic::Ordering::SeqCst); }

fn table() -> KFsOps {
    let mut o = KFsOps::EMPTY;
    o.info = Some(info); o.kill_sb = Some(kill);
    o.create_open = Some(create_open); o.poll = Some(poll); o.ioctl = Some(ioctl); o.seek_data_hole = Some(seek);
    o.read_direct = Some(rdirect); o.write_direct = Some(wdirect); o.writepages = Some(wpages);
    o.serve_bound = Some(bound); o.getattr_ttl = Some(gattr); o.lookup2 = Some(look2);
    o
}

#[test]
fn v3_slots_marshal() {
    let ops = Box::leak(Box::new(table()));
    let fs = ModFs::new("v3t", KSb { ops, sb: 0x1000 }, None).unwrap();
    let cx = Cx::root();
    let (e, o) = fs.create_open(Ino(3), b"a", 0o640, 2, &cx).unwrap();
    assert_eq!((e.ino, e.attr.mode, o), (Ino(103), 0o640, Some((Fh(77), OpenFlags(2)))));
    assert!(fs.create_open(Ino(3), b"ab", 0o640, 2, &cx).unwrap().1.is_none());
    assert_eq!(fs.create_open(Ino(3), b"", 0, 0, &cx).unwrap_err(), Errno(17));
    assert_eq!(fs.poll(Ino(1), Fh(2), 5).unwrap(), 3);
    assert_eq!(fs.poll(Ino(0), Fh(2), 5).unwrap_err(), Errno(5));
    let mut a = IoctlArg { data: vec![1, 2], user: 99, pid: 7 };
    assert_eq!(fs.ioctl(Ino(1), Fh(1), 0, &mut a).unwrap(), 99);
    assert_eq!(a.data, vec![0xfe, 0xfd, 9]);
    assert_eq!(fs.ioctl(Ino(1), Fh(1), 1, &mut a).unwrap_err(), Errno(25));
    assert_eq!(fs.seek_data_hole(Ino(1), Fh(1), 10, 4, 100, &cx).unwrap(), 14);
    assert_eq!(fs.seek_data_hole(Ino(1), Fh(1), 100, 4, 100, &cx).unwrap_err(), Errno(6));
    let mut b = [0u8; 8];
    assert_eq!(fs.read_direct(Ino(1), Fh(1), 7, &mut b).unwrap(), 8);
    assert_eq!(b, [7u8; 8]);
    assert_eq!(fs.write_direct(Ino(1), Fh(1), 0, &b).unwrap(), 7);
    let pg = [DirtyPage { pgoff: 1, frame_va: 0x1000, len: 4096 }, DirtyPage { pgoff: 5, frame_va: 0x2000, len: 4096 }];
    assert!(fs.writepages(Ino(1), &pg).is_ok());
    assert!(fs.writepages(Ino(1), &pg[..1]).is_err());
    assert_eq!(fs.getattr_ttl(Ino(55)).unwrap(), (Attr { size: 55, ..Attr::default() }, 1234));
    assert!(matches!(fs.lookup2(Ino(9), b"", &cx).unwrap(), Lookup::Pos(e) if e.ino == Ino(9)));
    assert!(matches!(fs.lookup2(Ino(9), b"x", &cx).unwrap(), Lookup::Neg(Some(42))));
    assert!(matches!(fs.lookup2(Ino(9), b"xy", &cx).unwrap(), Lookup::Neg(None)));
    assert_eq!(fs.lookup2(Ino(9), b"xyz", &cx).err(), Some(Errno(13)));
}

#[test]
fn v2_sized_table_keeps_defaults() {
    let mut t = table();
    t.size = core::mem::offset_of!(KFsOps, create_open) as u32;
    let ops = Box::leak(Box::new(kmod_fs::adapter::copy_ops(&t)));
    let fs = ModFs::new("v2t", KSb { ops, sb: 0x2000 }, None).unwrap();
    let cx = Cx::root();
    assert_eq!(fs.poll(Ino(1), Fh(1), 5).unwrap(), 5 & (POLLIN | POLLOUT));
    assert_eq!(fs.ioctl(Ino(1), Fh(1), 0, &mut IoctlArg { data: vec![], user: 0, pid: 0 }).unwrap_err(), ENOTTY);
    assert_eq!(fs.read_direct(Ino(1), Fh(1), 0, &mut [0u8; 1]).unwrap_err(), EOPNOTSUPP);
    assert_eq!(fs.writepages(Ino(1), &[]).unwrap_err(), EOPNOTSUPP);
    assert_eq!(fs.seek_data_hole(Ino(1), Fh(1), 0, 3, 10, &cx).unwrap(), 0);
    assert_eq!(fs.getattr_ttl(Ino(1)).unwrap_err(), EOPNOTSUPP);
}

#[test]
fn serve_binding_follows_the_superblock() {
    let ops = Box::leak(Box::new(table()));
    let fs = ModFs::new("v3b", KSb { ops, sb: 0x3000 }, None).unwrap();
    assert!(bound_serve(0x3000).is_none());
    let live: Arc<dyn std::any::Any + Send + Sync> = Arc::new(7u32);
    fs.bind_serve(Arc::downgrade(&live));
    assert_eq!(BOUND_SB.load(std::sync::atomic::Ordering::SeqCst), 0x3000);
    assert_eq!(*bound_serve(0x3000).unwrap().downcast::<u32>().unwrap(), 7);
    drop(live);
    assert!(bound_serve(0x3000).is_none());
    let live: Arc<dyn std::any::Any + Send + Sync> = Arc::new(8u32);
    fs.bind_serve(Arc::downgrade(&live));
    drop(fs);
    assert!(bound_serve(0x3000).is_none());
}
