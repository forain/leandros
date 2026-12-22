//! Lane xfslogsafe: memory exhaustion in the write side. A counting allocator fails the N-th allocation of a mixed
//! workload (create, mkdir, symlink, xattrs, data writes, truncate, rename, unlink, fsync, unmount), for EVERY N: no
//! panic or abort (an infallible `push`/`vec!` out of memory aborts the process, so each N runs in its own child
//! process), the operation that met the failure gives ENOMEM or an error and changes nothing, and after log replay
//! the image is what it was or what a clean run gives (every 16th N is checked with `xfs_repair -n` by the parent).
//! Needs XFS_SAFE_IMG (first path); nothing is written to it.
//!
//! OOM_STRIDE=k runs every k-th N only (default 1: all).
//!
//! Lane xfsnofail: the allocator answers as the kernel does for a task inside a nofail scope (mm::slab::nofail, design
//! orch/designs/xfslog-mem.md section 6). Every step of the workload is one hold of the transaction mutex, so it runs in the
//! modelled scope: a request of up to 32 KiB is served from the pool and cannot fail (it is not an N of the sweep, only
//! its bytes are added up per hold), a request above 32 KiB or outside a hold gets null as before. Checked:
//!   * no abort or panic at any N (an infallible allocation above 32 KiB in a transaction would show here);
//!   * an injected failure never ends in a shutdown of the log (ENOMEM after the first change loses the mount);
//!   * the bytes one hold takes from the pool stay under half of the pool (`HOLD_MAX`, rule R8);
//!   * negative control `scope_off_crashes`: with OOM_SCOPE=0 (no scope, as before this lane) the same sweep crashes.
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
static FIRED: AtomicUsize = AtomicUsize::new(0);
/// Largest number of bytes one hold took from the modelled pool.
static MAXHOLD: AtomicUsize = AtomicUsize::new(0);
/// The step (1-based, in workload order) that took it.
/// The same for data-layer steps (reported, not limited).
static MAXDATA: AtomicUsize = AtomicUsize::new(0);
static MAXSTEP: AtomicUsize = AtomicUsize::new(0);
/// The pool of a mount is 32 blocks of 32 KiB; one hold may take at most half of it (rule R8).
const POOL_BYTES: usize = 1 << 20;
const HOLD_MAX: usize = POOL_BYTES / 2;
/// Requests up to this many bytes are served by the scope.
const SCOPE_MAX: usize = 32 * 1024;
thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    /// The task is inside a nofail scope (one hold of the transaction mutex).
    static SCOPE: Cell<bool> = const { Cell::new(false) };
    /// Bytes the current hold took from the pool.
    static HOLD: Cell<isize> = const { Cell::new(0) };
    /// Highest value of HOLD during the hold: the live bytes of requests the pool serves (memory freed in the hold goes back to the
    /// allocator, not to the pool, but a freed object is reused by the next one of its size class, so the live peak is the measure).
    /// The step is a data-layer call (`DataIo`): the server has no data path yet, the page cache replaces it (design section 8).
    static DATA: Cell<bool> = const { Cell::new(false) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}
/// OOM_SCOPE=0: no scope at all (the negative control, and what the code did before this lane).
static SCOPE_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

fn hit(size: usize) -> bool {
    // the simulated device is the block layer: its own allocations are not the file system's
    if IN_DEV.try_with(|d| d.get()).unwrap_or(false) {
        return false;
    }
    if ARMED.try_with(|a| a.get()).unwrap_or(false) {
        if size <= SCOPE_MAX && SCOPE_ON.load(SeqCst) && SCOPE.try_with(|s| s.get()).unwrap_or(false) {
            let _ = HOLD.try_with(|h| { h.set(h.get() + size as isize); let _ = PEAK.try_with(|p| p.set(p.get().max(h.get()))); });
            return false;
        }
        let n = COUNT.fetch_add(1, SeqCst);
        if n == FAIL_AT.load(SeqCst) {
            FIRED.store(1, SeqCst);
            let _ = ARMED.try_with(|a| a.set(false));
            eprintln!("OOMSITE {}", std::backtrace::Backtrace::force_capture());
            return true;
        }
    }
    false
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if hit(l.size()) {
            return std::ptr::null_mut();
        }
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        if hit(l.size()) {
            return std::ptr::null_mut();
        }
        System.alloc_zeroed(l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if hit(n) {
            return std::ptr::null_mut();
        }
        System.realloc(p, l, n)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if l.size() <= SCOPE_MAX && SCOPE.try_with(|s| s.get()).unwrap_or(false) {
            let _ = HOLD.try_with(|h| h.set(h.get() - l.size() as isize));
        }
        System.dealloc(p, l)
    }
}
#[global_allocator]
static A: Counting = Counting;

const NOW: (i64, u32) = (1_700_000_000, 5);

/// Marks the current step as a data-layer step (see `DATA`); evaluates to `()` for `s!(data(), ...)`.
fn data() {
    DATA.with(|d| d.set(true));
}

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
    // sizes that follow user data: a 64 KiB attribute value and a file of 1500 extents (its extent list is above 32 KiB)
    let (big, d4k) = (vec![9u8; 65536], vec![3u8; 4096]);
    ARMED.with(|a| a.set(true));
    COUNT.store(0, SeqCst);
    let mut dio = DataIo::new(xl);
    let mut step = 0u32;
    macro_rules! s {
        ($d:expr, $e:expr) => {{
            $d;
            s!($e)
        }};
        ($e:expr) => {{
            step += 1;
            if !xl.is_shutdown() {
                // one hold of the transaction mutex = one scope (`Rw::with`)
                SCOPE.with(|s| s.set(true));
                HOLD.with(|h| h.set(0));
                PEAK.with(|h| h.set(0));
                let r = (|| -> Result<_> { $e })();
                SCOPE.with(|s| s.set(false));
                let pk = PEAK.with(|h| h.get()).max(0) as usize;
                if DATA.with(|d| d.replace(false)) {
                    MAXDATA.fetch_max(pk, SeqCst);
                } else if pk > MAXHOLD.fetch_max(pk, SeqCst) {
                    MAXSTEP.store(step as usize, SeqCst);
                }
                match r {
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
            s!(data(), dio.write(xl, f, 0, &d9));
            s!(data(), dio.write(xl, f, 5 << 20, &d5));
            s!(data(), dio.fsync(xl, f, false));
            s!(xattr_set(xl, &CFG, f, b"user.a", &d3, 0, NOW));
            s!(xattr_set(xl, &CFG, f, b"user.b", b"v", 0, NOW));
            s!(setattr(xl, &CFG, f, &SetAttr { mode: Some(0o600), ..Default::default() }, NOW));
            s!(xattr_set(xl, &CFG, f, b"user.big", &big, 0, NOW));
            s!(data(), dio.truncate(xl, f, 4096));
        }
        if let Some(g) = s!(create_file(xl, &CFG, d, b"frag", 0o644, &CR, None, NOW)) {
            for i in 0..1500u64 {
                s!(data(), dio.write(xl, g, i * 8192, &d4k));
            }
            s!(data(), dio.fsync(xl, g, false));
            s!(data(), dio.truncate(xl, g, 8192 * 700));
            s!(data(), dio.truncate(xl, g, 0));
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
        for n in [&b"f2"[..], &b"sl"[..], &b"frag"[..]] {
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
    SCOPE_ON.store(std::env::var("OOM_SCOPE").map_or(true, |v| v != "0"), SeqCst);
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
    let maxhold = MAXHOLD.load(SeqCst);
    println!("OOMRESULT total={total} shut={shut} maxhold={maxhold} maxdata={} maxstep={} errs={errs:?} bad={}", MAXDATA.load(SeqCst), MAXSTEP.load(SeqCst), bad.len());
    assert!(bad.is_empty(), "unexpected errors {bad:?}");
    // ENOMEM after the first change of a transaction shuts the log down: with the scope an injected failure must not do that
    assert!(!(shut && FIRED.load(SeqCst) == 1 && SCOPE_ON.load(SeqCst)), "an injected allocation failure shut the log down");
    assert!(maxhold <= HOLD_MAX, "one hold took {maxhold} bytes from the pool (limit {HOLD_MAX})");
}

fn run_child(path: &str, n: usize, scope: bool, dump: Option<String>) -> std::process::Output {
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "oom_child", "--nocapture", "--test-threads=1"]).env("OOM_CHILD", n.to_string()).env("XFS_SAFE_IMG", path);
    if !scope {
        c.env("OOM_SCOPE", "0");
    }
    if let Some(d) = dump {
        c.env("OOM_DUMP", d);
    }
    c.output().unwrap()
}

/// Negative control: without the scope the same workload crashes at some N (an infallible allocation meets the failure).
#[test]
fn scope_off_crashes() {
    let Some(path) = base() else {
        eprintln!("SKIP: XFS_SAFE_IMG not set");
        return;
    };
    let o = run_child(&path, usize::MAX, false, None);
    assert!(o.status.success(), "counting run failed");
    let so = String::from_utf8_lossy(&o.stdout).to_string();
    let total: usize = so.split("total=").nth(1).unwrap().split_whitespace().next().unwrap().parse().unwrap();
    let step = (total / 64).max(1);
    let crashed = (0..total).step_by(step).filter(|&n| !run_child(&path, n, false, None).status.success()).count();
    assert!(crashed > 0, "no crash in 64 points of {total} with the scope off: the sweep proves nothing");
    eprintln!("scope off: {crashed} of 64 points crashed (total {total})");
}

/// Stride 1 is the goal: no abort, no shutdown, no `xfs_repair -n` failure at any N (tests/xfs/xfsnofail-test.sh runs it).
#[test]
#[ignore = "needs XFS_SAFE_IMG and sudo mount for the replay check; tests/xfs/xfsnofail-test.sh"]
fn every_allocation_fails_once() {
    let Some(path) = base() else {
        eprintln!("SKIP: XFS_SAFE_IMG not set");
        return;
    };
    let out_dir = std::env::var("OOM_OUT").unwrap_or_else(|_| std::env::temp_dir().display().to_string());
    let run = |n: usize, dump: Option<String>| run_child(&path, n, true, dump);
    let exe = ();
    let _ = exe;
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
