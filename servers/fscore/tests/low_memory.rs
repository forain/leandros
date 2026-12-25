//! The node tables of `synth` are changed under a spin lock, where the heap refuses at once when there is no memory. An allocation
//! without an error path there ends this program, as it stopped the kernel.
use fscore::stock::{claim, map, Map, Need};
use fscore::synth::*;
use fscore::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Requests that are still served; negative: all are.
    static LEFT: Cell<i64> = const { Cell::new(-1) };
}
struct Heap;
// SAFETY: the system's allocator, or a refusal.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let n = LEFT.with(|c| c.get());
        if n == 0 { return std::ptr::null_mut(); }
        if n > 0 { LEFT.with(|c| c.set(n - 1)); }
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { unsafe { System.dealloc(p, l) } }
}
#[global_allocator]
static HEAP: Heap = Heap;

/// Run `f` with `n` more requests served.
fn with<T>(n: i64, f: impl FnOnce() -> T) -> T {
    let old = LEFT.with(|c| c.replace(n));
    let r = f();
    LEFT.with(|c| c.set(old));
    r
}

struct Numbers;
impl DirProvider for Numbers {
    // The provider is called without the lock; its own memory is not what is tested.
    fn lookup(&self, name: &[u8]) -> Option<Spec> { with(-1, || std::str::from_utf8(name).ok()?.parse::<u32>().ok().map(|_| Spec::text("x"))) }
    fn entry(&self, _idx: usize) -> Option<(Vec<u8>, Spec)> { None }
}

#[test]
fn a_claimed_insert_needs_no_heap() {
    let mut m: Map<(u64, Vec<u8>), (u64, u32)> = map();
    // Up, down and mixed keys: nodes split at the left, at the right and in the middle.
    for i in 0..30_000u64 {
        let k = match i % 3 { 0 => i, 1 => u64::MAX - i, _ => i.wrapping_mul(0x9e37_79b9_7f4a_7c15) };
        let c = claim(Need::default().insert::<(u64, Vec<u8>), (u64, u32)>(m.len())).unwrap();
        with(0, || m.insert((k, Vec::new()), (i, 0)));
        drop(c);
        if i % 5 == 0 { m.pop_first(); }
    }
    assert!(m.len() > 20_000);
}

#[test]
fn lookup_without_memory_says_so() {
    let s = Synth::new("proc");
    let d = s.add(ROOT, b"n", Spec::dir_with(std::sync::Arc::new(Numbers))).unwrap();
    let cx = Cx::root();
    let mut refused = 0;
    for i in 0..400 {
        let name = i.to_string();
        for n in 0.. {
            match with(n, || s.lookup(Ino(d), name.as_bytes(), &cx)) {
                Ok(e) => { assert_eq!(s.lookup(Ino(d), name.as_bytes(), &cx).unwrap().ino, e.ino); break; }
                Err(e) => { assert_eq!(e, ENOMEM); refused += 1; }
            }
        }
    }
    assert!(refused >= 400, "{refused}");
    // Taking them away again works with no memory at all.
    with(0, || s.remove(ROOT, b"n")).unwrap();
    assert_eq!(s.lookup(Ino(ROOT), b"n", &cx).err(), Some(ENOENT));
}

#[test]
fn add_and_open_without_memory_say_so() {
    let s = Synth::new("sys");
    for i in 0..200 {
        let name = format!("f{i}");
        let ino = (0..).find_map(|n| {
            let spec = Spec::text("x");
            with(n, || s.add(ROOT, name.as_bytes(), spec)).map_err(|e| assert_eq!(e, ENOMEM)).ok()
        }).unwrap();
        assert_eq!(s.child(ROOT, name.as_bytes()), Some(ino));
    }
}
