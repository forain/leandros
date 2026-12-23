//! Landlock: a program takes rights to files away from itself and from what it starts. ABI 1 (files). This is the state: rulesets,
//! the domains of the threads, who may look into whom, and what a call may work on ([`hold`]). The checks of the system calls
//! are in the kernel (`landlock.rs`), which knows paths. Reference: Linux `security/landlock`.
//!
//! A [`Ruleset`] lies behind a descriptor and grows by rules. `restrict_self` copies it into a new [`Domain`], the newest layer
//! of the calling thread; its children inherit it and nothing takes it away. An access needs the grant of every layer that
//! handles the right.
//!
//! Off unless the command line has `landlock=on`: then nobody is ever confined.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::ksync::{KSpinLock, MustFinish};
use crate::RUN_QUEUE;

pub const EXECUTE: u32 = 1 << 0;
pub const WRITE_FILE: u32 = 1 << 1;
pub const READ_FILE: u32 = 1 << 2;
pub const READ_DIR: u32 = 1 << 3;
pub const REMOVE_DIR: u32 = 1 << 4;
pub const REMOVE_FILE: u32 = 1 << 5;
pub const MAKE_CHAR: u32 = 1 << 6;
pub const MAKE_DIR: u32 = 1 << 7;
pub const MAKE_REG: u32 = 1 << 8;
pub const MAKE_SOCK: u32 = 1 << 9;
pub const MAKE_FIFO: u32 = 1 << 10;
pub const MAKE_BLOCK: u32 = 1 << 11;
pub const MAKE_SYM: u32 = 1 << 12;
/// All rights of ABI 1.
pub const ALL: u32 = (1 << 13) - 1;
/// Those that a rule for something else than a directory may give.
pub const OF_FILES: u32 = EXECUTE | WRITE_FILE | READ_FILE;

/// Layers of a domain (Linux `LANDLOCK_MAX_NUM_LAYERS`).
pub const MAX_LAYERS: usize = 16;
/// Rules of a ruleset. Each one keeps a file open.
const MAX_RULES: usize = 4096;

const EPERM: isize = -1;
const E2BIG: isize = -7;
const ENOMEM: isize = -12;

static ON: AtomicBool = AtomicBool::new(false);
/// Somebody has been confined since boot: before that no path call looks any further.
static USED: AtomicBool = AtomicBool::new(false);

/// Read `landlock=on|off` from the command line, before the first user process. The last one counts.
pub fn init(cmdline: &str) {
    for w in cmdline.split_whitespace() {
        match w { "landlock=on" => ON.store(true, Ordering::Release), "landlock=off" => ON.store(false, Ordering::Release), _ => {} }
    }
}

pub fn enabled() -> bool { ON.load(Ordering::Relaxed) }

// ── Rules ────────────────────────────────────────────────────────────────────

/// A file kept open, so that its inode number stays its own. Closed by a worker: the last reference may go in any context.
struct Pin(Option<Box<Closing>>);
// Nobody looks into it: it is only dropped.
unsafe impl Sync for Pin {}
struct Closing { _file: Box<dyn Any + Send>, next: Option<Box<Closing>> }

static CLOSING: KSpinLock<Option<Box<Closing>>> = KSpinLock::new(None);
static CLOSE_WORK: crate::workqueue::Work = crate::workqueue::Work::new(close_pins, 0);

impl Drop for Pin {
    fn drop(&mut self) {
        let Some(mut c) = self.0.take() else { return };
        {
            let mut l = CLOSING.lock();
            c.next = l.take();
            *l = Some(c);
        }
        crate::workqueue::queue_work(&CLOSE_WORK);
    }
}

extern "C" fn close_pins(_: usize) {
    loop {
        let _end = MustFinish::new();
        let c = {
            let mut l = CLOSING.lock();
            let Some(mut c) = l.take() else { return };
            *l = c.next.take();
            c
        };
        drop(c);
    }
}

#[derive(Clone)]
struct Rule { dev: u64, ino: u64, rights: u32, _pin: Arc<Pin> }

/// The rights that `rules` (sorted) give for an object.
fn rights_of(rules: &[Rule], id: (u64, u64)) -> u32 {
    rules.binary_search_by(|r| (r.dev, r.ino).cmp(&id)).map_or(0, |i| rules[i].rights)
}

pub struct Ruleset {
    id: u32,
    pub handled: u32,
    /// Descriptors that name it.
    refs: AtomicU32,
    /// Sorted by object.
    rules: KSpinLock<Vec<Rule>>,
}

/// The rulesets that have descriptors.
static RULESETS: KSpinLock<Vec<Arc<Ruleset>>> = KSpinLock::new(Vec::new());
static NEXT: AtomicU32 = AtomicU32::new(1);

/// Is there memory for the few small objects that a call makes? (Of an `Arc` nobody hears that there is none.)
fn memory_left() -> bool { Vec::<u8>::new().try_reserve_exact(1024).is_ok() }

/// Room for one more entry in the list behind `l`, made with the lock open. False: no memory.
fn grow<T>(l: &KSpinLock<Vec<T>>) -> bool {
    loop {
        let (len, cap) = { let v = l.lock(); (v.len(), v.capacity()) };
        if len < cap { return true; }
        let mut bigger: Vec<T> = Vec::new();
        if bigger.try_reserve_exact((cap * 2).max(8)).is_err() { return false; }
        let mut v = l.lock();
        if v.capacity() == cap && v.len() <= bigger.capacity() {
            bigger.append(&mut v);
            core::mem::swap(&mut *v, &mut bigger);
        }
        drop(v);
        // The old, empty list goes here, with the lock open.
        drop(bigger);
    }
}

/// A new ruleset with one descriptor reference, the caller's ([`put`]).
pub fn create(handled: u32) -> Option<Arc<Ruleset>> {
    if !memory_left() { return None; }
    let mut r = Arc::new(Ruleset { id: 0, handled, refs: AtomicU32::new(1), rules: KSpinLock::new(Vec::new()) });
    loop {
        if !grow(&RULESETS) { return None; }
        let mut l = RULESETS.lock();
        if l.len() == l.capacity() { continue; }
        let id = loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            if id != 0 && !l.iter().any(|r| r.id == id) { break id; }
        };
        if let Some(r) = Arc::get_mut(&mut r) { r.id = id; }
        l.push(r.clone());
        return Some(r);
    }
}

/// Another descriptor reference.
pub fn get(id: u32) -> Option<Arc<Ruleset>> {
    let l = RULESETS.lock();
    let r = l.iter().find(|r| r.id == id)?;
    r.refs.fetch_add(1, Ordering::Relaxed);
    Some(r.clone())
}

/// A descriptor reference goes; with the last one the ruleset.
pub fn put(id: u32) {
    let gone = {
        let mut l = RULESETS.lock();
        let Some(i) = l.iter().position(|r| r.id == id) else { return };
        if l[i].refs.fetch_sub(1, Ordering::AcqRel) != 1 { return; }
        l.swap_remove(i)
    };
    drop(gone);
}

impl Ruleset {
    pub fn id(&self) -> u32 { self.id }

    /// Allow `rights` on the object `(dev, ino)` and below it. `file` keeps it open.
    pub fn allow(&self, (dev, ino): (u64, u64), rights: u32, file: Box<dyn Any + Send>) -> isize {
        if !memory_left() { return ENOMEM; }
        let pin = Arc::new(Pin(Some(Box::new(Closing { _file: file, next: None }))));
        loop {
            if !grow(&self.rules) { return ENOMEM; }
            let mut l = self.rules.lock();
            match l.binary_search_by(|r| (r.dev, r.ino).cmp(&(dev, ino))) {
                Ok(i) => l[i].rights |= rights,
                Err(_) if l.len() >= MAX_RULES => return E2BIG,
                Err(_) if l.len() == l.capacity() => continue,
                Err(i) => l.insert(i, Rule { dev, ino, rights, _pin: pin }),
            }
            return 0;
        }
    }

    /// A copy of the rules as they are now.
    fn copy(&self) -> Option<Vec<Rule>> {
        let mut out = Vec::new();
        loop {
            let n = self.rules.lock().len();
            if out.try_reserve_exact(n).is_err() { return None; }
            let l = self.rules.lock();
            if l.len() > out.capacity() { continue; }
            out.extend(l.iter().cloned());
            return Some(out);
        }
    }
}

// ── Domains ──────────────────────────────────────────────────────────────────

pub struct Domain {
    handled: u32,
    rules: Vec<Rule>,
    parent: Option<Arc<Domain>>,
    layers: usize,
}

impl Domain {
    fn chain(&self) -> impl Iterator<Item = &Domain> { core::iter::successors(Some(self), |d| d.parent.as_deref()) }

    /// A request for `rights`.
    pub fn ask(&self, rights: u32) -> Ask<'_> {
        let mut left = [0; MAX_LAYERS];
        for (l, d) in left.iter_mut().zip(self.chain()) { *l = rights & d.handled; }
        Ask { d: self, left }
    }
}

/// What each layer still has to grant.
pub struct Ask<'a> { d: &'a Domain, left: [u32; MAX_LAYERS] }

impl Ask<'_> {
    /// Nothing is missing.
    pub fn granted(&self) -> bool { self.left.iter().all(|&l| l == 0) }
    /// The object `id` lies on the way from the file to the root.
    pub fn passes(&mut self, id: (u64, u64)) {
        for (l, d) in self.left.iter_mut().zip(self.d.chain()) {
            if *l != 0 { *l &= !rights_of(&d.rules, id); }
        }
    }
}

/// Is the calling thread confined? Takes no lock.
#[inline]
pub fn confined() -> bool {
    USED.load(Ordering::Relaxed) && crate::with_current_slot(|s| s.land.load(Ordering::Relaxed)).unwrap_or(true)
}

/// The calling thread's domain.
pub fn current() -> Option<Arc<Domain>> {
    if !confined() { return None; }
    RUN_QUEUE.lock().find_pid(crate::current_pid()).and_then(|t| t.landlock.clone())
}

/// Confine the calling thread by `r` too.
pub fn restrict(r: &Ruleset) -> isize {
    // The privilege is asked by the caller of this function first, as Linux orders the errors.
    let parent = current();
    let layers = parent.as_ref().map_or(0, |p| p.layers) + 1;
    if layers > MAX_LAYERS { return E2BIG; }
    let Some(rules) = r.copy() else { return ENOMEM };
    if !memory_left() { return ENOMEM; }
    let d = Arc::new(Domain { handled: r.handled, rules, parent, layers });
    USED.store(true, Ordering::Release);
    // Only the thread itself changes this, so the parent is still the one above.
    let old = RUN_QUEUE.lock().find_pid_mut(crate::current_pid()).and_then(|t| t.landlock.replace(d));
    let _ = crate::with_current_slot(|s| s.land.store(true, Ordering::Relaxed));
    drop(old);
    0
}

/// May the calling thread confine itself: no_new_privs, or CAP_SYS_ADMIN in its user namespace?
pub fn may_restrict() -> isize {
    if crate::no_new_privs() || crate::caps::capable(21 /* CAP_SYS_ADMIN */) { 0 } else { EPERM }
}

/// The calling thread ends: its domain goes outside the run queue lock.
pub(crate) fn release_current() {
    if !USED.load(Ordering::Relaxed) { return; }
    let d = RUN_QUEUE.lock().find_pid_mut(crate::current_pid()).and_then(|t| t.landlock.take());
    let _ = crate::with_current_slot(|s| s.land.store(false, Ordering::Relaxed));
    drop(d);
}

/// May a thread with domain `c` look into one with domain `t`? Only if that one is confined at least as much. Under RUN_QUEUE.
pub(crate) fn covers(c: &Option<Arc<Domain>>, t: &Option<Arc<Domain>>) -> bool {
    let Some(c) = c else { return true };
    t.as_ref().map_or(false, |t| t.chain().any(|d| core::ptr::eq(d, &**c)))
}

// ── What a call works on ─────────────────────────────────────────────────────
//
// The rights are asked for by path, and a path may lead elsewhere a moment later. So the file system tells of its walks
// (`fscore::serve::Host::walked`): the kernel notes the inodes on the way to what it judged ([`learn`]) and the walk of the
// call itself must find the same ones ([`hold`]). What the call then does, it does to the inodes of that walk.

/// The way of a walk: the inodes from the root of the volume at `port` to the object, by the file system's own numbers.
#[derive(Clone, PartialEq, Eq)]
pub struct Way { pub port: u32, pub inos: Vec<u64> }

/// What the walks of a call may find.
#[derive(Default)]
pub struct Held {
    /// The object itself.
    pub object: Option<Way>,
    /// The directory that it is in, or will be.
    pub parent: Option<Way>,
    /// The number of the object is not known: anything in `parent` will do.
    pub any_child: bool,
    /// For a rename: number and type of the file, and of the one that has the new name.
    pub names: Option<((u64, u32), Option<(u64, u32)>)>,
}
impl Held {
    fn allows(&self, port: u32, chain: &[u64]) -> bool {
        let is = |w: &Option<Way>, c: &[u64]| w.as_ref().map_or(false, |w| w.port == port && w.inos == c);
        is(&self.object, chain) || is(&self.parent, chain)
            || self.any_child && chain.split_last().map_or(false, |(_, dir)| is(&self.parent, dir))
    }
}

struct Watch {
    /// None: the walks are only noted.
    held: Option<*const Held>,
    last: Option<Way>,
    refused: bool,
}

/// The watch of the calling thread, for `f`.
fn with_watch<R>(f: impl FnOnce(&mut Watch) -> R) -> Option<R> {
    if !USED.load(Ordering::Relaxed) { return None; }
    let p = crate::with_current_slot(|s| s.land_watch.load(Ordering::Relaxed)).unwrap_or(0) as *mut Watch;
    // SAFETY: only this thread sets and reads it, and `watch` takes it away before the object goes.
    if p.is_null() { None } else { Some(f(unsafe { &mut *p })) }
}

fn set_watch(p: usize) -> usize { crate::with_current_slot(|s| s.land_watch.swap(p, Ordering::Relaxed)).unwrap_or(0) }

fn watch<R>(held: Option<*const Held>, f: impl FnOnce() -> R) -> (R, Watch) {
    let mut w = core::mem::ManuallyDrop::new(Watch { held, last: None, refused: false });
    let p: *mut Watch = &mut *w;
    // (A thread that is killed in `f` comes back here.)
    let _end = MustFinish::new();
    let was = set_watch(p as usize);
    let r = f();
    set_watch(was);
    // SAFETY: nobody has the pointer any more, and `w` is not used again.
    (r, unsafe { p.read() })
}

/// Run `f`, a look at one path. With its result the way of the last walk that found something (None: no file system was asked,
/// the VFS serves the path itself), or Err when a link was in the way or memory ran out.
pub fn learn<R>(f: impl FnOnce() -> R) -> (R, Result<Option<Way>, ()>) {
    let (r, w) = watch(None, f);
    (r, if w.refused { Err(()) } else { Ok(w.last) })
}

/// Run the call `f`, whose walks may find only what is in `held`. True with the result: something else was there, and nothing was
/// done to it.
pub fn hold<R>(held: &Held, f: impl FnOnce() -> R) -> (R, bool) {
    let (r, w) = watch(Some(held), f);
    (r, w.refused)
}

/// Are the walks of the calling thread looked at?
#[inline]
pub fn watched() -> bool {
    USED.load(Ordering::Relaxed) && crate::with_current_slot(|s| s.land_watch.load(Ordering::Relaxed)).unwrap_or(0) != 0
}

/// A walk has found the inodes `chain` (`fscore::serve::Host::walked`). After a refusal nothing is allowed any more: the call
/// begins again.
pub fn walked(port: u32, chain: &[u64], acts: bool) -> bool {
    with_watch(|w| {
        match w.held {
            None => {
                let mut inos = Vec::new();
                if inos.try_reserve_exact(chain.len()).is_err() { w.refused = true; return false; }
                inos.extend_from_slice(chain);
                w.last = Some(Way { port, inos });
            }
            // SAFETY: `hold` has borrowed it until the watch ends.
            Some(h) => if acts && (w.refused || !unsafe { &*h }.allows(port, chain)) { w.refused = true; return false; },
        }
        true
    }).unwrap_or(true)
}

/// A rename has found these files under its names: number and type.
pub fn renames(src: (u64, u32), dst: Option<(u64, u32)>) -> bool {
    with_watch(|w| {
        // SAFETY: as in `walked`.
        let Some(names) = w.held.and_then(|h| unsafe { &*h }.names) else { return true };
        // (Another spelling of the same name replaces nothing.)
        let ok = names.0 == src && (names.1 == dst || dst.is_none() && names.1 == Some(src));
        if !ok { w.refused = true; }
        ok
    }).unwrap_or(true)
}

/// A link was in the way of a watched call. False: nobody watches.
pub fn refuse() -> bool { with_watch(|w| w.refused = true).is_some() }

/// Until this is dropped the walks of the thread are its file system's own (the layers of an overlay).
pub struct Paused(usize);
pub fn pause() -> Paused { Paused(if USED.load(Ordering::Relaxed) { set_watch(0) } else { 0 }) }
impl Drop for Paused {
    fn drop(&mut self) { if self.0 != 0 { set_watch(self.0); } }
}
