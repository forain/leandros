//! Loop devices as disks: what a mount of `/dev/loopN` (or a partition of it) reads and writes.
//!
//! A disk exists from the first mount of the node to the end of the last one, lazily unmounted ones included, and holds the
//! node open meanwhile (`vfs_server::block::LoopRef`). Its requests run in a kernel thread of its own, one per disk, and the
//! caller waits, as with Linux's loop workers:
//! - every file system below starts on an empty stack, however deep the chain of overlays and loop files is;
//! - the worker holds no lock of the file system above. It may wait for the one below, never the other way round: a file system holds
//!   no lock that requests to another volume need while it does I/O (f2fs has one per volume). A disk whose
//!   file is on a volume of itself cannot be made (`LOOP_CHANGE_FD` checks), so workers never wait for each other in a circle;
//! - memory: the allocator never writes pages back to get memory (it drops clean ones), and a writer above its dirty limit
//!   writes only pages of its own mount. So a worker that needs memory never waits for a write of the volume above. A write
//!   that finds no memory in the tmpfs below waits for the OOM killer for about 5 seconds after the last progress (`OomWait`) before it is an error of the request, any other
//!   refused allocation there is one at once. The request itself allocates nothing, except for a buffer in user memory: that goes
//!   through a kernel buffer of up to 64 KiB, which the caller allocates before the worker is asked.
//!
//! read(2) and write(2) of the node itself stay on the caller's stack (`vfs_server::block`): nothing else is below them.
//!
//! The disks are in the block registry (`drivers::blkdev::register_stacked`) on every build, also where the real disks are not.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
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

struct Shared { q: spin::Mutex<Queue>, work: KWaitQueue, ended: KWaitQueue, at: LoopRef,
    /// Bytes; `LOOP_SET_CAPACITY` changes it, the next mount brings the news.
    size: AtomicU64 }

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
        // With the backing file in memory and requests always waiting nothing above sleeps, and interrupts are masked here.
        sched::kthread::cond_resched();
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
        if len == 0 || len % self.sh.at.lbs as usize != 0 { return Err(BlkErr::BadBuffer); }
        if (ptr as usize) < sched::uaccess::USER_END { self.bounced(op, lba, ptr, len) } else { self.run(op, lba, ptr, len) }
    }
}

impl BlockDevice for LoopDisk {
    fn sector_size(&self) -> u32 { self.sh.at.lbs }
    fn capacity_sectors(&self) -> u64 { self.sh.size.load(Ordering::Relaxed) / self.sh.at.lbs as u64 }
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

struct Disk { sh: Arc<Shared>, idx: usize }
/// In the order they were made: a volume on a loop device is mounted before a file on it can be bound to the next one.
static DISKS: KMutex<Vec<Disk>> = KMutex::new(Vec::new());
/// `DISKS.len()`: nothing below costs more than reading it while no loop device is mounted.
static COUNT: AtomicUsize = AtomicUsize::new(0);

/// Who mounts from which disk right now, (task, registry index): the disk has no mount yet but is in use. A task killed in
/// the middle of its mount(2) does not come back to let go of it; `task_gone` does that. Task 0: free.
static CLAIMS: spin::Mutex<[(u32, usize); 32]> = spin::Mutex::new([(0, 0); 32]);
/// How many there are: all that other mounts and every task's end look at.
static CLAIMED: AtomicUsize = AtomicUsize::new(0);

fn claim(idx: usize) -> bool {
    if sched::current_pid() == 0 { return false; }
    masked(|| {
        let mut c = CLAIMS.lock();
        let Some(e) = c.iter_mut().find(|e| e.0 == 0) else { return false };
        *e = (sched::current_pid(), idx);
        CLAIMED.fetch_add(1, Ordering::SeqCst);
        true
    })
}
/// Were there any of `pid`?
fn unclaim(pid: u32) -> bool {
    if CLAIMED.load(Ordering::SeqCst) == 0 { return false; }
    masked(|| {
        let mut n = 0;
        for e in CLAIMS.lock().iter_mut().filter(|e| e.0 == pid) { e.0 = 0; n += 1; }
        CLAIMED.fetch_sub(n, Ordering::SeqCst);
        n != 0
    })
}
fn claimed(idx: usize) -> bool { masked(|| CLAIMS.lock().iter().any(|e| e.0 != 0 && e.1 == idx)) }

/// The end of a task that will not run again; must not sleep.
pub(crate) fn task_gone(pid: u32) {
    if unclaim(pid) { crate::fsdetach::request_reap(); }
}

/// Held during a mount(2) of a file system type; disks that got no mount go when it ends.
pub(crate) struct Mounting;
impl Drop for Mounting {
    fn drop(&mut self) { unclaim(sched::current_pid()); reap(); }
}

/// Registry index of the disk for the node `/dev/<name>`, which is made if need be. None: `name` is no loop device. Only
/// within [`Mounting`], which ends the caller's claim on the disk.
pub(crate) fn find(name: &str) -> Option<Result<usize, isize>> {
    if !name.starts_with("loop") { return None; }
    crate::fsdetach::start_reaper();
    // Not killed between taking the node and the claim.
    sched::ksync::must_finish_begin();
    let r = find_claimed(name);
    sched::ksync::must_finish_end();
    r
}

fn find_claimed(name: &str) -> Option<Result<usize, isize>> {
    let at = match block::loop_take(name.as_bytes())? { Ok(r) => r, Err(e) => return Some(Err(e)) };
    let mut l = DISKS.lock();
    let r = match l.iter().find(|d| d.sh.at.same_device(&at)) {
        Some(d) => { d.sh.size.store(at.size, Ordering::Relaxed); Err(Ok(d.idx)) }
        None => make(name, at, &mut l).map_err(Err),
    };
    // Under DISKS: `reap` sees the disk with the claim. Without one it goes when the caller's mount ends.
    let held = match r { Ok(i) | Err(Ok(i)) => claim(i), Err(Err(_)) => true };
    drop(l);
    let r = match r {
        Ok(i) => Ok(i),
        Err(r) => { block::loop_put(at); r } // the disk that is there has its own
    };
    Some(if held { r } else { Err(-12) })
}

fn make(name: &str, at: LoopRef, l: &mut Vec<Disk>) -> Result<usize, isize> {
    l.try_reserve(1).map_err(|_| -12isize)?;
    let name = drivers::blkdev::intern_name(name).ok_or(-12isize)?;
    let sh = Arc::new(Shared {
        q: spin::Mutex::new(Queue { first: core::ptr::null_mut(), last: core::ptr::null_mut(), stop: false }),
        work: KWaitQueue::new(), ended: KWaitQueue::new(), at, size: AtomicU64::new(at.size),
    });
    // From here on dropping it ends the worker.
    let disk = Arc::new(LoopDisk { sh: sh.clone(), name });
    let work = sh.clone();
    sched::kthread::spawn(name, move || worker(work)).ok_or(-12isize)?;
    let idx = drivers::blkdev::register_stacked(disk).map_err(|e| if e == drivers::blockdev::BlkErr::Unsupported { -95isize } else { -12 })?;
    l.push(Disk { sh, idx });
    COUNT.store(l.len(), Ordering::SeqCst);
    Ok(idx)
}

/// Let go of the disks no mount has any more. After an unmount, without locks; sleeps.
pub(crate) fn reap() {
    while COUNT.load(Ordering::SeqCst) != 0 {
        // Not killed between taking the disk out and letting go of the node.
        sched::ksync::must_finish_begin();
        let more = reap_one();
        sched::ksync::must_finish_end();
        if !more { return; }
    }
}

fn reap_one() -> bool {
    let gone = {
        let mut l = DISKS.lock();
        // The claim first: it ends after its mount is in the lists.
        let Some(i) = l.iter().position(|d| !claimed(d.idx) && !crate::f2fsfs::dev_mounted(d.idx) && !crate::fstype::dev_mounted(d.idx)) else { return false };
        let d = l.remove(i);
        COUNT.store(l.len(), Ordering::SeqCst);
        drivers::blkdev::remove_disk(d.idx);
        d
    };
    block::loop_put(gone.sh.at); // the last use may close the file, and with it more
    true
}

/// Which loop device entry `idx` is, or is a partition of. None: it is no loop device.
pub(crate) fn number(idx: usize) -> Option<u8> {
    if COUNT.load(Ordering::SeqCst) == 0 { return None; }
    DISKS.lock().iter().find(|d| d.idx == idx).map(|d| d.sh.at.number())
}

/// The disks in use with the same bytes as `idx`: the partitions of a whole loop device, the whole device of a partition.
pub(crate) fn relatives(idx: usize) -> Vec<usize> {
    if COUNT.load(Ordering::SeqCst) == 0 { return Vec::new(); }
    let l = DISKS.lock();
    let Some(at) = l.iter().find(|d| d.idx == idx).map(|d| d.sh.at) else { return Vec::new() };
    l.iter().filter(|d| d.sh.at.shares_with(&at)).map(|d| d.idx).collect()
}

/// Registry indices, the newest first.
pub(crate) fn newest_first() -> Vec<usize> {
    if COUNT.load(Ordering::SeqCst) == 0 { return Vec::new(); }
    DISKS.lock().iter().rev().map(|d| d.idx).collect()
}
