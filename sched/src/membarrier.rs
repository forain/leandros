//! membarrier(2): a memory barrier on every CPU that may run a thread the
//! caller shares memory with.
//!
//! The caller interrupts every online CPU and waits until each has executed a
//! full barrier. A CPU is not left out because it runs another process or
//! idles: that would need a full barrier in each task switch between the change
//! of the address space and user mode, which the switch does not promise on
//! aarch64. So the private and the global commands do the same work.
//!
//! Rounds are numbered by a ticket and one runs at a time. A round covers every
//! caller that took its ticket before the round began, so callers that wait for
//! the lock usually return without interrupting anybody again.

use core::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};
use crate::MAX_CPUS;

const QUERY: u32 = 0;
const GLOBAL: u32 = 1;
const GLOBAL_EXPEDITED: u32 = 1 << 1;
const REGISTER_GLOBAL_EXPEDITED: u32 = 1 << 2;
const PRIVATE_EXPEDITED: u32 = 1 << 3;
const REGISTER_PRIVATE_EXPEDITED: u32 = 1 << 4;
const PRIVATE_EXPEDITED_SYNC_CORE: u32 = 1 << 5;
const GET_REGISTRATIONS: u32 = 1 << 9;

/// SYNC_CORE promises a context synchronising event on each thread before it
/// goes on in user mode. Every return to EL0 is one (`eret`). x86_64 returns
/// from a system call with `sysret`, which is not, so it does not offer them.
#[cfg(target_arch = "aarch64")]
const SYNC_CORE: u32 = PRIVATE_EXPEDITED_SYNC_CORE | 1 << 6; // and its registration
#[cfg(not(target_arch = "aarch64"))]
const SYNC_CORE: u32 = 0;

/// What MEMBARRIER_CMD_QUERY reports: exactly the commands that work.
const COMMANDS: u32 = GLOBAL | GLOBAL_EXPEDITED | REGISTER_GLOBAL_EXPEDITED | PRIVATE_EXPEDITED
    | REGISTER_PRIVATE_EXPEDITED | GET_REGISTRATIONS | SYNC_CORE;

const EPERM: isize = -1;
const EAGAIN: isize = -11;
const EINVAL: isize = -22;

/// Tickets handed out, and the last ticket covered by a finished round.
static TICKET: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
/// Held (with preemption off) by the CPU that runs a round.
static ROUND: AtomicBool = AtomicBool::new(false);
/// Per CPU: the last round that asked for a barrier, and the last one answered.
static REQ: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static ACK: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// An interrupt that is not answered after this long is sent again.
const RESEND_NS: u64 = 1_000_000;
/// A CPU silent for this long is stuck; the caller gets an error, never a false success.
const GIVE_UP_NS: u64 = 2_000_000_000;

extern "C" {
    fn arch_send_resched_ipi(cpu: usize);
    fn arch_tlb_service_pending();
}

/// Answer a pending request of this CPU. Called by the reschedule interrupt,
/// and by a caller that waits with interrupts masked.
#[inline]
pub fn service() {
    let me = unsafe { crate::cpu_id() };
    if me >= MAX_CPUS { return; }
    let r = REQ[me].load(Ordering::Acquire);
    if ACK[me].load(Ordering::Relaxed) >= r { return; }
    // Between the request and the answer: everything this CPU did before is
    // visible to the caller, everything it does after sees the caller's writes.
    fence(Ordering::SeqCst);
    ACK[me].fetch_max(r, Ordering::Release);
}

/// While waiting for another CPU this one may be waited for as well: system
/// calls run with interrupts masked, so its own requests are served by hand.
#[inline]
fn wait_step() {
    service();
    unsafe { arch_tlb_service_pending(); }
    core::hint::spin_loop();
}

/// A full barrier on every online CPU, or EAGAIN when one does not answer.
fn all_cpus() -> isize {
    fence(Ordering::SeqCst);
    if crate::active_cpu_count() <= 1 { return 0; }
    let ticket = TICKET.fetch_add(1, Ordering::SeqCst) + 1;
    // Pinned: "this CPU" is the same one from here to the end.
    crate::preempt_disable();
    let r = round(ticket);
    crate::preempt_enable();
    fence(Ordering::SeqCst);
    r
}

fn round(ticket: u64) -> isize {
    let start = crate::monotonic_ns();
    loop {
        if DONE.load(Ordering::Acquire) >= ticket { return 0; }
        if ROUND.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() { break; }
        if crate::monotonic_ns().wrapping_sub(start) > GIVE_UP_NS { return EAGAIN; }
        wait_step();
    }
    let r = if DONE.load(Ordering::Acquire) >= ticket { 0 } else { run_round() };
    ROUND.store(false, Ordering::Release);
    r
}

/// One round. `ROUND` is held and preemption is off.
fn run_round() -> isize {
    // Every ticket up to here was taken after its caller's barrier and before the requests below.
    let upto = TICKET.load(Ordering::SeqCst);
    let me = unsafe { crate::cpu_id() };
    let n = crate::active_cpu_count();
    fence(Ordering::SeqCst); // this CPU's own barrier
    for c in (0..n).filter(|&c| c != me) {
        REQ[c].store(upto, Ordering::Release);
        unsafe { arch_send_resched_ipi(c); }
    }
    let start = crate::monotonic_ns();
    let mut sent = start;
    for c in (0..n).filter(|&c| c != me) {
        while ACK[c].load(Ordering::Acquire) < upto {
            wait_step();
            let now = crate::monotonic_ns();
            if now.wrapping_sub(start) > GIVE_UP_NS { return EAGAIN; }
            if now.wrapping_sub(sent) > RESEND_NS {
                sent = now;
                unsafe { arch_send_resched_ipi(c); }
            }
        }
    }
    DONE.store(upto, Ordering::Release);
    0
}

/// The registrations of the calling process (`REGISTER_*` bits). They belong to
/// the address space: threads share them, fork copies them, execve starts anew.
fn registered() -> u32 {
    crate::with_current_address_space(|a| a.membarrier.load(Ordering::Relaxed)).unwrap_or(0)
}

fn register(bit: u32) -> isize {
    match crate::with_current_address_space(|a| { a.membarrier.fetch_or(bit, Ordering::Relaxed); }) {
        Some(()) => 0,
        None => EINVAL,
    }
}

/// membarrier(cmd, flags, cpu_id). `flags` is only for the rseq commands,
/// which are not offered.
pub fn sys_membarrier(cmd: u32, flags: u32) -> isize {
    if flags != 0 || (cmd != QUERY && (!cmd.is_power_of_two() || COMMANDS & cmd == 0)) { return EINVAL; }
    match cmd {
        QUERY => COMMANDS as isize,
        GLOBAL | GLOBAL_EXPEDITED => all_cpus(),
        PRIVATE_EXPEDITED | PRIVATE_EXPEDITED_SYNC_CORE => {
            // The registration bit is the one after the command.
            if registered() & (cmd << 1) == 0 { EPERM } else { all_cpus() }
        }
        GET_REGISTRATIONS => registered() as isize,
        _ => register(cmd),
    }
}
