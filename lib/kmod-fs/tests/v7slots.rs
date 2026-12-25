//! ABI v7 (lane xfsw3): the `finish` and `page_mkwrite` slots, the `KFSI_MKWRITE` opt-in, the fallbacks of a table without them,
//! and the shim over a filesystem that wants them.
use fscore::testfs::RamFs;
use fscore::*;
use kmod_fs::abi::*;
use kmod_fs::adapter::ModFs;
use kmod_fs::shim::OPS;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Arc;

extern "C" fn info(_sb: usize, out: *mut KFsInfo) { unsafe { *out = KFsInfo::default(); } }
extern "C" fn info_mk(_sb: usize, out: *mut KFsInfo) { unsafe { *out = KFsInfo { flags: KFSI_MKWRITE, ..KFsInfo::default() }; } }
extern "C" fn kill(_sb: usize) {}
static MK: AtomicU64 = AtomicU64::new(0);
extern "C" fn mkw(_sb: usize, ino: u64, pg: u64) -> i32 { MK.store(ino * 1000 + pg, SeqCst); if pg == 9 { -28 } else { 0 } }
extern "C" fn fin(_sb: usize) -> i32 { -5 }

fn table(i: extern "C" fn(usize, *mut KFsInfo)) -> KFsOps {
    let mut o = KFsOps::EMPTY;
    o.info = Some(i); o.kill_sb = Some(kill);
    o
}

#[test]
fn page_mkwrite_is_opt_in_and_errors_pass() {
    let mut t = table(info_mk);
    t.page_mkwrite = Some(mkw);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v7mk", KSb { ops, sb: 0x7100 }, None).unwrap();
    assert!(fs.wants_page_mkwrite());
    assert_eq!(fs.page_mkwrite(Ino(3), 4, &Cx::root()), Ok(()));
    assert_eq!(MK.load(SeqCst), 3004);
    assert_eq!(fs.page_mkwrite(Ino(3), 9, &Cx::root()), Err(ENOSPC), "ENOSPC reaches the caller (SIGBUS)");
    // negative control: a slot without the info flag is never called
    let mut t = table(info);
    t.page_mkwrite = Some(mkw);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v7nomk", KSb { ops, sb: 0x7200 }, None).unwrap();
    MK.store(0, SeqCst);
    assert!(!fs.wants_page_mkwrite());
    assert_eq!(fs.page_mkwrite(Ino(3), 9, &Cx::root()), Ok(()));
    assert_eq!(MK.load(SeqCst), 0);
    // the flag without the slot (an old table) is not "wants"
    let ops = Box::leak(Box::new(table(info_mk)));
    let fs = ModFs::new("v7noslot", KSb { ops, sb: 0x7300 }, None).unwrap();
    assert!(!fs.wants_page_mkwrite());
}

#[test]
fn finish_slot_and_fallback() {
    let mut t = table(info);
    t.finish = Some(fin);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v7fin", KSb { ops, sb: 0x7400 }, None).unwrap();
    assert_eq!(fs.finish(), Err(EIO));
    let ops = Box::leak(Box::new(table(info)));
    let fs = ModFs::new("v7fin2", KSb { ops, sb: 0x7500 }, None).unwrap();
    assert_eq!(fs.finish(), Ok(()), "an empty slot has nothing to finish");
}

#[test]
fn shim_forwards_both_to_the_filesystem() {
    let ram = RamFs::new();
    ram.probe.mkwrite_on.store(true, SeqCst);
    let ram: Arc<dyn Fs> = ram;
    let sb = Box::into_raw(Box::new(ram)) as usize;
    let fs = ModFs::new("v7shim", KSb { ops: &OPS, sb }, None).unwrap();
    assert!(fs.wants_page_mkwrite(), "the shim declares KFSI_MKWRITE for a filesystem that wants it");
    assert_eq!(fs.page_mkwrite(Ino(1), 2, &Cx::root()), Ok(()));
    assert_eq!(fs.finish(), Ok(()));
    let ram2: Arc<dyn Fs> = RamFs::new();
    let sb2 = Box::into_raw(Box::new(ram2)) as usize;
    let fs2 = ModFs::new("v7shim2", KSb { ops: &OPS, sb: sb2 }, None).unwrap();
    assert!(!fs2.wants_page_mkwrite());
}

extern "C" fn shown(sb: usize, ino: u64) -> u64 { ino - INO_ALIAS + sb as u64 }

#[test]
fn stat_ino_slot_and_fallback() {
    let mut t = table(info);
    t.stat_ino = Some(shown);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v7si", KSb { ops, sb: 0x7300 }, None).unwrap();
    assert_eq!(fs.stat_ino(Ino(INO_ALIAS | 5)), 0x7305);
    let ops = Box::leak(Box::new(table(info)));
    let fs = ModFs::new("v7si0", KSb { ops, sb: 0x7400 }, None).unwrap();
    assert_eq!(fs.stat_ino(Ino(INO_ALIAS | 5)), INO_ALIAS | 5);
}

#[test]
fn direct_open_is_opt_in() {
    extern "C" fn info_direct(_sb: usize, out: *mut KFsInfo) { unsafe { *out = KFsInfo { flags: KFSI_DIRECT, ..KFsInfo::default() }; } }
    let ops = Box::leak(Box::new(table(info_direct)));
    assert!(ModFs::new("v7dir", KSb { ops, sb: 0x7600 }, None).unwrap().direct_open());
    // through the shim: a filesystem that does not ask for it does not get it
    let ram: Arc<dyn Fs> = RamFs::new();
    let sb = Box::into_raw(Box::new(ram)) as usize;
    assert!(!ModFs::new("v7nodir", KSb { ops: &OPS, sb }, None).unwrap().direct_open());
}

static MAPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
extern "C" fn mapped(sb: usize, ino: u64) { MAPPED.store(sb as u64 + ino, std::sync::atomic::Ordering::SeqCst); }

#[test]
fn map_direct_slot_and_fallback() {
    let mut t = table(info);
    t.map_direct = Some(mapped);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v7md", KSb { ops, sb: 0x7700 }, None).unwrap();
    fs.map_direct(Ino(5));
    let ops = Box::leak(Box::new(table(info)));
    ModFs::new("v7md0", KSb { ops, sb: 0x7800 }, None).unwrap().map_direct(Ino(9)); // an empty slot does nothing
    assert_eq!(MAPPED.load(std::sync::atomic::Ordering::SeqCst), 0x7705);
}

extern "C" fn behind(sb: usize, fh: u64, pid: *mut u32, fd: *mut u64) -> i32 {
    if fh == 0 { return 0; }
    unsafe { *pid = sb as u32; *fd = fh + 1; }
    1
}

#[test]
fn backing_fd_slot_and_fallback() {
    let mut t = table(info);
    t.backing_fd = Some(behind);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v7bf", KSb { ops, sb: 0x7b00 }, None).unwrap();
    assert_eq!((fs.backing_fd(Fh(6)), fs.backing_fd(Fh(0))), (Some((0x7b00, 7)), None));
    let ops = Box::leak(Box::new(table(info)));
    assert_eq!(ModFs::new("v7bf0", KSb { ops, sb: 0x7c00 }, None).unwrap().backing_fd(Fh(6)), None);
}

extern "C" fn rd(_sb: usize, _ino: u64, _fh: u64, _off: u64, _dst: *mut u8, _len: usize, _cx: *const Cx) -> i64 { 1 }
extern "C" fn wr(_sb: usize, _ino: u64, _fh: u64, _off: u64, _src: *const u8, _len: usize, _cx: *const Cx) -> i64 { 2 }
extern "C" fn rd_od(sb: usize, ino: u64, fh: u64, off: u64, _dst: *mut u8, len: usize, _cx: *const Cx) -> i64 { if off == 9 { return -5; } (sb as u64 + ino + fh + off + len as u64) as i64 }
extern "C" fn wr_od(sb: usize, ino: u64, fh: u64, off: u64, _src: *const u8, len: usize, _cx: *const Cx) -> i64 { if off == 9 { return -28; } 1 + (sb as u64 + ino + fh + off + len as u64) as i64 }

#[test]
fn odirect_slots_and_fallback() {
    let mut t = table(info);
    t.read_file = Some(rd); t.write_file = Some(wr);
    t.read_file_odirect = Some(rd_od); t.write_file_odirect = Some(wr_od);
    let fs = ModFs::new("v7od", KSb { ops: Box::leak(Box::new(t)), sb: 0x7000 }, None).unwrap();
    let (mut b, cx) = ([0u8; 4], Cx::root());
    let p = b.as_mut_ptr();
    assert_eq!(fs.read_file_odirect(Ino(0x100), Fh(0x20), 8, p, 4, &cx), Ok(0x712c));
    assert_eq!(fs.write_file_odirect(Ino(0x100), Fh(0x20), 8, p, 4, &cx), Ok(0x712d));
    assert_eq!(fs.read_file_odirect(Ino(1), Fh(1), 9, p, 4, &cx), Err(Errno(5)));
    assert_eq!(fs.write_file_odirect(Ino(1), Fh(1), 9, p, 4, &cx), Err(Errno(28)));
    assert_eq!((fs.read_file(Ino(1), Fh(1), 9, p, 4, &cx), fs.write_file(Ino(1), Fh(1), 9, p, 4, &cx)), (Ok(1), Ok(2)));
    let mut t = table(info);
    t.read_file = Some(rd); t.write_file = Some(wr);
    let fs = ModFs::new("v7od0", KSb { ops: Box::leak(Box::new(t)), sb: 0x7100 }, None).unwrap();
    assert_eq!((fs.read_file_odirect(Ino(1), Fh(1), 9, p, 4, &cx), fs.write_file_odirect(Ino(1), Fh(1), 9, p, 4, &cx)), (Ok(1), Ok(2)));
}

extern "C" fn sample(sb: usize, ino: u64) -> u32 { sb as u32 + ino as u32 }
extern "C" fn late(_sb: usize, _ino: u64, since: *mut u32) -> i32 { unsafe { if *since == 4 { return 0; } *since = 4; } -28 }

#[test]
fn late_error_slots_and_fallback() {
    let mut t = table(info);
    t.late_sample = Some(sample);
    t.late_error = Some(late);
    let ops = Box::leak(Box::new(t));
    let fs = ModFs::new("v7le", KSb { ops, sb: 0x7900 }, None).unwrap();
    let mut s = fs.late_sample(Ino(5));
    assert_eq!(s, 0x7905);
    assert_eq!(fs.late_error(Ino(5), &mut s), Err(Errno(28)));
    assert_eq!((s, fs.late_error(Ino(5), &mut s)), (4, Ok(())));
    let ops = Box::leak(Box::new(table(info)));
    let fs = ModFs::new("v7le0", KSb { ops, sb: 0x7a00 }, None).unwrap();
    assert_eq!((fs.late_sample(Ino(5)), fs.late_error(Ino(5), &mut s)), (0, Ok(())));
}
