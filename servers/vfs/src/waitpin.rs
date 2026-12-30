//! What an open holds while it waits, for the answer of a fanotify listener or for the other end of a FIFO: its mount and the file
//! system behind it. There is no file yet that would keep them from an unmount.
//!
//! The table has them, not the thread's stack: a thread that is killed while it sleeps may never return from its call, and then
//! [`exit`] gives them back. Whoever takes an entry out of the table drops it, so that happens once. Only an open that waits comes
//! here at all.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use fscore::serve::{Pin, Serve};
use spin::Mutex;

/// The description that stands for the use of a mount (`ofd::put` when dropped).
struct Desc(u32);
impl Drop for Desc { fn drop(&mut self) { crate::ofd::put(self.0); } }

#[derive(Default)]
pub struct Held { mount: Option<Desc>, port: Option<(u32, Option<Pin>)> }
impl Held {
    /// The description, which is the caller's from now on and keeps all that was held. None: nothing was.
    pub fn description(&mut self) -> Result<Option<u32>, i32> {
        let pin = self.port.take().and_then(|p| p.1);
        let d = match self.mount.take() {
            Some(d) => d,
            None if pin.is_none() => return Ok(None),
            None => match crate::ofd::alloc_file(0) { 0 => return Err(-23), id => Desc(id) },
        };
        if let Some(p) = pin { crate::ofd::set_pin(d.0, p); }
        Ok(Some(core::mem::ManuallyDrop::new(d).0))
    }
}
/// `open`: the number of its [`Pins`]; 0: of the FIFO that `thread` waits in, of which there can be one.
struct Entry { open: u32, thread: u32, held: Held }

/// Also held over every change of both parts of an entry: see [`counted`].
static HELD: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
/// The length of `HELD`.
static N: AtomicUsize = AtomicUsize::new(0);
static NEXT: AtomicU32 = AtomicU32::new(1);

/// The entry of one open, by its number; 0: it has none. A thread can be in one open inside another.
pub struct Pins { open: u32, /** What the entry has, to know it without the lock. */ port: Option<u32>, mount: bool }
impl Pins {
    pub const fn none() -> Pins { Pins { open: 0, port: None, mount: false } }
    pub fn has_mount(&self) -> bool { self.mount }

    /// Hold the file system behind `port`, in place of another one, and the mount `rec`. None: nothing to do. 0 or a negative error;
    /// then nothing has changed. Waits while an unmount is being tried.
    pub fn hold(&mut self, port: Option<(u32, &Serve)>, rec: Option<crate::MntRec>) -> i32 {
        self.hold_with(port.map(|p| p.0).filter(|p| self.port != Some(*p)), || port.map_or(Ok(None), |p| p.1.hold_open_now()), rec)
    }
    /// As [`Pins::hold`], for a caller that has a file of `sv` open until this returns: it is held even while an unmount is being tried.
    pub fn hold_used(&mut self, port: u32, sv: &Serve, rec: Option<crate::MntRec>) -> i32 { self.hold_with(Some(port), || Ok(sv.hold_used()), rec) }
    /// As [`Pins::hold`], what the open file description `from` keeps in use; the caller has a reference to it. Never waits for an unmount.
    pub fn hold_like(&mut self, port: u32, from: u32, rec: Option<crate::MntRec>) -> i32 { self.hold_with(Some(port), || Ok(crate::ofd::pin_of(from)), rec) }
    /// `pin` is called with the lock held; -EAGAIN from it: again in a moment.
    fn hold_with(&mut self, port: Option<u32>, pin: impl Fn() -> Result<Option<Pin>, i32>, rec: Option<crate::MntRec>) -> i32 {
        if port.is_none() && rec.is_none() { return 0; }
        // Of no mount until the lock is held.
        let mut desc = match rec {
            None => None,
            // 0: no description is free, and the open will find that too.
            Some(_) => match crate::ofd::alloc_file(0) { 0 => return -23, id => Some(Desc(id)) },
        };
        let mut spare = Vec::new();
        loop {
            let mut t = HELD.lock();
            // Memory is taken without the lock.
            if !fscore::room::fits(&mut *t, &mut spare, 1) {
                let n = t.len() + 1;
                drop(t);
                spare = match fscore::room::grown(n) { Ok(v) => v, Err(e) => return e };
                continue;
            }
            let mut new = None;
            if let Some(port) = port {
                match pin() {
                    Ok(p) => new = Some((port, p)),
                    Err(-11) => { drop(t); if !fscore::serve::moment() { return -4; } continue; }
                    Err(e) => return e,
                }
            }
            if let (Some(d), Some((ns, mnt, mfl))) = (&desc, rec) { crate::ofd::set_mnt(d.0, ns, mnt, mfl); }
            let at = t.iter().position(|e| e.open == self.open && self.open != 0).unwrap_or_else(|| {
                self.open = loop {
                    let n = NEXT.fetch_add(1, Ordering::Relaxed);
                    if n != 0 && !t.iter().any(|e| e.open == n) { break n; }
                };
                t.push(Entry { open: self.open, thread: sched::current_pid(), held: Held::default() });
                N.store(t.len(), Ordering::Release);
                t.len() - 1
            });
            let h = &mut t[at].held;
            if desc.is_some() { self.mount = true; h.mount = desc.take(); }
            if new.is_some() { self.port = port; core::mem::swap(&mut h.port, &mut new); }
            // What was there is dropped after the lock.
            drop(t);
            return 0;
        }
    }
    /// The calling thread's open is of a FIFO: what it holds stays until [`fifo_over`] or [`fifo_abort`].
    pub fn into_fifo(&mut self) {
        if self.open == 0 { return; }
        if let Some(e) = HELD.lock().iter_mut().find(|e| e.open == self.open) { e.open = 0; }
        *self = Pins::none();
    }
}
impl Drop for Pins {
    fn drop(&mut self) { if self.open != 0 { let me = self.open; give_back(|e| e.open == me); } }
}

fn take(which: impl Fn(&Entry) -> bool, f: impl FnOnce(&mut Held)) -> Option<Held> {
    let mut t = HELD.lock();
    let mut e = t.iter().position(which).map(|i| t.swap_remove(i))?;
    N.store(t.len(), Ordering::Release);
    f(&mut e.held);
    Some(e.held)
}

fn give_back(which: impl Fn(&Entry) -> bool) {
    // Both under the lock; the description itself goes after it.
    while take(&which, |h| if let (Some(d), Some(_)) = (&h.mount, &h.port) { crate::ofd::set_mnt(d.0, 0, 0, 0); h.port = None; }).is_some() {}
}

/// `f` compares the files open on a file system with those opened through some of its mounts: no open in here is in one of the
/// numbers and not yet, or no longer, in the other. `f` does not sleep.
pub fn counted<R>(f: impl FnOnce() -> R) -> R { let _t = HELD.lock(); f() }

/// The calling thread is about to wait for the other end of a FIFO and holds this until [`fifo_over`] or [`fifo_abort`]. As [`Pins::hold`].
pub fn fifo(port: Option<(u32, &Serve)>, rec: Option<crate::MntRec>) -> i32 {
    let mut p = Pins::none();
    let r = p.hold(port, rec);
    if r == 0 { p.into_fifo(); }
    r
}
fn my_fifo() -> Option<impl Fn(&Entry) -> bool> {
    if N.load(Ordering::Acquire) == 0 { return None; }
    let me = sched::current_pid();
    Some(move |e: &Entry| e.open == 0 && e.thread == me)
}
/// The wait is over and there is a descriptor: what it held.
pub fn fifo_over() -> Option<Held> { take(my_fifo()?, |_| ()) }
/// The wait is over and there is none.
pub fn fifo_abort() { if let Some(f) = my_fifo() { give_back(f); } }

/// The new description `to` is of the same open file as `from`: it keeps the same mount `rec` and file system in use.
pub fn share(from: u32, to: u32, rec: Option<crate::MntRec>) {
    counted(|| {
        if let Some(p) = crate::ofd::pin_of(from) { crate::ofd::set_pin(to, p); }
        if let Some((ns, mnt, mfl)) = rec { crate::ofd::set_mnt(to, ns, mnt, mfl); }
    });
}

/// Thread `pid` is gone, and whatever it waited in.
pub fn exit(pid: u32) { if N.load(Ordering::Acquire) != 0 { give_back(|e| e.thread == pid); } }
