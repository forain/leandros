//! The sleeping locks of the write side. A layer call may take as long as a FUSE daemon likes, so nothing that calls a layer
//! may hold a spin lock; what must exclude others meanwhile is one of these flags. A thread waits for one asleep, a kill
//! (or another signal the thread will die of) ends the wait, and from before the wait until the release a group kill leaves
//! the thread to finish by itself ([`Waits::critical`]): the kill makes the layer call fail, the thread takes back what it had begun and releases the flag.
//!
//! Order (as Linux): `OvlFs::ren` (a rename between two directories), `Node::dirl` of directories (ancestor first), and last
//! `Node::cpl`: that of a file, then that of a directory above it (a parent to copy up); who holds that of a directory takes no
//! other lock. A change of an object in the upper layer (attributes, xattrs, a link, an open for writing) holds its `cpl` from the
//! copy-up on (`OvlFs::with_upper`), so that the object cannot lose its name, and with it itself, in between.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};

use fscore::*;

pub(crate) const EINTR: Errno = Errno(4);

/// The kernel's part of the locks, installed at mount ([`crate::OvlFs::set_waits`]).
pub trait Waits: Send + Sync {
    /// The calling thread holds (or waits for) something others need: a group kill waits until it is done.
    fn critical(&self, on: bool);
    /// Sleep until `cond()` holds; false: a signal the thread will die of ended the wait. `cond` is called with interrupts off.
    fn wait(&self, cond: &mut dyn FnMut() -> bool) -> bool;
    /// The calling thread was killed, or has a signal it will die of: a long copy stops.
    fn killed(&self) -> bool;
    /// Every thread in [`wait`](Self::wait) looks at its condition again.
    fn wake(&self);
}

#[derive(Default)]
pub(crate) struct Waiting {
    hook: spin::Once<Arc<dyn Waits>>,
    /// Threads in `Waits::wait`: a release without any wakes nobody.
    n: AtomicU32,
}

impl Waiting {
    pub(crate) fn set(&self, w: Arc<dyn Waits>) { self.hook.call_once(|| w); }

    pub(crate) fn killed(&self) -> bool { self.hook.get().map_or(false, |h| h.killed()) }

    /// `Waits::critical`: what the thread has begun is finished also when it is killed.
    pub(crate) fn critical(&self, on: bool) { if let Some(h) = self.hook.get() { h.critical(on); } }

    /// Until the value is dropped a group kill leaves the calling thread to finish what it does (a count that must go down again).
    pub(crate) fn finishing(&self) -> Finishing<'_> {
        self.critical(true);
        Finishing(self)
    }

    /// Take `flag`. EINTR: the thread was killed while it waited.
    pub(crate) fn lock<'a>(&'a self, flag: &'a AtomicBool) -> R<Held<'a>> {
        let mut take = || flag.compare_exchange(false, true, SeqCst, SeqCst).is_ok();
        let hook = self.hook.get();
        if let Some(h) = hook { h.critical(true); }
        if !take() {
            let ok = match hook {
                Some(h) => { self.n.fetch_add(1, SeqCst); let ok = h.wait(&mut take); self.n.fetch_sub(1, SeqCst); ok }
                None => { while !take() { core::hint::spin_loop(); } true }
            };
            if !ok { if let Some(h) = hook { h.critical(false); } return Err(EINTR); }
        }
        Ok(Held { w: self, flag })
    }
}

/// See [`Waiting::finishing`].
pub(crate) struct Finishing<'a>(&'a Waiting);
impl Drop for Finishing<'_> { fn drop(&mut self) { self.0.critical(false); } }

/// A flag held; dropping it lets the next one in.
pub(crate) struct Held<'a> { w: &'a Waiting, flag: &'a AtomicBool }
impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.flag.store(false, SeqCst);
        if let Some(h) = self.w.hook.get() {
            if self.w.n.load(SeqCst) != 0 { h.wake(); }
            h.critical(false);
        }
    }
}
