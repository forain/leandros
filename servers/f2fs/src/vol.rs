//! The mounted volumes. Each has its own lock, `Vol::lock`: it holds the volume's `MountState`, and a request, a mount, an
//! unmount or a remount of one volume never waits for another volume's.
//!
//! Finding a volume takes no lock: its place `i` in `VOLS` is the one whose `CP_SEQ[i].port` is its port. That port is set before
//! the state is there and cleared before it is gone, so whoever has the lock looks at the state again (`lock_vol`).
//!
//! Order: the volume's checkpoint lock (`CpSeq::lock`), then its `Vol::lock`, then the disk. `TABLE` (which volumes there are)
//! comes before a `Vol::lock`. A task never has the locks of two volumes: a volume in a file of another one (a loop device) waits
//! for that one while its I/O runs, on the loop device's own thread. So nothing a request to one volume does may take the lock
//! of another one either; what concerns all of them is a flag they look at (`drop_clean_soon`).
//!
//! The lock is a `sched::iolock::IoMutex`: a SLEEPING FIFO mutex (lane fsio). It used to be held across block I/O, a read on the
//! PC's USB stick takes milliseconds per command, and its waiters park instead of spinning. Since lane nostall no request reads
//! or writes the device with it held in normal operation: file data is read with the lock dropped (`read_unlocked`), metadata
//! misses are fetched with it dropped and the request rerun (`with_mount`), and checkpoints write unlocked
//! (`checkpoint_unlocked`). Callers must hold no spinlock (the survey of every entry point is in
//! artifacts/notes/lane-fsio-2026-10-09.md); a caller that cannot sleep degrades to a spin with interrupt windows and `[KSYNC]`
//! names it once. Its name in log lines, and in older comments of this crate, is `F2FS_MOUNTS`.

use super::*;
use atomic::Ordering::{Acquire, Relaxed, Release};
use alloc::vec::Vec;
use core::panic::Location;

/// The state is behind a pointer, and that is a correctness requirement: by value a slot of the table was a whole `MountState`,
/// which rustc builds on the stack before it moves it in (a 155,880 B frame in `mount`, on a 64 KiB kernel stack).
/// `scripts/check-stack-frames.py` fails the build if any frame gets near the stack again.
type State = Option<Box<MountState>>;

/// (Aligned: what one volume's requests write is not on another one's cache lines.)
#[repr(align(128))]
pub(crate) struct Vol {
    lock: sched::iolock::IoMutex<State>,
    /// The place is taken: from the start of a mount to the end of its unmount.
    used: atomic::AtomicBool,
    /// The block device of the volume while its state is here, else `NO_DEV`.
    dev: atomic::AtomicUsize,
    /// `/proc/f2fsdropcache`: the next request drops the clean blocks first.
    drop_clean: atomic::AtomicBool,
    /// Open-file slots closed where the lock could not be waited for (`close_slot_raw`), and those `fast_close` queued. The next
    /// one to get the lock applies them; `closes_n` is the length of both.
    pub(crate) closes: Mutex<Closes>,
    closes_n: atomic::AtomicU32,
    // What the holder of the lock does. Written by it only; the hung-task detector reads it without the lock it reports on.
    hold_t0: atomic::AtomicU64,
    hold_wait0: atomic::AtomicU64,
    hold_io_ns: [atomic::AtomicU64; IO_KINDS],
    hold_io_n: [atomic::AtomicU32; IO_KINDS],
    act_code: atomic::AtomicU64,
    act_loc: atomic::AtomicUsize,
    act_t0: atomic::AtomicU64,
}

/// `raw` may be pushed to where nothing can wait for memory: both lists get room for `CLOSES_ROOM` slots at the mount, and
/// `apply_closes` swaps them with the empty `spare` ones, so the room stays. Only more than that in one hold of the lock grows them.
pub(crate) struct Closes { raw: Vec<u64>, fast: Vec<u64>, spare: [Vec<u64>; 2] }
const CLOSES_ROOM: usize = 2 * CLOSES_MAX as usize;

pub(crate) const CLOSES_MAX: u32 = 64;

pub(crate) static VOLS: [Vol; MAX_MOUNTS] = [const { Vol {
    lock: sched::iolock::IoMutex::new_spinning(sched::lockwatch::L_F2FS, "F2FS_MOUNTS", None),
    used: atomic::AtomicBool::new(false),
    dev: atomic::AtomicUsize::new(NO_DEV),
    drop_clean: atomic::AtomicBool::new(false),
    closes: Mutex::new(Closes { raw: Vec::new(), fast: Vec::new(), spare: [Vec::new(), Vec::new()] }),
    closes_n: atomic::AtomicU32::new(0),
    hold_t0: atomic::AtomicU64::new(0),
    hold_wait0: atomic::AtomicU64::new(0),
    hold_io_ns: [const { atomic::AtomicU64::new(0) }; IO_KINDS],
    hold_io_n: [const { atomic::AtomicU32::new(0) }; IO_KINDS],
    act_code: atomic::AtomicU64::new(0),
    act_loc: atomic::AtomicUsize::new(0),
    act_t0: atomic::AtomicU64::new(0),
} }; MAX_MOUNTS];

/// One more than the highest place ever used: how far a look at all volumes goes.
static TOP: atomic::AtomicUsize = atomic::AtomicUsize::new(0);

fn used_vols() -> &'static [Vol] { &VOLS[..TOP.load(Acquire).min(MAX_MOUNTS)] }

/// Which volumes there are: held to look for a device and claim it (`mount_with_pinned`), to take a place and to put a new volume
/// there. No device I/O under it, and nobody who has a `Vol::lock` may ask for it.
pub(crate) static TABLE: sched::iolock::IoMutex<()> = sched::iolock::IoMutex::new(sched::lockwatch::L_F2FS, "f2fs volume table", ());

pub(crate) type TableGuard = sched::iolock::IoGuard<'static, ()>;

/// A free place, now taken. Give it back with `free_place`.
pub(crate) fn take_place(_t: &TableGuard) -> Option<usize> {
    let i = VOLS.iter().position(|v| !v.used.load(Acquire))?;
    VOLS[i].used.store(true, Release);
    TOP.fetch_max(i + 1, atomic::Ordering::AcqRel);
    Some(i)
}

/// The last thing a failed mount or an unmount does with its place.
pub(crate) fn free_place(i: usize) { VOLS[i].used.store(false, Release); }

/// The devices of the volumes that are mounted.
pub(crate) fn devs() -> impl Iterator<Item = usize> { used_vols().iter().map(|v| v.dev.load(Acquire)).filter(|&d| d != NO_DEV) }

/// A new volume is there for everybody.
pub(crate) fn put_state(_t: &TableGuard, i: usize, ms: Box<MountState>) {
    let mut room = [const { Vec::new() }; 4];
    for r in &mut room { r.reserve_exact(CLOSES_ROOM); } // bounded: 1 KiB, and the mount may wait for it
    let mut g = VOLS[i].lock.lock();
    {
        let mut q = VOLS[i].closes.lock();
        let q = &mut *q;
        for (v, r) in [&mut q.raw, &mut q.fast].into_iter().chain(&mut q.spare).zip(&mut room) { if v.capacity() < r.capacity() { r.append(v); core::mem::swap(v, r); } }
    }
    VOLS[i].dev.store(ms.dev, Release);
    *g = Some(ms);
}

type Inner = sched::iolock::IoGuard<'static, State>;

/// The lock of a volume whose state is there: `IoGuard` plus what the hold spent on device I/O.
/// On release, a hold of `LONG_HOLD_NS` or more is followed (after the lock
/// is free, after iolock's own `[LOCKHOLD]` line) by one `[F2FS] long hold`
/// line naming the request and splitting the time into device I/O by kind
/// and, of that, the wait for the disk lock (lane nostall).
pub(crate) struct VolGuard { g: Option<Inner>, v: &'static Vol }

impl core::ops::Deref for VolGuard {
    type Target = MountState;
    #[inline]
    fn deref(&self) -> &MountState { self.g.as_ref().and_then(|g| g.as_deref()).expect("f2fs: no state") }
}
impl core::ops::DerefMut for VolGuard {
    #[inline]
    fn deref_mut(&mut self) -> &mut MountState { self.g.as_mut().and_then(|g| g.as_deref_mut()).expect("f2fs: no state") }
}

/// The lock of a volume whose state is being taken down: nobody finds the volume any more, and its place is free when this goes.
pub(crate) struct Ending { _g: VolGuard, i: usize }
impl Ending { pub(crate) fn idx(&self) -> usize { self.i } }
impl Drop for Ending {
    fn drop(&mut self) {
        // The device last: a mount of it that finds it waits for the lock, one that does not may start.
        let mut q = self._g.v.closes.lock();
        q.raw.clear();
        q.fast.clear();
        self._g.v.closes_n.store(0, Release);
        drop(q);
        self._g.v.drop_clean.store(false, Relaxed);
        self._g.v.dev.store(NO_DEV, Release);
        free_place(self.i);
    }
}

impl VolGuard {
    /// `None`: nothing is mounted here (any more), or another volume than the caller looks for.
    #[inline]
    fn new(g: Inner, v: &'static Vol, loc: &'static Location<'static>, want: impl FnOnce(&MountState) -> bool) -> Option<Self> {
        if !g.as_deref().is_some_and(want) { return None; }
        v.hold_t0.store(sched::monotonic_ns(), Relaxed);
        v.hold_wait0.store(drivers::usb_storage::task_disk_wait_ns(sched::current_pid()), Relaxed);
        for k in 0..IO_KINDS {
            v.hold_io_ns[k].store(0, Relaxed);
            v.hold_io_n[k].store(0, Relaxed);
        }
        v.act_set(ACT_LOCKED, loc);
        let mut g = VolGuard { g: Some(g), v };
        if v.closes_n.load(Acquire) != 0 { g.apply_closes(); }
        Some(g)
    }

    /// Was a drop of the clean blocks asked for (`drop_clean_soon`)?
    pub(crate) fn drop_clean_due(&self) -> bool { self.v.drop_clean.load(Relaxed) && self.v.drop_clean.swap(false, Relaxed) }

    /// Take the state out for good (unmount). The lock stays held until `Ending` goes, at the end of the teardown.
    pub(crate) fn end(mut self) -> (Box<MountState>, Ending) {
        let ms = self.g.as_mut().and_then(|g| g.take()).expect("f2fs: no state");
        let i = (self.v as *const Vol as usize - VOLS.as_ptr() as usize) / core::mem::size_of::<Vol>();
        (ms, Ending { _g: self, i })
    }

    /// The closes that did not wait for the lock.
    #[cold]
    fn apply_closes(&mut self) {
        // Taken and counted under one guard: a push in between would be stranded (counter zeroed with an entry queued).
        let (mut raw, mut fast) = {
            let mut q = self.v.closes.lock();
            self.v.closes_n.store(0, Release);
            let [a, b] = core::mem::take(&mut q.spare);
            (core::mem::replace(&mut q.raw, a), core::mem::replace(&mut q.fast, b))
        };
        let ms = &mut **self;
        for slot in raw.drain(..) { close_slot_in(ms, slot as usize); }
        for slot in fast.drain(..) { ms.cache.run_bad = false; let _ = handle_close(ms, slot); }
        self.v.closes.lock().spare = [raw, fast];
    }
}

impl Drop for VolGuard {
    fn drop(&mut self) {
        let v = self.v;
        let now = sched::monotonic_ns();
        let held = now.saturating_sub(v.hold_t0.load(Relaxed));
        let mut long = held >= sched::iolock::LONG_HOLD_NS;
        // The first few holds of the boot that did device I/O are reported
        // whatever their length: after lane nostall that should be only
        // unmounts and the shutdown, so anything else names a path left.
        if !long && v.hold_io_n.iter().any(|n| n.load(Relaxed) != 0) && FIRST_IO_HOLDS_REPORTED.fetch_add(1, Relaxed) < 6 {
            long = true;
        }
        let (mut io_ns, mut io_n) = ([0u64; IO_KINDS], [0u32; IO_KINDS]);
        let (mut wait, mut code, mut loc) = (0, 0, 0);
        if long {
            loc = v.act_loc.load(Relaxed);
            for k in 0..IO_KINDS {
                io_ns[k] = v.hold_io_ns[k].load(Relaxed);
                io_n[k] = v.hold_io_n[k].load(Relaxed);
            }
            wait = drivers::usb_storage::task_disk_wait_ns(sched::current_pid()).saturating_sub(v.hold_wait0.load(Relaxed));
            code = v.act_code.load(Relaxed);
        }
        drop(self.g.take());
        if long { report_long_hold(now, held, code, loc, &io_ns, &io_n, wait); }
    }
}

/// The place of the volume behind `port`.
#[inline]
pub(crate) fn vol_of(port: u32) -> Option<&'static Vol> {
    if port == 0 { return None; }
    CP_SEQ.iter().position(|s| s.port.load(Acquire) == port).map(|i| &VOLS[i])
}

/// Lock the volume behind `port` (sleeping) and apply its deferred closes. None: there is none.
#[track_caller]
pub(crate) fn lock_vol(port: u32) -> Option<VolGuard> {
    let loc = Location::caller();
    let v = vol_of(port)?;
    VolGuard::new(v.lock.lock(), v, loc, |m| m.port == port)
}

/// `lock_vol`, but only if the lock is free now. Err: it is not.
#[track_caller]
pub(crate) fn try_lock_vol(port: u32) -> Result<Option<VolGuard>, ()> {
    let loc = Location::caller();
    let Some(v) = vol_of(port) else { return Ok(None) };
    let g = v.lock.try_lock().ok_or(())?;
    Ok(VolGuard::new(g, v, loc, |m| m.port == port))
}

/// Lock the volume on block device `dev`. Waits for the end of its unmount, if one runs: None then.
#[track_caller]
pub(crate) fn lock_dev(dev: usize) -> Option<VolGuard> {
    let loc = Location::caller();
    if dev == NO_DEV { return None; }
    let v = used_vols().iter().find(|v| v.dev.load(Acquire) == dev)?;
    VolGuard::new(v.lock.lock(), v, loc, |m| m.dev == dev)
}

/// Every volume in turn, each locked only while it is looked at.
#[track_caller]
pub(crate) fn each_vol() -> impl Iterator<Item = VolGuard> {
    let loc = Location::caller();
    used_vols().iter().filter(|v| v.dev.load(Acquire) != NO_DEV).filter_map(move |v| VolGuard::new(v.lock.lock(), v, loc, |_| true))
}

/// The ports of the volumes `f` names, without a lock held afterwards. Fixed array, no allocation.
#[track_caller]
pub(crate) fn ports_of(f: impl Fn(&MountState) -> bool) -> ([u32; MAX_MOUNTS], usize) {
    let (mut ports, mut n) = ([0u32; MAX_MOUNTS], 0);
    for m in each_vol() { if n < MAX_MOUNTS && f(&m) { ports[n] = m.port; n += 1; } }
    (ports, n)
}

/// Every volume drops its clean blocks at its next request.
pub(crate) fn drop_clean_soon() { for v in used_vols() { v.drop_clean.store(true, Relaxed); } }

impl Vol {
    /// Queue the close of an open-file slot for the next one that gets the lock; `fast`: `fast_close`.
    pub(crate) fn queue_close(&self, slot: u64, fast: bool, still: impl FnOnce() -> bool) {
        let mut q = self.closes.lock();
        // An unmount clears the queue after the volume's port: what comes later must not be left for the next volume here.
        if !still() { return; }
        if fast { q.fast.push(slot) } else { q.raw.push(slot) }
        self.closes_n.store((q.raw.len() + q.fast.len()) as u32, Release);
    }
    pub(crate) fn closes_full(&self) -> bool { self.closes_n.load(Acquire) >= CLOSES_MAX }

    fn act_set(&self, code: u64, loc: &'static Location<'static>) {
        // Every lock acquisition runs this: no clock read for the plain "holds the
        // lock" state (its age is the lock's own hold time, T0 == 0), and a store
        // only when the value changes, so the lines stay shared between CPUs that
        // take the lock in turn (create/unlink t4: monotonic_ns was 7% of the guest).
        let l = loc as *const _ as usize;
        if self.act_code.load(Relaxed) != code { self.act_code.store(code, Relaxed); }
        if self.act_loc.load(Relaxed) != l { self.act_loc.store(l, Relaxed); }
        if code == ACT_LOCKED {
            if self.act_t0.load(Relaxed) != 0 { self.act_t0.store(0, Relaxed); }
        } else {
            self.act_t0.store(sched::monotonic_ns(), Relaxed);
        }
    }
}

// ── Device I/O done while holding a volume's lock (lane nostall) ──────────────
//
// Every block request this server makes goes through `io_*`, which time it and, when the caller holds the lock of the
// device's volume, charge it to the hold by kind. Read only by the holder's own `VolGuard` drop.
pub(crate) const IO_KINDS: usize = 4;
pub(crate) const IO_READ_MISS: usize = 0;
pub(crate) const IO_READ_DIRECT: usize = 1;
pub(crate) const IO_WRITE: usize = 2;
pub(crate) const IO_FLUSH: usize = 3;
const IO_KIND_NAMES: [&str; IO_KINDS] = ["read-miss", "data-read", "write", "flush"];
/// Block requests issued with a lock held since the last summary window.
static LOCKED_IO_COUNT: atomic::AtomicU32 = atomic::AtomicU32::new(0);

pub(crate) fn io_charge(dev: usize, kind: usize, t0: u64) {
    let pid = sched::current_pid();
    if pid == 0 { return; }
    let Some(v) = used_vols().iter().find(|v| v.dev.load(Relaxed) == dev) else { return };
    if !v.lock.is_locked() || v.lock.owner_pid() != pid { return; }
    v.hold_io_ns[kind].fetch_add(sched::monotonic_ns().saturating_sub(t0), Relaxed);
    v.hold_io_n[kind].fetch_add(1, Relaxed);
    LOCKED_IO_COUNT.fetch_add(1, Relaxed);
}

/// Block requests issued with a volume's lock held since the previous call.
pub fn locked_io_window() -> u32 { LOCKED_IO_COUNT.swap(0, Relaxed) }

static LAST_LONG_HOLD_REPORT: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static FIRST_IO_HOLDS_REPORTED: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// `[F2FS] long hold 1291 ms (stat): I/O under the lock 1285 ms: read-miss
/// 2x 1285 ms; disk-lock wait 1270 ms` — printed with the lock released.
fn report_long_hold(now: u64, held: u64, code: u64, loc: usize, io_ns: &[u64; IO_KINDS], io_n: &[u32; IO_KINDS], wait: u64) {
    let last = LAST_LONG_HOLD_REPORT.load(atomic::Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < 1_000_000_000 { return; }
    LAST_LONG_HOLD_REPORT.store(now, atomic::Ordering::Relaxed);
    let total: u64 = io_ns.iter().sum();
    dbg_str("[F2FS] long hold ");
    dbg_dec((held / 1_000_000) as usize);
    dbg_str(" ms (");
    dbg_str(act_name(code));
    if code < ACT_LOCKED && code != 0 {
        dbg_str(" tag ");
        dbg_dec(code as usize);
    }
    if loc != 0 {
        let l = unsafe { &*(loc as *const core::panic::Location<'static>) };
        dbg_str(" at ");
        dbg_str(l.file());
        dbg_str(":");
        dbg_dec(l.line() as usize);
    }
    dbg_str("): I/O under the lock ");
    dbg_dec((total / 1_000_000) as usize);
    dbg_str(" ms:");
    for k in 0..IO_KINDS {
        if io_n[k] == 0 { continue; }
        dbg_str(" ");
        dbg_str(IO_KIND_NAMES[k]);
        dbg_str(" ");
        dbg_dec(io_n[k] as usize);
        dbg_str("x ");
        dbg_dec((io_ns[k] / 1_000_000) as usize);
        dbg_str(" ms");
    }
    dbg_str("; disk-lock wait ");
    dbg_dec((wait / 1_000_000) as usize);
    dbg_str(" ms\n");
}

// ── What the lock holder is doing (hung-task reports, lane loginhang) ─────────

/// Generic: "holds the lock, entered at <file:line>".
const ACT_LOCKED: u64 = 0x1_0000;
/// A checkpoint: write-back of the dirty cache, then the commit block.
pub(crate) const ACT_CHECKPOINT: u64 = 0x1_0001;

#[track_caller]
pub(crate) fn act_code(ms: &MountState, code: u64) { ms.vol.act_set(code, Location::caller()); }

fn act_name(code: u64) -> &'static str {
    match code {
        ACT_LOCKED => "holding the lock",
        ACT_CHECKPOINT => "checkpoint write-back",
        VFS_OPEN => "open", VFS_READ => "read", VFS_WRITE => "write", VFS_CLOSE => "close",
        VFS_STAT | VFS_LSTAT | VFS_FSTAT => "stat", VFS_GETDENTS64 => "getdents",
        VFS_UNLINK => "unlink", VFS_MKDIR => "mkdir", VFS_MKNOD => "mknod", VFS_RMDIR => "rmdir",
        VFS_RENAME => "rename", VFS_FTRUNCATE => "ftruncate", VFS_FSYNC => "fsync",
        VFS_SYMLINK => "symlink", VFS_LINK => "link", VFS_READLINK => "readlink",
        VFS_FALLOCATE => "fallocate", VFS_ACCESS => "access",
        _ => "request",
    }
}

/// The filesystem lock as the hung-task detector reports it.
pub struct FsLockSnapshot {
    /// Holder pid (0 = free).
    pub owner_pid: u32,
    /// How long the current holder has held it.
    pub hold_ns: u64,
    pub waiters: usize,
    pub oldest_pid: u32,
    pub oldest_wait_ns: u64,
    /// e.g. "fsync (servers/f2fs/src/lib.rs:4123)".
    pub activity: alloc::string::String,
    pub op_age_ns: u64,
}

/// Lock-free snapshot of the volume lock that is held or waited for the longest (never takes one).
pub fn lock_snapshot() -> FsLockSnapshot {
    let of = |v: &'static Vol| {
        let (waiters, oldest_pid, oldest_wait_ns) = v.lock.waiters();
        let owner_pid = if v.lock.is_locked() { v.lock.owner_pid() } else { 0 };
        let hold_ns = if owner_pid != 0 { v.lock.holder().1 } else { 0 };
        (v, waiters, oldest_pid, oldest_wait_ns, owner_pid, hold_ns)
    };
    let (v, waiters, oldest_pid, oldest_wait_ns, owner_pid, hold_ns) =
        used_vols().iter().map(of).max_by_key(|x| x.3.max(x.5)).unwrap_or_else(|| of(&VOLS[0]));
    let code = v.act_code.load(Relaxed);
    let loc = v.act_loc.load(Relaxed);
    let mut activity = alloc::string::String::from(act_name(code));
    if code < ACT_LOCKED && code != 0 {
        let _ = core::fmt::Write::write_fmt(&mut activity, format_args!(" (VFS tag {:#x})", code));
    }
    if loc != 0 {
        let l = unsafe { &*(loc as *const Location<'static>) };
        let _ = core::fmt::Write::write_fmt(&mut activity, format_args!(" at {}:{}", l.file(), l.line()));
    }
    FsLockSnapshot {
        owner_pid, hold_ns, waiters, oldest_pid, oldest_wait_ns, activity,
        op_age_ns: match v.act_t0.load(Relaxed) { 0 => hold_ns, t0 => sched::monotonic_ns().saturating_sub(t0) },
    }
}

/// Counters of all volume locks since the previous call (periodic summary).
pub fn mount_lock_window() -> sched::iolock::IoLockWindow {
    let mut s = sched::iolock::IoLockWindow::default();
    for v in used_vols() {
        let w = v.lock.take_window();
        s.acquires += w.acquires;
        s.waits += w.waits;
        s.wait_ns += w.wait_ns;
        s.wait_max_ns = s.wait_max_ns.max(w.wait_max_ns);
        s.hold_ns += w.hold_ns;
        s.hold_max_ns = s.hold_max_ns.max(w.hold_max_ns);
    }
    s
}
