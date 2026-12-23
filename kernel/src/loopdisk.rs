//! Loop devices as disks: what a mount of `/dev/loopN` (or a partition of it) reads and writes.
//!
//! A disk exists from the first mount of the node to the end of the last one, lazily unmounted ones included, and holds the
//! node open meanwhile (`vfs_server::block::LoopRef`). Its requests run in a kernel thread of its own, one per disk, and the
//! caller waits, as with Linux's loop workers:
//! - every file system below starts on an empty stack, however deep the chain of overlays and loop files is;
//! - the worker holds no lock of the file system above. It may wait for the one below, never the other way round. A disk whose
//!   file is on a volume of itself cannot be made (`LOOP_CHANGE_FD` checks), so workers never wait for each other in a circle;
//! - memory: the allocator never writes pages back to get memory (it drops clean ones), and a writer above its dirty limit
//!   writes only pages of its own mount. So a worker that needs memory never waits for a write of the volume above. A refused
//!   allocation in the file system below is an error of the request. The request itself allocates nothing.
//!
//! read(2) and write(2) of the node itself stay on the caller's stack (`vfs_server::block`): nothing else is below them.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicU8, AtomicUsize, Ordering};
use drivers::blkdev::{BlkErr, BlockDevice};
use sched::ksync::{KMutex, KWaitQueue};
use vfs_server::block::{self, LoopRef};
use crate::fstype::masked;

#[derive(Clone, Copy)]
enum Op { Read, Write, Flush }

/// A request, on the stack of the task that waits for it. `done` is the last thing the worker touches.
struct Req { op: Op, off: u64, ptr: *mut u8, len: usize, next: *mut Req, done: AtomicU8 }
const OK: u8 = 1;
const FAILED: u8 = 2;

struct Queue { first: *mut Req, last: *mut Req, stop: bool }
// SAFETY: the requests outlive their time in the queue (`LoopDisk::run` waits for them) and their buffers are kernel memory.
unsafe impl Send for Queue {}

struct Shared { q: spin::Mutex<Queue>, work: KWaitQueue, ended: KWaitQueue, at: LoopRef }

impl Shared {
    fn push(&self, r: *mut Req) {
        masked(|| {
            let mut q = self.q.lock();
            // SAFETY: `last` is in the queue, so its owner still waits.
            if q.first.is_null() { q.first = r; } else { unsafe { (*q.last).next = r; } }
            q.last = r;
        });
        self.work.wake_one();
    }
    /// The next request, or None when the disk is gone.
    fn pop(&self) -> Option<*mut Req> {
        self.work.wait_event(|| masked(|| { let q = self.q.lock(); !q.first.is_null() || q.stop }));
        masked(|| {
            let mut q = self.q.lock();
            let r = q.first;
            if r.is_null() { return None; }
            // SAFETY: in the queue until here.
            q.first = unsafe { (*r).next };
            Some(r)
        })
    }
}

fn worker(sh: Arc<Shared>) {
    while let Some(r) = sh.pop() {
        // SAFETY: the owner waits until `done` is set, with the buffer.
        let ok = masked(|| unsafe {
            let (off, ptr, len) = ((*r).off, (*r).ptr, (*r).len);
            match (*r).op {
                Op::Read => block::loop_read(&sh.at, off, core::slice::from_raw_parts_mut(ptr, len)),
                Op::Write => block::loop_write(&sh.at, off, core::slice::from_raw_parts(ptr, len)),
                Op::Flush => block::loop_flush(&sh.at),
            }
        });
        unsafe { (*r).done.store(if ok { OK } else { FAILED }, Ordering::Release); }
        sh.ended.wake_all();
    }
}

struct LoopDisk { sh: Arc<Shared>, name: &'static str }

impl LoopDisk {
    fn run(&self, op: Op, lba: u64, ptr: *mut u8, len: usize) -> Result<(), BlkErr> {
        if !sched::irqctx::can_sleep() || sched::current_pid() == 0 { return Err(BlkErr::Io); }
        let mut req = Req { op, off: lba * self.sh.at.lbs as u64, ptr, len, next: core::ptr::null_mut(), done: AtomicU8::new(0) };
        let r = &raw mut req;
        // A killed task waits, too: the worker uses this stack.
        sched::ksync::must_finish_begin();
        self.sh.push(r);
        // SAFETY: `req` lives until the end of this function; the worker is the only other one to use it.
        let done = || unsafe { (*r).done.load(Ordering::Acquire) };
        self.sh.ended.wait_event(|| done() != 0);
        sched::ksync::must_finish_end();
        if done() == OK { Ok(()) } else { Err(BlkErr::Io) }
    }
    /// The worker has no user memory of the caller: such a buffer goes through a kernel one.
    fn bounced(&self, op: Op, mut lba: u64, ptr: *mut u8, len: usize) -> Result<(), BlkErr> {
        const PART: usize = 64 * 1024;
        let mut v: Vec<u8> = Vec::new();
        v.try_reserve_exact(len.min(PART)).map_err(|_| BlkErr::Io)?;
        v.resize(len.min(PART), 0);
        let mut at = 0;
        while at < len {
            let n = (len - at).min(PART);
            // SAFETY: `copy_raw` answers a fault with what it could not copy.
            unsafe {
                if matches!(op, Op::Write) && sched::uaccess::copy_raw(v.as_mut_ptr(), ptr.add(at), n) != 0 { return Err(BlkErr::BadBuffer); }
                self.run(op, lba, v.as_mut_ptr(), n)?;
                if matches!(op, Op::Read) && sched::uaccess::copy_raw(ptr.add(at), v.as_ptr(), n) != 0 { return Err(BlkErr::BadBuffer); }
            }
            at += n;
            lba += (n / self.sh.at.lbs as usize) as u64;
        }
        Ok(())
    }
    fn rw(&self, op: Op, lba: u64, ptr: *mut u8, len: usize) -> Result<(), BlkErr> {
        const KERNEL: usize = 0xffff_8000_0000_0000;
        if len == 0 || len % self.sh.at.lbs as usize != 0 { return Err(BlkErr::BadBuffer); }
        if (ptr as usize) < KERNEL { self.bounced(op, lba, ptr, len) } else { self.run(op, lba, ptr, len) }
    }
}

impl BlockDevice for LoopDisk {
    fn sector_size(&self) -> u32 { self.sh.at.lbs }
    fn capacity_sectors(&self) -> u64 { self.sh.at.size / self.sh.at.lbs as u64 }
    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlkErr> { self.rw(Op::Read, lba, buf.as_mut_ptr(), buf.len()) }
    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> { self.rw(Op::Write, lba, buf.as_ptr() as *mut u8, buf.len()) }
    fn try_write_sectors(&self, _lba: u64, _buf: &[u8]) -> Result<(), BlkErr> { Err(BlkErr::Io) } // the panic path cannot wait
    fn flush(&self) -> Result<(), BlkErr> { self.run(Op::Flush, 0, core::ptr::null_mut(), 0) }
    fn removable(&self) -> bool { false }
    fn name_class(&self) -> &'static str { "loop" }
    fn disk_name(&self) -> Option<&'static str> { Some(self.name) }
    fn read_only(&self) -> bool { self.sh.at.ro }
    fn stacked(&self) -> bool { true }
}
impl Drop for LoopDisk {
    fn drop(&mut self) {
        masked(|| self.sh.q.lock().stop = true);
        self.sh.work.wake_one();
    }
}

struct Disk { at: LoopRef, idx: usize }
/// In the order they were made: a volume on a loop device is mounted before a file on it can be bound to the next one.
static DISKS: KMutex<Vec<Disk>> = KMutex::new(Vec::new());
/// `DISKS.len()`: nothing below costs more than reading it while no loop device is mounted.
static COUNT: AtomicUsize = AtomicUsize::new(0);
/// mount(2) calls under way: until they end, a disk without a mount may be theirs.
static MOUNTING: AtomicU32 = AtomicU32::new(0);

/// Held during a mount(2) of a file system type; disks that got no mount go when it ends.
pub(crate) struct Mounting;
impl Mounting {
    pub fn begin() -> Mounting { MOUNTING.fetch_add(1, Ordering::SeqCst); Mounting }
}
impl Drop for Mounting {
    fn drop(&mut self) { MOUNTING.fetch_sub(1, Ordering::SeqCst); reap(); }
}

/// Registry index of the disk for the node `/dev/<name>`, which is made if need be. None: `name` is no loop device. Only
/// within [`Mounting`].
pub(crate) fn find(name: &str) -> Option<Result<usize, isize>> {
    if !name.starts_with("loop") { return None; }
    let at = match block::loop_take(name.as_bytes())? { Ok(r) => r, Err(e) => return Some(Err(e)) };
    let mut l = DISKS.lock();
    let r = match l.iter().find(|d| d.at == at) {
        Some(d) => { let i = d.idx; Err(Ok(i)) }
        None => make(name, at, &mut l).map_err(Err),
    };
    drop(l);
    match r {
        Ok(i) => Some(Ok(i)),
        Err(r) => { block::loop_put(at); Some(r) } // the disk that is there has its own
    }
}

fn make(name: &str, at: LoopRef, l: &mut Vec<Disk>) -> Result<usize, isize> {
    l.try_reserve(1).map_err(|_| -12isize)?;
    let name = drivers::blkdev::intern_name(name).ok_or(-12isize)?;
    let sh = Arc::new(Shared {
        q: spin::Mutex::new(Queue { first: core::ptr::null_mut(), last: core::ptr::null_mut(), stop: false }),
        work: KWaitQueue::new(), ended: KWaitQueue::new(), at,
    });
    // From here on dropping it ends the worker.
    let disk = Arc::new(LoopDisk { sh: sh.clone(), name });
    sched::kthread::spawn(name, move || worker(sh)).ok_or(-12isize)?;
    let idx = drivers::blkdev::register_stacked(disk).map_err(|_| -12isize)?;
    l.push(Disk { at, idx });
    COUNT.store(l.len(), Ordering::SeqCst);
    Ok(idx)
}

/// Let go of the disks no mount has any more. After an unmount, without locks; sleeps.
pub(crate) fn reap() {
    while COUNT.load(Ordering::SeqCst) != 0 {
        let gone = {
            let mut l = DISKS.lock();
            if MOUNTING.load(Ordering::SeqCst) != 0 { return; } // its end comes here again
            let Some(i) = l.iter().position(|d| !f2fs_server::dev_mounted(d.idx) && !crate::fstype::dev_mounted(d.idx)) else { return };
            let d = l.remove(i);
            COUNT.store(l.len(), Ordering::SeqCst);
            drivers::blkdev::remove_disk(d.idx);
            d
        };
        block::loop_put(gone.at); // the last use may close the file, and with it more
    }
}

/// Registry indices, the newest first.
pub(crate) fn newest_first() -> Vec<usize> {
    if COUNT.load(Ordering::SeqCst) == 0 { return Vec::new(); }
    DISKS.lock().iter().rev().map(|d| d.idx).collect()
}

/// See `loop_f2fs_ok`; true for every disk that is no loop device.
pub(crate) fn f2fs_ok(idx: usize) -> bool {
    if COUNT.load(Ordering::SeqCst) == 0 { return true; }
    let at = DISKS.lock().iter().find(|d| d.idx == idx).map(|d| d.at);
    at.map_or(true, |at| block::loop_f2fs_ok(&at))
}
