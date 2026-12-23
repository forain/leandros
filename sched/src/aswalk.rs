//! Walks over every address space (there is no reverse map from a page to its
//! mappings) and the forks they would miss.
//!
//! Write-back write-protects a page in every address space before it copies it
//! ([`crate::wrprotect_cache_all`]); truncate, hole punch and invalidation drop
//! pages from every address space ([`crate::zap_backing_all`],
//! [`crate::zap_cached_key_all`]). All of them find the address spaces through
//! the run queue. The child of a fork is not there between the copy of its
//! parent's address space and its enqueue: a walk in that window visits the
//! parent and misses the child, which then keeps a writable PTE of a page that
//! was marked clean (its next store is never written back), or a page the file
//! no longer has.
//!
//! So a fork looks whether a walk could have missed its child. While it still
//! holds the parent's address space it takes a [`ForkMark`]; in the run-queue
//! hold that enqueues the child it asks [`ForkMark::missed`], and if a walk ran
//! in between it first does to the whole child what the walk does to the pages
//! it names (write-protect every written page of a shared file mapping, drop
//! every page that can be faulted in again and every private copy past the end of
//! its file), then enqueues. A newer truncate can have moved an end meanwhile, so
//! the drop is repeated for it, a few times at most. The walker never
//! waits for a fork (write-back may be what the fork is waiting for) and need
//! not look twice.
//!
//! Why no child is missed. A walk raises `ACTIVE`, then `GEN`, then lists the
//! processes under RUN_QUEUE; it lowers `ACTIVE` when it has visited them all.
//!  * The child was enqueued before the walk listed the processes: it is listed.
//!  * Enqueued after, mark taken before the walk began: `GEN` was raised before
//!    the list was made, so the enqueuing hold, which comes later, sees it.
//!  * Enqueued after, mark taken during the walk: `ACTIVE` was not 0.
//!  * Mark taken after the walk ended: the walk visited the parent before the
//!    fork copied it (both hold the parent's `busy`; a walk between two chunks
//!    of the copy restarts it, or comes after a mark taken before the copy), or the parent was itself such a child
//!    and has been treated: the copy is right.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use crate::runqueue;
use crate::task::Pid;
use crate::RUN_QUEUE;

/// What a walk does to the address spaces.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Write-protects cached pages (write-back).
    Protect = 0,
    /// Drops pages (truncate, hole punch, invalidation).
    Zap = 1,
}

struct Gate { active: AtomicU64, gen: AtomicU64 }
static GATES: [Gate; 2] = [const { Gate { active: AtomicU64::new(0), gen: AtomicU64::new(0) } }; 2];

/// Forks whose child a walk could have missed, by [`Kind`] (diagnostics).
pub static FORKS_REDONE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Forks between the end of their copy and the enqueue of the child, by the parity of the [`EPOCH`] they began in.
static UNDER_WAY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static EPOCH: AtomicU64 = AtomicU64::new(0);
/// Forks whose copy was complete, ever: see [`any`].
static FORKS: AtomicU64 = AtomicU64::new(0);
/// The file [`maywrite`] asks about (its two names, see `AddressSpace::maps_maywrite`; both 0: nobody asks), and whether
/// a fork copied a mapping of it meanwhile.
static ASKED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static COPIED: AtomicBool = AtomicBool::new(false);

/// Taken by a fork under the parent's `busy`, when the copy is complete, or before it begins if other lockers do not restart it
/// (then the VMAs stay the same until its end); dropped as soon as the child is enqueued or given
/// up, before the parent waits for anything the child does. A thread killed in between finishes this first.
pub struct ForkMark { gen: [u64; 2], walking: [bool; 2], epoch: u64 }

impl ForkMark {
    #[inline]
    pub fn take(parent: &mm::vmm::AddressSpace) -> ForkMark {
        crate::ksync::must_finish_begin();
        let epoch = Self::begin(parent);
        // `gen` first: a walk that begins between the two loads raises `active` before `gen`, so it is
        // seen either as walking now or as a newer generation later.
        let gen = [GATES[0].gen.load(SeqCst), GATES[1].gen.load(SeqCst)];
        let walking = [GATES[0].active.load(SeqCst) != 0, GATES[1].active.load(SeqCst) != 0];
        ForkMark { gen, walking, epoch }
    }
    /// Count a fork that copied `a` (or into it) as under way, and tell [`maywrite`] if it asks for a mapping that is there.
    #[inline]
    fn begin(a: &mm::vmm::AddressSpace) -> u64 {
        let epoch = loop {
            let e = EPOCH.load(SeqCst);
            UNDER_WAY[e as usize & 1].fetch_add(1, SeqCst);
            if EPOCH.load(SeqCst) == e { break e; }
            UNDER_WAY[e as usize & 1].fetch_sub(1, SeqCst);
        };
        FORKS.fetch_add(1, SeqCst); // after UNDER_WAY: whoever has not counted this one yet sees it there
        let (key, vmo) = (ASKED[0].load(SeqCst), ASKED[1].load(SeqCst));
        if (key != 0 || vmo != 0) && a.maps_maywrite(key, vmo) { COPIED.store(true, SeqCst); }
        epoch
    }
    /// Run `f`, which may wait for a user's filesystem server, without letting [`maywrite`] wait for this fork: it finds
    /// `child` in [`PAUSED`] meanwhile. `f` leaves `child` alone. The other walks are not concerned: see `missed`.
    pub fn paused(&mut self, child: &Arc<mm::vmm::AddressSpace>, f: impl FnOnce()) {
        let listed = {
            let mut l = PAUSED.lock();
            l.try_reserve(1).is_ok() && { l.push(child.clone()); true }
        };
        // No memory for the list: then this fork is waited for, for as long as `maywrite` does that.
        if !listed { return f(); }
        UNDER_WAY[self.epoch as usize & 1].fetch_sub(1, SeqCst);
        f();
        // Counted again before the child leaves the list, so there is no moment without either.
        self.epoch = Self::begin(child);
        let mut l = PAUSED.lock();
        if let Some(i) = l.iter().position(|a| Arc::ptr_eq(a, child)) { l.swap_remove(i); }
    }
    /// Could a walk of `k` have missed the child? Ask with RUN_QUEUE held, in the hold that enqueues it.
    #[inline]
    pub fn missed(&self, k: Kind) -> bool {
        self.walking[k as usize] || GATES[k as usize].gen.load(SeqCst) != self.gen[k as usize]
    }
    /// The whole child is treated now, for every walk that has begun: [`missed`](Self::missed) is true again only after
    /// a newer one. Call before the treatment.
    pub fn renew(&mut self, k: Kind) {
        self.gen[k as usize] = GATES[k as usize].gen.load(SeqCst);
        self.walking[k as usize] = false;
    }
}

/// Does `f` hold for the address space of any process? Also for one that a fork is about to enqueue: while there is such
/// a fork, or one copied an address space during the walk, it is asked again. `None`: forks came without a break.
/// Same locking rules as [`for_each`].
pub fn any(mut f: impl FnMut(&mm::vmm::AddressSpace) -> bool) -> Option<bool> {
    for _ in 0..1000 {
        let n = FORKS.load(SeqCst); // first: a fork counted in it is in the list or still in UNDER_WAY
        if UNDER_WAY[0].load(SeqCst) == 0 && UNDER_WAY[1].load(SeqCst) == 0 {
            if visit_all(&mut |a| f(a) as usize) != 0 { return Some(true); }
            if FORKS.load(SeqCst) == n { return Some(false); }
        }
        crate::yield_now("fork");
    }
    None
}

impl Drop for ForkMark {
    fn drop(&mut self) {
        UNDER_WAY[self.epoch as usize & 1].fetch_sub(1, SeqCst);
        crate::ksync::must_finish_end();
    }
}

/// The children of forks that wait in [`ForkMark::paused`].
static PAUSED: crate::ksync::KMutex<Vec<Arc<mm::vmm::AddressSpace>>> = crate::ksync::KMutex::new(Vec::new());

/// How long [`maywrite`] waits for forks. They take microseconds; more only on a machine that is short of CPUs.
const FORK_WAIT_NS: u64 = 1_000_000_000;

/// Has any process a shared mapping of the file `key` / `vmo` that may be written (`AddressSpace::maps_maywrite`)? The
/// caller keeps new ones from being mapped, and is the only one that asks; same locking rules as [`for_each`].
///
/// Then only a fork can make one. One that began before the epoch changed is waited for: its child is in the list of the
/// walk. One that has to bring in a page for the child's number may take for ever, if the page's filesystem has a server
/// that does not answer; it is not waited for, its child is looked at in [`PAUSED`]. The wait ends after [`FORK_WAIT_NS`]
/// at the latest, and for a killed caller, with "yes": there may be one.
///
/// A later fork sees what is asked and tells when the parent has such a mapping. If the walk meets a parent after it
/// dropped its mapping, the fork that copied it came before that (both hold the parent's `busy`) and has told.
pub fn maywrite(key: u64, vmo: u64) -> bool {
    let end = crate::monotonic_ns().saturating_add(FORK_WAIT_NS);
    let gone = |i: usize| loop {
        if UNDER_WAY[i].load(SeqCst) == 0 { break true; }
        if crate::monotonic_ns() >= end || crate::signal::fatal_signal_pending() { break false; }
        crate::yield_now("fork");
    };
    // The forks of the epoch before this one, if the last caller gave up waiting for them: the next epoch counts in their place.
    if !gone(EPOCH.load(SeqCst) as usize + 1 & 1) { return true; }
    COPIED.store(false, SeqCst);
    ASKED[0].store(key, SeqCst);
    ASKED[1].store(vmo, SeqCst);
    let old = EPOCH.fetch_add(1, SeqCst) as usize & 1;
    if !gone(old) {
        ASKED[0].store(0, SeqCst);
        ASKED[1].store(0, SeqCst);
        return true;
    }
    let found = visit_all(&mut |a| a.maps_maywrite(key, vmo) as usize) != 0
        || PAUSED.lock().iter().any(|a| a.maps_maywrite(key, vmo));
    ASKED[0].store(0, SeqCst);
    ASKED[1].store(0, SeqCst);
    found || COPIED.load(SeqCst)
}

/// Run `f` on the address space of every process and return the sum of its results. Takes each one's `busy`:
/// call with no filesystem lock and no address-space lock held. Needs no memory (it uses a list of the
/// processes if there is some, else it looks up one at a time).
pub(crate) fn for_each(k: Kind, mut f: impl FnMut(&mut mm::vmm::AddressSpace) -> usize) -> usize {
    let g = &GATES[k as usize];
    // A caller killed here must not be reaped before it lowers `active`: every later fork would redo its child.
    crate::ksync::must_finish_begin();
    g.active.fetch_add(1, SeqCst);
    g.gen.fetch_add(1, SeqCst);
    let total = visit_all(&mut f);
    g.active.fetch_sub(1, SeqCst);
    crate::ksync::must_finish_end();
    total
}

fn visit_all(f: &mut impl FnMut(&mut mm::vmm::AddressSpace) -> usize) -> usize {
    let mut total = 0usize;
    let mut pids: alloc::vec::Vec<Pid> = alloc::vec::Vec::new();
    if !mm::failinj::wb_fail() && pids.try_reserve_exact(runqueue::MAX_TASKS).is_ok() {
        // At most MAX_TASKS slots, one entry each: the pushes never allocate.
        {
            let rq = RUN_QUEUE.lock();
            for i in rq.live_slots() {
                if let Some(t) = rq.get(i) {
                    if speaks_for_group(&rq, t) && pids.len() < pids.capacity() { pids.push(t.tgid); }
                }
            }
        }
        pids.sort_unstable();
        pids.dedup();
        for &p in &pids { total += visit(p, f); }
    } else {
        // Ascending. A process that appears behind the cursor meanwhile is a fork's child: see above.
        let mut from: Pid = 1;
        loop {
            let next = {
                let rq = RUN_QUEUE.lock();
                let mut best: Option<Pid> = None;
                for i in rq.live_slots() {
                    if let Some(t) = rq.get(i) {
                        if t.tgid >= from && best.map_or(true, |b| t.tgid < b) && speaks_for_group(&rq, t) { best = Some(t.tgid); }
                    }
                }
                best
            };
            let Some(p) = next else { break };
            total += visit(p, f);
            from = match p.checked_add(1) { Some(p) => p, None => break };
        }
    }
    total
}

/// One task per thread group is enough: the leader, or any thread of a group whose leader was reaped first
/// (a group kill run by another thread; the others may still be in user space). Kernel tasks have no space.
fn speaks_for_group(rq: &runqueue::RunQueue, t: &crate::task::Task) -> bool {
    t.address_space.is_some() && (t.pid == t.tgid || rq.find_pid_idx(t.tgid).is_none())
}

fn visit(tgid: Pid, f: &mut impl FnMut(&mut mm::vmm::AddressSpace) -> usize) -> usize {
    if let Some(n) = crate::with_address_space_mut(tgid, |a| f(a)) { return n; }
    // The leader went away since it was listed: a thread of the group may still run in the space.
    let member = {
        let rq = RUN_QUEUE.lock();
        rq.thread_slots(tgid).filter_map(|i| rq.get(i)).find(|t| t.tgid == tgid && t.address_space.is_some()).map(|t| t.pid)
    };
    member.and_then(|p| crate::with_address_space_mut(p, |a| f(a))).unwrap_or(0)
}
