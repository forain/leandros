//! Cost of open, create, unlink and stat in the generic layer alone, on the in-memory reference filesystem: time and
//! allocations for each call. Not a pass/fail test; run it by hand:
//! `cargo test --release -p fscore --test metabench -- --ignored --nocapture`
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

struct Count;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { ALLOCS.fetch_add(1, Relaxed); unsafe { System.alloc(l) } }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { unsafe { System.dealloc(p, l) } }
}
#[global_allocator]
static A: Count = Count;

/// Paths are passed as the address of a `Vec<u8>`.
struct H;
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { &*(p as *const Vec<u8>) } }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, a: &Attr) { std::hint::black_box(a); }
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
fn pa(v: &Vec<u8>) -> u64 { v as *const _ as u64 }

/// Median of 15 rounds of `n` calls.
fn row(name: &str, n: u64, mut f: impl FnMut(u64)) {
    for i in 0..n { f(i); }
    let a0 = ALLOCS.load(Relaxed);
    for i in 0..n { f(i); }
    let al = (ALLOCS.load(Relaxed) - a0) as f64 / n as f64;
    let mut t: Vec<f64> = (0..15).map(|_| { let s = Instant::now(); for i in 0..n { f(i); } s.elapsed().as_nanos() as f64 / n as f64 }).collect();
    t.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("{name:<34} {:>8.0} ns {al:>6.1} allocations", t[7]);
}

#[test]
#[ignore = "a benchmark"]
fn metadata_calls() {
    const CREAT: u64 = 0o100;
    const EXCL: u64 = 0o200;
    const TRUNC: u64 = 0o1000;
    let sv = Serve::new(RamFs::new(), "/");
    let mut d = String::new();
    for c in ["bench", "work", "t0"] { d = format!("{d}/{c}"); assert_eq!(op(&sv, VFS_MKDIR, &[pa(&d.clone().into_bytes()), 0o755]), 0); }
    let names: Vec<Vec<u8>> = (0..64).map(|i| format!("{d}/c{i}").into_bytes()).collect();
    let file = format!("{d}/file").into_bytes();
    let miss = format!("{d}/nope").into_bytes();
    let fid = op(&sv, VFS_OPEN, &[pa(&file), 1 | CREAT | TRUNC, 0o644]);
    assert!(fid >= 0);
    sv.close_direct(fid as u64);
    let cu = |fl: u64| { let (sv, names) = (&sv, &names); move |i: u64| {
        let p = pa(&names[i as usize & 63]);
        let f = op(sv, VFS_OPEN, &[p, fl, 0o644]);
        assert!(f >= 0);
        sv.close_direct(f as u64);
        assert_eq!(op(sv, VFS_UNLINK, &[p]), 0);
    } };
    row("create, close, unlink", 20_000, cu(1 | CREAT | TRUNC));
    row("create (O_EXCL), close, unlink", 20_000, cu(1 | CREAT | EXCL));
    row("open, close", 100_000, |_| { let f = sv.open_direct(&H, &file, 0, 1).unwrap(); assert!(f >= 0); sv.close_direct(f as u64); });
    row("stat", 100_000, |_| assert_eq!(sv.stat_direct(&H, &file, true, 1, 0), Some(0)));
    row("stat, missing name", 100_000, |_| assert_eq!(sv.stat_direct(&H, &miss, true, 1, 0), Some(-2)));
    let held: Vec<i64> = (0..1000).map(|_| sv.open_direct(&H, &file, 0, 1).unwrap()).collect();
    row("create, close, unlink; 1000 open", 5_000, cu(1 | CREAT | TRUNC));
    for f in held { sv.close_direct(f as u64); }
}
