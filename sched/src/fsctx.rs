//! Lock-free per-task fs / credential snapshot (lane credsnap).
//!
//! The syscall path used to read the calling task's root, cwd, mount
//! namespace and credentials through `RUN_QUEUE` (about five holds per
//! `stat`). Every task slot now owns a published copy of exactly those
//! fields. The reader is the running task itself: it finds its slot through
//! the per-CPU `CURRENT_SLOT`, takes the slot's own tiny spin lock (IRQs off,
//! the line is private to the CPU the task runs on) and copies or clones out.
//! No `RUN_QUEUE`, no shared line.
//!
//! Writers keep `RUN_QUEUE` as the authority: every site that changes a
//! mirrored `Task` field calls [`publish`] right after the change, still under
//! `RUN_QUEUE` (lock order RUN_QUEUE -> cell). A write is visible to the
//! writer's next syscall and to every other thread's next read. The tick
//! checker ([`check`]) compares each cell with its task and heals + counts a
//! write site that forgot to publish (`MISS`).
//!
//! Reclamation: the cell holds its own `Arc` clones of root/cwd, taken and
//! dropped under the cell lock; a replaced `Arc` is dropped after the cell is
//! unlocked. A reader clones under the lock, so no `Arc` it holds can be freed
//! under it (the Task's own clone is what the reaper drops).
//!
//! `sched.fsctx=0` (cmdline knob [`set_enabled`]) restores the RUN_QUEUE path.

use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::runqueue::MAX_TASKS;
use crate::task::Task;

pub struct Data {
    /// Chroot root (`None` = not chrooted).
    pub root: Option<Arc<[u8]>>,
    /// Working directory (`None` = "/", never changed).
    pub cwd: Option<Arc<[u8]>>,
    /// Private "/" handed out for an unset cwd, created by the first reader (never
    /// allocated under RUN_QUEUE) and carried across publishes.
    slash: Option<Arc<[u8]>>,
    pub mntns: crate::ns::NsId,
    pub netns: crate::ns::NsId,
    pub ipcns: crate::ns::NsId,
    pub umask: u32,
    pub cred: crate::CredSnap,
    /// The credential the task runs file-system calls with instead of its own ([`borrow_cred`]). Part of the slot of this
    /// task and of nothing keyed by its number: `on_remove` drops it on every way out of the run queue, a kill that
    /// never unwinds the kernel stack included, so no later task can get it. Carried across publishes.
    borrowed: Option<Arc<xattr::Cred>>,
    /// File-system calls the task is in that were made by a stacking file system ([`Nested`]). Carried across publishes.
    nested: u8,
    /// Every path of the current call is resolved ([`crate::strict_links`]): 0 or 1. Carried across publishes. Not a `bool`:
    /// `None` of `Option<Data>` would be a third value of it, and has to be all zero ([`assert_zero_is_none`]).
    strict: u8,
}

/// Tasks with [`Data::strict`] set (a cheap "anyone at all" gate).
static STRICTS: AtomicU32 = AtomicU32::new(0);
/// Tasks with a borrowed credential (a cheap "anyone at all" gate).
static BORROWS: AtomicU32 = AtomicU32::new(0);

#[repr(C, align(64))]
struct Cell {
    lock: AtomicU32,
    valid: AtomicBool,
    d: UnsafeCell<Option<Data>>,
}
unsafe impl Sync for Cell {}

impl Cell {
    #[inline]
    fn lock(&self) {
        while self.lock.compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
    }
    #[inline]
    fn unlock(&self) { self.lock.store(0, Ordering::Release); }
}

static CELLS: mm::tasktab::TaskArray<Cell, {mm::tasktab::idx::FSCTX}, MAX_TASKS> = mm::tasktab::TaskArray::new();
pub(crate) fn tasktab_register() { CELLS.register(); }
/// A fresh window page is all zero; Rust does not promise that this reads as
/// `None` for `Option<Data>` (`publish` would drop the "old" value). Boot check.
pub(crate) fn assert_zero_is_none() {
    let c = &CELLS[0];
    assert!(unsafe { (*c.d.get()).is_none() } && !c.valid.load(Ordering::Relaxed), "tasktab: zeroed fsctx cell is not None");
}
static ENABLED: AtomicBool = AtomicBool::new(true);
/// Cells found out of date by the tick checker (a write site without `publish`).
pub static MISS: AtomicU64 = AtomicU64::new(0);

pub fn set_enabled(on: bool) { ENABLED.store(on, Ordering::Relaxed); }

impl Data {
    /// Does the task run file-system calls with a credential that is not its own ([`borrow_cred`])?
    #[inline]
    pub(crate) fn borrows(&self) -> bool { self.borrowed.is_some() }

    /// The working directory, "/" when unset.
    #[inline]
    pub fn cwd_arc(&mut self) -> Arc<[u8]> {
        match &self.cwd {
            Some(c) => c.clone(),
            None => self.slash.get_or_insert_with(|| Arc::from(&b"/"[..])).clone(),
        }
    }
}

fn build(t: &Task, old: Option<&mut Data>) -> Data {
    let cred = crate::cred_of_task(t);
    let (slash, borrowed, nested, strict) = old.map_or((None, None, 0, 0), |o| (o.slash.take(), o.borrowed.take(), o.nested, o.strict));
    Data { root: t.root.clone(), cwd: t.cwd.clone(), slash, borrowed, nested, strict, mntns: t.mntns.id(), netns: t.netns.id(), ipcns: t.ipcns.id(), umask: t.umask, cred }
}

/// Re-publish `t`'s mirrored fields. Call next to every write of `root`,
/// `cwd`, `mntns`, `userns`, `caps` or any uid / gid / group field, with
/// RUN_QUEUE held.
pub fn publish(t: &Task) {
    if t.slot == crate::slot::NO_SLOT { return; }
    let c = &CELLS[t.slot as usize];
    let fl = crate::ksync::irq_save();
    c.lock();
    let mut old = unsafe { (*c.d.get()).take() };
    let new = build(t, old.as_mut());
    unsafe { *c.d.get() = Some(new); }
    c.valid.store(true, Ordering::Release);
    c.unlock();
    crate::ksync::irq_restore(fl);
    drop(old);
}

/// The task leaves its slot: drop the clones (decrements; the Task still owns its own). Returns the credential it had
/// borrowed (killed inside a file-system call): perhaps the last reference, to be dropped without locks.
pub(crate) fn on_remove(idx: usize) -> Option<Arc<xattr::Cred>> {
    let c = &CELLS[idx];
    let fl = crate::ksync::irq_save();
    c.lock();
    c.valid.store(false, Ordering::Release);
    let mut old = unsafe { (*c.d.get()).take() };
    let borrowed = old.as_mut().and_then(|d| d.borrowed.take());
    if borrowed.is_some() { BORROWS.fetch_sub(1, Ordering::Release); }
    // (It may have been killed while it slept in such a call.)
    if old.as_ref().is_some_and(|d| d.strict != 0) { STRICTS.fetch_sub(1, Ordering::Release); }
    c.unlock();
    crate::ksync::irq_restore(fl);
    drop(old);
    borrowed
}

/// Tick checker: heal (and count) a cell that disagrees with its task.
pub(crate) fn check(idx: usize, t: &Task) {
    let c = &CELLS[idx];
    let cred = crate::cred_of_task(t);
    let same = {
        let fl = crate::ksync::irq_save();
        c.lock();
        let s = match unsafe { &*c.d.get() } {
            Some(d) => c.valid.load(Ordering::Relaxed)
                && d.mntns == t.mntns.id() && d.netns == t.netns.id() && d.ipcns == t.ipcns.id() && d.umask == t.umask
                && cred_eq(&d.cred, &cred)
                && opt_eq(&d.root, &t.root)
                && opt_eq(&d.cwd, &t.cwd),
            None => false,
        };
        c.unlock();
        crate::ksync::irq_restore(fl);
        s
    };
    if !same {
        if MISS.fetch_add(1, Ordering::Relaxed) < 8 {
            extern "C" { fn arch_serial_putc(c: u8); fn print_number(n: u32); }
            for &b in b"[fsctx] stale cell, a write site missed publish(): pid=" { unsafe { arch_serial_putc(b) } }
            unsafe { print_number(t.pid); arch_serial_putc(b'\n'); }
        }
        publish(t);
    }
}

fn opt_eq(a: &Option<Arc<[u8]>>, b: &Option<Arc<[u8]>>) -> bool {
    match (a, b) { (None, None) => true, (Some(x), Some(y)) => Arc::ptr_eq(x, y), _ => false }
}

fn cred_eq(a: &crate::CredSnap, b: &crate::CredSnap) -> bool {
    a.fsuid == b.fsuid && a.fsgid == b.fsgid && a.ruid == b.ruid && a.rgid == b.rgid && a.euid == b.euid
        && a.ngroups == b.ngroups && a.groups == b.groups && a.userns == b.userns && a.caps == b.caps
}

/// Run `f` on the calling task's published snapshot. `None` when there is no
/// current task / no published cell / the knob is off: take the RUN_QUEUE path.
#[inline]
pub fn with_current<R>(f: impl FnOnce(&mut Data) -> R) -> Option<R> {
    if !ENABLED.load(Ordering::Relaxed) { return None; }
    let fl = crate::ksync::irq_save();
    let r = match crate::current_slot_idx_irqoff() {
        Some(i) => {
            let c = &CELLS[i];
            c.lock();
            let r = if c.valid.load(Ordering::Relaxed) {
                match unsafe { &mut *c.d.get() } { Some(d) => Some(f(d)), None => None }
            } else { None };
            c.unlock();
            r
        }
        None => None,
    };
    crate::ksync::irq_restore(fl);
    r
}

/// Run `f` on the cell of slot `i` (IRQs off, the cell locked). `None`: no task there.
fn with_slot<R>(i: usize, f: impl FnOnce(&mut Data) -> R) -> Option<R> {
    let c = &CELLS[i];
    c.lock();
    let r = if c.valid.load(Ordering::Relaxed) { unsafe { (*c.d.get()).as_mut() }.map(f) } else { None };
    c.unlock();
    r
}

/// The calling task's file-system calls run with `new` from here on (`None` = its own credential); returns what it had
/// before, to be put back. Not subject to `sched.fsctx=0`. Without a current task (early boot) nothing is recorded.
pub fn borrow_cred(new: Option<Arc<xattr::Cred>>) -> Option<Arc<xattr::Cred>> {
    let (mut new, mut done) = (new, false);
    let fl = crate::ksync::irq_save();
    if let Some(i) = crate::current_slot_idx_irqoff() {
        done = with_slot(i, |d| {
            core::mem::swap(&mut d.borrowed, &mut new);
            match (new.is_some(), d.borrowed.is_some()) {
                (false, true) => { BORROWS.fetch_add(1, Ordering::Release); }
                (true, false) => { BORROWS.fetch_sub(1, Ordering::Release); }
                _ => {}
            }
        }).is_some();
    }
    crate::ksync::irq_restore(fl);
    if done { new } else { None }
}

/// The calling task is inside a call that a stacking file system makes to another one through the VFS. Each runs on the
/// stack of the one before, whatever path led from one to the next, so they are counted where the call is made.
pub struct Nested(());
impl Nested {
    /// None: `max` such calls are under way already.
    pub fn enter(max: u8) -> Option<Nested> {
        // Without a current task (early boot) nothing is counted, by the drop neither.
        with_own(|d| { let ok = d.nested < max; if ok { d.nested += 1; } ok }).unwrap_or(true).then_some(Nested(()))
    }
    /// Is the calling task in one? Then the stacking file system may hold locks of its own.
    pub fn now() -> bool { with_own(|d| d.nested != 0).unwrap_or(false) }
}
impl Drop for Nested { fn drop(&mut self) { with_own(|d| d.nested = d.nested.saturating_sub(1)); } }

/// [`crate::strict_links`]: one flag of the calling task's cell, and no lock while no task at all has it set.
#[inline]
pub(crate) fn strict() -> bool { STRICTS.load(Ordering::Acquire) != 0 && with_own(|d| d.strict != 0).unwrap_or(false) }
/// [`crate::set_strict_links`]. Without a current task (early boot) nothing is recorded.
pub(crate) fn set_strict(v: bool) -> bool {
    // (The task's own flag is counted, so with a count of zero it is clear.)
    if !v && STRICTS.load(Ordering::Acquire) == 0 { return false; }
    with_own(|d| {
        match (d.strict != 0, v) {
            (false, true) => { STRICTS.fetch_add(1, Ordering::Release); }
            (true, false) => { STRICTS.fetch_sub(1, Ordering::Release); }
            _ => {}
        }
        core::mem::replace(&mut d.strict, v as u8) != 0
    }).unwrap_or(false)
}

/// Run `f` on the calling task's cell. Not subject to `sched.fsctx=0`.
fn with_own<R>(f: impl FnOnce(&mut Data) -> R) -> Option<R> {
    let fl = crate::ksync::irq_save();
    let r = crate::current_slot_idx_irqoff().and_then(|i| with_slot(i, f));
    crate::ksync::irq_restore(fl);
    r
}

/// The credential task `pid` has borrowed. Read from the slot the task itself occupies, never by its number alone.
#[inline]
pub fn borrowed_cred(pid: u32) -> Option<xattr::Cred> {
    if BORROWS.load(Ordering::Acquire) == 0 { return None; }
    borrowed_cred_slow(pid)
}
fn borrowed_cred_slow(pid: u32) -> Option<xattr::Cred> {
    if is_current(pid) {
        let fl = crate::ksync::irq_save();
        let r = crate::current_slot_idx_irqoff().and_then(|i| with_slot(i, |d| d.borrowed.as_deref().copied()));
        crate::ksync::irq_restore(fl);
        if let Some(r) = r { return r; }
    }
    // A server thread asks for its client: RUN_QUEUE keeps the task in its slot meanwhile.
    let rq = crate::RUN_QUEUE.lock();
    let i = rq.find_pid(pid)?.slot;
    if i == crate::slot::NO_SLOT { return None; }
    let fl = crate::ksync::irq_save();
    let r = with_slot(i as usize, |d| d.borrowed.as_deref().copied());
    crate::ksync::irq_restore(fl);
    r.flatten()
}

/// True when `pid` is the task running on this CPU (so its cell is the one `with_current` reads).
#[inline]
pub fn is_current(pid: u32) -> bool { pid != 0 && crate::current_pid() == pid }
