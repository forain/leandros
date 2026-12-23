//! `epolltest race`: a descriptor becomes ready at the very moment it is added to an instance another thread is parked on. Whichever
//! comes first, the parked thread hears of it: the add finds the descriptor ready, or its later edge reaches the thread. The writer's
//! delay goes through the length of the add, so that the write falls into every part of it in some rounds.

use crate::*;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::SeqCst};

const ROUNDS: u32 = 20_000;
/// Enough rounds by then where the threads have to share a CPU.
const MAX_MS: i64 = 20_000;
/// The longest delay of the writer, in turns of its loop.
const SWEEP: u32 = 4_000;

static EP: AtomicI32 = AtomicI32::new(-1);
static FD: AtomicI32 = AtomicI32::new(-1);
static GO: AtomicU32 = AtomicU32::new(0);
static SEEN: AtomicU32 = AtomicU32::new(0);
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn waiter(_a: *mut c_void) -> *mut c_void {
    unsafe {
        let mut ev = [epoll_event { events: 0, data: epoll_data { u64: 0 } }; 1];
        // Longer than the main thread waits for an answer: only a wake can make it in time.
        while !STOP.load(SeqCst) {
            if epoll_wait(EP.load(SeqCst), ev.as_mut_ptr(), 1, 3000) == 1 { SEEN.store(ev[0].data.u64 as u32, SeqCst); }
        }
    }
    core::ptr::null_mut()
}

extern "C" fn writer(_a: *mut c_void) -> *mut c_void {
    let mut last = 0;
    while !STOP.load(SeqCst) {
        let n = GO.load(SeqCst);
        if n == last { core::hint::spin_loop(); continue; }
        last = n;
        for _ in 0..n.wrapping_mul(37) % SWEEP { core::hint::spin_loop(); }
        unsafe { efd_bump(FD.load(SeqCst)); }
    }
    core::ptr::null_mut()
}

pub unsafe fn race_main() -> i32 {
    let (ep, fd) = (epoll_create1(0), efd_new());
    if ep < 0 || fd < 0 { report(b"epoll race: setup\0", false); return 1; }
    EP.store(ep, SeqCst); FD.store(fd, SeqCst);
    let mut th: [pthread_t; 2] = [core::ptr::null_mut(); 2];
    if pthread_create(&mut th[0], core::ptr::null(), waiter, core::ptr::null_mut()) != 0
        || pthread_create(&mut th[1], core::ptr::null(), writer, core::ptr::null_mut()) != 0 {
        report(b"epoll race: setup\0", false);
        return 1;
    }
    let mut ok = true;
    let start = now_ms();
    for n in 1..=ROUNDS {
        if now_ms() - start > MAX_MS { break; }
        usleep(100); // the waiter parks again
        let mut ev = epoll_event { events: EPOLLIN | EPOLLET, data: epoll_data { u64: n as u64 } };
        GO.store(n, SeqCst);
        if epoll_ctl(ep, EPOLL_CTL_ADD, fd, &mut ev) != 0 { ok = false; break; }
        let t0 = now_ms();
        while SEEN.load(SeqCst) != n && now_ms() - t0 < 1000 { usleep(20); }
        if SEEN.load(SeqCst) != n { ok = false; break; }
        epoll_ctl(ep, 2 /* EPOLL_CTL_DEL */, fd, &mut ev);
        efd_drain(fd);
    }
    STOP.store(true, SeqCst);
    for t in th { pthread_join(t, core::ptr::null_mut()); }
    report(b"epoll race: a descriptor that becomes ready while it is added wakes the parked thread\0", ok);
    !ok as i32
}
