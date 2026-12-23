//! Growing a table that lives behind a spin lock.
//!
//! Under a spin lock the heap cannot wait: a block above 32 KiB may be refused at once when memory is fragmented, and `Vec::push`
//! then panics the kernel. [`lock_room`] takes the memory before the lock and says ENOMEM instead.
use alloc::boxed::Box;
use alloc::vec::Vec;
use spin::{Mutex, MutexGuard};

const ENOMEM: i32 = -12;

/// An empty Vec for `len` entries now and room to double, or for exactly `len` when that much is refused.
pub fn grown<T>(len: usize) -> Result<Vec<T>, i32> {
    let mut v = Vec::new();
    if v.try_reserve_exact((len + len / 2).max(8)).is_err() && v.try_reserve_exact(len).is_err() { return Err(ENOMEM); }
    Ok(v)
}

/// `t` has room for `n` more entries, if need be by moving into `spare` (which then holds the old block). No allocation.
pub fn fits<T>(t: &mut Vec<T>, spare: &mut Vec<T>, n: usize) -> bool {
    if t.capacity() - t.len() >= n { return true; }
    if spare.capacity() < t.len() + n { return false; }
    spare.append(t);
    core::mem::swap(t, spare);
    true
}

/// Lock `m` with room for `n` more entries: that many `push`es under this lock allocate nothing.
pub fn lock_room<T>(m: &Mutex<Vec<T>>, n: usize) -> Result<MutexGuard<'_, Vec<T>>, i32> {
    let mut spare = Vec::new();
    loop {
        let mut g = m.lock();
        if fits(&mut g, &mut spare, n) { return Ok(g); }
        let want = g.len() + n;
        drop(g);
        spare = grown(want)?;
    }
}

/// `v.push(x)`, or ENOMEM.
pub fn push<T>(v: &mut Vec<T>, x: T) -> Result<(), i32> {
    v.try_reserve(1).map_err(|_| ENOMEM)?;
    v.push(x);
    Ok(())
}

/// A copy of `s`, or ENOMEM.
pub fn copy(s: &[u8]) -> Result<Vec<u8>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(s.len()).map_err(|_| ENOMEM)?;
    v.extend_from_slice(s);
    Ok(v)
}
/// [`copy`], boxed (the capacity is exact, so nothing is allocated again).
pub fn boxed(s: &[u8]) -> Result<Box<[u8]>, i32> { copy(s).map(Vec::into_boxed_slice) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pushes_after_lock_room_do_not_move_the_table() {
        let m = Mutex::new(Vec::new());
        for i in 0..1000 {
            let mut g = lock_room(&m, 3).unwrap();
            let p = g.as_ptr();
            for k in 0..3 { g.push(i * 3 + k); }
            assert_eq!(p, g.as_ptr());
        }
        assert!(m.lock().iter().copied().eq(0..3000));
    }

    #[test]
    fn a_refusal_leaves_the_table_alone() {
        let m = Mutex::new(alloc::vec![1u64, 2]);
        assert_eq!(lock_room(&m, usize::MAX / 16).err(), Some(-12));
        assert_eq!(*m.lock(), [1, 2]);
    }
}
