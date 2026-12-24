//! Out fences of flips that are under way (OUT_FENCE_PTR), and the eventfd each one signals. Host tests: drivers/uapi-tests.

/// Ids of flip fences have this bit. An id is never given twice.
pub const FLIP_FENCE: u64 = 1 << 62;

#[derive(Clone, Copy, PartialEq)]
enum St { Free, Pending, Signalling, Retry }

/// `fd` is the eventfd's whole name (`SlotId::to_bits`, all 64 bits of it).
#[derive(Clone, Copy)]
struct Entry { id: u64, fd: u64, st: St }

/// An entry is `Pending` until its flip is done. Then its eventfd is signalled without this table's lock; that may fail when the
/// eventfds are in use, and the entry waits as `Retry` for the tick.
pub struct FlipFences<const N: usize>([Entry; N]);

impl<const N: usize> FlipFences<N> {
    pub const fn new() -> Self { FlipFences([Entry { id: 0, fd: 0, st: St::Free }; N]) }

    /// False: the table is full.
    pub fn add(&mut self, id: u64, fd: u64) -> bool {
        let Some(e) = self.0.iter_mut().find(|e| e.st == St::Free) else { return false };
        *e = Entry { id, fd, st: St::Pending };
        true
    }

    pub fn pending(&self, id: u64) -> bool { self.0.iter().any(|e| e.st == St::Pending && e.id == id) }

    /// The flip is done: the fence is signalled from here on. The eventfd to signal, once; `signalled` says how that went.
    pub fn finish(&mut self, id: u64) -> Option<u64> {
        let e = self.0.iter_mut().find(|e| e.st == St::Pending && e.id == id)?;
        e.st = St::Signalling;
        Some(e.fd)
    }

    /// The eventfd of entry `i` (0..N) if it waits for another try: `(id, fd)`.
    pub fn retry(&mut self, i: usize) -> Option<(u64, u64)> {
        let e = self.0.get_mut(i).filter(|e| e.st == St::Retry)?;
        e.st = St::Signalling;
        Some((e.id, e.fd))
    }

    pub fn signalled(&mut self, id: u64, ok: bool) {
        if let Some(e) = self.0.iter_mut().find(|e| e.st == St::Signalling && e.id == id) { e.st = if ok { St::Free } else { St::Retry }; }
    }
}
