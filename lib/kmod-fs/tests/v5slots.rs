//! ABI v5: `map_target` marshalling (target / none / -errno / bad kind), a v4-sized table keeps `Ok(None)`,
//! and the size handshake of `KLayer` (a v4-sized write leaves the bytes after `offset_of!(real)` alone).
use fscore::*;
use kmod_fs::abi::*;
use kmod_fs::adapter::ModFs;

extern "C" fn info(_sb: usize, out: *mut KFsInfo) { unsafe { *out = KFsInfo::default(); } }
extern "C" fn kill(_sb: usize) {}
extern "C" fn mt(_sb: usize, ino: u64, fh: u64, shared: u32, out: *mut KRealTarget) -> i32 {
    match ino {
        1 => { unsafe { *out = KRealTarget { size: 24, kind: KRT_INO, port: 7 + shared, sb: 9, ino: fh }; } 0 }
        2 => 1,
        3 => { unsafe { *out = KRealTarget { size: 24, kind: 99, ..Default::default() }; } 0 }
        _ => -19,
    }
}

fn table() -> KFsOps {
    let mut o = KFsOps::EMPTY;
    o.info = Some(info); o.kill_sb = Some(kill); o.map_target = Some(mt);
    o
}

#[test]
fn map_target_marshals() {
    let ops = Box::leak(Box::new(table()));
    let fs = ModFs::new("v5t", KSb { ops, sb: 0x5000 }, None).unwrap();
    match fs.map_target(Ino(1), Fh(42), true).unwrap() {
        Some(stack::RealTarget::Ino { port, sb, ino }) => assert_eq!((port, sb, ino), (8, SbId(9), 42)),
        None => panic!("no target"),
    }
    assert!(fs.map_target(Ino(2), Fh(0), false).unwrap().is_none());
    assert_eq!(fs.map_target(Ino(3), Fh(0), false).unwrap_err(), Errno(5));
    assert_eq!(fs.map_target(Ino(4), Fh(0), true).unwrap_err(), Errno(19));
}

#[test]
fn v4_sized_table_has_no_target() {
    let mut t = table();
    t.size = core::mem::offset_of!(KFsOps, map_target) as u32;
    let ops = Box::leak(Box::new(kmod_fs::adapter::copy_ops(&t)));
    let fs = ModFs::new("v4t", KSb { ops, sb: 0x5100 }, None).unwrap();
    assert!(fs.map_target(Ino(1), Fh(1), true).unwrap().is_none());
}

#[test]
fn klayer_v4_prefix_leaves_the_tail() {
    let v4 = core::mem::offset_of!(KLayer, real);
    let mut canary = [0xA5u8; 256];
    assert!(core::mem::size_of::<KLayer>() <= canary.len());
    let src = [0x11u8; 256];
    unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), canary.as_mut_ptr(), v4); }
    assert!(canary[v4..core::mem::size_of::<KLayer>()].iter().all(|&b| b == 0xA5));
    // `real` directly after the v4 fields, then `run_as` and `run_always` (with its padding) as the tail.
    assert!(v4 + core::mem::size_of::<usize>() == core::mem::offset_of!(KLayer, run_as));
    assert!(core::mem::offset_of!(KLayer, run_as) + 2 * core::mem::size_of::<usize>() == core::mem::size_of::<KLayer>());
}

extern "C" fn rf(_sb: usize, ino: u64, fh: u64, off: u64, _dst: *mut u8, len: usize, _cx: *const Cx) -> i64 {
    if ino == 9 { -5 } else { (fh + off + len as u64) as i64 }
}
extern "C" fn rfile(_sb: usize, _ino: u64, _fh: u64, _off: u64, _dst: *mut u8, _len: usize, _cx: *const Cx) -> i64 { 7 }

#[test]
fn read_fault_slot_and_fallback() {
    let cx = Cx::default();
    let mut t = table();
    t.read_file = Some(rfile); t.read_fault = Some(rf);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v5rf", KSb { ops, sb: 0x5200 }, None).unwrap();
    assert_eq!(fs.read_fault(Ino(1), Fh(10), 20, core::ptr::null_mut(), 3, &cx).unwrap(), 33);
    assert_eq!(fs.read_fault(Ino(9), Fh(0), 0, core::ptr::null_mut(), 1, &cx).unwrap_err(), Errno(5));
    // an empty slot (older module) falls back to read_file
    let mut t = table();
    t.read_file = Some(rfile);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v5rf2", KSb { ops, sb: 0x5300 }, None).unwrap();
    assert_eq!(fs.read_fault(Ino(1), Fh(0), 0, core::ptr::null_mut(), 1, &cx).unwrap(), 7);
}

static FP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
extern "C" fn fpages(_sb: usize, ino: u64) { FP.store(ino, std::sync::atomic::Ordering::SeqCst); }

#[test]
fn flush_pages_slot_and_fallback() {
    let mut t = table();
    t.flush_pages = Some(fpages);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v5fp", KSb { ops, sb: 0x5400 }, None).unwrap();
    fs.flush_pages(Ino(77));
    assert_eq!(FP.load(std::sync::atomic::Ordering::SeqCst), 77);
    // an empty slot (older module) does nothing
    let ops = Box::leak(Box::new(table()));
    let fs = ModFs::new("v5fp2", KSb { ops, sb: 0x5500 }, None).unwrap();
    fs.flush_pages(Ino(5));
    assert_eq!(FP.load(std::sync::atomic::Ordering::SeqCst), 77);
}
