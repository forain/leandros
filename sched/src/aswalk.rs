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
//!    fork copied it (both hold the parent's `busy`, and a walk between two
//!    chunks of the copy restarts it), or the parent was itself such a child
//!    and has been treated: the copy is right.

use core::sync::atomic::{AtomicU64, Ordering::SeqCst};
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

/// Forks whose copy was complete, and those whose child is in the run queue (or was given up): see [`any`].
static COPIED: AtomicU64 = AtomicU64::new(0);
static ENQUEUED: AtomicU64 = AtomicU64::new(0);

/// Taken by a fork under the parent's `busy`, when the copy is complete; dropped when the child is enqueued. A kill of the
/// group waits for it (`must_finish_begin`): a fork reaped with the mark would leave [`COPIED`] ahead for ever.
pub struct ForkMark { gen: [u64; 2], walking: [bool; 2] }

impl ForkMark {
    #[inline]
    pub fn take() -> ForkMark {
        crate::ksync::must_finish_begin();
        COPIED.fetch_add(1, SeqCst);
        // `gen` first: a walk that begins between the two loads raises `active` before `gen`, so it is
        // seen either as walking now or as a newer generation later.
        let gen = [GATES[0].gen.load(SeqCst), GATES[1].gen.load(SeqCst)];
        let walking = [GATES[0].active.load(SeqCst) != 0, GATES[1].active.load(SeqCst) != 0];
        ForkMark { gen, walking }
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

impl Drop for ForkMark {
    fn drop(&mut self) {
        ENQUEUED.fetch_add(1, SeqCst);
        crate::ksync::must_finish_end();
    }
}

/// Does `f` hold for the address space of any process? Also for one that a fork is about to enqueue: while there is such
/// a fork, or one copied an address space during the walk, it is asked again. `None`: forks came without a break.
/// Same locking rules as [`for_each`].
pub fn any(mut f: impl FnMut(&mm::vmm::AddressSpace) -> bool) -> Option<bool> {
    for _ in 0..1000 {
        let done = ENQUEUED.load(SeqCst);
        let quiet = COPIED.load(SeqCst) == done;
        if quiet {
            if visit_all(&mut |a| f(a) as usize) != 0 { return Some(true); }
            if COPIED.load(SeqCst) == done { return Some(false); }
        }
        crate::yield_now("fork");
    }
    None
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
        rq.live_slots().filter_map(|i| rq.get(i)).find(|t| t.tgid == tgid && t.address_space.is_some()).map(|t| t.pid)
    };
    member.and_then(|p| crate::with_address_space_mut(p, |a| f(a))).unwrap_or(0)
}
