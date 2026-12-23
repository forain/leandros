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

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, AtomicU64, Ordering};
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

struct Pick { pid: Pid, score: i64, anon: usize, file: usize, shmem: usize, tables: usize, adj: i32, vm: usize }

/// Process groups whose kill is held by a nofail scope that cannot end before memory comes: those with a task that waits in a
/// scope with its pool empty, and the caller's own group when it is inside a scope. Killing one frees nothing now. A group whose
/// scope is only passing by stays a candidate: its kill is held for the rest of one transaction (else a memory hog that writes
/// to such a file system would escape and an innocent process would die for it).
fn held_groups() -> ([Pid; 17], usize) {
    let mut ids = [0usize; 16];
    let mut n = mm::slab::nofail::waiting_ids(&mut ids);
    let mut g = [0 as Pid; 17];
    for i in 0..n { g[i] = crate::tgid_of(ids[i] as Pid); }
    if mm::slab::nofail::in_scope() { g[n] = crate::current_tgid(); n += 1; }
    (g, n)
}

/// Self test (kernel tests): inside a scope, the running task's group is a held group and `pick` does not choose it.
pub fn scoped_group_is_skipped() -> (bool, bool) {
    let me = crate::current_tgid();
    let (g, n) = held_groups();
    (g[..n].contains(&me), pick().map_or(true, |p| p.pid != me))
}

fn pick() -> Option<Pick> {
    let total = mm::buddy::total_pages() as i64;
    let mut best: Option<Pick> = None;
    let (held, nheld) = held_groups();
    let mut from: Pid = 2; // pid 1 is never a candidate
    let mut buf = [0 as Pid; 512];
    loop {
        let n = crate::process_pids_from(from, &mut buf);
        if n == 0 { break; }
        for &pid in &buf[..n] {
            if is_victim(pid) || held[..nheld].contains(&pid) { continue; }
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
            // What the kernel holds for the mappings, as Linux's oom_badness() adds mm_pgtables_bytes().
            let tables = crate::proc_page_tables(pid);
            let score = (c.rss_anon + c.rss_file + c.rss_shmem + c.lists + tables) as i64 + kstack + adj as i64 * total / 1000;
            if best.as_ref().map_or(true, |b| score > b.score) {
                best = Some(Pick { pid, score, anon: c.rss_anon, file: c.rss_file, shmem: c.rss_shmem, tables, adj, vm: c.size });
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
    put(b"kB, pgtables:"); putn((v.tables * 4) as u64);
    put(b"kB, oom_score_adj:");
    if v.adj < 0 { put(b"-"); }
    putn(v.adj.unsigned_abs() as u64);
    put(b"\n");
    let slot = NEXT.fetch_add(1, Ordering::Relaxed) % RECENT;
    VICTIMS[slot].store(v.pid as u32, Ordering::Relaxed);
    KILLS.fetch_add(1, Ordering::Relaxed);
    KILLED_PAGES.fetch_add(v.anon + v.file + v.shmem + v.tables, Ordering::Relaxed);
    PENDING.store(v.pid as u32, Ordering::Relaxed);
    PENDING_NS.store(unsafe { crate::arch_monotonic_ns() }, Ordering::Relaxed);
    PROG_FREE.store(mm::buddy::free_pages(), Ordering::Relaxed);
    PROG_NS.store(unsafe { crate::arch_monotonic_ns() }, Ordering::Relaxed);
    crate::deliver_signal_process(v.pid, 9, crate::task::SigInfo::KERNEL);
}

/// Free pages when the victim last made progress, and when that was (its teardown returns frames gradually).
static PROG_FREE: AtomicUsize = AtomicUsize::new(0);
static PROG_NS: AtomicU64 = AtomicU64::new(0);
/// The victim's address space is closed but its frames are still on the way (a large teardown, parked TLB
/// flushes): wait while free memory grows, and this long after it stopped growing.
const SETTLE_NS: u64 = 250_000_000;
/// A victim that is itself the task waiting for memory cannot exit before it gets some: look for another one soon.
const SELF_GRACE_NS: u64 = 500_000_000;
/// The self-held case was logged (once per boot).
static SELF_HELD_LOGGED: AtomicBool = AtomicBool::new(false);
/// One task at a time judges victims; the others wait for its verdict instead of each killing one more.
static PICKING: AtomicBool = AtomicBool::new(false);

/// What the last victim's state says, `age` ns after its kill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Judge {
    /// It is the task that asks, inside a nofail scope: it cannot die before it gets memory. Judge another one.
    SelfHeld,
    /// It still has its address space and its time is not up: wait for it.
    Wait,
    /// Its address space is closed and the frames are on the way, or it is another process that needs longer than its time to get
    /// there: wait while free memory grows.
    Settle,
    /// Nothing more to expect from it.
    Over,
}

/// `gone`: the victim's address space is closed. `own`: the victim is the caller's group. `scoped`: the caller is in a nofail scope.
fn judge(gone: bool, own: bool, scoped: bool, age: u64) -> Judge {
    if gone { return if age < 2 * GRACE_NS { Judge::Settle } else { Judge::Over }; }
    if own && scoped && age >= SELF_GRACE_NS { return Judge::SelfHeld; }
    if age < if own { SELF_GRACE_NS } else { GRACE_NS } { return Judge::Wait; }
    if !own && age < 2 * GRACE_NS { Judge::Settle } else { Judge::Over }
}

/// Self test (kernel tests): a condemned task that waits for memory inside a nofail scope is given up after `SELF_GRACE_NS`, and
/// only then and only there. Such a kill needs another task that judges while the scope is only passing by, so it cannot be
/// provoked on demand; the decision and what follows it (`held_groups`: `pick` skips the group) are tested apart. The names of
/// the wrong cases.
pub fn self_held_failures() -> alloc::vec::Vec<&'static str> {
    let (s, g) = (SELF_GRACE_NS, GRACE_NS);
    [
        ("own victim in a scope, grace not over", judge(false, true, true, s - 1) == Judge::Wait),
        ("own victim in a scope, grace over", judge(false, true, true, s) == Judge::SelfHeld),
        ("own victim in a scope, long after", judge(false, true, true, 100 * g) == Judge::SelfHeld),
        ("own victim outside a scope", judge(false, true, false, s) == Judge::Over),
        ("foreign victim, asked from a scope", judge(false, false, true, s) == Judge::Wait),
        ("foreign victim, grace over", judge(false, false, true, g) == Judge::Settle),
        ("foreign victim, twice the grace over", judge(false, false, true, 2 * g) == Judge::Over),
        ("teardown under way", judge(true, true, true, s) == Judge::Settle),
        ("teardown over", judge(true, false, false, 2 * g) == Judge::Over),
    ].iter().filter(|c| !c.1).map(|c| c.0).collect()
}

/// Is the last victim still expected to give memory back?
fn victim_pending(me: Pid) -> bool {
    let p = PENDING.load(Ordering::Relaxed);
    if p == 0 { return false; }
    let now = unsafe { crate::arch_monotonic_ns() };
    let age = now.saturating_sub(PENDING_NS.load(Ordering::Relaxed));
    let gone = crate::proc_mem_of(p as Pid).is_none();
    let own = p as Pid == me;
    let v = judge(gone, own, own && mm::slab::nofail::in_scope(), age);
    if v == Judge::SelfHeld {
        // The victim is the task that waits for memory inside a nofail scope: its kill is held until the scope ends, which needs
        // memory. Give the victim up (it stays condemned) and judge again: pick() skips groups stuck in a scope (`held_groups`), so
        // another process is chosen, or nothing is left and the allocator panics ("nofail pool empty") instead of waiting forever.
        if !SELF_HELD_LOGGED.swap(true, Ordering::Relaxed) {
            put(b"oom: the victim is the task waiting for nofail memory inside a scope; its kill is held, judging another one\n");
        }
        let _ = PENDING.compare_exchange(p, 0, Ordering::Relaxed, Ordering::Relaxed);
        return false;
    }
    if v == Judge::Wait { return true; }
    if v == Judge::Settle {
        // "No address space" is the start of the teardown, not its end: judging the next process here killed
        // a login shell 4 ms after the 800 MiB hog (kheap_pressure, aarch64). A victim with many threads may
        // need longer than the grace to get there: as long as memory comes back nobody else is judged.
        let free = mm::buddy::free_pages();
        if free > PROG_FREE.load(Ordering::Relaxed) {
            PROG_FREE.store(free, Ordering::Relaxed);
            PROG_NS.store(now, Ordering::Relaxed);
            return true;
        }
        if now.saturating_sub(PROG_NS.load(Ordering::Relaxed)) < SETTLE_NS { return true; }
    }
    if PENDING.compare_exchange(p, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() && gone {
        // The pid may be reused: the new owner is neither condemned nor exempt.
        for v in VICTIMS.iter() { let _ = v.compare_exchange(p, 0, Ordering::Relaxed, Ordering::Relaxed); }
    }
    false
}

/// One step of the OOM policy: false only when nothing can be killed. `order`: the failed kernel allocation. `frag`: judge although
/// frames are not short (they are too fragmented for that order). The limit of that wait starts again at every kill, whoever caused
/// it: the memory just freed gets the same time to give a block before one more process dies.
fn step(order: Option<usize>, frag: bool) -> bool {
    let recent = || KILLS.load(Ordering::Relaxed) != 0
        && unsafe { crate::arch_monotonic_ns() }.saturating_sub(PENDING_NS.load(Ordering::Relaxed)) < mm::slab::nofail::frag_limit_ns();
    let back = || !mm::buddy::below_reserve(64) && (!frag || recent());
    let me = crate::current_tgid();
    if back() || victim_pending(me) { return true; }
    // The judge may park on a foreign address space: a group kill must not reap it with the flag set.
    crate::ksync::must_finish_begin();
    let r = if PICKING.swap(true, Ordering::Acquire) { true } else {
        let r = if back() || victim_pending(me) { true } else {
            match pick() {
                Some(v) => {
                    if let Some(o) = order {
                        put(b"kalloc: order "); putn(o as u64); put(b" allocation failed, free pages ");
                        putn(mm::buddy::free_pages() as u64); put(b"\n");
                    }
                    kill(&v);
                    true
                }
                None => false,
            }
        };
        PICKING.store(false, Ordering::Release);
        r
    };
    crate::ksync::must_finish_end();
    r
}

/// A user page fault of the current task found no frame. Returns true when the
/// faulting access should be retried (memory is back, a victim is dying, or a
/// victim was just chosen), false when nothing at all can be killed.
pub fn on_fault_oom() -> bool {
    if !mm::buddy::below_reserve(64) { return true; }
    if !step(None, false) { return false; }
    crate::yield_now("oom: waiting for the victim");
    true
}

/// Kernel heap allocation of `order` failed in a sleepable context (mm slab slow path, lane kallocpol).
/// Returns true when waiting and retrying can still help (memory came back, a victim is dying, or one was
/// just chosen), false when there is nothing left to kill or wait for.
///
/// Unlike `on_fault_oom` the caller is in the middle of a syscall, possibly holding a sleeping lock, and
/// nothing may exit here: the victim gets SIGKILL (asynchronous), even when it is the current task. That
/// one cannot die before its allocation ends, so the next candidate is judged after `SELF_GRACE_NS`; any
/// other victim stuck behind a lock the caller holds costs `GRACE_NS`. The allocator bounds the whole wait.
///
/// `frag`: memory is free, but no block of `order` came within the limit of a nofail wait: a victim is judged all the same.
pub fn on_kalloc_oom(order: usize, frag: bool) -> bool { step(Some(order), frag) }
