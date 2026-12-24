//! cgroup v2 core (design-cgroup lane CG1): the hierarchy, task membership,
//! migration rules and the pids/cpu counters. The cgroupfs that exposes it
//! (lane CG2) is a thin layer over this API.
//!
//! The cpu controller's limits are in `cgcpu.rs`, its weights in `cgweight.rs`.
//!
//! Hot state is atomic arrays in the `ns.rs` style, usable under RUN_QUEUE.
//! Cold state (names, owners) sits behind one `Mutex<CgTree>` that is only
//! taken from VFS-side operations (create/remove/lookup/path). Lock order:
//! CgTree, then RUN_QUEUE; nothing takes CgTree while holding RUN_QUEUE.
//!
//! Membership: every `Task` has `cgroup: CgId` (inherited at clone). The
//! charge happens in `RunQueue::enqueue` (`charge`) and is dropped in
//! `RunQueue::remove` (`uncharge`), so a zombie counts until it is reaped,
//! like Linux. `NR_TASKS` is hierarchical, `DIRECT` counts the tasks that
//! sit in the node itself (no-internal-process rule).
//!
//! Only the domain cgroup type exists; threads of a tgid always share a
//! cgroup (a move updates every thread).

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering::*};
use spin::Mutex;

pub type CgId = u16;
pub const CG_MAX: usize = 1024;
/// Hard cap on nesting depth (root = 0).
pub const MAX_DEPTH: u8 = 32;
pub const UNLIMITED: u32 = u32::MAX;

/// Controller bits, in the order they are listed.
pub const C_CPU: u8 = 1;
pub const C_IO: u8 = 2;
pub const C_MEMORY: u8 = 4;
pub const C_PIDS: u8 = 8;
pub const C_ALL: u8 = C_CPU | C_IO | C_MEMORY | C_PIDS;
pub const CTRL_NAMES: [&str; 4] = ["cpu", "io", "memory", "pids"];

const E_NOENT: isize = -2;
const E_SRCH: isize = -3;
const E_AGAIN: isize = -11;
const E_NOMEM: isize = -12;
const E_BUSY: isize = -16;
const E_EXIST: isize = -17;
const E_NODEV: isize = -19;
const E_INVAL: isize = -22;
const E_NOSPC: isize = -28;

const Z16: AtomicU16 = AtomicU16::new(0);
const Z32: AtomicU32 = AtomicU32::new(0);
const Z64: AtomicU64 = AtomicU64::new(0);
const Z8: AtomicU8 = AtomicU8::new(0);
const UNL32: AtomicU32 = AtomicU32::new(UNLIMITED);

/// 0 free, 1 alive, 2 being created or removed.
static ALIVE: [AtomicU8; CG_MAX] = [Z8; CG_MAX];
static PARENT: [AtomicU16; CG_MAX] = [Z16; CG_MAX];
static DEPTH: [AtomicU8; CG_MAX] = [Z8; CG_MAX];
/// Bumped on every create; lets a handle detect a deleted-and-reused node.
static GEN: [AtomicU32; CG_MAX] = [Z32; CG_MAX];
/// Threads in the node and all descendants (zombies included until reap).
static NR_TASKS: [AtomicU32; CG_MAX] = [Z32; CG_MAX];
/// Calls that work on slot `i` right now (see [`Held`]): it is not given to a new cgroup meanwhile.
static USERS: [AtomicU32; CG_MAX] = [Z32; CG_MAX];
/// cgroup.freeze requested on this cgroup itself (hierarchical: see `freeze_effective`).
static FREEZE_REQ: [AtomicU8; CG_MAX] = [Z8; CG_MAX];
/// Threads in the node itself.
static DIRECT: [AtomicU32; CG_MAX] = [Z32; CG_MAX];
/// Live direct children.
static NR_CHILDREN: [AtomicU16; CG_MAX] = [Z16; CG_MAX];
/// Live descendants (hierarchical).
static NR_DESC: [AtomicU32; CG_MAX] = [Z32; CG_MAX];
/// cgroup namespaces whose root is this node (they pin it against rmdir).
static NS_PINS: [AtomicU32; CG_MAX] = [Z32; CG_MAX];
/// subtree_control: controllers enabled for the children.
static SUBTREE: [AtomicU8; CG_MAX] = [Z8; CG_MAX];
static PIDS_MAX: [AtomicU32; CG_MAX] = [UNL32; CG_MAX];
static PIDS_PEAK: [AtomicU32; CG_MAX] = [Z32; CG_MAX];
static PIDS_EV_MAX: [AtomicU32; CG_MAX] = [Z32; CG_MAX];
static MAX_DEPTH_LIM: [AtomicU32; CG_MAX] = [UNL32; CG_MAX];
static MAX_DESC_LIM: [AtomicU32; CG_MAX] = [UNL32; CG_MAX];
/// Number of the last `cgroup.kill` of the node (0: never), counted by `KILLS` over all nodes. Written under RUN_QUEUE.
static KILLED_AT: [AtomicU64; CG_MAX] = [Z64; CG_MAX];
static KILLS: AtomicU64 = AtomicU64::new(0);
/// CPU time (ns) of exited tasks, of tasks that moved away and of removed children, charged to the node. The time of
/// the members is added when `cpu.stat` is read (`cpu_usage_ns`), so the scheduler's hot path has nothing to count.
static DEAD_USER_NS: [AtomicU64; CG_MAX] = [Z64; CG_MAX];
static DEAD_SYS_NS: [AtomicU64; CG_MAX] = [Z64; CG_MAX];
/// The user and system time `cpu_usage_ns` reported last: neither may run backwards. Written under RUN_QUEUE.
static STAT_USER_NS: [AtomicU64; CG_MAX] = [Z64; CG_MAX];
static STAT_SYS_NS: [AtomicU64; CG_MAX] = [Z64; CG_MAX];

/// `memory.oom.group`: the OOM killer ends all processes of the cgroup together.
static OOM_GROUP: [AtomicU8; CG_MAX] = [Z8; CG_MAX];
pub fn set_oom_group(cg: CgId, on: bool) { OOM_GROUP[cg as usize % CG_MAX].store(on as u8, Release) }

/// The highest cgroup from `cg` up to `top` that has `memory.oom.group` set.
pub fn oom_group_of(cg: CgId, top: CgId) -> Option<CgId> {
    let (mut a, mut found) = (cg, None);
    loop {
        if OOM_GROUP[a as usize % CG_MAX].load(Acquire) != 0 { found = Some(a); }
        if a == top || a == 0 { return found; }
        a = parent(a);
    }
}

struct CgTree {
    names: Vec<String>,
    owner: Vec<(u32, u32)>,
    creator: Vec<(u32, u32)>,
}

static TREE: Mutex<CgTree> = Mutex::new(CgTree { names: Vec::new(), owner: Vec::new(), creator: Vec::new() });

/// Initialise node 0 (idempotent; also called lazily by every VFS-side entry).
fn init_tree(t: &mut CgTree) {
    if t.names.is_empty() {
        t.names.resize(CG_MAX, String::new());
        t.owner.resize(CG_MAX, (0, 0));
        t.creator.resize(CG_MAX, (0, 0));
        ALIVE[0].store(1, Release);
        GEN[0].store(1, Release);
    }
}

/// Node 0 is alive from boot, before anything calls `init_tree`.
#[inline]
/// Record the `cgroup.freeze` request of `cg`.
pub fn set_freeze_req(cg: CgId, on: bool) { FREEZE_REQ[cg as usize % CG_MAX].store(on as u8, Release) }

/// True when `cg` or any ancestor has `cgroup.freeze` set (Linux: a cgroup is
/// frozen if it or an ancestor is). Tasks joining such a cgroup are frozen.
pub fn freeze_effective(mut cg: CgId) -> bool {
    loop {
        if FREEZE_REQ[cg as usize % CG_MAX].load(Acquire) != 0 { return true; }
        if cg == 0 { return false; }
        cg = parent(cg);
    }
}

pub fn alive(cg: CgId) -> bool {
    cg == 0 || ((cg as usize) < CG_MAX && ALIVE[cg as usize].load(Acquire) == 1)
}

/// One cgroup for good: its slot is given to others after it is removed, this is not (Linux: the kernfs node id). What an open
/// file or directory keeps.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CgKey { cg: CgId, gen: u32 }

impl CgKey {
    /// The cgroup that is in slot `cg` now.
    pub fn of(cg: CgId) -> CgKey { CgKey { cg, gen: generation(cg) } }
    pub fn new(cg: CgId, gen: u32) -> CgKey { CgKey { cg, gen } }
    pub fn gen(self) -> u32 { self.gen }
    pub fn slot(self) -> CgId { self.cg }
    /// Not removed yet.
    pub fn alive(self) -> bool { alive(self.cg) && generation(self.cg) == self.gen }
    /// To work on it. None: it was removed (ENODEV).
    pub fn hold(self) -> Option<Held> {
        // Before the count: a thread reaped in between would keep the slot for ever.
        crate::ksync::must_finish_begin();
        USERS[self.cg as usize % CG_MAX].fetch_add(1, SeqCst);
        let h = Held(self.cg);
        // `create` marks the slot first and looks at USERS then: either it sees this user or this sees the mark.
        core::sync::atomic::fence(SeqCst);
        if self.alive() { Some(h) } else { None }
    }
}

/// While it lives its slot belongs to this cgroup, removed or not.
pub struct Held(CgId);
impl Held { pub fn id(&self) -> CgId { self.0 } }
impl Drop for Held {
    fn drop(&mut self) {
        USERS[self.0 as usize % CG_MAX].fetch_sub(1, SeqCst);
        crate::ksync::must_finish_end();
    }
}

/// Alive, or just being made or removed.
pub(crate) fn used(cg: CgId) -> bool { cg == 0 || ALIVE[cg as usize % CG_MAX].load(Acquire) != 0 }
pub fn generation(cg: CgId) -> u32 { if cg == 0 { 1 } else { GEN[cg as usize % CG_MAX].load(Acquire) } }
pub fn parent(cg: CgId) -> CgId { PARENT[cg as usize % CG_MAX].load(Acquire) }
pub fn depth(cg: CgId) -> u8 { DEPTH[cg as usize % CG_MAX].load(Acquire) }
/// Threads in the subtree of `cg` (zombies included).
pub fn subtree_tasks(cg: CgId) -> u32 { NR_TASKS[cg as usize % CG_MAX].load(Acquire) }
/// Threads directly in `cg`.
pub fn direct_tasks(cg: CgId) -> u32 { DIRECT[cg as usize % CG_MAX].load(Acquire) }
pub fn populated(cg: CgId) -> bool { subtree_tasks(cg) != 0 }
pub fn nr_children(cg: CgId) -> u32 { NR_CHILDREN[cg as usize % CG_MAX].load(Acquire) as u32 }
/// Live descendants (`cgroup.stat nr_descendants`).
pub fn nr_descendants(cg: CgId) -> u32 { NR_DESC[cg as usize % CG_MAX].load(Acquire) }
/// Removed descendants whose kernel memory (`memcg::Owned`: a pipe or socket still open elsewhere) is not all freed: until then
/// their numbers are taken. As on Linux `cgroup.stat` shows them; here they also count for `cgroup.max.descendants`, for there are
/// only [`CG_MAX`] numbers for the whole machine.
pub fn nr_dying(cg: CgId) -> u32 {
    if !mm::memcg::on() { return 0; }
    (1..CG_MAX as CgId).filter(|&i| ALIVE[i as usize].load(Acquire) == 0 && !mm::memcg::node_idle(i) && i != cg && in_subtree(i, cg)).count() as u32
}
/// `cgroup.subtree_control` bits of `cg`.
pub fn subtree_control(cg: CgId) -> u8 { SUBTREE[cg as usize % CG_MAX].load(Acquire) }
/// `cgroup.controllers` bits of `cg`: the parent's subtree_control (every
/// supported controller at the root).
pub fn controllers(cg: CgId) -> u8 { if cg == 0 { C_ALL } else { subtree_control(parent(cg)) } }

/// Is `x` equal to or below `anc`?
pub fn in_subtree(mut x: CgId, anc: CgId) -> bool {
    let da = depth(anc);
    while depth(x) > da { x = parent(x); }
    x == anc
}

/// Deepest common ancestor of `a` and `b` (possibly one of them).
pub fn common_ancestor(mut a: CgId, mut b: CgId) -> CgId {
    while depth(a) > depth(b) { a = parent(a); }
    while depth(b) > depth(a) { b = parent(b); }
    while a != b { a = parent(a); b = parent(b); }
    a
}

// ── hierarchy ────────────────────────────────────────────────────────────────

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 255 && n != "." && n != ".." && !n.contains('/') && !n.contains('\0')
}

/// Child of `parent` called `name`.
pub fn lookup_child(parent_cg: CgId, name: &str) -> Option<CgId> {
    let mut t = TREE.lock();
    init_tree(&mut t);
    (1..CG_MAX).find(|&i| ALIVE[i].load(Acquire) == 1 && PARENT[i].load(Acquire) == parent_cg && t.names[i] == name)
        .map(|i| i as CgId)
}

/// Live children of `cg`, in creation-slot order.
pub fn children(cg: CgId) -> Vec<CgId> {
    let mut t = TREE.lock();
    init_tree(&mut t);
    (1..CG_MAX).filter(|&i| ALIVE[i].load(Acquire) == 1 && PARENT[i].load(Acquire) == cg).map(|i| i as CgId).collect()
}

pub fn name(cg: CgId) -> String {
    let mut t = TREE.lock();
    init_tree(&mut t);
    t.names[cg as usize % CG_MAX].clone()
}

/// Directory owner (host fsuid/fsgid of the creator).
pub fn dir_owner(cg: CgId) -> (u32, u32) {
    let mut t = TREE.lock();
    init_tree(&mut t);
    t.owner[cg as usize % CG_MAX]
}

/// Who made the directory: the owner of its limits, which a chown of the directory doesn't hand over.
pub fn dir_creator(cg: CgId) -> (u32, u32) {
    let mut t = TREE.lock();
    init_tree(&mut t);
    t.creator[cg as usize % CG_MAX]
}

/// chown of a cgroup directory (cgroupfs; the DAC check is the caller's).
pub fn set_dir_owner(cg: CgId, uid: u32, gid: u32) {
    let mut t = TREE.lock();
    init_tree(&mut t);
    if alive(cg) { t.owner[cg as usize % CG_MAX] = (uid, gid); }
}

/// mkdir: a new child of `parent_cg`. Errors: ENOENT parent gone, EEXIST,
/// EINVAL bad name, EAGAIN depth/descendant limit, ENOSPC table full, ENOMEM.
/// `forget`: drop what others keep about the number, before the cgroup can be found.
pub fn create(parent_cg: CgId, name: &str, uid: u32, gid: u32, forget: fn(CgId)) -> Result<CgId, isize> {
    if !valid_name(name) { return Err(E_INVAL); }
    // Copied before the spin lock: memory may be short.
    let mut own = String::new();
    if own.try_reserve_exact(name.len()).is_err() { return Err(E_NOMEM); }
    own.push_str(name);
    let mut t = TREE.lock();
    init_tree(&mut t);
    if !alive(parent_cg) { return Err(E_NOENT); }
    if (1..CG_MAX).any(|i| ALIVE[i].load(Acquire) == 1 && PARENT[i].load(Acquire) == parent_cg && t.names[i] == name) {
        return Err(E_EXIST);
    }
    let nd = depth(parent_cg) + 1;
    if nd > MAX_DEPTH { return Err(E_AGAIN); }
    // cgroup.max.depth / max.descendants of every ancestor (and the parent).
    let mut a = parent_cg;
    loop {
        if nd - depth(a) > MAX_DEPTH_LIM[a as usize].load(Acquire).min(255) as u8 { return Err(E_AGAIN); }
        let most = MAX_DESC_LIM[a as usize].load(Acquire);
        if most != UNLIMITED && NR_DESC[a as usize].load(Acquire).saturating_add(nr_dying(a)) >= most { return Err(E_AGAIN); }
        if a == 0 { break; }
        a = parent(a);
    }
    for i in 1..CG_MAX {
        if mm::memcg::node_idle(i as CgId) && ALIVE[i].compare_exchange(0, 2, SeqCst, Relaxed).is_ok() {
            core::sync::atomic::fence(SeqCst);
            if USERS[i].load(SeqCst) != 0 { ALIVE[i].store(0, Release); continue; }
            PARENT[i].store(parent_cg, Release);
            DEPTH[i].store(nd, Release);
            NR_TASKS[i].store(0, Release);
            DIRECT[i].store(0, Release);
            NR_CHILDREN[i].store(0, Release);
            NR_DESC[i].store(0, Release);
            NS_PINS[i].store(0, Release);
            SUBTREE[i].store(0, Release);
            FREEZE_REQ[i].store(0, Release);
            PIDS_MAX[i].store(UNLIMITED, Release);
            PIDS_PEAK[i].store(0, Release);
            PIDS_EV_MAX[i].store(0, Release);
            MAX_DEPTH_LIM[i].store(UNLIMITED, Release);
            MAX_DESC_LIM[i].store(UNLIMITED, Release);
            DEAD_USER_NS[i].store(0, Release);
            DEAD_SYS_NS[i].store(0, Release);
            STAT_USER_NS[i].store(0, Release);
            STAT_SYS_NS[i].store(0, Release);
            crate::cgcpu::reset(i as CgId);
            OOM_GROUP[i].store(0, Release);
            mm::memcg::node_new(i as CgId, parent_cg);
            GEN[i].fetch_add(1, AcqRel);
            t.names[i] = own;
            t.owner[i] = (uid, gid);
            t.creator[i] = (uid, gid);
            KILLED_AT[i].store(0, Release);
            NR_CHILDREN[parent_cg as usize].fetch_add(1, AcqRel);
            let mut a = parent_cg;
            loop {
                NR_DESC[a as usize].fetch_add(1, AcqRel);
                if a == 0 { break; }
                a = parent(a);
            }
            forget(i as CgId);
            ALIVE[i].store(1, Release);
            return Ok(i as CgId);
        }
    }
    Err(E_NOSPC)
}

/// rmdir. EBUSY while it has tasks (zombies included), children, or a
/// cgroup namespace rooted at it; EINVAL for the root; ENODEV when gone.
/// Its accumulated CPU time moves to the parent. `forget`: as for [`create`], before the number can be given to another.
pub fn remove(cg: CgId, forget: fn(CgId)) -> isize {
    if cg == 0 { return E_INVAL; }
    // Until the node is free again a kill waits: nobody else would finish the removal.
    crate::ksync::must_finish_begin();
    let r = remove_node(cg, forget);
    crate::ksync::must_finish_end();
    r
}

fn remove_node(cg: CgId, forget: fn(CgId)) -> isize {
    let mut t = TREE.lock();
    init_tree(&mut t);
    if !alive(cg) { return E_NODEV; }
    // RUN_QUEUE serialises against migrate/enqueue, which only ever grow
    // NR_TASKS of a node that is ALIVE under that lock.
    let rq = crate::RUN_QUEUE.lock();
    if NR_TASKS[cg as usize].load(Acquire) != 0 || NR_CHILDREN[cg as usize].load(Acquire) != 0
        || NS_PINS[cg as usize].load(Acquire) != 0 {
        return E_BUSY;
    }
    ALIVE[cg as usize].store(2, Release);
    drop(rq);
    // State 2 keeps the node and, as its child, the parent from going away or being reused meanwhile.
    drop(t);
    mm::memcg::node_gone(cg);
    let mut t = TREE.lock();
    let p = parent(cg);
    DEAD_USER_NS[p as usize].fetch_add(DEAD_USER_NS[cg as usize].load(Acquire), AcqRel);
    DEAD_SYS_NS[p as usize].fetch_add(DEAD_SYS_NS[cg as usize].load(Acquire), AcqRel);
    NR_CHILDREN[p as usize].fetch_sub(1, AcqRel);
    let mut a = p;
    loop {
        NR_DESC[a as usize].fetch_sub(1, AcqRel);
        if a == 0 { break; }
        a = parent(a);
    }
    crate::cgcpu::reset(cg);
    t.names[cg as usize].clear();
    forget(cg);
    ALIVE[cg as usize].store(0, Release);
    crate::bpfcg::cg_released(cg);
    0
}

/// Write to `cgroup.subtree_control`: enable `add`, disable `del` (controller
/// bit sets). ENOENT: an `add` bit is not in `cgroup.controllers`; EBUSY:
/// the no-internal-process rule (add on a non-root node with tasks) or a
/// child still uses a bit being removed.
pub fn set_subtree_control(cg: CgId, add: u8, del: u8) -> isize {
    if add & !C_ALL != 0 || del & !C_ALL != 0 || add & del != 0 { return E_INVAL; }
    let mut t = TREE.lock();
    init_tree(&mut t);
    if !alive(cg) { return E_NODEV; }
    if add & !controllers(cg) != 0 { return E_NOENT; }
    let rq = crate::RUN_QUEUE.lock();
    let cur = SUBTREE[cg as usize].load(Acquire);
    let new = (cur | add) & !del;
    if new == cur { return 0; }
    if add & !cur != 0 && cg != 0 && DIRECT[cg as usize].load(Acquire) != 0 { return E_BUSY; }
    if del & cur != 0 {
        for i in 1..CG_MAX {
            if ALIVE[i].load(Acquire) == 1 && PARENT[i].load(Acquire) == cg
                && SUBTREE[i].load(Acquire) & del != 0 { return E_BUSY; }
        }
    }
    SUBTREE[cg as usize].store(new, Release);
    drop(rq);
    // Without the controller a child has no limit; it gets the defaults back.
    if del & cur & C_CPU != 0 {
        for i in 1..CG_MAX {
            if ALIVE[i].load(Acquire) == 1 && PARENT[i].load(Acquire) == cg { crate::cgcpu::reset(i as CgId); }
        }
    }
    0
}

/// Path of `cg` relative to a reader whose cgroup namespace root is `root`:
/// `/a/b`, `/` for the root itself, `/../x` when `cg` lies outside `root`.
pub fn path_rel(cg: CgId, root: CgId) -> String {
    let mut t = TREE.lock();
    init_tree(&mut t);
    let common = common_ancestor(cg, root);
    let mut out = String::new();
    let mut r = root;
    while r != common { out.push_str("/.."); r = parent(r); }
    let mut chain: Vec<CgId> = Vec::new();
    let mut c = cg;
    while c != common { chain.push(c); c = parent(c); }
    for &c in chain.iter().rev() { out.push('/'); out.push_str(&t.names[c as usize]); }
    if out.is_empty() { out.push('/'); }
    out
}

/// Resolve an absolute-from-`root` path (`a/b`, leading `/` optional; no `..`).
pub fn resolve(root: CgId, path: &str) -> Option<CgId> {
    let mut cg = root;
    for comp in path.split('/').filter(|c| !c.is_empty()) {
        cg = lookup_child(cg, comp)?;
    }
    Some(cg)
}

// ── task membership ──────────────────────────────────────────────────────────

/// Charge one thread to `cg` and its ancestors (RunQueue::enqueue; atomics only).
pub fn charge(cg: CgId) {
    DIRECT[cg as usize].fetch_add(1, AcqRel);
    let mut a = cg;
    loop {
        let n = NR_TASKS[a as usize].fetch_add(1, AcqRel) + 1;
        PIDS_PEAK[a as usize].fetch_max(n, AcqRel);
        if a == 0 { break; }
        a = parent(a);
    }
}

/// Undo `charge` and fold the thread's CPU time into the node (RunQueue::remove).
pub fn uncharge(cg: CgId, user_ns: u64, sys_ns: u64) {
    DEAD_USER_NS[cg as usize].fetch_add(user_ns, AcqRel);
    DEAD_SYS_NS[cg as usize].fetch_add(sys_ns, AcqRel);
    DIRECT[cg as usize].fetch_sub(1, AcqRel);
    let mut a = cg;
    loop {
        NR_TASKS[a as usize].fetch_sub(1, AcqRel);
        if a == 0 { break; }
        a = parent(a);
    }
}

/// Fork admission for a new thread in `cg`: 0, or EAGAIN when some ancestor's
/// `pids.max` would be exceeded (that ancestor's `pids.events max` is bumped).
/// Asked early, before anything is allocated, and again by `join_parent` in the
/// hold that charges the child.
pub fn fork_check(cg: CgId) -> isize {
    let mut a = cg;
    loop {
        let max = PIDS_MAX[a as usize].load(Acquire);
        if max != UNLIMITED && NR_TASKS[a as usize].load(Acquire) >= max {
            PIDS_EV_MAX[a as usize].fetch_add(1, AcqRel);
            return E_AGAIN;
        }
        if a == 0 { return 0; }
        a = parent(a);
    }
}

/// Where a new task starts in place of its creator's cgroup (clone3's CLONE_INTO_CGROUP). cgroupfs has checked the creator's
/// rights on the way from `src` to `dst`.
#[derive(Clone, Copy)]
pub struct StartIn { pub src: CgId, pub dst: CgKey }

/// [`join_parent`]: the creator is not in `StartIn::src` any more. The rights have to be checked again.
pub const MOVED: isize = -516;

/// Put the new task `child` into the cgroup its creator `parent` is in now, or into `into`, under the hold that enqueues it: the
/// creator may have been moved since the child was prepared. 0, or EAGAIN over a `pids.max` ([`fork_check`], exact here). With
/// `into` also ENODEV (removed), EBUSY (it hands out controllers, so it takes no process) and [`MOVED`].
pub(crate) fn join_parent(rq: &crate::runqueue::RunQueue, parent: u32, child: &mut crate::task::Task, into: Option<StartIn>) -> isize {
    let Some(p) = rq.find_pid(parent) else { return 0 };
    child.cgroup = p.cgroup;
    child.cgroup_since = if killed(p) { p.cgroup_since } else { KILLS.load(Acquire) };
    if let Some(StartIn { src, dst }) = into {
        if p.cgroup != src { return MOVED; }
        // `remove` marks a cgroup under the same lock.
        if !dst.alive() { return E_NODEV; }
        let dst = dst.slot();
        if dst != 0 && SUBTREE[dst as usize].load(Acquire) != 0 { return E_BUSY; }
        // A `cgroup.kill` that is on its way to the creator reaches the child there too.
        if killed(p) { child.cgroup_since = DOOMED; }
        child.cgroup = dst;
    }
    fork_check(child.cgroup)
}

/// The new process `tgid` started in `into`: if that is frozen, so is the process, as one that is moved there.
pub(crate) fn freeze_started(tgid: u32, into: Option<StartIn>) {
    let Some(StartIn { dst, .. }) = into else { return };
    if !freeze_effective(dst.slot()) { return; }
    crate::freeze_group(tgid);
    // Thawed in between: that walk may have come before the freeze here.
    if !freeze_effective(dst.slot()) { crate::thaw_group(tgid); }
}

/// `cgroup_since` of a task that was moved with a `cgroup.kill` on its way to it.
const DOOMED: u64 = u64::MAX;

/// Whether a `cgroup.kill` reached the task: one of its cgroup, or of one above, after the task got there. Its SIGKILL may still be
/// on the way; a child it makes until then has to die as well (Linux `kill_seq`).
pub(crate) fn killed(t: &crate::task::Task) -> bool {
    if t.cgroup_since == DOOMED { return true; }
    let mut a = t.cgroup;
    loop {
        if KILLED_AT[a as usize % CG_MAX].load(Acquire) > t.cgroup_since { return true; }
        if a == 0 { return false; }
        a = parent(a);
    }
}

/// `cgroup.kill`: SIGKILL for every process of the subtree of `cg`, and for the children they make before it arrives. Process 1
/// takes no such signal. The caller keeps moves away meanwhile.
pub fn kill_subtree(cg: CgId) {
    {
        let mut rq = crate::RUN_QUEUE.lock();
        let n = KILLS.fetch_add(1, AcqRel) + 1;
        KILLED_AT[cg as usize % CG_MAX].store(n, Release);
        for i in rq.live_slots() {
            if let Some(t) = rq.get_mut(i) { if t.tgid == 1 || t.kthread { t.cgroup_since = n; } }
        }
    }
    let mut ids = [0u32; 128];
    let mut after = 1;
    loop {
        let n = next_tgids_below(cg, after, &mut ids);
        if n == 0 { break; }
        for &t in &ids[..n] {
            // The process that was listed, not one that got its number since.
            let ok = |rq: &crate::runqueue::RunQueue| {
                let hit = rq.thread_slots(t).any(|i| rq.get(i).is_some_and(|x| x.tgid == t && killed(x)));
                if hit { 0 } else { -3 }
            };
            let _ = crate::deliver_process_when(t, 9, crate::task::SigInfo::KERNEL, ok);
        }
        after = ids[n - 1];
    }
}

/// Resolve the cgroup a freshly built child will be charged to. A child whose
/// inherited node was removed meanwhile falls back to the root.
pub fn adopt(cg: CgId) -> CgId { if alive(cg) { cg } else { 0 } }

/// Cgroup of thread `pid` (0 when unknown).
pub fn cg_of(pid: u32) -> CgId {
    crate::RUN_QUEUE.lock().find_pid(pid).map(|t| t.cgroup).unwrap_or(0)
}
/// Cgroup of the calling thread.
pub fn current() -> CgId { cg_of(crate::current_pid()) }

/// Migrate every thread of `tgid` to `dst` (write to `cgroup.procs`).
/// `scope` is the writer's cgroup-namespace root: source and destination
/// must both lie inside it (ENOENT). Errors: ESRCH no such process, ENODEV
/// destination gone, EBUSY destination has subtree_control set (no internal
/// processes; the root is exempt), EAGAIN a pids.max on the way down. The
/// caller (cgroupfs) does the DAC checks, using `common_ancestor`.
pub fn migrate_tgid(tgid: u32, dst: CgId, scope: CgId) -> isize {
    let mut rq = crate::RUN_QUEUE.lock();
    let mut src: Option<CgId> = None;
    let mut n = 0u32;
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.tgid == tgid { src.get_or_insert(t.cgroup); if t.cgroup != dst { n += 1; } }
        }
    }
    let Some(src) = src else { return E_SRCH };
    if !alive(dst) { return E_NODEV; }
    if !in_subtree(src, scope) || !in_subtree(dst, scope) { return E_NOENT; }
    if dst != 0 && SUBTREE[dst as usize].load(Acquire) != 0 { return E_BUSY; }
    if n == 0 { return 0; }
    let common = common_ancestor(src, dst);
    let mut a = dst;
    while a != common {
        let max = PIDS_MAX[a as usize].load(Acquire);
        if max != UNLIMITED && NR_TASKS[a as usize].load(Acquire).saturating_add(n) > max { return E_AGAIN; }
        a = parent(a);
    }
    let (kills, now) = (KILLS.load(Acquire), crate::monotonic_ns());
    for i in rq.thread_slots(tgid) {
        let Some(t) = rq.get_mut(i) else { continue };
        if t.tgid != tgid || t.cgroup == dst { continue; }
        // The time used so far stays with the old cgroup (Linux: usage is not moved).
        let (c, s) = (crate::slot::cpu_ns_live(i, now, |c| crate::cpu_steal_ns(c)), t.sys_ns());
        let (u, s) = crate::slot::cg_time(i, c, s, true);
        DEAD_USER_NS[t.cgroup as usize].fetch_add(u, AcqRel);
        DEAD_SYS_NS[t.cgroup as usize].fetch_add(s, AcqRel);
        // Each thread leaves the node it is charged to.
        move_charge(t.cgroup, dst);
        // One that is dying stays so for its children, wherever it goes.
        t.cgroup_since = if killed(t) { DOOMED } else { kills };
        t.cgroup = dst;
        crate::slot::SCHED[i].m_cg.store(dst, Release);
        crate::cgcpu::wake(i, t);
    }
    0
}

/// One thread goes from `src` to `dst`.
fn move_charge(src: CgId, dst: CgId) {
    let common = common_ancestor(src, dst);
    DIRECT[src as usize].fetch_sub(1, AcqRel);
    DIRECT[dst as usize].fetch_add(1, AcqRel);
    let mut a = src;
    while a != common { NR_TASKS[a as usize].fetch_sub(1, AcqRel); a = parent(a); }
    let mut a = dst;
    while a != common {
        let v = NR_TASKS[a as usize].fetch_add(1, AcqRel) + 1;
        PIDS_PEAK[a as usize].fetch_max(v, AcqRel);
        a = parent(a);
    }
}

/// Thread-group ids that have a thread in the subtree of `cg` (cgroup.freeze). One RUN_QUEUE hold; ascending, deduplicated.
pub fn subtree_tgids(cg: CgId) -> Vec<u32> {
    let rq = crate::RUN_QUEUE.lock();
    let mut v: Vec<u32> = Vec::new();
    for i in rq.live_slots() {
        if let Some(t) = rq.get(i) { if in_subtree(t.cgroup, cg) { v.push(t.tgid); } }
    }
    v.sort_unstable();
    v.dedup();
    v
}
/// Tgids directly in `cg` (the content of its `cgroup.procs`).
/// The lowest ids above `after`, sorted, as many as `out` takes; 0 = no more. No memory is needed under the task table lock,
/// and a list that changes between calls still gives every process that stays in the cgroup once.
pub fn next_tgids(cg: CgId, after: u32, out: &mut [u32]) -> usize { next_tgids_if(|c| c == cg, after, out) }
/// [`next_tgids`] of `cg` and everything below it.
pub fn next_tgids_below(cg: CgId, after: u32, out: &mut [u32]) -> usize { next_tgids_if(|c| in_subtree(c, cg), after, out) }

fn next_tgids_if(member: impl Fn(CgId) -> bool, after: u32, out: &mut [u32]) -> usize {
    let (mut n, mut cut) = (0usize, u32::MAX);
    {
        let rq = crate::RUN_QUEUE.lock();
        for i in rq.live_slots() {
            let Some(t) = rq.get(i) else { continue };
            if !member(t.cgroup) || t.tgid <= after || t.tgid >= cut { continue; }
            if n > 0 && out[n - 1] == t.tgid { continue; } // threads of one process often follow each other
            if n == out.len() {
                n = sort_dedup(out);
                if n > out.len() / 2 { n = out.len() / 2; cut = out[n]; if t.tgid >= cut { continue; } }
            }
            out[n] = t.tgid;
            n += 1;
        }
    }
    sort_dedup(&mut out[..n])
}
/// Sort `v` and move its distinct values to the front; their number.
fn sort_dedup(v: &mut [u32]) -> usize {
    v.sort_unstable();
    let mut n = 0;
    for i in 0..v.len() { if n == 0 || v[n - 1] != v[i] { v[n] = v[i]; n += 1; } }
    n
}

// ── pids / cpu accessors for cgroupfs ────────────────────────────────────────

pub fn pids_max(cg: CgId) -> u32 { PIDS_MAX[cg as usize % CG_MAX].load(Acquire) }
pub fn set_pids_max(cg: CgId, v: u32) { PIDS_MAX[cg as usize % CG_MAX].store(v, Release) }
pub fn pids_peak(cg: CgId) -> u32 { PIDS_PEAK[cg as usize % CG_MAX].load(Acquire) }
pub fn pids_events_max(cg: CgId) -> u32 { PIDS_EV_MAX[cg as usize % CG_MAX].load(Acquire) }
pub fn max_depth(cg: CgId) -> u32 { MAX_DEPTH_LIM[cg as usize % CG_MAX].load(Acquire) }
pub fn set_max_depth(cg: CgId, v: u32) { MAX_DEPTH_LIM[cg as usize % CG_MAX].store(v, Release) }
pub fn max_descendants(cg: CgId) -> u32 { MAX_DESC_LIM[cg as usize % CG_MAX].load(Acquire) }
pub fn set_max_descendants(cg: CgId, v: u32) { MAX_DESC_LIM[cg as usize % CG_MAX].store(v, Release) }

/// `(user_ns, sys_ns)` used in the subtree of `cg` (`cpu.stat`): what tasks that are gone left behind plus the time
/// of the members, the running stretch included. For the root that is every task there is or was.
pub fn cpu_usage_ns(cg: CgId) -> (u64, u64) {
    let (mut total, mut sys) = (0u64, 0u64);
    let rq = crate::RUN_QUEUE.lock();
    for i in 0..CG_MAX {
        if alive(i as CgId) && in_subtree(i as CgId, cg) {
            let s = DEAD_SYS_NS[i].load(Acquire);
            total += DEAD_USER_NS[i].load(Acquire) + s;
            sys += s;
        }
    }
    let now = crate::monotonic_ns();
    for i in rq.live_slots() {
        let Some(t) = rq.get(i) else { continue };
        if !in_subtree(t.cgroup, cg) { continue; }
        let s = t.sys_ns();
        let c = crate::slot::cpu_ns_live(i, now, |c| crate::cpu_steal_ns(c));
        let (u, s) = crate::slot::cg_time(i, c, s, false);
        total += u + s;
        sys += s;
    }
    // The split lags behind the total (a system call in progress counts as user time until the task is switched out),
    // so keep both parts monotonic, as Linux's cputime_adjust does.
    let (pu, ps) = (STAT_USER_NS[cg as usize].load(Relaxed), STAT_SYS_NS[cg as usize].load(Relaxed));
    if total <= pu + ps { return (pu, ps); }
    let mut s = sys.max(ps).min(total);
    let mut u = total - s;
    if u < pu { u = pu; s = total - pu; }
    STAT_USER_NS[cg as usize].store(u, Relaxed);
    STAT_SYS_NS[cg as usize].store(s, Relaxed);
    (u, s)
}

// ── cgroup namespace pinning (used by ns.rs) ─────────────────────────────────

/// A cgroup namespace rooted at `cg` is created: pin the node against rmdir.
pub fn ns_pin(cg: CgId) { if cg != 0 { NS_PINS[cg as usize].fetch_add(1, AcqRel); } }
/// The namespace died.
pub fn ns_unpin(cg: CgId) { if cg != 0 { NS_PINS[cg as usize].fetch_sub(1, AcqRel); } }
