//! mmapfixrace -- a MAP_FIXED (or MREMAP_FIXED) over a range larger than the
//! kernel's chunked-unmap threshold (8 MiB) must never expose the old range
//! as a hole to a sibling thread's non-fixed mmap.
//!
//! Thread A loops: reserve 24 MiB PROT_NONE, then place a 10 MiB mapping at
//! reserve+1 MiB with MAP_FIXED (anonymous, private file, shared memfd) or
//! MREMAP_FIXED, then munmap the whole reserve. Thread B loops:
//! mmap(0, 64 KiB, RW, anon), write the first byte, check the address is not
//! inside A's reserve (nothing but A's own mappings may live there), munmap.
//!
//! Prints `mmapfixrace: PASS` or `mmapfixrace: FAIL (...)`; exit status 0/1.
//! Usage: mmapfixrace [iterations] [max_seconds]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn mremap(old: *mut u8, old_len: usize, new_len: usize, flags: i32, ...) -> *mut u8;
    fn memfd_create(name: *const u8, flags: u32) -> i32;
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn close(fd: i32) -> i32;
    fn sched_yield() -> i32;
}

const PROT_NONE: i32 = 0;
const PROT_RW: i32 = 3;
const MAP_SHARED: i32 = 0x01;
const MAP_PRIVATE: i32 = 0x02;
const MAP_FIXED: i32 = 0x10;
const MAP_ANON: i32 = 0x20;
const MREMAP_MAYMOVE: i32 = 1;
const MREMAP_FIXED: i32 = 2;

const MIB: usize = 1 << 20;
const RESERVE: usize = 24 * MIB;
const TARGET_OFF: usize = MIB;
const TARGET_LEN: usize = 10 * MIB; // > 8 MiB: takes the chunked unmap path

static LO: AtomicUsize = AtomicUsize::new(0);
static HI: AtomicUsize = AtomicUsize::new(0);

fn failed(p: *mut u8) -> bool { p as isize == -1 || p.is_null() }

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let iters: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(400);
    let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(40);
    let stop = Arc::new(AtomicBool::new(false));
    let violations = Arc::new(AtomicUsize::new(0));
    let first_iter = Arc::new(AtomicUsize::new(0));
    let cur_iter = Arc::new(AtomicUsize::new(0));
    let b_loops = Arc::new(AtomicUsize::new(0));

    let b = {
        let (stop, violations, first_iter, cur_iter, b_loops) =
            (stop.clone(), violations.clone(), first_iter.clone(), cur_iter.clone(), b_loops.clone());
        thread::spawn(move || {
            while !stop.load(SeqCst) {
                let p = unsafe { mmap(std::ptr::null_mut(), 64 * 1024, PROT_RW, MAP_PRIVATE | MAP_ANON, -1, 0) };
                if failed(p) { unsafe { sched_yield(); } continue; }
                let a = p as usize;
                let (lo, hi) = (LO.load(SeqCst), HI.load(SeqCst));
                if lo != 0 && a + 64 * 1024 > lo && a < hi {
                    // Landed in A's reserve: the hole was visible. Leak it
                    // (A's munmap of the reserve reaps it).
                    if violations.fetch_add(1, SeqCst) == 0 {
                        first_iter.store(cur_iter.load(SeqCst), SeqCst);
                    }
                    continue;
                }
                unsafe { *p = 1; }
                unsafe { munmap(p, 64 * 1024); }
                b_loops.fetch_add(1, SeqCst);
            }
        })
    };

    let t0 = Instant::now();
    let memfd = unsafe { memfd_create(b"mmapfixrace\0".as_ptr(), 0) };
    let mut ok = memfd >= 0 && unsafe { ftruncate(memfd, (TARGET_LEN + MIB) as i64) } == 0;
    if !ok { println!("mmapfixrace: FAIL (memfd setup)"); std::process::exit(1); }
    let mut done = 0;
    for i in 0..iters {
        if violations.load(SeqCst) != 0 || t0.elapsed() > Duration::from_secs(secs) { break; }
        cur_iter.store(i + 1, SeqCst);
        let r = unsafe { mmap(std::ptr::null_mut(), RESERVE, PROT_NONE, MAP_PRIVATE | MAP_ANON, -1, 0) };
        if failed(r) { println!("mmapfixrace: FAIL (reserve mmap)"); ok = false; break; }
        let target = unsafe { r.add(TARGET_OFF) };
        LO.store(r as usize, SeqCst);
        HI.store(r as usize + RESERVE, SeqCst);
        let got = match i % 4 {
            0 => unsafe { mmap(target, TARGET_LEN, PROT_RW, MAP_PRIVATE | MAP_ANON | MAP_FIXED, -1, 0) },
            1 => unsafe { mmap(target, TARGET_LEN, PROT_RW, MAP_SHARED | MAP_FIXED, memfd, 0) },
            2 => unsafe { mmap(target, TARGET_LEN, PROT_RW, MAP_PRIVATE | MAP_FIXED, memfd, 0) },
            _ => {
                let src = unsafe { mmap(std::ptr::null_mut(), TARGET_LEN, PROT_RW, MAP_PRIVATE | MAP_ANON, -1, 0) };
                if failed(src) { println!("mmapfixrace: FAIL (mremap src mmap)"); ok = false; break; }
                let r2 = unsafe { mremap(src, TARGET_LEN, TARGET_LEN, MREMAP_MAYMOVE | MREMAP_FIXED, target) };
                if r2 != target { unsafe { munmap(src, TARGET_LEN); } }
                r2
            }
        };
        if got != target {
            println!("mmapfixrace: FAIL (iter {} mode {} placed {:p} want {:p})", i + 1, i % 4, got, target);
            ok = false;
            break;
        }
        unsafe { sched_yield(); }
        // Retire the range before it goes away, so a B mmap that reuses the
        // freed addresses is not counted as landing in a live reserve.
        LO.store(0, SeqCst);
        HI.store(0, SeqCst);
        unsafe { munmap(r, RESERVE); }
        done = i + 1;
    }
    stop.store(true, SeqCst);
    b.join().ok();
    unsafe { close(memfd); }
    let v = violations.load(SeqCst);
    if v != 0 {
        println!("mmapfixrace: FAIL (sibling mmap landed in the MAP_FIXED hole {} times, first at iteration {}, a-iters {}, b-loops {})",
                 v, first_iter.load(SeqCst), done, b_loops.load(SeqCst));
        std::process::exit(1);
    }
    if !ok { std::process::exit(1); }
    println!("mmapfixrace: PASS ({} iterations, {} sibling mmaps, {:?})", done, b_loops.load(SeqCst), t0.elapsed());
}
