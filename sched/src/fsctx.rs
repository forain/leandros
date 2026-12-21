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
}

#[repr(C, align(64))]
struct Cell {
    lock: AtomicU32,
    valid: AtomicBool,
    d: UnsafeCell<Option<Data>>,
}
unsafe impl Sync for Cell {}

impl Cell {
    const fn new() -> Cell { Cell { lock: AtomicU32::new(0), valid: AtomicBool::new(false), d: UnsafeCell::new(None) } }
    #[inline]
    fn lock(&self) {
        while self.lock.compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
    }
    #[inline]
    fn unlock(&self) { self.lock.store(0, Ordering::Release); }
}

static CELLS: mm::tasktab::TaskArray<Cell, 1, MAX_TASKS> = mm::tasktab::TaskArray::new();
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
    let slash = old.and_then(|o| o.slash.take());
    Data { root: t.root.clone(), cwd: t.cwd.clone(), slash, mntns: t.mntns.id(), netns: t.netns.id(), ipcns: t.ipcns.id(), umask: t.umask, cred }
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

/// The task leaves its slot: drop the clones (decrements; the Task still owns its own).
pub(crate) fn on_remove(idx: usize) {
    let c = &CELLS[idx];
    let fl = crate::ksync::irq_save();
    c.lock();
    c.valid.store(false, Ordering::Release);
    let old = unsafe { (*c.d.get()).take() };
    c.unlock();
    crate::ksync::irq_restore(fl);
    drop(old);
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

/// True when `pid` is the task running on this CPU (so its cell is the one `with_current` reads).
#[inline]
pub fn is_current(pid: u32) -> bool { pid != 0 && crate::current_pid() == pid }
