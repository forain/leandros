//! Out fences of flips that are under way (OUT_FENCE_PTR), and the eventfd each one signals. Host tests: drivers/uapi-tests.

/// Ids of flip fences have this bit. An id is never given twice.
pub const FLIP_FENCE: u64 = 1 << 62;

#[derive(Clone, Copy, PartialEq)]
enum St { Free, Pending, Signalling, Retry }

/// `fd` is the eventfd's name, `sched::slotid::SlotId` in the kernel. None: the entry was never used.
#[derive(Clone, Copy)]
struct Entry<F> { id: u64, fd: Option<F>, st: St }

/// An entry is `Pending` until its flip is done. Then its eventfd is signalled without this table's lock; that may fail when the
/// eventfds are in use, and the entry waits as `Retry` for the tick.
pub struct FlipFences<F, const N: usize>([Entry<F>; N]);

impl<F: Copy, const N: usize> FlipFences<F, N> {
    pub const fn new() -> Self { FlipFences([Entry { id: 0, fd: None, st: St::Free }; N]) }

    /// False: the table is full.
    pub fn add(&mut self, id: u64, fd: F) -> bool {
        let Some(e) = self.0.iter_mut().find(|e| e.st == St::Free) else { return false };
        *e = Entry { id, fd: Some(fd), st: St::Pending };
        true
    }

    pub fn pending(&self, id: u64) -> bool { self.0.iter().any(|e| e.st == St::Pending && e.id == id) }

    /// The flip is done: the fence is signalled from here on. The eventfd to signal, once; `signalled` says how that went.
    pub fn finish(&mut self, id: u64) -> Option<F> {
        let e = self.0.iter_mut().find(|e| e.st == St::Pending && e.id == id)?;
        e.st = St::Signalling;
        e.fd
    }

    /// The eventfd of entry `i` (0..N) if it waits for another try: `(id, fd)`.
    pub fn retry(&mut self, i: usize) -> Option<(u64, F)> {
        let e = self.0.get_mut(i).filter(|e| e.st == St::Retry)?;
        e.st = St::Signalling;
        e.fd.map(|fd| (e.id, fd))
    }

    pub fn signalled(&mut self, id: u64, ok: bool) {
        if let Some(e) = self.0.iter_mut().find(|e| e.st == St::Signalling && e.id == id) { e.st = if ok { St::Free } else { St::Retry }; }
    }
}
