//! Small blocks for the tables of a user page fault.
//!
//! Such a table grows under the lock of the address space, where the heap cannot wait and may refuse. [`grow`] then takes a block
//! from here or notes the size it needs. The fault handler, which has dropped the lock, gets the noted blocks where it may wait
//! ([`refill`]), and the access is tried again. Only faults that found no memory come here.
extern crate alloc;
use alloc::vec::Vec;
use core::alloc::Layout;
use spin::Mutex;

/// Blocks and noted sizes at a time: faults of so many threads. One that finds no place is tried again like before.
const N: usize = 8;
/// The largest directory part of a frame table has 24 KiB. A larger block is not noted.
const MAX: usize = 32 << 10;

/// (address, size) of a block, and a noted size; size 0: a free place.
struct Spare { have: [(usize, usize); N], want: [usize; N] }
static SPARE: Mutex<Spare> = Mutex::new(Spare { have: [(0, 0); N], want: [0; N] });

fn layout(size: usize) -> Option<Layout> { Layout::from_size_align(size, core::mem::align_of::<usize>()).ok() }

/// Room for `cap` entries in `v`, whose entries are aligned like a word at most. False: no memory, `v` is unchanged.
pub fn grow<T>(v: &mut Vec<T>, cap: usize) -> bool {
    if v.capacity() >= cap || v.try_reserve_exact(cap - v.len()).is_ok() { return true; }
    let Some(size) = cap.checked_mul(core::mem::size_of::<T>()).filter(|&s| s != 0 && s <= MAX) else { return false };
    const { assert!(core::mem::align_of::<T>() == core::mem::align_of::<usize>()); }
    let mut s = SPARE.lock();
    if let Some(b) = s.have.iter_mut().find(|b| b.1 == size) {
        let p = core::mem::take(b).0;
        drop(s);
        // SAFETY: a block of the global allocator with the layout of `cap` entries, and nobody else's any more.
        let mut n = unsafe { Vec::from_raw_parts(p as *mut T, 0, cap) };
        n.append(v);
        *v = n;
        return true;
    }
    if let Some(w) = s.want.iter_mut().find(|w| **w == 0) { *w = size; }
    false
}

/// Get the noted blocks. Without a lock held it waits for memory; where it may not wait it gets what there is.
pub fn refill() {
    let want = core::mem::replace(&mut SPARE.lock().want, [0; N]);
    for l in want.into_iter().filter(|&s| s != 0).filter_map(layout) {
        // SAFETY: not of size 0.
        let p = unsafe { alloc::alloc::alloc(l) } as usize;
        if p == 0 { continue; }
        // A full stock gives up its first block, which nobody came back for.
        let old = {
            let mut s = SPARE.lock();
            let i = s.have.iter().position(|b| b.1 == 0).unwrap_or_else(|| { s.have.rotate_left(1); N - 1 });
            core::mem::replace(&mut s.have[i], (p, l.size()))
        };
        // SAFETY: made above in an earlier call, with this layout.
        if let Some(l) = layout(old.1).filter(|_| old.1 != 0) { unsafe { alloc::alloc::dealloc(old.0 as *mut u8, l); } }
    }
}
