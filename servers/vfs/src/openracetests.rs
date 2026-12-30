//! The object an open of the tmpfs pool has found is the one its descriptor gets, whatever happens to the name in between. And an
//! open that gets no descriptor makes and empties nothing.

extern crate std;
use crate::*;
use std::boxed::Box;
use std::cell::RefCell;

std::thread_local! { static BETWEEN: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) }; }

/// Called by the open between the lookup and the descriptor, without a lock: what another thread does there.
pub fn between() {
    let f = BETWEEN.with(|b| b.borrow_mut().take());
    if let Some(f) = f { f(); }
}

const PID: u32 = 1;

/// The tests here count the files of the one pool and the descriptors of the one process.
static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn alone() -> std::sync::MutexGuard<'static, ()> { ALONE.lock().unwrap_or_else(|e| e.into_inner()) }

fn open(path: &'static [u8], flags: u32) -> i64 { reply_val(&handle_open_m(PID, path.as_ptr() as usize, flags, 0o600, &mut OpenMnt::none())) }
fn mkdir(path: &'static [u8]) { assert_eq!(reply_val(&handle_mkdir(PID, path.as_ptr() as usize, 0o700)), 0); }
fn rmdir(path: &'static [u8]) { assert_eq!(reply_val(&handle_rmdir(PID, path.as_ptr() as usize)), 0); }
fn unlink(path: &'static [u8]) { assert_eq!(reply_val(&handle_unlink(PID, path.as_ptr() as usize)), 0); }
fn meanwhile(f: impl FnOnce() + 'static) { BETWEEN.with(|b| *b.borrow_mut() = Some(Box::new(f))); }
fn slot(path: &[u8]) -> Option<usize> { tmp_find(&TMP_FILES.lock(), path) }
fn slot_of(fd: i64) -> usize {
    let mut tbls = TblSlot::new();
    match find_tbl(PID, &mut tbls).and_then(|t| t.fds.get(fd as usize).copied()).expect("an open descriptor").kind {
        VnodeKind::TmpFile { idx, .. } => idx,
        _ => panic!("not of the pool"),
    }
}
fn used() -> usize { TMP_FILES.lock().count() }

#[test]
fn slot_stays() {
    let _alone = alone();
    hoststubs::on_cpu0();
    let before = used();

    // A directory: removed, and another one made.
    mkdir(b"/tmp/a\0");
    let was = slot(b"/tmp/a").unwrap();
    meanwhile(|| { rmdir(b"/tmp/a\0"); mkdir(b"/tmp/b\0"); });
    let fd = open(b"/tmp/a\0", O_DIRECTORY);
    assert!(fd >= 0, "{fd}");
    assert_eq!(slot_of(fd), was);
    assert_ne!(slot(b"/tmp/b"), Some(was), "the open of /tmp/a ended on /tmp/b");
    assert_eq!(TMP_FDREFS[was].load(atomic::Ordering::SeqCst), 1);
    handle_close(PID, fd as usize, false);
    assert_eq!(TMP_FDREFS[was].load(atomic::Ordering::SeqCst), 0);
    rmdir(b"/tmp/b\0");
    assert_eq!(used(), before);

    // A file that this open makes, then one that exists.
    for _ in 0..2 {
        meanwhile(|| { unlink(b"/tmp/f\0"); mkdir(b"/tmp/b\0"); });
        let fd = open(b"/tmp/f\0", O_CREAT | O_RDWR);
        assert!(fd >= 0, "{fd}");
        let is = slot_of(fd);
        assert_ne!(slot(b"/tmp/b"), Some(is), "the open of /tmp/f ended on /tmp/b");
        assert_eq!((TMP_FDREFS[is].load(atomic::Ordering::SeqCst), TMP_WRREFS[is].load(atomic::Ordering::SeqCst)), (1, 1));
        handle_close(PID, fd as usize, false);
        assert_eq!((TMP_FDREFS[is].load(atomic::Ordering::SeqCst), TMP_WRREFS[is].load(atomic::Ordering::SeqCst)), (0, 0));
        rmdir(b"/tmp/b\0");
        assert_eq!(used(), before);
        let fd = open(b"/tmp/f\0", O_CREAT | O_RDWR);
        handle_close(PID, fd as usize, false);
    }
    unlink(b"/tmp/f\0");

    // An open that gets no descriptor gives back what it held, and nothing of the object that came after.
    mkdir(b"/tmp/a\0");
    mkdir(b"/tmp/c\0");
    let mut fds = std::vec::Vec::new();
    while let fd @ 0.. = open(b"/tmp/a\0", O_DIRECTORY) { fds.push(fd); }
    let was = slot(b"/tmp/c").unwrap();
    meanwhile(|| { rmdir(b"/tmp/c\0"); mkdir(b"/tmp/b\0"); });
    assert_eq!(open(b"/tmp/c\0", O_DIRECTORY), -24);
    assert!(slot(b"/tmp/b").is_some());
    assert_eq!(TMP_FDREFS[was].load(atomic::Ordering::SeqCst), 0);
    for fd in fds { handle_close(PID, fd as usize, false); }
    rmdir(b"/tmp/a\0");
    rmdir(b"/tmp/b\0");
    assert_eq!(used(), before);
}

/// With the table of shared offsets full an open fails (ENFILE), and it neither makes nor empties a file.
#[test]
fn no_offset_no_file() {
    let _alone = alone();
    hoststubs::on_cpu0();
    mkdir(b"/tmp/no\0");
    let fd = open(b"/tmp/no/old\0", O_CREAT | O_RDWR);
    let old = slot_of(fd);
    TMP_FILES.lock()[old].len = 77;
    handle_close(PID, fd as usize, false);

    tmpofd::FULL.set(true);
    for flags in [O_CREAT | O_RDWR, O_CREAT | O_EXCL | O_WRONLY, O_CREAT | O_TRUNC | O_WRONLY] {
        assert_eq!(open(b"/tmp/no/new\0", flags), -23);
        assert_eq!(slot(b"/tmp/no/new"), None, "a file that nobody has open");
    }
    assert_eq!(open(b"/tmp/no/old\0", O_TRUNC | O_WRONLY), -23);
    assert_eq!(TMP_FILES.lock()[old].len, 77, "emptied, and the open failed");
    assert_eq!(open(b"/tmp/no/old\0", O_RDWR), -23);
    let fd = open(b"/tmp/no\0", O_DIRECTORY); // needs no entry
    assert!(fd >= 0, "{fd}");
    handle_close(PID, fd as usize, false);
    tmpofd::FULL.set(false);

    let fd = open(b"/tmp/no/new\0", O_CREAT | O_RDWR);
    assert!(fd >= 0, "{fd}");
    handle_close(PID, fd as usize, false);
    unlink(b"/tmp/no/new\0");
    unlink(b"/tmp/no/old\0");
    rmdir(b"/tmp/no\0");
}

/// Numbers that opens have reserved in the table.
fn taken() -> (usize, usize) {
    let mut tbls = TblSlot::new();
    find_tbl(PID, &mut tbls).map_or((0, 0), |t| (t.fds.reserved, t.fds.waits.len()))
}

#[test]
fn no_descriptor_no_file() {
    let _alone = alone();
    hoststubs::on_cpu0();
    let before = used();
    mkdir(b"/tmp/nd\0");
    let fd = open(b"/tmp/nd/old\0", O_CREAT | O_RDWR);
    assert!(fd >= 0, "{fd}");
    assert_eq!(taken(), (0, 0));
    let old = slot_of(fd);
    TMP_FILES.lock()[old].len = 77;
    handle_close(PID, fd as usize, false);
    let was = used();

    let mut fds = std::vec::Vec::new();
    while let fd @ 0.. = open(b"/tmp/nd\0", O_DIRECTORY) { fds.push(fd); }
    for flags in [O_CREAT | O_RDWR, O_CREAT | O_EXCL | O_WRONLY, O_CREAT | O_TRUNC | O_WRONLY] {
        assert_eq!(open(b"/tmp/nd/new\0", flags), -24);
        assert_eq!(slot(b"/tmp/nd/new"), None, "a file without a descriptor");
    }
    assert_eq!(open(b"/tmp/nd/old\0", O_TRUNC | O_WRONLY), -24);
    assert_eq!(TMP_FILES.lock()[old].len, 77, "emptied without a descriptor");
    assert_eq!((used(), taken()), (was, (0, 0)));

    // One free number: an open that fails leaves it free, the next one gets it.
    let free = fds.swap_remove(3);
    handle_close(PID, free as usize, false);
    assert_eq!(open(b"/tmp/nd/none/new\0", O_CREAT | O_RDWR), -2);
    assert_eq!(open(b"/tmp/nd/old\0", O_CREAT | O_EXCL | O_RDWR), -17);
    assert_eq!(taken(), (0, 0));
    // While the open is under way nobody else gets the number.
    meanwhile(|| { assert_eq!(taken(), (1, 1)); with_tbl(PID, |t| assert_eq!(t.alloc_fd(), None)); });
    assert_eq!(open(b"/tmp/nd/old\0", O_CREAT | O_RDWR), free);
    assert_eq!(taken(), (0, 0));
    fds.push(free);
    for fd in fds { handle_close(PID, fd as usize, false); }
    unlink(b"/tmp/nd/old\0");
    rmdir(b"/tmp/nd\0");
    assert_eq!(used(), before);
}
