//! Lane xfslogsafe: memory exhaustion in the write side. A counting allocator fails the N-th allocation of a mixed
//! workload (create, mkdir, symlink, xattrs, data writes, truncate, rename, unlink, fsync, unmount), for EVERY N: no
//! panic or abort (an infallible `push`/`vec!` out of memory aborts the process, so each N runs in its own child
//! process), the operation that met the failure gives ENOMEM or an error and changes nothing, and after log replay
//! the image is what it was or what a clean run gives (every 16th N is checked with `xfs_repair -n` by the parent).
//! Needs XFS_SAFE_IMG (first path); nothing is written to it.
//!
//! OOM_STRIDE=k runs every k-th N only (default 1: all).
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs::File;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use xfs_log::ops_data::DataIo;
use xfs_log::ops_ns::*;
use xfs_log::ops_ns::{mkdir, rename, unlink};
use xfs_log::*;

mod common;
use common::nsmodel::*;
use common::sim::*;

struct Counting;
static COUNT: AtomicUsize = AtomicUsize::new(0);
static FAIL_AT: AtomicUsize = AtomicUsize::new(usize::MAX);
thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

fn hit() -> bool {
    if ARMED.try_with(|a| a.get()).unwrap_or(false) {
        let n = COUNT.fetch_add(1, SeqCst);
        if n == FAIL_AT.load(SeqCst) {
            let _ = ARMED.try_with(|a| a.set(false));
            eprintln!("OOMSITE {}", std::backtrace::Backtrace::force_capture());
            return true;
        }
    }
    false
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if hit() {
            return std::ptr::null_mut();
        }
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        if hit() {
            return std::ptr::null_mut();
        }
        System.alloc_zeroed(l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if hit() {
            return std::ptr::null_mut();
        }
        System.realloc(p, l, n)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}
#[global_allocator]
static A: Counting = Counting;

const NOW: (i64, u32) = (1_700_000_000, 5);

fn open(path: &str) -> XLog<SimDev> {
    let f = File::open(path).unwrap();
    let sb = open_sb(&f);
    XLog::open(SimDev::new(f), sb).expect("open log")
}

/// The workload; returns the errno of every failed step (an error ends nothing: the next step runs if the log lives).
fn workload(xl: &mut XLog<SimDev>, errs: &mut Vec<(u32, i32)>) {
    let root = xl.sb.rootino;
    // the test's own buffers are made before the allocator is armed: only the library's allocations fail
    let (d9, d5, d3, d6, lnk) = (vec![5u8; 9000], vec![6u8; 5000], vec![1u8; 3000], vec![7u8; 100], vec![b'x'; 600]);
    let names: Vec<Vec<u8>> = (0..40).map(|k| format!("many-{k:03}-yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy").into_bytes()).collect();
    let _ = &d6;
    ARMED.with(|a| a.set(true));
    COUNT.store(0, SeqCst);
    let mut dio = DataIo::new(xl);
    let mut step = 0u32;
    macro_rules! s {
        ($e:expr) => {{
            step += 1;
            if !xl.is_shutdown() {
                match (|| -> Result<_> { $e })() {
                    Ok(v) => Some(v),
                    Err(e) => {
                        errs.push((step, errno(&e)));
                        None
                    }
                }
            } else {
                None
            }
        }};
    }
    let d = s!(mkdir(xl, &CFG, root, b"oomd", 0o755, &CR, None, NOW));
    if let Some(d) = d {
        let f = s!(create_file(xl, &CFG, d, b"f1", 0o644, &CR, None, NOW));
        if let Some(f) = f {
            s!(dio.write(xl, f, 0, &d9));
            s!(dio.write(xl, f, 5 << 20, &d5));
            s!(dio.fsync(xl, f, false));
            s!(xattr_set(xl, &CFG, f, b"user.a", &d3, 0, NOW));
            s!(xattr_set(xl, &CFG, f, b"user.b", b"v", 0, NOW));
            s!(setattr(xl, &CFG, f, &SetAttr { mode: Some(0o600), ..Default::default() }, NOW));
            s!(dio.truncate(xl, f, 4096));
        }
        s!(symlink(xl, &CFG, d, b"sl", &lnk, &CR, NOW));
        for n in &names {
            s!(create_file(xl, &CFG, d, n, 0o644, &CR, None, NOW));
        }
        s!(rename(xl, &CFG, d, b"f1", d, b"f2", 0, NOW));
        s!(xl.log_force());
        for n in &names {
            if let Some((i, true)) = s!(unlink(xl, &CFG, d, n, NOW)) {
                s!(release(xl, &CFG, i));
            }
        }
        for n in [&b"f2"[..], &b"sl"[..]] {
            if let Some((i, true)) = s!(unlink(xl, &CFG, d, n, NOW)) {
                s!(release(xl, &CFG, i));
            }
        }
        s!(reclaim_unlinked(xl));
    }
    s!(xl.ail_push_all());
    s!(xl.unmount());
    ARMED.with(|a| a.set(false));
}

fn base() -> Option<String> {
    std::env::var("XFS_SAFE_IMG").ok().map(|p| p.split(':').next().unwrap().to_string())
}

/// Child mode: OOM_CHILD=N (usize::MAX: count only).
#[test]
fn oom_child() {
    let Ok(n) = std::env::var("OOM_CHILD") else { return };
    let n: usize = n.parse().unwrap();
    let path = base().expect("XFS_SAFE_IMG");
    let mut xl = open(&path);
    FAIL_AT.store(n, SeqCst);
    let mut errs = Vec::with_capacity(256);
    workload(&mut xl, &mut errs);
    let total = COUNT.load(SeqCst);
    let shut = xl.is_shutdown();
    // what the failure may give: ENOMEM (12), or the consequences (EIO after a shutdown, ENOENT of a step that did not run)
    let bad: Vec<_> = errs.iter().filter(|(_, e)| !matches!(e, 12 | 2 | 17 | 5 | 39 | 61)).collect();
    // crash and recover: the device state as it lies, replayed by a fresh mount
    let SimDev { base: bf, ov, .. } = xl.dev;
    let ov_keep = ov.clone();
    let mut dev2 = SimDev::new(bf);
    dev2.ov = ov;
    let sb = open_sb(&dev2.base);
    // a dirty log is replayed by the next mount (Linux, in the parent's check); a clean one reopens and unmounts
    let final_ov = match XLog::open(dev2, sb) {
        Ok(mut x) => {
            x.unmount().expect("unmount after a failure");
            std::mem::take(&mut x.dev.ov)
        }
        Err(LogError::Unsupported(_)) => ov_keep,
        Err(e) => panic!("reopen after the failure: {e:?}"),
    };
    if let Ok(out) = std::env::var("OOM_DUMP") {
        let st = std::process::Command::new("cp").args(["--sparse=always", &path, &out]).status().unwrap();
        assert!(st.success());
        let of = std::fs::OpenOptions::new().write(true).open(&out).unwrap();
        use std::os::unix::fs::FileExt;
        for (d, s) in &final_ov {
            of.write_at(s, d * 512).unwrap();
        }
    }
    println!("OOMRESULT total={total} shut={shut} errs={errs:?} bad={}", bad.len());
    assert!(bad.is_empty(), "unexpected errors {bad:?}");
}

/// Known gaps remain (see the lane report): run with `--ignored` (tests/xfs/xfslogsafe-test.sh does, OOM_STRIDE=40).
#[test]
#[ignore = "allocation sites still infallible, see the lane report"]
fn every_allocation_fails_once() {
    let Some(path) = base() else {
        eprintln!("SKIP: XFS_SAFE_IMG not set");
        return;
    };
    let exe = std::env::current_exe().unwrap();
    let out_dir = std::env::var("OOM_OUT").unwrap_or_else(|_| std::env::temp_dir().display().to_string());
    let run = |n: usize, dump: Option<String>| {
        let mut c = std::process::Command::new(&exe);
        c.args(["--exact", "oom_child", "--nocapture", "--test-threads=1"]).env("OOM_CHILD", n.to_string()).env("XFS_SAFE_IMG", &path);
        if let Some(d) = dump {
            c.env("OOM_DUMP", d);
        }
        c.output().unwrap()
    };
    let o = run(usize::MAX, None);
    let so = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(o.status.success(), "counting run failed: {so} {}", String::from_utf8_lossy(&o.stderr));
    let total: usize = so.split("total=").nth(1).unwrap().split_whitespace().next().unwrap().parse().unwrap();
    let stride: usize = std::env::var("OOM_STRIDE").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    eprintln!("workload allocations: {total}; stride {stride}");
    let ns: Vec<usize> = (0..total).step_by(stride).collect();
    let next = AtomicUsize::new(0);
    let fails = std::sync::Mutex::new(Vec::<(usize, String)>::new());
    let sites = std::sync::Mutex::new(std::collections::BTreeMap::<String, usize>::new());
    let repair_bad = std::sync::Mutex::new(Vec::<usize>::new());
    let mount_lock = std::sync::Mutex::new(());
    let jobs: usize = std::env::var("OOM_JOBS").ok().and_then(|s| s.parse().ok()).unwrap_or(8);
    std::thread::scope(|sc| {
        for _ in 0..jobs {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, SeqCst);
                if i >= ns.len() {
                    break;
                }
                let n = ns[i];
                let dump = if i % 16 == 0 { Some(format!("{out_dir}/oom-{n}.img")) } else { None };
                let o = run(n, dump.clone());
                let se = String::from_utf8_lossy(&o.stderr).to_string();
                if !o.status.success() {
                    let site = se.lines().filter(|l| l.contains("/src/") && l.trim_start().starts_with("at ./")).take(2).map(|l| l.trim().trim_start_matches("at ").trim_start_matches("./lib/xfs-log/").trim_start_matches("./")).collect::<Vec<_>>().join(" < ");
                    let how = if se.contains("panicked") { "panic" } else { "abort/other" };
                    fails.lock().unwrap().push((n, how.to_string()));
                    *sites.lock().unwrap().entry(format!("{how}: {}", site.trim())).or_default() += 1;
                }
                if let Some(d) = dump {
                    if o.status.success() {
                        let rep = |d: &str| std::process::Command::new("xfs_repair").args(["-n", d]).output().unwrap().status.success();
                        if !rep(&d) {
                            // a dirty log: Linux replays it by a mount, then the image must be clean
                            let _g = mount_lock.lock().unwrap();
                            let m = format!("{d}.mnt");
                            let _ = std::fs::create_dir_all(&m);
                            let ok = std::process::Command::new("sudo").args(["-n", "mount", "-o", "loop,nouuid", &d, &m]).status().map_or(false, |s| s.success())
                                && std::process::Command::new("sudo").args(["-n", "umount", &m]).status().map_or(false, |s| s.success());
                            let _ = std::fs::remove_dir(&m);
                            if !ok || !rep(&d) {
                                repair_bad.lock().unwrap().push(n);
                            }
                        }
                    }
                    let _ = std::fs::remove_file(&d);
                }
            });
        }
    });
    let fails = fails.into_inner().unwrap();
    let sites = sites.into_inner().unwrap();
    eprintln!("N tried {}; crashed {}; xfs_repair -n failed after N={:?}", ns.len(), fails.len(), repair_bad.lock().unwrap());
    let mut v: Vec<_> = sites.iter().collect();
    v.sort_by_key(|(_, c)| std::cmp::Reverse(**c));
    for (s, c) in v.iter().take(40) {
        eprintln!("  {c:6}  {s}");
    }
    assert!(fails.is_empty() && repair_bad.lock().unwrap().is_empty(), "{} allocation failures crashed", fails.len());
}
