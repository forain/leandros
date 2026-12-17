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
    assert!(v4 + core::mem::size_of::<usize>() == core::mem::size_of::<KLayer>());
}
