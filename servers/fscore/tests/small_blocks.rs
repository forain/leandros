//! Memory is fragmented: the heap has no block above one page, or none at all for a while. A mount and a growing table of open
//! files then work, or answer ENOMEM; an allocation that may not fail would end this whole test program.
use fscore::proto::*;
use fscore::registry::Registry;
use fscore::serve::{Host, Room, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Blocks above this many bytes are refused.
    static MOST: Cell<usize> = const { Cell::new(usize::MAX) };
    /// Allocations until one is refused (0: none).
    static FAIL_AT: Cell<usize> = const { Cell::new(0) };
    static LIVE: Cell<isize> = const { Cell::new(0) };
}
struct Heap;
// SAFETY: every block comes from the system's allocator and goes back to it.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let n = FAIL_AT.get();
        if n != 0 { FAIL_AT.set(n - 1); }
        if n == 1 || l.size() > MOST.get() { return std::ptr::null_mut(); }
        LIVE.set(LIVE.get() + l.size() as isize);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.set(LIVE.get() - l.size() as isize);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static HEAP: Heap = Heap;

fn with_most<T>(most: usize, f: impl FnOnce() -> T) -> T {
    MOST.set(most);
    let r = f();
    MOST.set(usize::MAX);
    r
}

struct H;
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, _: u64) -> &'a [u8] { b"/f" }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}
fn op(sv: &Serve, tag: u64, a: &[u64]) -> i64 {
    let mut m = Message::empty();
    m.tag = tag;
    for (i, x) in a.iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes()); }
    i64::from_le_bytes(sv.handle(&H, &m, 1).data[0..8].try_into().unwrap())
}
fn open(sv: &Serve) -> i64 { op(sv, VFS_OPEN, &[1, 2, 0]) }
fn ram() -> std::sync::Arc<RamFs> {
    let fs = RamFs::new();
    fs.create(fs.root(), b"f", NewNode::Reg, 0o644, &Cx::root()).unwrap();
    fs
}

/// Everything a mount takes, and thousands of open files, in blocks of a page.
#[test]
fn a_mount_needs_no_block_above_a_page() {
    let fs = ram();
    let mut ids = Vec::with_capacity(5000);
    with_most(4096, || {
        let sv = Serve::in_room(Room::take().ok().expect("room"), fs, "/");
        for _ in 0..5000 { ids.push(open(&sv)); }
        assert!(ids.iter().all(|&i| i >= 0), "{:?}", ids.iter().find(|&&i| i < 0));
        assert_eq!(sv.open_files(), 5000);
        for &i in &ids[..2500] { assert_eq!(op(&sv, VFS_CLOSE, &[i as u64]), 0); }
        assert_eq!(op(&sv, VFS_CLOSE, &[ids[0] as u64]), -9, "closed already");
        assert_eq!(sv.open_files(), 2500);
        // The places are used again.
        for _ in 0..2500 { assert!(ids[..2500].contains(&open(&sv))); }
        assert_eq!(sv.open_files(), 5000);
        sv.shutdown();
        assert_eq!(sv.open_files(), 0);
        assert!(open(&sv) >= 0);
    });
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 5000, "no id twice");
}

/// The table of mounts, too.
#[test]
fn many_mounts_need_no_block_above_a_page() {
    let r = Registry::new();
    with_most(4096, || for i in 0..1500u32 {
        let mut p = *b"/mnt/0000";
        for (k, d) in p[5..].iter_mut().enumerate() { *d += (i / 10u32.pow(3 - k as u32) % 10) as u8; }
        r.add(&p, i + 1, "tmpfs", None, 0);
    });
    assert_eq!(r.route(b"/mnt/1499/x").unwrap().port, 1500);
    assert_eq!(r.route(b"/mnt/0000").unwrap().port, 1);
}

/// Whichever block is refused, the mount gets ENOMEM and what was taken goes back.
#[test]
fn a_refused_mount_says_enomem_and_keeps_nothing() {
    let mut n = 0;
    loop {
        n += 1;
        let live = LIVE.get();
        FAIL_AT.set(n);
        let r = Room::take();
        let refused = FAIL_AT.replace(0) == 0;
        assert_eq!(r.is_err(), refused, "block {n}");
        if let Err(e) = &r { assert_eq!(*e, -12); }
        drop(r);
        assert_eq!(LIVE.get(), live, "block {n}: something stayed");
        if !refused { break; }
    }
    assert!(n > 60, "a mount takes more blocks than {n}");
}

/// No memory for more slots: open(2) says ENOMEM, the open files stay, and later it works again.
#[test]
fn an_open_without_memory_says_enomem() {
    let sv = Serve::in_room(Room::take().ok().unwrap(), ram(), "/");
    let first = open(&sv);
    assert!(first >= 0);
    let (mut ok, mut e) = (0, 0);
    with_most(1024, || while e == 0 && ok < 1000 { match open(&sv) { i if i >= 0 => ok += 1, x => e = x } });
    assert_eq!((ok, e), (31, -12), "the rest of the block, then a refusal");
    assert_eq!(sv.open_files(), 32);
    assert_eq!(op(&sv, VFS_CLOSE, &[first as u64]), 0);
    assert_eq!(with_most(1024, || open(&sv)), first, "a free place needs no memory");
    assert!(open(&sv) >= 0);
    assert_eq!(sv.open_files(), 33);
}
