//! Shared offsets of tmpfs files, one for each open file description.
//!
//! POSIX: dup(2), fork(2) and SCM_RIGHTS copy a *descriptor*, and every copy shares one open file description, so one offset:
//! `(seq 1 10000; seq 1 10) > /tmp/x` has to write the second child's bytes behind the first child's. A mounted file's offset lives in
//! its server's open-file slot, a tmpfs file's here.
//!
//! One entry for each open(2) of a regular file, counted by every copy (`pipe_ref_inc` / `pipe_ref_dec` / `release_vnode` /
//! `handle_close`). The table grows by one page at a time and never shrinks; free entries are linked, so taking one costs the same
//! however many files are open. An open that gets no entry fails (ENFILE): with an offset of its own, a copy would overwrite.
//!
//! Leaf lock: may be taken under FD_TABLES and TMP_FILES, never held while taking another lock.

#[cfg(test)]
extern crate std;
use alloc::{boxed::Box, vec::Vec};
use spin::Mutex;

/// `next` links the free entries (0 = none).
#[derive(Clone, Copy)]
struct Entry { pos: usize, refs: u32, next: u32 }

/// Entries in a chunk: one page, the largest size the heap has without needing several free pages in a row.
const CHUNK: usize = 4096 / core::mem::size_of::<Entry>();
/// Every description has one of these at most, and there are at most this many.
const MAX: usize = crate::ofd::MAX_OFDS;

/// Entry `i` is number `i + 1`; 0 means "no shared offset".
struct Table { chunks: Vec<Box<[Entry]>>, free: u32 }
static T: Mutex<Table> = Mutex::new(Table { chunks: Vec::new(), free: 0 });

impl Table {
    fn at(&mut self, n: u32) -> &mut Entry { let i = n as usize - 1; &mut self.chunks[i / CHUNK][i % CHUNK] }

    fn take(&mut self, pos: usize) -> Option<u32> {
        let n = self.free;
        if n == 0 { return None; }
        let e = self.at(n);
        let next = e.next;
        *e = Entry { pos, refs: 1, next: 0 };
        self.free = next;
        Some(n)
    }

    /// Add `c`, all of it free. False, with `c` dropped by the caller, when the list of chunks cannot grow.
    fn add(&mut self, c: &mut Option<Box<[Entry]>>) -> bool {
        let base = self.chunks.len() * CHUNK;
        if base + CHUNK > MAX || self.chunks.try_reserve(1).is_err() { return false; }
        let Some(mut c) = c.take() else { return false };
        for (i, e) in c.iter_mut().enumerate() {
            e.next = if i + 1 < CHUNK { (base + i + 2) as u32 } else { self.free };
        }
        self.chunks.push(c);
        self.free = base as u32 + 1;
        true
    }
}

/// The entry of an open that is under way; it goes back when the open fails.
#[derive(Default)]
pub(crate) struct Reserved(u32);
impl Reserved {
    /// False: no memory, or the table is full.
    pub(crate) fn reserve(&mut self) -> bool {
        if self.0 == 0 { self.0 = alloc(0).unwrap_or(0); }
        self.0 != 0
    }
    /// The entry for the file, with offset `pos`: the reserved one, or else a new one as from [`alloc`].
    pub(crate) fn take(&mut self, pos: usize) -> Option<u32> {
        let n = core::mem::take(&mut self.0);
        if n == 0 { return alloc(pos); }
        if pos != 0 { T.lock().at(n).pos = pos; }
        Some(n)
    }
}
impl Drop for Reserved {
    #[inline]
    fn drop(&mut self) { put(self.0); }
}

/// For the tests of the open: this thread finds the table full.
#[cfg(test)]
std::thread_local! { pub static FULL: core::cell::Cell<bool> = const { core::cell::Cell::new(false) }; }

/// A description with one reference and offset `pos`. None: no memory, or the table is full.
pub(crate) fn alloc(pos: usize) -> Option<u32> {
    #[cfg(test)]
    if FULL.get() { return None; }
    if let Some(n) = T.lock().take(pos) { return Some(n); }
    // The page is allocated without the lock, where the allocator may reclaim.
    let mut v = Vec::new();
    v.try_reserve_exact(CHUNK).ok()?;
    v.resize(CHUNK, Entry { pos: 0, refs: 0, next: 0 });
    let mut c = Some(v.into_boxed_slice());
    let mut t = T.lock();
    if t.free == 0 { t.add(&mut c); }
    let n = t.take(pos);
    drop(t);
    n
}

pub(crate) fn get(n: u32) { if n != 0 { T.lock().at(n).refs += 1; } }

pub(crate) fn put(n: u32) {
    if n == 0 { return; }
    let mut t = T.lock();
    let free = t.free;
    let e = t.at(n);
    if e.refs == 0 { return; }
    e.refs -= 1;
    if e.refs == 0 { e.next = free; t.free = n; }
}

pub(crate) fn pos(n: u32) -> usize { T.lock().at(n).pos }
pub(crate) fn set_pos(n: u32, pos: usize) { T.lock().at(n).pos = pos; }
