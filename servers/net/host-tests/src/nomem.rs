//! An allocator that has nothing for one large request, as the kernel's when memory is short: small ones wait there until
//! there is some, a request above 32 KiB is answered at once. Code without an error path for it ends the test program.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

const LARGE: usize = 32 << 10;

thread_local! {
    /// Large requests of this thread that still succeed; 0 = the next one fails, less than 0 = none does.
    static LEFT: Cell<i64> = const { Cell::new(-1) };
    static FAILED: Cell<bool> = const { Cell::new(false) };
}

struct Short;

fn refuse(size: usize) -> bool {
    if size <= LARGE { return false; }
    LEFT.try_with(|l| {
        let n = l.get();
        if n >= 0 { l.set(n - 1); }
        if n == 0 { FAILED.with(|f| f.set(true)); }
        n == 0
    }).unwrap_or(false)
}

unsafe impl GlobalAlloc for Short {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { if refuse(l.size()) { std::ptr::null_mut() } else { unsafe { System.alloc(l) } } }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { unsafe { System.dealloc(p, l) } }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 { if refuse(n) { std::ptr::null_mut() } else { unsafe { System.realloc(p, l, n) } } }
}

#[global_allocator]
static A: Short = Short;

/// Run `f` with the large request number `n` (from 0) refused; whether there was one.
pub(crate) fn without<R>(n: usize, f: impl FnOnce() -> R) -> (R, bool) {
    FAILED.set(false);
    LEFT.set(n as i64);
    let r = f();
    LEFT.set(-1);
    (r, FAILED.get())
}
