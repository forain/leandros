//! Memory for `BTreeMap`s that live behind a spin lock.
//!
//! `BTreeMap::insert` makes its nodes where it stands and has no error to give. Under a spin lock the heap cannot wait, so a
//! shortage there stopped the kernel. A map in [`Stocked`] memory takes a node from the heap and, when the heap has none, from a
//! small stock. Who inserts asks [`claim`] first, which is where a shortage becomes ENOMEM: a claimed insert finds its nodes.
use alloc::alloc::{AllocError, Allocator, Global};
use alloc::collections::BTreeMap;
use core::alloc::Layout;
use core::ptr::NonNull;
use spin::Mutex;

/// Block sizes; those of the heap, so that rounding up to one costs nothing.
const SIZES: [usize; 5] = [256, 512, 1024, 2048, 4096];
const N: usize = SIZES.len();

fn block(l: Layout) -> Option<(usize, Layout)> {
    let c = SIZES.iter().position(|&s| l.size() <= s)?;
    if l.size() == 0 || l.align() > 16 { return None; }
    Some((c, Layout::from_size_align(SIZES[c], 16).ok()?))
}

/// `head`: free blocks, chained through their first word. `claimed` of the `n` belong to inserts that go on now.
struct Shelf { head: [usize; N], n: [usize; N], claimed: [usize; N] }
static SHELF: Mutex<Shelf> = Mutex::new(Shelf { head: [0; N], n: [0; N], claimed: [0; N] });

impl Shelf {
    /// `p`: a new block of `SIZES[c]` bytes.
    fn add(&mut self, c: usize, p: NonNull<usize>) {
        // SAFETY: the block is big enough and aligned for the word.
        unsafe { p.write(self.head[c]); }
        self.head[c] = p.as_ptr() as usize;
        self.n[c] += 1;
    }
    fn take(&mut self, c: usize) -> Option<NonNull<u8>> {
        let p = NonNull::new(self.head[c] as *mut usize)?;
        // SAFETY: `add` wrote the word, and a block on the shelf is nobody else's.
        self.head[c] = unsafe { p.read() };
        self.n[c] -= 1;
        Some(p.cast())
    }
}

/// The allocator of such a map ([`map`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct Stocked;
pub type Map<K, V> = BTreeMap<K, V, Stocked>;

// SAFETY: a block is the heap's own of the rounded layout, which `deallocate` computes from the same request again.
unsafe impl Allocator for Stocked {
    fn allocate(&self, l: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let Some((c, b)) = block(l) else { return Global.allocate(l) };
        let p = Global.allocate(b).map(|p| p.cast()).or_else(|e| SHELF.lock().take(c).ok_or(e))?;
        Ok(NonNull::slice_from_raw_parts(p, l.size()))
    }
    unsafe fn deallocate(&self, p: NonNull<u8>, l: Layout) {
        unsafe { Global.deallocate(p, block(l).map_or(l, |b| b.1)) }
    }
}

/// What the inserts of one lock hold may take at most.
#[derive(Clone, Copy, Default)]
pub struct Need([usize; N]);
impl Need {
    /// One more insert, into a map of `len` entries.
    pub fn insert<K, V>(mut self, len: usize) -> Need {
        // std's node: 11 keys and values, a pointer, two u16; an inner one also 12 pointers. Rounded up for any order of fields.
        let leaf = 11 * (size_of::<K>() + size_of::<V>()) + 32;
        if len == 0 || len >= 11 { self.add(leaf); }
        if len >= 11 {
            // Every node but the root is at least half full (5 entries, 6 children); each level may split, and a new root come.
            let levels = ((len + 1) / 2).ilog(6) as usize + 1;
            for _ in 0..levels { self.add(leaf + 96); }
        }
        self
    }
    fn add(&mut self, size: usize) {
        // The true size of the node may lie in the class below: claim there too.
        for s in [size, size - 32] {
            let c = SIZES.iter().position(|&x| s <= x).expect("a map entry too big for the stock");
            if s == size || SIZES[c] < size { self.0[c] += 1; }
        }
    }
}

/// While it lives, the inserts it was made for find memory.
pub struct Claim([usize; N]);
impl Claim {
    /// Is it enough for `need` too?
    pub fn covers(&self, need: &Need) -> bool { self.0.iter().zip(&need.0).all(|(have, n)| have >= n) }
}
impl Drop for Claim {
    fn drop(&mut self) {
        let mut s = SHELF.lock();
        for c in 0..N { s.claimed[c] -= self.0[c]; }
    }
}

/// Set the memory for `need` aside. Without a lock held it waits for memory; under a spin lock the heap may refuse. None: there is
/// not enough (the stock keeps what it got).
pub fn claim(need: Need) -> Option<Claim> {
    loop {
        let mut s = SHELF.lock();
        let Some(c) = (0..N).find(|&c| s.n[c] < s.claimed[c] + need.0[c]) else {
            for c in 0..N { s.claimed[c] += need.0[c]; }
            return Some(Claim(need.0));
        };
        drop(s);
        // SAFETY: a layout of non-zero size.
        let p = NonNull::new(unsafe { alloc::alloc::alloc(Layout::from_size_align_unchecked(SIZES[c], 16)) } as *mut usize)?;
        SHELF.lock().add(c, p);
    }
}

/// An empty map.
pub const fn map<K, V>() -> Map<K, V> { BTreeMap::new_in(Stocked) }
