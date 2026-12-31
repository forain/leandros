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
/// Moves when a waiter for memory has a reason to go on: write-back made progress ([`wb`]), or a process was ended.
pub fn hope() -> usize { kills().wrapping_add(wb::PROGRESSES.load(Ordering::Relaxed)) }
pub fn killed_pages() -> usize { KILLED_PAGES.load(Ordering::Relaxed) }

fn is_victim(pid: Pid) -> bool {
    VICTIMS.iter().any(|v| v.load(Ordering::Relaxed) == pid as u32)
}

/// Was process `tgid` ended for its memory, by the machine's or a cgroup's limit?
pub(crate) fn chosen(tgid: Pid) -> bool {
    is_victim(tgid) || CG_VICTIM.iter().any(|v| v.load(Ordering::Relaxed) == tgid as u32)
}

struct Pick { pid: Pid, start: u64, score: i64, anon: usize, file: usize, shmem: usize, tables: usize, adj: i32, vm: usize }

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

fn pick() -> Option<Pick> { pick_in(None) }

/// `within`: only processes of this cgroup and those below it, against its limit instead of all memory.
fn pick_in(within: Option<crate::cgroup::CgId>) -> Option<Pick> {
    let total = match within { Some(cg) => mm::memcg::max(cg).min(mm::buddy::total_pages()), None => mm::buddy::total_pages() } as i64;
    let mut best: Option<Pick> = None;
    let (held, nheld) = held_groups();
    let mut from: Pid = 2; // pid 1 is never a candidate
    let mut buf = [0 as Pid; 512];
    loop {
        let n = crate::process_pids_from(from, &mut buf);
        if n == 0 { break; }
        for &pid in &buf[..n] {
            if is_victim(pid) || held[..nheld].contains(&pid) { continue; }
            let (adj, start) = {
                let rq = crate::RUN_QUEUE.lock();
                match rq.find_pid(pid) {
                    Some(t) if !t.kthread && t.state != crate::task::TaskState::Zombie
                        && within.map_or(true, |cg| crate::cgroup::in_subtree(t.cgroup, cg)) => (t.oom_score_adj, t.start_ns),
                    _ => continue,
                }
            };
            if adj <= -1000 { continue; }
            let (c, threads) = match crate::proc_mem_of(pid) { Some(x) => x, None => continue };
            let kstack = threads as i64 * (crate::KERNEL_STACK_SIZE / mm::buddy::PAGE_SIZE) as i64;
            // What the kernel holds for the mappings, as Linux's oom_badness() adds mm_pgtables_bytes(). A cgroup is charged
            // for the page tables, but not for the rest: ending the owner would not bring the group below its limit.
            let tables = crate::proc_page_tables(pid);
            let kernel = if within.is_none() { (c.lists + tables) as i64 + kstack } else { tables as i64 };
            let score = (c.rss_anon + c.rss_file + c.rss_shmem) as i64 + kernel + adj as i64 * total / 1000;
            if best.as_ref().map_or(true, |b| score > b.score) {
                best = Some(Pick { pid, start, score, anon: c.rss_anon, file: c.rss_file, shmem: c.rss_shmem, tables, adj, vm: c.size });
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

fn log_kill(what: &[u8], v: &Pick) {
    let mut name = [0u8; 32];
    let nl = crate::exe_basename(v.pid, &mut name).unwrap_or(0).min(name.len());
    put(what); put(b": Killed process "); putn(v.pid as u64);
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
}

fn kill(v: &Pick) {
    log_kill(b"Out of memory", v);
    let slot = NEXT.fetch_add(1, Ordering::Relaxed) % RECENT;
    VICTIMS[slot].store(v.pid as u32, Ordering::Relaxed);
    KILLS.fetch_add(1, Ordering::Relaxed);
    KILLED_PAGES.fetch_add(v.anon + v.file + v.shmem + v.tables, Ordering::Relaxed);
    PENDING.store(v.pid as u32, Ordering::Relaxed);
    PENDING_NS.store(unsafe { crate::arch_monotonic_ns() }, Ordering::Relaxed);
    PROG_FREE.store(mm::buddy::free_pages(), Ordering::Relaxed);
    PROG_THREADS.store(u32::MAX, Ordering::Relaxed);
    PROG_NS.store(unsafe { crate::arch_monotonic_ns() }, Ordering::Relaxed);
    if crate::deliver_signal_to(v.pid, v.start, 9, crate::task::SigInfo::KERNEL) != 0 {
        // It ended by itself; its number may already be another process's, which is no victim and gives no memory back.
        let p = v.pid as u32;
        let _ = VICTIMS[slot].compare_exchange(p, 0, Ordering::Relaxed, Ordering::Relaxed);
        let _ = PENDING.compare_exchange(p, 0, Ordering::Relaxed, Ordering::Relaxed);
    }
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

/// With `killunwind`: a victim's threads leave the kernel by themselves, which takes as long as their waits. The victim keeps
/// its turn while threads of it end or free memory grows, and loses it after this long without either.
const STALL_NS: u64 = 2_000_000_000;
/// The victim's threads when it last made progress.
static PROG_THREADS: AtomicU32 = AtomicU32::new(u32::MAX);

fn victim_progresses(threads: u32, now: u64) -> bool {
    let free = mm::buddy::free_pages();
    // Both only move one way, so that this ends.
    let more = free > PROG_FREE.fetch_max(free, Ordering::Relaxed);
    let fewer = threads < PROG_THREADS.fetch_min(threads, Ordering::Relaxed);
    if more || fewer { PROG_NS.store(now, Ordering::Relaxed); return true; }
    now.saturating_sub(PROG_NS.load(Ordering::Relaxed)) < STALL_NS
}

/// Is the last victim still expected to give memory back?
fn victim_pending(me: Pid) -> bool {
    let p = PENDING.load(Ordering::Relaxed);
    if p == 0 { return false; }
    let now = unsafe { crate::arch_monotonic_ns() };
    let age = now.saturating_sub(PENDING_NS.load(Ordering::Relaxed));
    let mem = crate::proc_mem_of(p as Pid);
    let gone = mem.is_none();
    let own = p as Pid == me;
    let v = match mem {
        Some((_, threads)) if !own && crate::killunwind::on() => if victim_progresses(threads, now) { Judge::Wait } else { Judge::Over },
        _ => judge(gone, own, own && mm::slab::nofail::in_scope(), age),
    };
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

/// Changed file data is written back before a process is ended for memory: written pages are clean, and the next reclaim takes
/// them. The kernel threads that write back (0 and 1: `kernel::fstype`, 2: f2fs) register here; `step` asks them for a round and lets its
/// caller try again until a round found nothing more to write, one took too long, or the whole made no progress for [`LIMIT_NS`]; [`MOST_NS`] in all.
pub mod wb {
    use super::*;
    use crate::ksync::KCompletion;

    pub const FLUSHERS: usize = 3;
    /// This long without progress ([`ENOUGH`]), and a process is ended: the disk or a FUSE daemon is stuck, or itself waits for
    /// memory.
    const LIMIT_NS: u64 = 2_000_000_000;
    /// The longest time for one shortage, whatever is written meanwhile: a slow card gets its changed pages out in this, and a
    /// program that writes all the time does not keep the one that takes all the memory for ever. A write that waits for memory
    /// (`fscore::kstore::OomWait`) has more time after each progress and each kill, so it does not give up before the rounds do.
    pub const MOST_NS: u64 = 30_000_000_000;
    /// The same when the kernel itself lacks memory, or a program inside a system call that holds a lock (`for_kernel`). It may hold a file system's lock, and its own wait ends after 10 s
    /// (`mm::slab`, `SLOW_LIMIT_NS`), without a memory block: a victim must be chosen and gone by then.
    const KERNEL_NS: u64 = 4_000_000_000;
    /// 4 MiB, so 2 MiB a second at least. So many written pages that reclaim can take (`pagecache::made_usable`: no mapping holds them) start [`LIMIT_NS`]
    /// again, also in the middle of a round. Not one page: a program that changes a few all the time would keep the one that takes
    /// all the memory alive.
    const ENOUGH: usize = 1024;
    /// Shortages this far apart have nothing to do with each other.
    const GAP_NS: u64 = 1_000_000_000;

    static KICK: [KCompletion; FLUSHERS] = [const { KCompletion::new() }; FLUSHERS];
    static HERE: [AtomicBool; FLUSHERS] = [const { AtomicBool::new(false) }; FLUSHERS];
    /// The threads: one that finds no memory while it writes must not wait for its own round.
    static WHO: [AtomicU32; FLUSHERS] = [const { AtomicU32::new(0) }; FLUSHERS];
    /// Number of the last round asked for, and of the last one each thread has finished.
    static WANT: AtomicU64 = AtomicU64::new(0);
    static DONE: [AtomicU64; FLUSHERS] = [const { AtomicU64::new(0) }; FLUSHERS];
    /// Pages written in the current round; of all rounds since boot.
    static WROTE: AtomicUsize = AtomicUsize::new(0);
    static TOTAL: AtomicUsize = AtomicUsize::new(0);
    /// In the current round a volume was left out because it was locked: that nothing was written says nothing about it.
    static LEFT_OUT: AtomicBool = AtomicBool::new(false);
    /// Start of the shortage; the start or the last progress in it, and `pagecache::made_usable` then.
    static BEGAN_NS: AtomicU64 = AtomicU64::new(0);
    static START_NS: AtomicU64 = AtomicU64::new(0);
    static START_AT: AtomicUsize = AtomicUsize::new(0);
    /// Since when those lack memory whom others wait for (`for_kernel`), and when one last asked.
    static KERNEL_BEGAN_NS: AtomicU64 = AtomicU64::new(0);
    static KERNEL_LAST_NS: AtomicU64 = AtomicU64::new(0);
    /// How often progress started the time again.
    pub(super) static PROGRESSES: AtomicUsize = AtomicUsize::new(0);
    static LAST_NS: AtomicU64 = AtomicU64::new(0);

    pub fn rounds() -> u64 { WANT.load(Ordering::Relaxed) }
    pub fn pages() -> usize { TOTAL.load(Ordering::Relaxed) }

    /// Flusher thread `i`: sleep up to `ns`. True: write back now, everything that is dirty, then call [`served`] with the number.
    pub fn sleep(i: usize, ns: u64) -> Option<u64> {
        WHO[i].store(crate::current_pid() as u32, Ordering::Relaxed);
        HERE[i].store(true, Ordering::Release);
        let want = || Some(WANT.load(Ordering::Acquire)).filter(|&w| w != DONE[i].load(Ordering::Relaxed));
        if let Some(w) = want() { return Some(w); }
        KICK[i].wait_timeout(ns);
        want()
    }

    /// Can a round free memory for the caller? Not without changed pages, and not for a flusher.
    fn useful() -> bool {
        let me = crate::current_pid() as u32;
        mm::pagecache::dirty_pages() != 0 && HERE.iter().any(|h| h.load(Ordering::Acquire))
            && !WHO.iter().any(|w| { let w = w.load(Ordering::Relaxed); w != 0 && w == me })
    }

    /// `left_out`: something could not be looked at because it was locked.
    pub fn served(i: usize, round: u64, pages: usize, left_out: bool) {
        if left_out { LEFT_OUT.store(true, Ordering::Release); }
        WROTE.fetch_add(pages, Ordering::AcqRel);
        TOTAL.fetch_add(pages, Ordering::Relaxed);
        DONE[i].store(round, Ordering::Release);
    }

    /// What to do about a shortage.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Next {
        /// Wait for the round that runs.
        Wait,
        /// Ask for one more.
        Ask,
        /// The rounds are over: end a process.
        End,
    }

    /// `total`: the time since its start; `kernel`: how long those have waited whom others wait for (`for_kernel`), if one asks; `idle`: since its start or the last progress. `last`: the pages the finished round wrote,
    /// and whether it left something out; None: it still runs. `fresh`: a new shortage, the round belongs to another one.
    fn next(total: u64, kernel: Option<u64>, idle: u64, fresh: bool, last: Option<(usize, bool)>) -> Next {
        if fresh { return if last.is_some() { Next::Ask } else { Next::Wait }; }
        match last {
            _ if total > MOST_NS || idle > LIMIT_NS || kernel.is_some_and(|k| k > KERNEL_NS) => Next::End,
            None => Next::Wait,
            // tmpfs pages count as dirty and nobody can write them: a round without a page ends it.
            Some((0, false)) => Next::End,
            Some(_) => Next::Ask,
        }
    }

    /// `ns` into a shortage in which the disk made progress just now: is a process ended? `kernel`: as for [`first`].
    pub(super) fn ends_while_writing(ns: u64, kernel: bool) -> bool { next(ns, kernel.then_some(ns), 0, false, None) == Next::End }

    /// Between two values of `pagecache::made_usable`.
    fn progress(from: usize, to: usize) -> bool { to.wrapping_sub(from) >= ENOUGH }

    /// Self test (kernel tests): the names of the wrong cases. A slow disk and a locked volume cannot be had on demand.
    pub fn next_failures() -> alloc::vec::Vec<&'static str> {
        let (l, m, k) = (LIMIT_NS, MOST_NS, KERNEL_NS);
        let user = |total, idle, last| next(total, None, idle, false, last);
        [
            ("a new shortage asks", next(0, None, 0, true, Some((0, false))) == Next::Ask),
            ("a new shortage waits for the round of another", next(0, None, 0, true, None) == Next::Wait),
            ("a slow round is waited for", user(l, l, None) == Next::Wait),
            ("a stuck round is given up", user(l + 1, l + 1, None) == Next::End),
            ("a slow round that writes is waited for", user(m, l, None) == Next::Wait),
            ("nothing to write", user(0, 0, Some((0, false))) == Next::End),
            ("nothing written, but a volume was locked", user(l, l, Some((0, true))) == Next::Ask),
            ("a volume stays locked", user(l + 1, l + 1, Some((0, true))) == Next::End),
            ("a slow disk that writes", user(m, l, Some((1, false))) == Next::Ask),
            ("a disk that writes for ever", user(m + 1, 0, Some((usize::MAX, false))) == Next::End),
            ("a round that writes for ever", user(m + 1, 0, None) == Next::End),
            ("written pages that mappings hold", user(l + 1, l + 1, Some((usize::MAX, false))) == Next::End),
            ("little progress is none", !progress(7, 7 + ENOUGH - 1) && progress(7, 7 + ENOUGH)),
            ("the kernel waits for a disk that writes", next(m, Some(k), 0, false, None) == Next::Wait),
            ("the kernel does not wait as long as a program", next(k + 1, Some(k + 1), 0, false, None) == Next::End && user(k + 1, 0, None) == Next::Wait),
        ].iter().filter(|c| !c.1).map(|c| c.0).collect()
    }

    /// Called by one judge at a time (`PICKING`). True: a round runs or was just asked for, do not end anything yet.
    /// `kernel`: see `for_kernel`.
    pub(super) fn first(kernel: bool) -> bool {
        if !useful() { return false; }
        let now = unsafe { crate::arch_monotonic_ns() };
        let fresh = now.saturating_sub(LAST_NS.swap(now, Ordering::Relaxed)) > GAP_NS;
        let at = mm::pagecache::made_usable();
        if fresh { BEGAN_NS.store(now, Ordering::Relaxed); }
        let kernel = kernel.then(|| {
            if now.saturating_sub(KERNEL_LAST_NS.swap(now, Ordering::Relaxed)) > GAP_NS { KERNEL_BEGAN_NS.store(now, Ordering::Relaxed); }
            now.saturating_sub(KERNEL_BEGAN_NS.load(Ordering::Relaxed))
        });
        if fresh || progress(START_AT.load(Ordering::Relaxed), at) {
            if !fresh { PROGRESSES.fetch_add(1, Ordering::Relaxed); }
            START_NS.store(now, Ordering::Relaxed);
            START_AT.store(at, Ordering::Relaxed);
        }
        let want = WANT.load(Ordering::Acquire);
        let runs = (0..FLUSHERS).any(|i| HERE[i].load(Ordering::Acquire) && DONE[i].load(Ordering::Acquire) < want);
        let last = (!runs).then(|| (WROTE.load(Ordering::Acquire), LEFT_OUT.load(Ordering::Acquire)));
        let since = |t: &AtomicU64| now.saturating_sub(t.load(Ordering::Relaxed));
        match next(since(&BEGAN_NS), kernel, since(&START_NS), fresh, last) {
            Next::Wait => {}
            Next::Ask => ask(want),
            Next::End => return false,
        }
        true
    }

    /// Ask for the round after `want`, the last one, which is finished.
    fn ask(want: u64) {
        WROTE.store(0, Ordering::Release);
        LEFT_OUT.store(false, Ordering::Release);
        WANT.store(want + 1, Ordering::Release);
        for (i, k) in KICK.iter().enumerate() { if HERE[i].load(Ordering::Acquire) { k.complete(); } }
    }

    /// A cgroup waits this long for a page of its own to be written while the disk is busy with those of others.
    /// Below the 5 s of a write without memory, as `LIMIT_NS`.
    const GROUP_NS: u64 = 4_000_000_000;
    /// A page of it may just be on its way to the disk without the round's help.
    const SETTLE_NS: u64 = 100_000_000;

    /// What one cgroup at its limit waits for. The machine's own shortage (`START_NS`, `LAST_NS`) is another matter: several
    /// cgroups may be at their limits for any length of time while memory is free.
    struct Group {
        /// Last call; the start of the wait, or the last time a page of the cgroup was written; the last time any page was.
        last: AtomicU64, start: AtomicU64, disk: AtomicU64,
        /// `memcg::written` of the cgroup and of the machine at that time, and the last round asked for at `start`.
        own: AtomicUsize, all: AtomicUsize, round: AtomicU64,
    }
    static GROUP: [Group; crate::cgroup::CG_MAX] = [const { Group {
        last: AtomicU64::new(0), start: AtomicU64::new(0), disk: AtomicU64::new(0),
        own: AtomicUsize::new(0), all: AtomicUsize::new(0), round: AtomicU64::new(0),
    } }; crate::cgroup::CG_MAX];

    /// [`first`] for the limit of cgroup `cg`: true as long as its pages are being written. A cgroup that writes more than its
    /// limit is slowed down to the speed of the disk, however long that takes. Called with `PICKING`, too.
    pub(super) fn group(cg: crate::cgroup::CgId, now: u64) -> bool {
        if !useful() { return false; }
        let g = &GROUP[cg as usize % crate::cgroup::CG_MAX];
        let (own, all) = (mm::memcg::written(cg), mm::memcg::written(0));
        let want = WANT.load(Ordering::Acquire);
        let fresh = now.saturating_sub(g.last.swap(now, Ordering::Relaxed)) > GAP_NS;
        if g.own.swap(own, Ordering::Relaxed) != own || fresh {
            g.start.store(now, Ordering::Relaxed);
            g.round.store(want, Ordering::Relaxed);
        }
        if g.all.swap(all, Ordering::Relaxed) != all || fresh { g.disk.store(now, Ordering::Relaxed); }
        if now.saturating_sub(g.start.load(Ordering::Relaxed)) > GROUP_NS || now.saturating_sub(g.disk.load(Ordering::Relaxed)) > LIMIT_NS { return false; }
        if (0..FLUSHERS).any(|i| HERE[i].load(Ordering::Acquire) && DONE[i].load(Ordering::Acquire) < want) { return true; }
        // As in `first`: pages of a tmpfs are never written, a round without a page says so.
        if want != g.round.load(Ordering::Relaxed) && WROTE.load(Ordering::Acquire) == 0
            && !LEFT_OUT.load(Ordering::Acquire) && now.saturating_sub(g.start.load(Ordering::Relaxed)) > SETTLE_NS { return false; }
        ask(want);
        true
    }
}

/// Do others wait for whoever asks for memory? Then the write-back has less time (`wb::KERNEL_NS`): for an allocation of the kernel's
/// own, and for a page of a program or of the page cache wanted in a system call that holds `locks` sleeping locks or sections that
/// must finish (the gates of FUSE and NFS files are held in one).
fn for_kernel(order: Option<usize>, locks: u32) -> bool { order.is_some() || locks != 0 }

/// [`for_kernel`] for the running task.
fn asked_for_kernel(order: Option<usize>) -> bool { for_kernel(order, crate::ksync::current_klocks_awaited()) }

/// Kernel tests: would the running task, short of memory for `ms` by now, have a process ended although the disk still writes?
/// The answer of [`step`] for a page of a program, without the shortage.
pub fn would_end_one(ms: u64) -> bool { wb::ends_while_writing(ms * 1_000_000, asked_for_kernel(None)) }

/// Self test (kernel tests, task context): the names of the wrong cases.
pub fn for_kernel_failures() -> alloc::vec::Vec<&'static str> {
    static LOCK: crate::ksync::KMutex<()> = crate::ksync::KMutex::new(());
    let now = || crate::ksync::current_klocks();
    let before = now();
    let lock = { let _g = LOCK.lock(); (now(), asked_for_kernel(None)) };
    let section = { let _s = crate::ksync::must_finish(); (now(), asked_for_kernel(None)) };
    [
        ("a program without a lock", !for_kernel(None, 0)),
        ("an allocation of the kernel", for_kernel(Some(0), 0)),
        ("a page wanted under a sleeping lock", lock == (before + 1, true)),
        ("a page wanted in a section that must finish", section == (before + 1, true)),
        ("nothing is left counted", now() == before),
    ].iter().filter(|c| !c.1).map(|c| c.0).collect()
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
    let kernel = asked_for_kernel(order); // before the section below, which counts as a lock too
    // The judge may park on a foreign address space: a group kill must not reap it with the flag set.
    crate::ksync::must_finish_begin();
    let r = if PICKING.swap(true, Ordering::Acquire) { true } else {
        // Unmapped memory may only be waiting for a TLB flush: nobody has to die for that. Nor for what can be written back.
        let r = if back() || victim_pending(me) || { mm::buddy::drain_parked(); back() } || (!frag && wb::first(kernel)) { true } else {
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

/// The last victim in a cgroup at its memory limit, and when it was chosen.
static CG_VICTIM: [AtomicU32; crate::cgroup::CG_MAX] = [const { AtomicU32::new(0) }; crate::cgroup::CG_MAX];
static CG_VICTIM_NS: [AtomicU64; crate::cgroup::CG_MAX] = [const { AtomicU64::new(0) }; crate::cgroup::CG_MAX];

/// The last look through the page cache that found nothing of the cgroup to take: when, and `memcg::written` then.
static CG_DRY_NS: [AtomicU64; crate::cgroup::CG_MAX] = [const { AtomicU64::new(0) }; crate::cgroup::CG_MAX];
static CG_DRY_AT: [AtomicUsize; crate::cgroup::CG_MAX] = [const { AtomicUsize::new(0) }; crate::cgroup::CG_MAX];

/// Take clean cache pages of `cg` out. Its waiting tasks ask every millisecond: after a look in vain the next one comes when a page
/// of it was written, or 50 ms later.
fn memcg_reclaim(cg: crate::cgroup::CgId, now: u64) -> bool {
    const AGAIN_NS: u64 = 50_000_000;
    let i = cg as usize % crate::cgroup::CG_MAX;
    let written = mm::memcg::written(cg);
    if written == CG_DRY_AT[i].load(Ordering::Relaxed) && now.saturating_sub(CG_DRY_NS[i].load(Ordering::Relaxed)) < AGAIN_NS { return false; }
    let over = mm::memcg::used(cg).saturating_sub(mm::memcg::max(cg));
    if mm::pagecache::reclaim_cgroup(cg, over.clamp(32, 4096), usize::MAX) != 0 {
        CG_DRY_NS[i].store(0, Ordering::Relaxed);
        mm::memcg::cache_gives(cg);
        return true;
    }
    CG_DRY_AT[i].store(written, Ordering::Relaxed);
    CG_DRY_NS[i].store(now, Ordering::Relaxed);
    false
}

/// The limit of cgroup `cg` refused the running task a page: end a process of that cgroup, or wait for the one chosen before.
/// Returns true when the access should be retried, false when nothing in it can be killed.
/// `need`: the pages the access needs at once.
pub fn on_memcg_oom(cg: crate::cgroup::CgId, need: usize) -> bool {
    let r = memcg_step(cg, need);
    if r { crate::yield_now("memcg: waiting for the victim"); }
    r
}

/// Did the limit of a cgroup refuse the running task its last page? Then one step towards room in it (what [`memcg_step`] says),
/// for a system call that waits and tries again.
pub fn refused_by_limit() -> Option<bool> { take_refusal().map(|(cg, need)| memcg_step(cg, need)) }

/// Which cgroup's limit refused the running task memory, and how many pages; asked once. Nothing is done about it.
pub fn take_refusal() -> Option<(crate::cgroup::CgId, usize)> {
    if !mm::memcg::on() { return None; }
    let v = crate::with_current_slot(|s| s.mem_refused.swap(0, Ordering::Relaxed)).unwrap_or(0);
    (v != 0).then_some((v as crate::cgroup::CgId, (v >> 16) as usize))
}

/// Charge `pages` pages of kernel memory to the running task's cgroup. At a limit the caller waits up to 5 s until page cache was
/// given back or a process there has ended. None: there is no room, or the caller may not wait.
pub fn kernel_charge(kind: usize, pages: usize) -> Option<mm::memcg::Owned> {
    let mut end = 0;
    loop {
        // Each time: the task may be moved while it waits, and the old cgroup removed.
        let node = match mm::memcg::Owned::new(mm::memcg::current(), kind, pages) { Ok(o) => return Some(o), Err(n) => n };
        mm::memcg::count(node, mm::memcg::EV_MAX);
        let now = crate::monotonic_ns();
        if end == 0 { end = now + 5_000_000_000; }
        if now > end || !crate::irqctx::can_sleep() || crate::signal::fatal_signal_pending() || !memcg_step(node, pages) { return None; }
        crate::kthread::msleep(1);
    }
}

/// The process ended last for the limit of `cg`, once its address space is gone; else 0.
pub fn memcg_victim_gone(cg: crate::cgroup::CgId) -> u32 {
    let v = CG_VICTIM[cg as usize % crate::cgroup::CG_MAX].load(Ordering::Relaxed);
    if v != 0 && crate::proc_mem_of(v as Pid).is_none() { v } else { 0 }
}

/// One step towards `cg` having room for `need` pages: true when it has, or when its page cache gave pages back, is being written back,
/// or when a victim is on its way out or was just chosen.
pub fn memcg_step(cg: crate::cgroup::CgId, need: usize) -> bool {
    let i = cg as usize % crate::cgroup::CG_MAX;
    // A task on its way out may pass the limit (`memcg::Hooks::dying`), so a victim that waits here itself does not wait long.
    if !mm::memcg::full(cg, need) || crate::signal::fatal_signal_pending() { return true; }
    let now = unsafe { crate::arch_monotonic_ns() };
    let v = CG_VICTIM[i].load(Ordering::Relaxed);
    if v != 0 {
        let age = now.saturating_sub(CG_VICTIM_NS[i].load(Ordering::Relaxed));
        // Its pages come back a little after its address space is gone.
        if age < if crate::proc_mem_of(v as Pid).is_some() { GRACE_NS } else { SETTLE_NS } { return true; }
    }
    // First, as in `step`: a group kill between the two would leave the flag set for good.
    crate::ksync::must_finish_begin();
    if PICKING.swap(true, Ordering::Acquire) { crate::ksync::must_finish_end(); return true; }
    // Nobody has to end for what can be read again, nor for what can be written back first.
    // Shared memory is never written back.
    if mm::memcg::has_cache(cg) && memcg_reclaim(cg, now) || mm::memcg::stat(cg)[mm::memcg::FILE] != 0 && wb::group(cg, now) {
        PICKING.store(false, Ordering::Release);
        crate::ksync::must_finish_end();
        return true;
    }
    mm::memcg::count(cg, mm::memcg::EV_OOM);
    let r = match pick_in(Some(cg)) {
        Some(v) => {
            log_kill(b"Memory cgroup out of memory", &v);
            CG_VICTIM[i].store(v.pid as u32, Ordering::Relaxed);
            CG_VICTIM_NS[i].store(now, Ordering::Relaxed);
            let own = crate::cgroup::cg_of(v.pid as u32);
            let mut n = 0u32;
            if let Some(g) = crate::cgroup::oom_group_of(own, cg) {
                let (mut ids, mut after) = ([0u32; 64], 0);
                loop {
                    let k = crate::cgroup::next_tgids_below(g, after, &mut ids);
                    if k == 0 { break; }
                    for &t in &ids[..k] {
                        if t == v.pid as u32 || adj_of(t as Pid) <= -1000 { continue; }
                        crate::deliver_signal_process(t as Pid, 9, crate::task::SigInfo::KERNEL);
                        n += 1;
                    }
                    after = ids[k - 1];
                }
            }
            crate::deliver_signal_process(v.pid, 9, crate::task::SigInfo::KERNEL);
            for _ in 0..=n { mm::memcg::count(own, mm::memcg::EV_OOM_KILL); }
            true
        }
        None => false,
    };
    PICKING.store(false, Ordering::Release);
    crate::ksync::must_finish_end();
    r
}

fn adj_of(pid: Pid) -> i32 { crate::RUN_QUEUE.lock().find_pid(pid).map_or(0, |t| t.oom_score_adj) }

/// `kalloc.kill=1`: see [`kill_current_for_kalloc`].
static KALLOC_KILL: AtomicBool = AtomicBool::new(false);
static KALLOC_KILLS: AtomicUsize = AtomicUsize::new(0);
pub fn set_kalloc_kill(on: bool) { KALLOC_KILL.store(on, Ordering::Relaxed); }
pub fn kalloc_kill_on() -> bool { KALLOC_KILL.load(Ordering::Relaxed) }
/// Processes ended because a kernel allocation that has no error path failed (since boot).
pub fn kalloc_kills() -> usize { KALLOC_KILLS.load(Ordering::Relaxed) }

/// The current process, if it may be ended right here (see [`kill_current_for_kalloc`]).
pub fn endable() -> Option<Pid> {
    // First the test that takes no lock: with it passed, `RUN_QUEUE` is not held here.
    if !crate::irqctx::can_sleep() || crate::kalloc_wait_forbidden_reason().is_some() || crate::ksync::current_klocks() != 0 { return None; }
    let pid = crate::current_pid();
    let rq = crate::RUN_QUEUE.lock();
    rq.find_pid(pid).filter(|t| !t.kthread && t.tgid > 1 && !t.group_killed && t.state != crate::task::TaskState::Zombie).map(|t| t.tgid)
}

/// Last resort for a failed allocation whose caller cannot take an error (called by the panic handler, before it does
/// anything else): end the current process instead of the machine. Returns when that is not safe, and the panic goes on.
///
/// The frames of the system call are abandoned, not unwound: what they own is never freed and what they were changing stays
/// half changed. So it is done only for a user process that holds no lock of any kind (a spin lock, an address space's busy flag,
/// a sleeping lock: `current_klocks`), never for pid 1, a kernel thread or a task already on its way out.
/// Off by default: a leaked reference can keep a file or a mount busy until the next boot.
#[cold]
pub fn kill_current_for_kalloc() {
    if !kalloc_kill_on() { return; }
    let Some(tgid) = endable() else { return };
    let mut name = [0u8; 32];
    let nl = crate::exe_basename(tgid, &mut name).unwrap_or(0).min(name.len());
    KALLOC_KILLS.fetch_add(1, Ordering::Relaxed);
    put(b"kalloc: an allocation without an error path failed: killed process "); putn(tgid as u64);
    put(b" ("); put(&name[..nl]); put(b"); what its system call held is lost\n");
    crate::exit_group_signal(9)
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
