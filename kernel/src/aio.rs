//! Linux AIO: io_setup, io_submit, io_getevents and what belongs to them. Boot option `aio=1`; without it ENOSYS, and
//! programs use threads.
//!
//! A read or write of a regular file opened with O_DIRECT is done by a worker of the process (iowork.rs), so several run at
//! once. Anything else runs in io_submit, in the thread that submits it, as on Linux, and nothing of it is left when the call
//! returns. docs/kernel/syscalls.md says what is missing.
//!
//! A context belongs to an address space: a fork child has none, and the end of the address space (exit, exec) is the end
//! of the context. Its id is the address of the ring (`struct aio_ring`) in the process, from which programs take events
//! without a call. The ring is the process's own memory and never believed: the number of slots, the tail and the count of
//! running operations are kept here, and the head, which the program may move, counts modulo the slots. It is read and
//! written through the direct map, and only while it is still private anonymous memory: whatever the program has mapped in
//! its place, say a file of a FUSE server that does not answer, nobody waits for it with the ring's lock held.

use super::*;
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use sched::ksync::{KMutex, KWaitQueue};
use sched::share::{Limits, Shares};

static ON: AtomicBool = AtomicBool::new(false);

/// `aio=1`.
pub fn enable() {
    iowork::enable();
    vfs::AIO_ON.store(true, Ordering::Relaxed);
    ON.store(true, Ordering::Release);
}
#[inline]
pub fn on() -> bool { ON.load(Ordering::Acquire) }

/// As the VFS keeps it, on both architectures.
const O_DIRECT: u32 = 0o40000;

const EINTR: isize = -4;
const EBADF: isize = -9;
const EAGAIN: isize = -11;
const ENOMEM: isize = -12;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const EOPNOTSUPP: isize = -95;

/// `struct aio_ring`: id, nr, head, tail, magic, compat_features, incompat_features, header_length; then the events.
const HEAD: usize = 32;
const EVENT: usize = 32;
const RING_HEAD: usize = 8;
const RING_TAIL: usize = 12;
const RING_MAGIC: u32 = 0xa10a_10a1;
/// What a context counts at least against fs.aio-max-nr, so that this limits their number too.
const LEAST: usize = 32;

struct Ctx {
    /// `AddressSpace::id`.
    space: u64,
    /// The ring's address in it: `aio_context_t`.
    at: usize,
    bytes: usize,
    slots: u32,
    /// Its name, never used again.
    serial: u64,
    payer: u32,
    charge: usize,
    /// Where the next event goes. Held while the ring is read or written; the holder waits for no file and no user copy.
    tail: KMutex<u32>,
    /// Operations that have a slot of the ring and no event in it yet.
    running: AtomicU32,
    /// Out of the table.
    dead: AtomicBool,
    /// io_destroy, until nothing is running.
    idle: KWaitQueue,
}

struct Table {
    /// Sorted by `(space, at)`.
    list: Vec<Arc<Ctx>>,
    users: Shares,
}
static TABLE: spin::Mutex<Table> = spin::Mutex::new(Table { list: Vec::new(), users: Shares::new() });

impl Table {
    fn find(&self, space: u64, at: usize) -> Result<usize, usize> { self.list.binary_search_by_key(&(space, at), |c| (c.space, c.at)) }

    fn charge(&mut self, n: usize) -> Result<u32, isize> {
        let max = vfs::AIO_MAX_NR.load(Ordering::Relaxed);
        let lim = Limits { max, reserve: max / 8, share: max / 2 };
        let p = sched::cred::payer();
        lim.check(p, self.users.of(p.uid) + n - 1, self.users.total() + n - 1).map_err(|_| EAGAIN)?;
        if !self.users.add_n(p.uid, n) { return Err(ENOMEM); }
        vfs::AIO_NR.store(self.users.total(), Ordering::Relaxed);
        Ok(p.uid)
    }
    fn uncharge(&mut self, uid: u32, n: usize) {
        self.users.sub_n(uid, n);
        vfs::AIO_NR.store(self.users.total(), Ordering::Relaxed);
    }
    /// Entry `i` goes. The caller drops it after the table's lock.
    fn take(&mut self, i: usize) -> Arc<Ctx> {
        let c = self.list.remove(i);
        c.dead.store(true, Ordering::Release);
        self.uncharge(c.payer, c.charge);
        c
    }
}

fn space() -> Option<u64> { with_current_address_space(|a| a.id) }

/// The caller's context `at`. Whoever gets one must run on until it is dropped (`MustFinish`).
fn lookup(at: usize) -> Option<Arc<Ctx>> {
    let s = space()?;
    let t = TABLE.lock();
    t.find(s, at).ok().map(|i| t.list[i].clone())
}

/// The hook of the end of an address space: its contexts go. None of its threads is in a call any more.
pub(super) fn space_ended(id: u64) {
    if vfs::AIO_NR.load(Ordering::Relaxed) == 0 { return; }
    loop {
        let gone = {
            let mut t = TABLE.lock();
            let i = t.list.partition_point(|c| c.space < id);
            if t.list.get(i).is_some_and(|c| c.space == id) { Some(t.take(i)) } else { None }
        };
        if gone.is_none() { return; }
    }
}

/// Counts the events of all contexts whose serial has these low bits: a waiter that has announced itself looks here for one
/// that came after its look into the ring.
static NEWS: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];
fn news(serial: u64) -> &'static AtomicU32 { &NEWS[serial as usize % NEWS.len()] }
fn key(serial: u64) -> u64 { sched::poll_key(sched::poll_class::AIO, serial as u32) }

impl Ctx {
    fn wake(&self) {
        news(self.serial).fetch_add(1, Ordering::SeqCst);
        sched::wake_poll_key(key(self.serial));
    }

    /// Run `f` with the page of the ring at `off` in the direct map. EINVAL: the ring is not there any more. EAGAIN: no
    /// memory for the page (absent, or shared with a fork child).
    fn page<R>(&self, off: usize, f: impl FnOnce(*mut u8) -> R) -> Result<R, isize> {
        with_current_address_space_mut(|a| {
            let va = self.at + off;
            if !a.find(va).is_some_and(own_memory) { return Err(EINVAL); }
            // Anonymous memory: no fault here reads a file.
            if !a.page_ready(va, true) && !a.handle_user_page_fault(va, true) { return Err(EAGAIN); }
            Ok(f(mm::phys_to_virt(a.virt_to_phys(va).ok_or(EAGAIN)?) as *mut u8))
        }).unwrap_or(Err(EINVAL))
    }

    /// One of the two counters. The program stores there without a lock.
    fn load(&self, off: usize) -> Result<u32, isize> {
        // SAFETY: an aligned word of a page that the held address space keeps.
        self.page(off, |p| unsafe { AtomicU32::from_ptr(p.cast()) }.load(Ordering::Acquire))
    }
    fn store(&self, off: usize, v: u32) -> Result<(), isize> {
        // SAFETY: as in `load`.
        self.page(off, |p| unsafe { AtomicU32::from_ptr(p.cast()) }.store(v, Ordering::Release))
    }
    /// The program's head.
    fn head(&self) -> Result<u32, isize> { Ok(self.load(RING_HEAD)? % self.slots) }

    /// Slot `i`, which never crosses a page: header and events are 32 bytes each.
    fn slot<R>(&self, i: u32, f: impl FnOnce(*mut [u64; 4]) -> R) -> Result<R, isize> {
        self.page(HEAD + i as usize * EVENT, |p| f(p.cast()))
    }

    /// Keep a slot for one operation. EAGAIN: there is none until events are taken.
    fn begin(&self) -> Result<(), isize> {
        let tail = self.tail.lock();
        if self.dead.load(Ordering::Acquire) { return Err(EINVAL); }
        let used = (*tail + self.slots - self.head()?) % self.slots;
        let running = self.running.load(Ordering::Relaxed);
        // One stays free, or a full ring would look empty.
        if used + running + 1 >= self.slots { return Err(EAGAIN); }
        // Its page now, so that `end` needs no memory (but after a fork meanwhile).
        self.slot((*tail + running) % self.slots, |_| ())?;
        self.running.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// The operation of a [`Self::begin`] is over, with an event or (it was refused) without one. If the program has
    /// taken its ring away the event is lost.
    fn end(&self, ev: Option<[u64; 4]>) {
        let mut tail = self.tail.lock();
        if let (Some(ev), false) = (ev, self.dead.load(Ordering::Acquire)) {
            let next = (*tail + 1) % self.slots;
            // SAFETY: the slot lies in the page. Volatile: the program may look at it.
            let put = self.slot(*tail, |p| unsafe { p.write_volatile(ev) });
            if put.and_then(|_| self.store(RING_TAIL, next)).is_ok() { *tail = next; }
        }
        self.running.fetch_sub(1, Ordering::Release);
        drop(tail);
        if self.dead.load(Ordering::Acquire) { self.idle.wake_all(); }
        if ev.is_some() { self.wake(); }
    }

    /// Move up to `max` events to the program's array at `to`. True: the array's next page has to be brought in first, which
    /// may take long and is for the caller to do, without the ring.
    fn take(&self, max: usize, to: usize) -> Result<(usize, bool), isize> {
        let tail = self.tail.lock();
        if self.dead.load(Ordering::Acquire) { return Err(EINVAL); }
        let (mut head, mut n, mut absent) = (self.head()?, 0, false);
        while n < max && head != *tail {
            // SAFETY: as in `end`.
            let ev = match self.slot(head, |p| unsafe { p.read_volatile() }) { Ok(ev) => ev, Err(_) if n > 0 => break, Err(e) => return Err(e) };
            let dst = to.wrapping_add(n * EVENT);
            // SAFETY: from `ev`, as long as an event, to a range of user space; a fault ends the copy.
            absent = dst == 0 || !ua::user_range_ok(dst, EVENT)
                || unsafe { ua::copy_raw_nofault(dst as *mut u8, ev.as_ptr().cast(), EVENT) } != 0;
            if absent { break; }
            head = (head + 1) % self.slots;
            n += 1;
        }
        if n != 0 { self.store(RING_HEAD, head)?; }
        Ok((n, absent))
    }

    /// The ring that io_setup made is still where it was.
    fn in_place(&self) -> bool {
        with_current_address_space(|a| {
            let mut h = [0u8; HEAD];
            a.find(self.at).is_some_and(|r| own_memory(r) && r.end >= self.at + self.bytes) && a.read_user_buf(self.at, &mut h)
                && h[..4] == (self.serial as u32).to_ne_bytes() && h[16..20] == RING_MAGIC.to_ne_bytes()
        }).unwrap_or(false)
    }
}

/// Memory as io_setup maps it for a ring: private, anonymous, for reading and writing.
fn own_memory(r: &mm::vmm::VmaRegion) -> bool {
    use mm::vmm::{MAP_ANONYMOUS, MAP_SHARED};
    r.file_cap == 0 && r.vmo == 0 && r.shm.is_none() && r.map_flags & (MAP_ANONYMOUS | MAP_SHARED) == MAP_ANONYMOUS && r.prot & 3 == 3
}

pub fn sys_io_setup(nr: usize, ctxp: usize) -> isize {
    static SERIAL: AtomicU64 = AtomicU64::new(1);
    let nr = nr as u32 as usize;
    match ua::read_user::<u64>(ctxp) { None => return EFAULT, Some(0) if nr != 0 => {} Some(_) => return EINVAL }
    if nr > 0x1000_0000 / EVENT { return EINVAL; }
    // One slot stays free (`begin`); the rest of the last page is used.
    let bytes = (HEAD + (nr + 1) * EVENT + 4095) & !4095;
    let slots = ((bytes - HEAD) / EVENT) as u32;
    let charge = nr.max(LEAST);
    let Some(space) = space() else { return EINVAL };
    // Until the table has it, or the charge would stay.
    let end = MustFinish::new();
    let payer = match TABLE.lock().charge(charge) { Ok(p) => p, Err(e) => return e };
    let at = sys_mmap(0, bytes, 3 /* READ | WRITE */, 0x22 /* PRIVATE | ANONYMOUS */, usize::MAX, 0);
    if at < 0 { TABLE.lock().uncharge(payer, charge); return ENOMEM; }
    let at = at as usize;
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let head: [u32; 8] = [serial as u32, slots, 0, 0, RING_MAGIC, 1, 0, HEAD as u32];
    let made = fscore::room::arc(Ctx { space, at, bytes, slots, serial, payer, charge, tail: KMutex::new(0), running: AtomicU32::new(0),
                                       dead: AtomicBool::new(false), idle: KWaitQueue::new() });
    // SAFETY: the ring's first 32 bytes, in one page.
    let ready = made.as_ref().is_ok_and(|c| c.page(0, |p| unsafe { p.cast::<[u32; 8]>().write_volatile(head) }).is_ok());
    let mut old = None;
    let r = {
        let mut t = TABLE.lock();
        match made {
            Ok(c) if ready && t.list.try_reserve(1).is_ok() => {
                // A ring that the program unmapped itself was here: that context can't be named any more.
                if let Ok(i) = t.find(space, at) { old = Some(t.take(i)); }
                let i = t.find(space, at).unwrap_or_else(|i| i);
                t.list.insert(i, c);
                0
            }
            _ => { t.uncharge(payer, charge); ENOMEM }
        }
    };
    drop(old);
    if r != 0 { let _ = sys_unmap_mem(at, bytes); return r; }
    // From here the end of the process gives it back, and `ctxp` may be in memory that takes long to come.
    drop(end);
    if !ua::write_user::<u64>(ctxp, at as u64) { sys_io_destroy(at); return EFAULT; }
    0
}

pub fn sys_io_destroy(at: usize) -> isize {
    let _end = MustFinish::new();
    destroy(at)
}

fn destroy(at: usize) -> isize {
    let Some(space) = space() else { return EINVAL };
    let (c, reused) = {
        let mut t = TABLE.lock();
        let Ok(i) = t.find(space, at) else { return EINVAL };
        let c = t.take(i);
        // The program gave back a part of the ring, and another one was made there.
        let reused = t.list.get(i).is_some_and(|n| n.space == space && n.at < at + c.bytes);
        (c, reused)
    };
    // Its io_getevents calls end with EINVAL.
    c.wake();
    // What other threads have submitted still uses the program's buffers. Only the kill of the process ends the wait early.
    c.idle.wait_event_killable_deadline(|| c.running.load(Ordering::Acquire) == 0, u64::MAX);
    // An operation that began before `dead` was set may be storing its event.
    drop(c.tail.lock());
    // What the program has mapped there since is not ours to take away.
    if !reused && c.in_place() { let _ = sys_unmap_mem(c.at, c.bytes); }
    0
}

pub fn sys_io_submit(at: usize, nr: usize, list: usize, frame: usize) -> isize {
    if (nr as isize) < 0 { return EINVAL; }
    let slots = {
        let _end = MustFinish::new();
        match lookup(at) { Some(c) => c.slots as usize, None => return EINVAL }
    };
    let mut done = 0;
    while done < nr.min(slots) {
        let r = match ua::read_user::<u64>(list.wrapping_add(done * 8)) { Some(p) => submit(at, p as usize, frame), None => EFAULT };
        if r < 0 { return if done > 0 { done as isize } else { r }; }
        done += 1;
        if sched::signal::fatal_signal_pending() { break; }
    }
    done as isize
}

/// One `struct iocb`, taken apart.
pub(super) struct Op { code: u16, prio: u16, pub fd: usize, buf: usize, len: usize, pub off: i64, pub rw: usize, flags: u32, resfd: usize }
impl Op {
    /// For io_uring: a transfer.
    pub fn new(fd: usize, buf: usize, len: usize, off: i64, rw: usize) -> Op { Op { code: 0, prio: 0, fd, buf, len, off, rw, flags: 0, resfd: 0 } }
}

fn submit(at: usize, cb: usize, frame: usize) -> isize {
    const FLAG_RESFD: u32 = 1;
    // Read once: the program may change it meanwhile. aio_data; aio_key, aio_rw_flags; aio_lio_opcode, aio_reqprio,
    // aio_fildes; aio_buf; aio_nbytes; aio_offset; aio_reserved2; aio_flags, aio_resfd.
    let Some(w) = ua::read_user::<[u64; 8]>(cb) else { return EFAULT };
    let op = Op { code: w[2] as u16, prio: (w[2] >> 16) as u16, fd: int_arg((w[2] >> 32) as usize), buf: w[3] as usize,
                  len: w[4] as usize, off: w[5] as i64, rw: (w[1] >> 32) as usize, flags: w[7] as u32, resfd: int_arg((w[7] >> 32) as usize) };
    if w[6] != 0 || (op.len as isize) < 0 { return EINVAL; }
    // aio_key: what io_cancel wants to find there.
    if !ua::write_user(cb.wrapping_add(8), 0u32) { return EFAULT; }
    // Until the vector, the slot, the eventfd and the context are given back.
    let _end = MustFinish::new();
    let iov = match buffers(&op) { Ok(v) => v, Err(e) => return e };
    let Some(c) = lookup(at) else { return EINVAL };
    if let Err(e) = c.begin() { return e; }
    let bell = if op.flags & FLAG_RESFD == 0 { Ok(None) } else { vfs::eventfd_ref_of(current_pid(), op.resfd).map(|s| Some(Bell(s))) };
    let bell = match bell { Ok(b) => b, Err(e) => { c.end(None); return e as isize; } };
    let end = End { c, bell, data: w[0], cb: cb as u64, over: false };
    match run(op, iov, end, frame) { Ok(()) => 0, Err(e) => e }
}

/// A reference to an eventfd.
pub(super) struct Bell(pub vfs::SlotId);
impl Bell { pub fn ring(&self) { vfs::eventfd_slot_signal(self.0); } }
impl Drop for Bell { fn drop(&mut self) { vfs::eventfd_slot_unref(self.0); } }

/// What is owed to an operation of a [`Ctx::begin`]: its event, or if it is dropped before, only its slot.
struct End { c: Arc<Ctx>, bell: Option<Bell>, data: u64, cb: u64, over: bool }
impl End {
    fn event(mut self, res: isize) {
        self.over = true;
        self.c.end(Some([self.data, self.cb, res as u64, 0]));
        if let Some(b) = &self.bell { b.ring(); }
    }
}
impl Drop for End { fn drop(&mut self) { if !self.over { self.c.end(None); } } }

const PREAD: u16 = 0;
const PWRITE: u16 = 1;
const FSYNC: u16 = 2;
const FDSYNC: u16 = 3;
const PREADV: u16 = 7;
const PWRITEV: u16 = 8;

/// The buffers of the operation, read before anything is kept for it. EINVAL also for an unknown operation.
fn buffers(op: &Op) -> Result<Vec<[usize; 2]>, isize> {
    match op.code {
        PREAD | PWRITE => one(op),
        PREADV | PWRITEV => vector(op),
        FSYNC | FDSYNC if op.buf | op.len | op.off as usize | op.rw == 0 => Ok(Vec::new()),
        _ => Err(EINVAL),
    }
}

/// The operation. Ok: `end` has its result, or gets it from a worker. Err: it was not begun, io_submit fails.
fn run(op: Op, iov: Vec<[usize; 2]>, end: End, frame: usize) -> Result<(), isize> {
    let pid = current_pid();
    priority(&op)?;
    loop {
        let mut file = vfs::fd_ref(pid, op.fd);
        if file.is_none() || file.path_only() { return Err(EBADF); }
        // Linux takes every file with a read_iter and waits in io_submit for a pipe or socket. Those have better calls.
        if !file.is_file() && !file.is_block_dev() { return Err(EINVAL); }
        let r = match op.code {
            FSYNC | FDSYNC => {
                let kind = if op.code == FSYNC { vfs::FSYNC_KIND_FILE } else { vfs::FSYNC_KIND_DATA };
                vfs_reply_val(&vfs::handle_held(&make_vfs_msg(vfs::VFS_FSYNC, &[op.fd as u64, kind]), pid, &file))
            }
            _ => {
                let write = matches!(op.code, PWRITE | PWRITEV);
                if !file.allows(write) { return Err(EBADF); }
                if op.off < 0 { return Err(EINVAL); }
                if op.rw & !RWF_SUPPORTED != 0 { return Err(EOPNOTSUPP); }
                if op.rw & RWF_APPEND != 0 && op.rw & RWF_NOAPPEND != 0 { return Err(EINVAL); }
                if op.rw & RWF_NOWAIT != 0 && vfs::fd_rwf_nowait_capable(pid, op.fd) == Some(false) { return Err(EOPNOTSUPP); }
                // The page cache is quick or can't be waited for by itself; a transfer that goes past it is what AIO is for.
                if file.is_file() && file.open_flags() & O_DIRECT != 0 {
                    // In a program with one thread the file has no reference yet.
                    if !file.is_held() {
                        let held = vfs::fd_ref_held(pid, op.fd).0;
                        if held.description() == file.description() { file = held; }
                    }
                    if let Some(cred) = sched::cred::IoCred::current() {
                        if let Some(kept) = file.keep() {
                            let bytes = iov.capacity() * 16;
                            let run = Box::new(move |file: Result<vfs::FileRef, isize>| {
                                // Whoever has seen the event finds the file closed if it has closed it.
                                let r = match file { Ok(f) => no_restart(transfer(current_pid(), &op, &f, &iov, write)), Err(e) => e };
                                end.event(r);
                            });
                            if let Err(w) = iowork::queue(iowork::Work { file: kept, cred, tag: (0, 0), run, bytes, owed: write }, frame) { (w.run)(Ok(w.file.take())); }
                            return Ok(());
                        }
                    }
                }
                transfer(pid, &op, &file, &iov, write)
            }
        };
        // Another thread gave the number to another file before anything was done.
        if r == EBADF && vfs::fd_moved(pid, op.fd, &file) { continue; }
        end.event(no_restart(r));
        return Ok(());
    }
}

/// The call isn't made again, so there is no restart.
pub(super) fn no_restart(r: isize) -> isize { if matches!(r, ERESTARTSYS | ERESTARTNOHAND | ERESTART_RESTARTBLOCK) { EINTR } else { r } }

/// The buffer as a vector of one. EFAULT: no address of user space.
pub(super) fn one(op: &Op) -> Result<Vec<[usize; 2]>, isize> {
    if op.buf.checked_add(op.len).map_or(true, |e| e > USER_SPACE_END) { return Err(EFAULT); }
    let mut v = Vec::new();
    v.try_reserve_exact(1).map_err(|_| ENOMEM)?;
    v.push([op.buf, op.len]);
    Ok(v)
}

/// The vector of `aio_nbytes` elements at `aio_buf`, checked as Linux `import_iovec` does.
pub(super) fn vector(op: &Op) -> Result<Vec<[usize; 2]>, isize> {
    if op.len > UIO_MAXIOV { return Err(EINVAL); }
    let mut v = Vec::new();
    v.try_reserve_exact(op.len).map_err(|_| ENOMEM)?;
    for i in 0..op.len {
        let [base, len] = ua::read_user::<[usize; 2]>(op.buf.wrapping_add(i * 16)).ok_or(EFAULT)?;
        if (len as isize) < 0 { return Err(EINVAL); }
        if base.checked_add(len).map_or(true, |e| e > USER_SPACE_END) { return Err(EFAULT); }
        v.push([base, len]);
    }
    Ok(v)
}

/// `aio_reqprio` (IOCB_FLAG_IOPRIO) has no effect, but is checked as Linux `ioprio_check_cap` does.
fn priority(op: &Op) -> Result<(), isize> {
    const FLAG_IOPRIO: u32 = 2;
    const CAP_SYS_NICE: u32 = 23;
    if op.flags & FLAG_IOPRIO == 0 { return Ok(()); }
    match (op.prio >> 13, op.prio & 0x1fff) {
        (0, 0) | (2 | 3, _) => Ok(()),
        (1, _) if sched::caps::host_capable(CAP_SYS_NICE) || sched::caps::host_capable(sched::caps::CAP_SYS_ADMIN) => Ok(()),
        (1, _) => Err(-1),
        _ => Err(EINVAL),
    }
}

/// preadv2 or pwritev2 at a position, with the vector in the kernel (`rw_vectored_on`).
pub(super) fn transfer(pid: u32, op: &Op, file: &vfs::FileRef, iov: &[[usize; 2]], write: bool) -> isize {
    let ap: u64 = if op.rw & RWF_NOAPPEND != 0 { 1 } else if op.rw & RWF_APPEND != 0 { 2 } else { 0 };
    let nowait = op.rw & RWF_NOWAIT != 0;
    // Several buffers that are appended are one piece, as in `rw_vectored_on`: the position lock, then the append lock.
    let whole = write && iov.len() > 1 && file.append_key(ap).is_some();
    let mut at_pos = match if !whole { Ok(vfs::PosGuard::none()) }
        else if nowait { vfs::fd_pos_try_lock_on(pid, op.fd, file) } // EAGAIN
        else { vfs::fd_pos_lock_on(pid, op.fd, file) } { Ok(g) => g, Err(e) => return e };
    if whole { at_pos.override_append(file, ap); }
    let _append = match append_lock_for(&at_pos) {
        Some(m) if nowait => match m.try_lock() { Some(g) => Some(g), None => return EAGAIN },
        m => m.map(|m| m.lock()),
    };
    // Under the locks each buffer goes where they were taken for, whatever another thread does to O_APPEND now.
    let ap = if whole { at_pos.append_arg() } else { ap };
    let mut total = 0usize;
    for &[base, len] in iov {
        let full = iov_budget(len, total);
        if full == 0 { if total == MAX_RW_COUNT { break; } continue; }
        let mut len = full;
        if !write && !user_buf_writable(base, len) { len = user_prefix_len(base, len, true); }
        if len == 0 || !validate_user_buf(base, len) { return if total > 0 { total as isize } else { EFAULT }; }
        if write { prefault_user_ro(base, len); } else { prefault_user(base, len); }
        let at = (op.off as usize).saturating_add(total);
        let mut n = if write { pwrite_at(pid, op.fd, file, base, len, at, ap, nowait, whole) } else { pread_at(pid, op.fd, file, base, len, at) };
        if write && (n == EFAULT || n == 0) {
            n = write_retry_prefix(n, base, len, &mut |l| pwrite_at(pid, op.fd, file, base, l, at, ap, nowait, whole)).0;
        }
        if n < 0 { return if total > 0 { total as isize } else { n }; }
        total += n as usize;
        if (n as usize) < full { break; }
    }
    if write && total > 0 && op.rw & (RWF_DSYNC | RWF_SYNC) != 0 && file.has_storage() {
        let kind = if op.rw & RWF_SYNC != 0 { vfs::FSYNC_KIND_FILE } else { vfs::FSYNC_KIND_DATA };
        let r = vfs_reply_val(&vfs::handle_held(&make_vfs_msg(vfs::VFS_FSYNC, &[op.fd as u64, kind]), pid, file));
        if r < 0 && r != EINVAL { return r; }
    }
    total as isize
}

/// A read or write can't be cancelled, as on Linux: EINVAL.
pub fn sys_io_cancel(at: usize, cb: usize, _result: usize) -> isize {
    if ua::read_user::<u32>(cb.wrapping_add(8)).is_none() { return EFAULT; }
    let _end = MustFinish::new();
    let _ = lookup(at);
    EINVAL
}

pub fn sys_io_getevents(at: usize, min: usize, nr: usize, events: usize, timeout: usize) -> isize {
    match until(timeout) { Ok(d) => getevents(at, min, nr, events, d), Err(e) => e }
}

/// `usig`: a `struct __aio_sigset`, the signal mask for the wait and its size.
pub fn sys_io_pgetevents(at: usize, min: usize, nr: usize, events: usize, timeout: usize, usig: usize) -> isize {
    let deadline = match until(timeout) { Ok(d) => d, Err(e) => return e };
    let mut mask = NO_SIGMASK;
    if usig != 0 {
        let Some([ptr, size]) = ua::read_user::<[usize; 2]>(usig) else { return EFAULT };
        if ptr != 0 { mask = match read_user_sigmask(ptr, size) { Ok(m) => m, Err(e) => return e }; }
    }
    masked_timed_wait(mask, 0, 0, || getevents(at, min, nr, events, deadline))
}

/// The deadline (monotonic) of a relative timeout; NULL: none.
fn until(timeout: usize) -> Result<u64, isize> { if timeout == 0 { Ok(u64::MAX) } else { read_user_timespec(timeout).map(deadline_after_ns) } }

fn getevents(at: usize, min: usize, nr: usize, events: usize, deadline: u64) -> isize {
    let serial = {
        let _end = MustFinish::new();
        match lookup(at) { Some(c) => c.serial, None => return EINVAL }
    };
    if (min as isize) < 0 || (nr as isize) < 0 || min > nr { return EINVAL; }
    let tag = sched::PollTag::keyed(&[key(serial)], 0);
    let (mut got, mut tries) = (0usize, 0);
    // What there is already counts more than why the wait ended.
    let or = |got: usize, e: isize| if got > 0 { got as isize } else { e };
    loop {
        let seen = news(serial).load(Ordering::SeqCst);
        let r = {
            let _end = MustFinish::new();
            match lookup(at) { Some(c) if c.serial == serial => c.take(nr - got, events.wrapping_add(got * EVENT)), _ => Err(EINVAL) }
        };
        let absent = match r { Ok((n, absent)) => { if n > 0 { tries = 0; } got += n; absent } Err(e) => return or(got, e) };
        if absent {
            // Nothing is held here, so this may wait for a file and be killed in it.
            let to = events.wrapping_add(got * EVENT);
            tries += 1;
            if tries > 64 || !validate_user_buf(to, EVENT) || !user_buf_writable(to, EVENT) { return or(got, EFAULT); }
            if sched::signal::fatal_signal_pending() { return or(got, EINTR); }
            prefault_user(to, EVENT);
            continue;
        }
        if got >= min || monotonic_ns() >= deadline { return got as isize; }
        // Nothing of the context is held in the sleep: the thread may be removed there.
        sched::block_on_poll_prepare_tag(deadline, &tag);
        if news(serial).load(Ordering::SeqCst) != seen || monotonic_ns() >= deadline {
            sched::block_on_poll_cancel();
        } else if interrupted() || sched::signal::stop_or_exit_pending() {
            sched::block_on_poll_cancel();
            return or(got, EINTR);
        } else {
            sched::block_on_poll_commit();
        }
    }
}
