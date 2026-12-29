//! What an open holds while it waits for the answer of a fanotify listener: its mount and the file system behind it. There is no
//! file yet that would keep them from an unmount.
//!
//! The table has them, not the thread's stack: a thread that is killed while it sleeps may never return from its call, and then
//! [`exit`] gives them back. Whoever takes an entry out of the table drops it, so that happens once. Only an open that asks somebody
//! comes here at all.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use spin::Mutex;

/// The description that stands for the use of a mount (`ofd::put` when dropped).
struct Desc(u32);
impl Drop for Desc { fn drop(&mut self) { crate::ofd::put(self.0); } }

/// (Dropped in this order: the files of a file system are never fewer than those of its mounts.)
#[derive(Default)]
struct Held { mount: Option<Desc>, port: Option<(u32, Option<fscore::serve::Pin>)> }
struct Entry { open: u32, thread: u32, held: Held }

static HELD: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
/// The length of `HELD`.
static N: AtomicUsize = AtomicUsize::new(0);
static NEXT: AtomicU32 = AtomicU32::new(1);

/// The entry of one open, by its number; 0: it has none. A thread can be in one open inside another.
pub struct Pins(u32);
impl Pins {
    pub const fn none() -> Pins { Pins(0) }

    /// `f` on the entry, which is made if there is none. Err: no memory.
    fn with<R>(&mut self, f: impl FnOnce(&mut Held) -> R) -> Result<R, i32> {
        let mut spare = Vec::new();
        loop {
            let mut t = HELD.lock();
            if let Some(e) = t.iter_mut().find(|e| e.open == self.0 && self.0 != 0) { return Ok(f(&mut e.held)); }
            // Memory is taken without the lock.
            if fscore::room::fits(&mut *t, &mut spare, 1) {
                self.0 = loop {
                    let n = NEXT.fetch_add(1, Ordering::Relaxed);
                    if n != 0 && !t.iter().any(|e| e.open == n) { break n; }
                };
                let mut held = Held::default();
                let r = f(&mut held);
                t.push(Entry { open: self.0, thread: sched::current_pid(), held });
                N.store(t.len(), Ordering::Release);
                return Ok(r);
            }
            let n = t.len() + 1;
            drop(t);
            spare = fscore::room::grown(n).map_err(|_| -12)?;
        }
    }

    /// Hold the file system `sv` behind `port`, in place of another one. None: nothing to do. Waits while an unmount is being tried.
    pub fn port(&mut self, port: Option<(u32, &fscore::serve::Serve)>) -> Result<(), i32> {
        let Some((port, sv)) = port else { return Ok(()) };
        if self.0 != 0 && self.with(|h| h.port.as_ref().map_or(false, |p| p.0 == port))? { return Ok(()); }
        // The entry first: with it nothing sleeps between the taking and the noting.
        self.with(|_| ())?;
        let mut new = Some((port, sv.hold_open()?));
        // What was there is dropped here, after the lock.
        self.with(|h| core::mem::swap(&mut h.port, &mut new))
    }

    pub fn has_mount(&mut self) -> bool { self.0 != 0 && self.with(|h| h.mount.is_some()).unwrap_or(false) }

    /// Hold the mount `rec`. 0 or a negative error.
    pub fn mount(&mut self, rec: crate::MntRec) -> i32 {
        if let Err(e) = self.with(|_| ()) { return e; }
        // 0: no description is free, and the open will find that too.
        let id = crate::ofd::alloc_rec(Some(rec), 0);
        if id == 0 { return -23; }
        let mut new = Some(Desc(id));
        match self.with(|h| core::mem::swap(&mut h.mount, &mut new)) { Ok(()) => 0, Err(e) => e }
    }
}
impl Drop for Pins {
    fn drop(&mut self) { if self.0 != 0 { let me = self.0; give_back(|e| e.open == me); } }
}

fn give_back(which: impl Fn(&Entry) -> bool) {
    loop {
        let old = {
            let mut t = HELD.lock();
            let old = t.iter().position(&which).map(|i| t.swap_remove(i));
            N.store(t.len(), Ordering::Release);
            old
        };
        // Dropped without the lock.
        if old.is_none() { return; }
    }
}

/// Thread `pid` is gone, and whatever it waited in.
pub fn exit(pid: u32) { if N.load(Ordering::Acquire) != 0 { give_back(|e| e.thread == pid); } }
