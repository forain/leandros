//! Out-of-memory policy (lane procmem).
//!
//! User memory is allocated from outside a reserve (`mm::buddy::alloc_user`,
//! `refuse_for_memory`), so when RAM runs out the kernel's own allocations --
//! heap objects, kernel stacks, the exit paths that free memory -- still
//! succeed. What fails is the *user* side: fork/clone return ENOMEM, and a
//! page fault that cannot get a frame (`mm::vmm::Fault::Oom`) lands here.
//!
//! `on_fault_oom` picks the process with the largest footprint (resident pages
//! plus its threads' kernel stacks plus `oom_score_adj` scaled to RAM, as
//! Linux's `oom_badness`), never pid 1, kernel threads, `oom_score_adj` -1000
//! or one already condemned, sends it SIGKILL and logs it in Linux's words
//! ("Out of memory: Killed process N (name) ..."). The faulting task yields
//! and retries its access; while a victim is still tearing down no second one
//! is chosen, and none at all once frames are back above the reserve.

use core::sync::atomic::{AtomicU32, AtomicUsize, AtomicU64, Ordering};
use crate::task::Pid;

static KILLS: AtomicUsize = AtomicUsize::new(0);
/// Pages of memory the OOM killer asked to be freed, summed (victim footprints).
static KILLED_PAGES: AtomicUsize = AtomicUsize::new(0);
const RECENT: usize = 64;
static VICTIMS: [AtomicU32; RECENT] = [const { AtomicU32::new(0) }; RECENT];
static NEXT: AtomicUsize = AtomicUsize::new(0);
/// The victim whose teardown has not returned its memory yet, and when it was picked.
static PENDING: AtomicU32 = AtomicU32::new(0);
static PENDING_NS: AtomicU64 = AtomicU64::new(0);
/// Longest we wait for one victim before judging the next.
const GRACE_NS: u64 = 3_000_000_000;

pub fn kills() -> usize { KILLS.load(Ordering::Relaxed) }
pub fn killed_pages() -> usize { KILLED_PAGES.load(Ordering::Relaxed) }

fn is_victim(pid: Pid) -> bool {
    VICTIMS.iter().any(|v| v.load(Ordering::Relaxed) == pid as u32)
}

struct Pick { pid: Pid, score: i64, anon: usize, file: usize, shmem: usize, adj: i32, vm: usize }

fn pick() -> Option<Pick> {
    let total = mm::buddy::total_pages() as i64;
    let mut best: Option<Pick> = None;
    let mut from: Pid = 2; // pid 1 is never a candidate
    let mut buf = [0 as Pid; 512];
    loop {
        let n = crate::process_pids_from(from, &mut buf);
        if n == 0 { break; }
        for &pid in &buf[..n] {
            if is_victim(pid) { continue; }
            let adj = {
                let rq = crate::RUN_QUEUE.lock();
                match rq.find_pid(pid) {
                    Some(t) if !t.kthread && t.state != crate::task::TaskState::Zombie => t.oom_score_adj,
                    _ => continue,
                }
            };
            if adj <= -1000 { continue; }
            let (c, threads) = match crate::proc_mem_of(pid) { Some(x) => x, None => continue };
            let kstack = threads as i64 * (crate::KERNEL_STACK_SIZE / mm::buddy::PAGE_SIZE) as i64;
            let score = (c.rss_anon + c.rss_file + c.rss_shmem) as i64 + kstack + adj as i64 * total / 1000;
            if best.as_ref().map_or(true, |b| score > b.score) {
                best = Some(Pick { pid, score, anon: c.rss_anon, file: c.rss_file, shmem: c.rss_shmem, adj, vm: c.size });
            }
        }
        from = buf[n - 1] + 1;
        if n < buf.len() { break; }
    }
    best
}

fn put(s: &[u8]) { extern "C" { fn arch_serial_putc(c: u8); } for &b in s { unsafe { arch_serial_putc(b) }; } }
fn putn(mut v: u64) {
    let mut d = [0u8; 20]; let mut i = d.len();
    loop { i -= 1; d[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    put(&d[i..]);
}

fn kill(v: &Pick) {
    let mut name = [0u8; 32];
    let nl = crate::exe_basename(v.pid, &mut name).unwrap_or(0).min(name.len());
    put(b"Out of memory: Killed process "); putn(v.pid as u64);
    put(b" ("); put(&name[..nl]);
    put(b") total-vm:"); putn((v.vm * 4) as u64);
    put(b"kB, anon-rss:"); putn((v.anon * 4) as u64);
    put(b"kB, file-rss:"); putn((v.file * 4) as u64);
    put(b"kB, shmem-rss:"); putn((v.shmem * 4) as u64);
    put(b"kB, oom_score_adj:");
    if v.adj < 0 { put(b"-"); }
    putn(v.adj.unsigned_abs() as u64);
    put(b"\n");
    let slot = NEXT.fetch_add(1, Ordering::Relaxed) % RECENT;
    VICTIMS[slot].store(v.pid as u32, Ordering::Relaxed);
    KILLS.fetch_add(1, Ordering::Relaxed);
    KILLED_PAGES.fetch_add(v.anon + v.file + v.shmem, Ordering::Relaxed);
    PENDING.store(v.pid as u32, Ordering::Relaxed);
    PENDING_NS.store(unsafe { crate::arch_monotonic_ns() }, Ordering::Relaxed);
    crate::deliver_signal_process(v.pid, 9, crate::task::SigInfo::KERNEL);
}

/// A user page fault of the current task found no frame. Returns true when the
/// faulting access should be retried (memory is back, a victim is dying, or a
/// victim was just chosen), false when nothing at all can be killed.
pub fn on_fault_oom() -> bool {
    let back = || !mm::buddy::below_reserve(64);
    if back() { return true; }
    let p = PENDING.load(Ordering::Relaxed);
    if p != 0 {
        let now = unsafe { crate::arch_monotonic_ns() };
        if crate::proc_mem_of(p as Pid).is_some() && now.saturating_sub(PENDING_NS.load(Ordering::Relaxed)) < GRACE_NS {
            crate::yield_now("oom: waiting for the victim");
            return true;
        }
        PENDING.store(0, Ordering::Relaxed);
        if back() { return true; }
    }
    match pick() {
        Some(v) => { kill(&v); crate::yield_now("oom: victim chosen"); true }
        None => false,
    }
}

/// Kernel heap allocation of `order` failed in a sleepable context (mm slab slow path, lane kallocpol).
/// Returns true when waiting and retrying can still help (memory came back, a victim is dying, or one was
/// just chosen), false when there is nothing left to kill or wait for.
///
/// Unlike `on_fault_oom` the caller is in the middle of a syscall, possibly holding a sleeping lock, and
/// nothing may exit here: the victim gets SIGKILL (asynchronous), even when it is the current task. The
/// allocator bounds the wait (see `mm::slab::slow_path`), so a victim that is stuck behind a lock the
/// caller holds costs one `GRACE_NS`, after which the next candidate is judged. Takes RUN_QUEUE and the
/// process walk like `on_fault_oom`; the allocator calls it only when `can_sleep()` holds.
pub fn on_kalloc_oom(order: usize) -> bool {
    let me = crate::current_tgid();
    // A condemned task allocating on its way out cannot kill anything useful; others' exits may free memory.
    if is_victim(me) { return true; }
    if !mm::buddy::below_reserve(64) { return true; }
    let p = PENDING.load(Ordering::Relaxed);
    if p != 0 {
        let now = unsafe { crate::arch_monotonic_ns() };
        if crate::proc_mem_of(p as Pid).is_some() && now.saturating_sub(PENDING_NS.load(Ordering::Relaxed)) < GRACE_NS {
            return true;
        }
        PENDING.store(0, Ordering::Relaxed);
        if !mm::buddy::below_reserve(64) { return true; }
    }
    match pick() {
        Some(v) => {
            put(b"kalloc: order "); putn(order as u64); put(b" allocation failed, free pages "); putn(mm::buddy::free_pages() as u64);
            put(b"\n");
            kill(&v);
            v.pid != me
        }
        None => false,
    }
}
