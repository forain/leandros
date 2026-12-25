//! Host tests of kernel files, included verbatim; most of the tests are in those files.
#![feature(allocator_api)] // Box::try_new

extern crate self as mm; // the name exepath.rs knows it by
#[path = "../../src/hmap.rs"]
pub mod hmap;
#[path = "../../src/spare.rs"]
pub mod spare;
#[path = "../../src/pagevec.rs"]
pub mod pagevec;
#[path = "../../../sched/src/exepath.rs"]
pub mod exepath;
#[path = "../../src/kfail.rs"]
#[allow(dead_code)]
pub mod kfail;

// What kfail.rs uses of the memory manager. The probes of the allocator's slow path are not tested here.
pub mod atomic_pool { pub fn in_irq_context() -> bool { false } }
pub mod buddy {
    pub const PAGE_SIZE: usize = 4096;
    pub fn dbg_str(_s: &[u8]) {}
    pub fn dbg_hex(_v: usize) {}
    pub fn below_reserve(_n: usize) -> bool { false }
    pub fn free_pages() -> usize { 0 }
    pub fn reserve_pages() -> usize { 0 }
    pub fn try_alloc(_order: usize) -> Option<usize> { None }
    pub fn free(_p: usize, _order: usize) {}
}
pub mod failinj {
    pub const PAGEVEC: usize = 0;
    pub fn fail(_site: usize) -> bool { false }
}
pub fn phys_to_virt(p: usize) -> usize { p }
pub mod slab {
    use std::sync::atomic::AtomicBool;
    pub static SLOW_OFF: AtomicBool = AtomicBool::new(false);
    pub mod nofail {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        pub static OFF: AtomicBool = AtomicBool::new(false);
        pub static NOHOLD: AtomicBool = AtomicBool::new(false);
        pub static FRAG_LIMIT_MS: AtomicUsize = AtomicUsize::new(0);
        pub static TAKEN: AtomicUsize = AtomicUsize::new(0);
        pub static WAITS: AtomicUsize = AtomicUsize::new(0);
        pub struct Pool;
        pub struct Low { pub level: usize, pub need: usize, pub hi: usize, pub need_hi: usize }
        impl Pool {
            pub fn new(_blocks: usize) -> Option<Pool> { None }
            pub fn level(&self) -> usize { 0 }
            pub fn level_hi(&self) -> usize { 0 }
            pub fn refill(&self) -> Result<(), ()> { Err(()) }
        }
        pub fn scope(_p: &Pool, _level: usize) -> Result<(), Low> { Ok(()) }
        pub fn scope_hi(_p: &Pool, _level: usize, _hi: usize) -> Result<(), Low> { Ok(()) }
        pub fn covers_heap(_size: usize) -> bool { false }
        /// What `can_scope` answers.
        pub static MAY_WAIT: AtomicBool = AtomicBool::new(true);
        pub fn can_scope() -> bool { MAY_WAIT.load(std::sync::atomic::Ordering::Relaxed) }
        pub fn serve_forced(_size: usize) -> Option<*mut u8> { None }
        pub fn set_singles_ms(_ms: u64) {}
        pub fn pause_ms(_ms: u64) {}
    }
}

#[cfg(test)]
mod tests {
    use crate::hmap::{HMap, Node};
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    struct Counting;
    thread_local! { static ALLOCS: Cell<usize> = const { Cell::new(0) }; static REFUSE: Cell<bool> = const { Cell::new(false) }; }
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 { let _ = ALLOCS.try_with(|n| n.set(n.get() + 1)); if REFUSE.try_with(Cell::get) == Ok(true) { return std::ptr::null_mut(); } System.alloc(l) }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) { System.dealloc(p, l) }
    }
    #[global_allocator]
    static A: Counting = Counting;

    /// A list that finds no memory under the lock grows with the block that was made for it afterwards.
    #[test]
    fn a_refused_list_grows_at_the_second_try() {
        use crate::spare::{grow, refill};
        let under_lock = |v: &mut Vec<usize>, n| { REFUSE.set(true); let r = grow(v, n); REFUSE.set(false); r };
        let mut v = vec![1usize, 2];
        assert!(!under_lock(&mut v, 64) && v == [1, 2]);
        refill();
        assert!(!under_lock(&mut v, 32)); // another size
        assert!(under_lock(&mut v, 64) && v == [1, 2] && v.capacity() == 64);
        assert!(!under_lock(&mut Vec::new(), 64)); // it was the only one
        refill();
        assert!(under_lock(&mut Vec::new(), 32) && under_lock(&mut Vec::new(), 64));
        // More than the stock holds: the oldest go, and nothing fails.
        for n in 1..40 { let mut l = Vec::new(); assert!(!under_lock(&mut l, n)); refill(); assert!(under_lock(&mut l, n)); }
        for n in 1..40 { under_lock(&mut Vec::new(), n); if n % 4 == 0 { refill(); } }
    }

    /// Everything that is done under the lock allocates nothing, however many entries there are. (A `BTreeMap` does.)
    #[test]
    fn nothing_is_allocated_under_the_lock() {
        let mut m = HMap::<u32, [u8; 40], 16>::new();
        let mut made: Vec<_> = (0..500).map(|k| Node::new(k, [k as u8; 40])).collect();
        let before = ALLOCS.with(Cell::get);
        while let Some(n) = made.pop() { assert!(m.insert(n).is_none()); }
        m.each_mut(|_, v| v[0] ^= 1);
        let n = m.iter().filter(|(k, v)| m.get(*k) == Some(*v)).count();
        for k in (0..500).step_by(3) { let mut n = m.take(k).unwrap(); n.key += 1000; assert!(m.insert(n).is_none()); }
        for k in 0..1500 { m.remove(k); }
        assert_eq!((ALLOCS.with(Cell::get) - before, n, m.len()), (0, 500, 0));
    }
}
