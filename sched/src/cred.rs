//! Credential-based permission checks — Linux credentials(7), kill(2),
//! setpgid(2), setreuid(2), setpriority(2), setrlimit(2), sched_setscheduler(2).
//!
//! "CAP_KILL", "CAP_SYS_NICE", … are the caller's effective capabilities
//! ([`crate::caps`]): over the target's user namespace (`cap_over`), or in the
//! initial one (`host_cap`).
//!
//! Every check runs under one RUN_QUEUE hold together with the lookup of the
//! target, so the answer cannot go stale between "may I?" and "do it" for the
//! state this module itself changes.
//!
//! The kernel's own signal sources (tty job control, SIGCHLD, timers, VT
//! release/acquire) call `deliver_signal*`/`kill_pgrp` directly and are not
//! subject to these checks — exactly as in-kernel `send_sig` is not on Linux.

use crate::task::{self, Pid, Task, TaskState};
use crate::{runqueue, RUN_QUEUE, current_pid, deliver_process_when, deliver_thread_when, init_pid};

const EPERM: isize = -1;
const ESRCH: isize = -3;
const EACCES: isize = -13;
const EINVAL: isize = -22;

const SIGCONT: u32 = 18;

/// Snapshot of the identity a check needs from the calling thread.
#[derive(Clone, Copy)]
struct Caller { tgid: Pid, sid: Pid, uid: u32, euid: u32, gid: u32, pidns: crate::ns::NsId,
    /// Caller's user namespace and effective caps, for `cap_over` (the RUN_QUEUE is held, so
    /// `caps::ns_capable_in` cannot be called).
    cns: crate::ns::NsId, caps: u64 }

fn caller(rq: &runqueue::RunQueue) -> Option<Caller> { rq.find_pid(current_pid()).map(who) }

fn who(t: &Task) -> Caller {
    Caller {
        tgid: t.tgid, sid: t.sid,
        uid: t.uid, euid: t.euid, gid: t.gid, pidns: t.pidns.id(),
        cns: t.userns.id(), caps: t.caps[0],
    }
}

/// A thread or process that is ending, as the sender of the PR_SET_PDEATHSIG signals of its children.
pub(crate) struct Dying(Caller);

impl Dying {
    /// `pid` itself, or the thread that ends it.
    pub fn of(rq: &runqueue::RunQueue, pid: Pid) -> Option<Dying> { rq.find_pid(pid).map(who).or_else(|| caller(rq)).map(Dying) }
    /// May it send `sig` to the process of leader `t` (Linux group_send_sig_info)?
    pub fn may(&self, t: &Task, sig: u32) -> bool { may_signal(&self.0, t, sig) && !crate::pidns::init_drops(self.0.pidns, t, sig) }
    pub fn info(&self, tn: crate::ns::NsId) -> task::SigInfo {
        crate::pidns::fix_info(task::SigInfo::user(self.0.tgid, self.0.uid), tn, self.0.pidns)
    }
}

/// Whether `c` may (still) send `sig` to process `pid`, in the hold in which the signal is posted.
fn ok_now(rq: &runqueue::RunQueue, c: &Caller, pid: Pid, sig: u32) -> isize {
    rq.find_pid(pid).map_or(ESRCH, |t| ok_for(c, t, sig))
}
fn ok_for(c: &Caller, t: &Task, sig: u32) -> isize {
    // Not visible to the caller, or an init that ignores the signal: then it is not the process that was looked up.
    if !crate::pidns::is_ancestor_or_eq(c.pidns, t.pidns.id()) || crate::pidns::init_drops(c.pidns, t, sig) { return ESRCH; }
    if may_signal(c, t, sig) { 0 } else { EPERM }
}

const CAP_KILL: u32 = 5;
const CAP_SYS_PTRACE: u32 = 19;
const CAP_SYS_NICE: u32 = 23;
const CAP_SYS_RESOURCE: u32 = 24;

/// Linux `ns_capable(target->cred->user_ns, cap)` for the caller snapshot: host root, or the cap
/// in the caller's own namespace when it is the TARGET's namespace or an ancestor of it (or the
/// caller owns the target's namespace). A capability in a sibling or child namespace is not power
/// over the target.
/// `cap` effective in the caller's own namespace, and that is the initial one (Linux `capable()`).
fn host_cap(c: &Caller, cap: u32) -> bool { c.cns == 0 && c.caps >> cap & 1 != 0 }

fn cap_over(c: &Caller, t: &Task, cap: u32) -> bool {
    crate::caps::capable_snap(c.cns, c.euid, c.caps, t.userns.id(), cap)
}

/// Linux `kill_ok_by_cred` plus the two exemptions of `check_kill_permission`:
/// the caller's own thread group, and SIGCONT within the caller's session.
fn may_signal(c: &Caller, t: &Task, sig: u32) -> bool {
    if t.tgid == c.tgid { return true; }
    if cap_over(c, t, CAP_KILL) { return true; } // CAP_KILL in the target's userns (host root included)
    if c.euid == t.suid || c.euid == t.uid || c.uid == t.suid || c.uid == t.uid { return true; }
    sig == SIGCONT && t.sid == c.sid
}

/// Who pays for a place in a table of all users ([`crate::share`]) that the calling task takes: its real user, or for a task in a
/// user namespace the creator of the outermost one, so that a range of subordinate ids gives no more shares. Takes no lock of
/// the scheduler. Before the first task, and with the credential snapshots switched off, the kernel pays.
pub fn payer() -> crate::share::Payer { payer_and_owner().0 }

/// The credentials of a thread, for a worker of its process that does something in its name.
#[derive(Clone, PartialEq, Eq)]
pub struct IoCred { /** uid, gid, euid, egid, suid, sgid, fsuid, fsgid */ ids: [u32; 8], caps: [u64; 6], ngroups: u8, groups: [u32; task::NGROUPS_MAX] }

impl IoCred {
    fn of(t: &Task) -> IoCred {
        IoCred { ids: [t.uid, t.gid, t.euid, t.egid, t.suid, t.sgid, t.fsuid, t.fsgid], caps: t.caps, ngroups: t.ngroups, groups: t.groups }
    }
    /// The caller's.
    pub fn current() -> Option<IoCred> { RUN_QUEUE.lock().find_pid(current_pid()).map(IoCred::of) }

    /// The calling worker, or a thread in `exit`, has these from now on. They are those of a thread of the same process, so nothing about the process changes.
    pub fn adopt(&self) {
        let mut rq = RUN_QUEUE.lock();
        let Some(t) = rq.find_pid_mut(current_pid()).filter(|t| t.io_worker || t.exiting) else { return };
        if IoCred::of(t) == *self { return; }
        crate::uidcount::moved(t.uid, self.ids[0]);
        [t.uid, t.gid, t.euid, t.egid, t.suid, t.sgid, t.fsuid, t.fsgid] = self.ids;
        (t.caps, t.ngroups, t.groups) = (self.caps, self.ngroups, self.groups);
        crate::fsctx::publish(t);
        bump_gen();
    }
}

/// [`payer`], and with one look the user and group that a new object of the calling task belongs to (its fsuid and fsgid).
/// None for the owner: the task runs with a borrowed credential, or has no published one.
pub fn payer_and_owner() -> (crate::share::Payer, Option<(u32, u32)>) {
    const LIFTS: u64 = 1 << crate::caps::CAP_SYS_ADMIN | 1 << crate::caps::CAP_SYS_RESOURCE;
    let (uid, ns, caps, owner) = crate::fsctx::with_current(|d| (d.cred.ruid, d.cred.userns, d.cred.caps[0],
        if d.borrows() { None } else { Some((d.cred.fsuid, d.cred.fsgid)) })).unwrap_or((0, 0, LIFTS, None));
    (payer_of(uid, ns, caps & LIFTS != 0), owner)
}

fn payer_of(uid: u32, mut ns: crate::ns::NsId, lifts: bool) -> crate::share::Payer {
    if ns == 0 { return crate::share::Payer { uid, privileged: lifts }; }
    loop {
        let up = crate::ns::parent(ns);
        if up == 0 { return crate::share::Payer { uid: crate::ns::owner(ns).0, privileged: false }; }
        ns = up;
    }
}

/// Permission and existence check for a process-directed signal (`kill(pid)`,
/// `rt_sigqueueinfo`). 0 = allowed, else -ESRCH / -EPERM. `sig == 0` (the
/// existence probe) is checked like any other signal, as on Linux.
pub fn kill_check(tgid: Pid, sig: u32) -> isize { let r = kill_check_ns(tgid, sig).0; if r == DROPPED { 0 } else { r } }

/// Internal marker: permitted but silently dropped (namespace init).
const DROPPED: isize = isize::MIN;

/// `kill_check` plus the target's pid namespace and the caller's (for `si_pid`).
/// A target outside the caller's namespace subtree does not exist (ESRCH).
fn kill_check_ns(tgid: Pid, sig: u32) -> (isize, crate::ns::NsId, Option<Caller>) {
    let rq = RUN_QUEUE.lock();
    let c = match caller(&rq) { Some(c) => c, None => return (ESRCH, 0, None) };
    match rq.find_pid(tgid) {
        Some(t) if t.pid == t.tgid && !crate::reaped_zombie(t) => {
            let tn = t.pidns.id();
            if !crate::pidns::is_ancestor_or_eq(c.pidns, tn) { return (ESRCH, tn, None); }
            let r = if may_signal(&c, t, sig) { 0 } else { EPERM };
            // A namespace init without a handler ignores this signal: dropped, success.
            if r == 0 && sig != 0 && crate::pidns::init_drops(c.pidns, t, sig) { return (DROPPED, tn, None); }
            (r, tn, Some(c))
        }
        // A zombie whose slot is already recycled (lane exitorder): Linux
        // kill() succeeds on an unreaped zombie and the signal is dropped.
        None if crate::absent_zombie(tgid) => (DROPPED, 0, None),
        _ => (ESRCH, 0, None),
    }
}

/// `kill(pid > 0, sig)`.
pub fn kill_process(tgid: Pid, sig: u32, info: task::SigInfo) -> isize {
    let (r, tn, c) = kill_check_ns(tgid, sig);
    if r == DROPPED { return 0; }
    if r != 0 || sig == 0 { return r; }
    let Some(c) = c else { return ESRCH };
    deliver_process_when(tgid, sig, crate::pidns::fix_info(info, tn, c.pidns), |rq| ok_now(rq, &c, tgid, sig))
}

/// `tkill(tid)` / `tgkill(tgid, tid)` (`tgid == None` for tkill): the thread
/// must exist (and belong to `tgid`), then the usual kill permission against
/// its process. Signal 0 stops after the checks.
pub fn kill_thread(tgid: Option<Pid>, tid: Pid, sig: u32, info: task::SigInfo) -> isize {
    let (tn, c, group);
    {
        let rq = RUN_QUEUE.lock();
        c = match caller(&rq) { Some(c) => c, None => return ESRCH };
        let t = match rq.find_pid(tid) { Some(t) => t, None => return ESRCH };
        if crate::reaped_zombie(t) { return ESRCH; }
        if let Some(g) = tgid { if t.tgid != g { return ESRCH; } }
        if !crate::pidns::is_ancestor_or_eq(c.pidns, t.pidns.id()) { return ESRCH; }
        let owner = rq.find_pid(t.tgid).unwrap_or(t);
        if !may_signal(&c, owner, sig) { return EPERM; }
        if sig != 0 && crate::pidns::init_drops(c.pidns, owner, sig) { return 0; }
        tn = t.pidns.id();
        group = t.tgid;
    }
    if sig == 0 { return 0; }
    deliver_thread_when(tid, sig, crate::pidns::fix_info(info, tn, c.pidns), |rq| match rq.find_pid(tid) {
        Some(t) if t.tgid == group => ok_for(&c, rq.find_pid(group).unwrap_or(t), sig),
        _ => ESRCH,
    })
}

/// `kill(-pgid, sig)` / `killpg`: every process in the group the caller may
/// signal gets it. Linux `__kill_pgrp_info`: 0 if at least one delivery
/// succeeded, else the last error (EPERM); ESRCH for an empty group.
pub fn kill_pgrp_checked(pgid: Pid, sig: u32, info: task::SigInfo) -> isize {
    // Heap, reserved before RUN_QUEUE (16 KiB as a stack array at 4096 tasks).
    let mut targets: alloc::vec::Vec<(Pid, crate::ns::NsId)> = alloc::vec::Vec::new();
    if targets.try_reserve_exact(runqueue::MAX_TASKS).is_err() { return -12; } // ENOMEM
    let mut found = false;
    let mut dropped = false;
    let c;
    {
        let rq = RUN_QUEUE.lock();
        c = match caller(&rq) { Some(c) => c, None => return ESRCH };
        for i in rq.pgrp_slots(pgid) {
            if let Some(t) = rq.get(i) {
                if t.pgid != pgid || t.pid != t.tgid || crate::reaped_zombie(t) { continue; }
                if !crate::pidns::is_ancestor_or_eq(c.pidns, t.pidns.id()) { continue; }
                found = true;
                if may_signal(&c, t, sig) && sig != 0 && crate::pidns::init_drops(c.pidns, t, sig) {
                    dropped = true;
                } else if may_signal(&c, t, sig) && targets.len() < targets.capacity() {
                    targets.push((t.pid, t.pidns.id()));
                }
            }
        }
    }
    if !found { return ESRCH; }
    if targets.is_empty() { return if dropped { 0 } else { EPERM }; }
    if sig != 0 {
        for &(pid, tn) in targets.iter() {
            let _ = deliver_process_when(pid, sig, crate::pidns::fix_info(info, tn, c.pidns), |rq| {
                if rq.find_pid(pid).is_some_and(|t| t.pgid != pgid) { ESRCH } else { ok_now(rq, &c, pid, sig) }
            });
        }
    }
    0
}

/// `kill(-1, sig)`: every process except init and the caller's own, that the
/// caller may signal. Linux `kill_something_info(-1)` counts every candidate
/// but ignores EPERM in its result, so this is 0 whenever any other process
/// exists — even if none of them could be signalled — and ESRCH otherwise.
/// Kernel tasks (no address space) and zombies are not candidates.
pub fn kill_all_checked(sig: u32, info: task::SigInfo) -> isize {
    let init = init_pid();
    let mut targets: alloc::vec::Vec<(Pid, crate::ns::NsId)> = alloc::vec::Vec::new();
    if targets.try_reserve_exact(runqueue::MAX_TASKS).is_err() { return -12; } // ENOMEM
    let mut count = 0;
    let c;
    {
        let rq = RUN_QUEUE.lock();
        c = match caller(&rq) { Some(c) => c, None => return ESRCH };
        for i in rq.live_slots() {
            if let Some(t) = rq.get(i) {
                if t.pid != t.tgid || t.tgid == init || t.tgid == c.tgid || crate::reaped_zombie(t) { continue; }
                if !crate::pidns::is_ancestor_or_eq(c.pidns, t.pidns.id()) { continue; }
                // The caller namespace's own init is skipped like the global one.
                if c.pidns != 0 && t.tgid == crate::ns::pid_init(c.pidns) { continue; }
                if t.address_space.is_none() || t.state == TaskState::Zombie { continue; }
                count += 1;
                if may_signal(&c, t, sig) && !(sig != 0 && crate::pidns::init_drops(c.pidns, t, sig))
                    && targets.len() < targets.capacity() {
                    targets.push((t.pid, t.pidns.id()));
                }
            }
        }
    }
    if count == 0 { return ESRCH; }
    if sig != 0 {
        for &(pid, tn) in targets.iter() {
            let _ = deliver_process_when(pid, sig, crate::pidns::fix_info(info, tn, c.pidns), |rq| ok_now(rq, &c, pid, sig));
        }
    }
    0
}

/// getsid(pid): the session of `pid` (0 = the caller), ESRCH if none.
pub fn sid_of(pid: Pid) -> isize {
    let rq = RUN_QUEUE.lock();
    let pid = if pid == 0 { current_pid() } else { pid };
    match rq.find_pid(pid) {
        Some(t) => t.sid as isize,
        None => crate::exit_logged_sid(pid).map_or(ESRCH, |s| s as isize),
    }
}

/// setpgid(2) with Linux's rules (`ksys_setpgid`): the target is the caller or
/// one of its children (else ESRCH); a child in another session, or any
/// session leader, is EPERM; joining an existing group requires that group to
/// live in the caller's session (EPERM). `pid`/`pgid` 0 mean "the caller" /
/// "the target's own pid". Not modelled: EACCES for a child that has exec'd.
pub fn set_pgid_checked(pid_raw: i32, pgid_raw: i32) -> isize {
    if pid_raw < 0 || pgid_raw < 0 { return EINVAL; }
    let mut rq = RUN_QUEUE.lock();
    let c = match caller(&rq) { Some(c) => c, None => return ESRCH };
    let pid = if pid_raw == 0 { c.tgid } else { pid_raw as Pid };
    let pgid = if pgid_raw == 0 { pid } else { pgid_raw as Pid };
    let (t_tgid, t_sid, t_parent) = match rq.find_pid(pid) {
        Some(t) => {
            if t.pid != t.tgid { return EINVAL; } // a thread id, not a process
            let parent = rq.find_pid(t.ppid).map(|p| p.tgid).unwrap_or(t.ppid);
            (t.tgid, t.sid, parent)
        }
        None => {
            drop(rq);
            // Already exited but not yet reaped: keep the historical
            // record-only update for the caller's own children.
            return if crate::set_pgid_exited_child(pid, pgid, c.tgid) { 0 } else { ESRCH };
        }
    };
    if t_parent == c.tgid && t_tgid != c.tgid {
        if t_sid != c.sid { return EPERM; }
    } else if t_tgid != c.tgid {
        return ESRCH;
    }
    if t_sid == t_tgid { return EPERM; } // a session leader cannot move
    if pgid != pid {
        let mut ok = false;
        for i in rq.pgrp_slots(pgid) {
            if let Some(t) = rq.get(i) {
                if t.pgid == pgid && t.sid == c.sid { ok = true; break; }
            }
        }
        // A zombie keeps its group alive until it is waited for, as on Linux,
        // but its run-queue slot is recycled the moment it dies; only the
        // exit record is left. `a | b` in brush puts `b` in `a`'s group, and a
        // fast `a` (cat moving a small file with splice) is a zombie by then:
        // without this, `b`'s setpgid failed with EPERM and the command with it.
        if !ok { ok = crate::exit_logged_pgid(pgid, c.sid); }
        if !ok { return EPERM; }
    }
    for i in rq.thread_slots(t_tgid) {
        if let Some(t) = rq.get_mut(i) {
            if t.tgid == t_tgid { t.pgid = pgid; }
        }
        rq.relink(i);
    }
    0
}

/// setreuid(2) / setregid(2) (`gid == true`). u32::MAX = unchanged. Linux
/// rules: without privilege the real id may become the current real or
/// effective id, the effective id any of real/effective/saved; the saved id
/// follows the new effective id whenever the real id is set or the effective
/// id is set to something other than the old real id. EPERM changes nothing.
pub fn set_re_ids(r: u32, e: u32, gid: bool) -> isize {
    let mut rq = RUN_QUEUE.lock();
    let pid = current_pid();
    let t = match rq.find_pid_mut(pid) { Some(t) => t, None => return ESRCH };
    let before = [t.euid, t.egid, t.fsuid, t.fsgid];
    let old_uids = (t.uid, t.euid, t.suid);
    let privileged = crate::setid_priv(t, gid); // CAP_SETUID / CAP_SETGID
    let (or, oe, os) = if gid { (t.gid, t.egid, t.sgid) } else { (t.uid, t.euid, t.suid) };
    let (mut nr, mut ne, mut ns) = (or, oe, os);
    if r != u32::MAX {
        if !privileged && r != or && r != oe { return EPERM; }
        nr = r;
    }
    if e != u32::MAX {
        if !privileged && e != or && e != oe && e != os { return EPERM; }
        ne = e;
    }
    if r != u32::MAX || (e != u32::MAX && e != or) { ns = ne; }
    // The filesystem id follows the effective one (Linux `__sys_setreuid`).
    if gid { t.gid = nr; t.egid = ne; t.sgid = ns; t.fsgid = ne; }
    else   { crate::uidcount::moved(t.uid, nr); t.uid = nr; t.euid = ne; t.suid = ns; t.fsuid = ne; crate::caps::on_uid_change(t, old_uids); }
    crate::commit_id_change(&mut rq, pid, before);
    0
}

/// Linux `set_one_prio_perm`: root, or the caller's euid is the target's real
/// or effective uid.
fn same_owner(c: &Caller, t: &Task) -> bool {
    c.euid == t.uid || c.euid == t.euid || cap_over(c, t, CAP_SYS_NICE)
}

/// All `[soft, hard]` limits of the process (thread) `pid` (the thread group leader's), for `/proc/<pid>/limits`.
pub fn rlimits_of(pid: Pid) -> Option<[[u64; 2]; task::RLIM_NLIMITS]> {
    let rq = RUN_QUEUE.lock();
    let tgid = rq.find_pid(pid)?.tgid;
    rq.find_pid(tgid).map(|l| l.rlimits)
}

fn leader_rlimit(rq: &runqueue::RunQueue, tgid: Pid, res: usize) -> u64 {
    rq.find_pid(tgid).map(|l| l.rlimits[res][0]).unwrap_or(task::RLIM_INFINITY)
}

/// setpriority(2) for every task `matches` selects. Per task: EPERM unless
/// same owner; EACCES when lowering the nice value beyond what RLIMIT_NICE
/// allows (`20 - nice <= rlim`, Linux `can_nice`), root exempt. Result as
/// Linux: ESRCH if nothing matched, else the last error, else 0.
pub fn set_nice_checked(matches: impl Fn(&Task) -> bool, nice: i8) -> isize {
    let nice = nice.clamp(-20, 19);
    let mut rq = RUN_QUEUE.lock();
    let c = match caller(&rq) { Some(c) => c, None => return ESRCH };
    let rlim_nice = leader_rlimit(&rq, c.tgid, task::RLIMIT_NICE);
    let can_nice = host_cap(&c, 23) || (20 - nice as i64) as u64 <= rlim_nice;
    let mut err = ESRCH;
    for i in rq.live_slots() {
        let (m, owner_ok, lowering) = match rq.get(i) {
            Some(t) if matches(t) => (true, same_owner(&c, t), nice < t.priority),
            _ => (false, false, false),
        };
        if !m { continue; }
        if err == ESRCH { err = 0; }
        if !owner_ok { err = EPERM; continue; }
        if lowering && !can_nice { err = EACCES; continue; }
        if let Some(t) = rq.get_mut(i) {
            t.priority = nice;
            t.weight   = t.sched.weight(nice);
        }
        rq.place_home(i);
    }
    err
}

/// What sched_setscheduler(2), sched_setparam(2) and sched_setattr(2) ask for. None: as it is.
#[derive(Clone, Copy)]
pub struct SchedReq { pub policy: Option<u32>, pub prio: Option<i32>, pub nice: Option<i8>, pub reset: Option<bool> }

/// Give thread `pid` (0 = the caller) a policy (`rt`). Linux's answers: EINVAL for a bad policy or a priority that does not go
/// with it, ESRCH for a missing target, and without CAP_SYS_NICE EPERM for a target of another owner, a real-time priority
/// beyond the target's RLIMIT_RTPRIO (0 by default) that it does not have yet, a lower nice value or an end of SCHED_IDLE
/// beyond RLIMIT_NICE, and for taking SCHED_RESET_ON_FORK away.
pub fn sched_set(pid: Pid, r: SchedReq) -> isize {
    use crate::rt::{Policy, SCHED_BATCH, SCHED_FIFO, SCHED_IDLE, SCHED_OTHER, SCHED_RR};
    let mut rq = RUN_QUEUE.lock();
    let c = match caller(&rq) { Some(c) => c, None => return ESRCH };
    let pid = if pid == 0 { current_pid() } else { pid };
    // Linux looks at the numbers first, but a policy that is kept has to be known for that.
    let bad = |policy: u8, prio: i32| !matches!(policy, SCHED_OTHER | SCHED_FIFO | SCHED_RR | SCHED_BATCH | SCHED_IDLE)
        || if matches!(policy, SCHED_FIFO | SCHED_RR) { !(1..=99).contains(&prio) } else { prio != 0 };
    if let (Some(p), Some(prio)) = (r.policy, r.prio) { if p > 255 || bad(p as u8, prio) { return EINVAL; } }
    let Some(i) = rq.find_pid_idx(pid) else { return ESRCH };
    let Some(t) = rq.get(i) else { return ESRCH };
    let (old, old_nice) = (t.sched, t.priority);
    let policy = match r.policy { Some(p) if p > 255 => return EINVAL, Some(p) => p as u8, None => old.policy };
    let prio = r.prio.unwrap_or(old.prio as i32);
    if bad(policy, prio) { return EINVAL; }
    let new = Policy { policy, prio: prio as u8, reset: r.reset.unwrap_or(old.reset) };
    // A nice value belongs to OTHER and BATCH.
    let nice = r.nice.filter(|_| matches!(policy, SCHED_OTHER | SCHED_BATCH)).map_or(old_nice, |n| n.clamp(-20, 19));
    if !host_cap(&c, 23) {
        if !same_owner(&c, t) { return EPERM; }
        let can_nice = |n: i8| (20 - n as i64) as u64 <= leader_rlimit(&rq, t.tgid, task::RLIMIT_NICE);
        if nice < old_nice && !can_nice(nice) { return EPERM; }
        if new.is_rt() {
            let lim = leader_rlimit(&rq, t.tgid, task::RLIMIT_RTPRIO);
            if policy != old.policy && lim == 0 || new.prio > old.prio && new.prio as u64 > lim { return EPERM; }
        }
        if old.policy == SCHED_IDLE && policy != SCHED_IDLE && !can_nice(old_nice) { return EPERM; }
        if old.reset && !new.reset { return EPERM; }
    }
    if let Some(t) = rq.get_mut(i) {
        t.sched = new;
        t.priority = nice;
        t.weight = new.weight(nice);
    }
    rq.repolicy(i);
    0
}

/// Policy and nice value of thread `pid` (0 = the caller).
pub fn sched_get(pid: Pid) -> Option<(crate::rt::Policy, i8)> {
    let pid = if pid == 0 { current_pid() } else { pid };
    RUN_QUEUE.lock().find_pid(pid).map(|t| (t.sched, t.priority))
}

/// sched_setaffinity(2) admission: the target must exist and share our owner.
pub fn sched_affinity_check(pid: Pid) -> isize { sched_setaffinity(pid, None) }

/// sched_setaffinity(2): store `mask` (`None` = admission check only) on
/// thread `pid` (0 = the caller), for sched_getaffinity to report.
pub fn sched_setaffinity(pid: Pid, mask: Option<u64>) -> isize {
    let mut rq = RUN_QUEUE.lock();
    let c = match caller(&rq) { Some(c) => c, None => return ESRCH };
    let pid = if pid == 0 { current_pid() } else { pid };
    let ok = match rq.find_pid(pid) {
        Some(t) => same_owner(&c, t),
        None => return ESRCH,
    };
    if !ok { return EPERM; }
    if let (Some(m), Some(idx)) = (mask, rq.find_pid_idx(pid)) {
        rq.set_affinity(idx, m);
    }
    0
}

/// The stored sched_setaffinity mask of `pid` (0 = the caller): 0 = all CPUs.
pub fn sched_affinity_of(pid: Pid) -> Result<u64, isize> {
    let rq = RUN_QUEUE.lock();
    let pid = if pid == 0 { current_pid() } else { pid };
    rq.find_pid(pid).map(|t| t.affinity).ok_or(ESRCH)
}

/// prlimit64(2) / getrlimit / setrlimit. `pid` 0 = the caller. Reading
/// another process needs the same real/effective/saved uid AND gid as ours
/// (Linux `check_prlimit_permission`), or CAP_SYS_RESOURCE in its user namespace. A new limit with cur > max
/// is EINVAL; raising a hard limit is root-only (CAP_SYS_RESOURCE).
/// Returns the old limit (or the error) — the old value is valid on success.
pub fn prlimit(pid: Pid, res: usize, new: Option<[u64; 2]>) -> Result<[u64; 2], isize> {
    if res >= task::RLIM_NLIMITS { return Err(EINVAL); }
    if let Some([cur, max]) = new { if cur > max { return Err(EINVAL); } }
    // No descriptor limit past nr_open, for root either (Linux do_prlimit).
    if let Some([_, max]) = new {
        if res == task::RLIMIT_NOFILE && max > task::NR_OPEN { return Err(EPERM); }
    }
    let mut rq = RUN_QUEUE.lock();
    let c = match caller(&rq) { Some(c) => c, None => return Err(ESRCH) };
    let tgid = if pid == 0 { c.tgid } else {
        match rq.find_pid(pid) {
            Some(t) => {
                if t.tgid != c.tgid && !cap_over(&c, t, CAP_SYS_RESOURCE)
                    && !(c.uid == t.uid && c.uid == t.euid && c.uid == t.suid
                         && c.gid == t.gid && c.gid == t.egid && c.gid == t.sgid) {
                    return Err(EPERM);
                }
                t.tgid
            }
            None => return Err(ESRCH),
        }
    };
    let l = match rq.find_pid_mut(tgid) { Some(l) => l, None => return Err(ESRCH) };
    let old = l.rlimits[res];
    if let Some(nl) = new {
        if nl[1] > old[1] && !host_cap(&c, CAP_SYS_RESOURCE) { return Err(EPERM); }
        l.rlimits[res] = nl;
        if res == task::RLIMIT_CPU && nl[0] != task::RLIM_INFINITY {
            super::CPU_RLIMIT_SET.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        if res == task::RLIMIT_FSIZE && nl[0] != task::RLIM_INFINITY {
            super::FSIZE_RLIMIT_SET.store(true, core::sync::atomic::Ordering::Relaxed);
        }
    }
    Ok(old)
}

/// ([ruid, euid, suid, fsuid], [rgid, egid, sgid, fsgid]) of `pid`, for
/// /proc/<pid>/status.
pub fn ids_of(pid: Pid) -> Option<([u32; 4], [u32; 4])> {
    RUN_QUEUE.lock().find_pid(pid)
        .map(|t| ([t.uid, t.euid, t.suid, t.fsuid], [t.gid, t.egid, t.sgid, t.fsgid]))
}

/// Linux `task_dump_owner` for /proc/<pid>: the task's effective kuid/kgid;
/// a non-dumpable task (its thread group leader's flag) shows the root of its
/// user namespace instead (kuid 0 when that root is unmapped). Kernel ids:
/// the reader's view translation happens on the copy to user memory.
pub fn proc_dump_owner(pid: Pid) -> (u32, u32) {
    let rq = RUN_QUEUE.lock();
    let Some(t) = rq.find_pid(pid) else { return (0, 0) };
    let dumpable = rq.find_pid(t.tgid).unwrap_or(t).dumpable;
    if dumpable { return (t.euid, t.egid); }
    let ns = t.userns.id();
    (crate::ns::to_k(0, ns, 0).unwrap_or(0), crate::ns::to_k(1, ns, 0).unwrap_or(0))
}

/// Generation of what /proc ownership and visibility derive from and the /proc cache epoch keys on: effective ids, dumpable,
/// user namespace id and uid/gid maps. Bumped (after the write, before the syscall returns) by every writer of those:
/// `commit_id_change`, `set_dumpable`, `exec_commit_ids` (only when an effective id or dumpable actually changes), the exec
/// leader promotion, `ns::write_map` and the user-namespace swaps (unshare/setns). The caller's capabilities and groups are not
/// part of it: they are checked live in `mayl`. The bumps in capset/setgroups are kept (harmless). Task creation, exit and
/// reap move `task_gen` instead.
static CRED_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
#[inline] pub fn cred_gen() -> u64 { CRED_GEN.load(core::sync::atomic::Ordering::Acquire) }
#[inline] pub fn bump_gen() { CRED_GEN.fetch_add(1, core::sync::atomic::Ordering::Release); }

/// `process_start_ns(pid)|1 == tok` (tok 0 = any) and `proc_dump_owner(pid) == (uid, gid)` under one task-table lock; false when
/// no such task. The revalidation of an interned `/proc/<pid>` directory.
pub fn proc_fresh(pid: Pid, tok: u64, uid: u32, gid: u32) -> bool { proc_fresh_locked(pid, tok, uid, gid) }

fn proc_fresh_locked(pid: Pid, tok: u64, uid: u32, gid: u32) -> bool {
    let rq = RUN_QUEUE.lock();
    let Some(t) = rq.find_pid(pid) else { return false };
    if tok != 0 && (t.start_ns | 1) != tok { return false; }
    let dumpable = if t.tgid == pid { t.dumpable } else { rq.find_pid(t.tgid).unwrap_or(t).dumpable };
    if dumpable { return (t.euid, t.egid) == (uid, gid); }
    let ns = t.userns.id();
    (crate::ns::to_k(0, ns, 0).unwrap_or(0), crate::ns::to_k(1, ns, 0).unwrap_or(0)) == (uid, gid)
}

/// May the calling thread put a message on a queue port owned by `owner`
/// (SYS_IPC_SEND / SYS_IPC_CALL, and a caller-chosen `reply_port`)?
/// 0 = allowed, else -EPERM.
///
/// A queued message is indistinguishable from one the owner's peer sent: a
/// reply port is where the VFS/net servers' answers land, so a foreign
/// message there is a forged syscall result. The rule is therefore
/// `ptrace_may_access`, not `kill`: root, the owner's own process, or a
/// caller whose euid/egid is every one of the owner's real, effective and
/// saved ids. The `kill` rule (caller's ruid == target's ruid) would let a
/// user forge the VFS replies a set-user-ID program it started (su, sudo)
/// waits for. A port whose owner task is gone is reachable by root only.
///
/// Server ports (a kernel handler is registered) are not checked here: the
/// handler sees the caller's pid and applies the operation's own checks.
pub fn ipc_send_check(owner: Pid) -> isize {
    let rq = RUN_QUEUE.lock();
    let c = match rq.find_pid(current_pid()) { Some(t) => t, None => return EPERM };
    let t = match rq.find_pid(owner) { Some(t) => t, None => return EPERM };
    let ids_ok = t.uid == c.euid && t.euid == c.euid && t.suid == c.euid
              && t.gid == c.egid && t.egid == c.egid && t.sgid == c.egid;
    // Not the dumpable flag: nothing of the target's memory is read.
    if t.tgid == c.tgid || ptrace_cap(c, t.userns.id()) || (ids_ok && caps_within(c.caps[0], c, t)) { 0 } else { EPERM }
}

/// Linux `ns_capable(ns, CAP_SYS_PTRACE)` for the caller `c`: host root, or the cap over `ns`.
fn ptrace_cap(c: &task::Task, ns: crate::ns::NsId) -> bool {
    crate::caps::capable_snap(c.userns.id(), c.euid, c.caps[0], ns, CAP_SYS_PTRACE)
}

/// The `__ptrace_may_access` tail: the ids match or the caller has CAP_SYS_PTRACE in the target's
/// cred userns; then a non-dumpable mm also needs CAP_SYS_PTRACE in `mm->user_ns`.
fn ptrace_gate(rq: &runqueue::RunQueue, c: &task::Task, t: &task::Task, ids_ok: bool) -> bool {
    if !(ids_ok || ptrace_cap(c, t.userns.id())) { return false; }
    let leader = rq.find_pid(t.tgid).unwrap_or(t);
    leader.dumpable || ptrace_cap(c, leader.mm_userns.id())
}

/// The capability rule (Linux `cap_ptrace_access_check`): who looks into `t` gets at everything `t` may do. So `c` is in the
/// same user namespace and `t`'s permitted capabilities are among `caps`, or it has CAP_SYS_PTRACE in `t`'s user namespace.
/// Equal ids are not enough: a process inside a namespace has the ids of its user outside.
pub(crate) fn caps_within(caps: u64, c: &task::Task, t: &task::Task) -> bool {
    (c.userns.id() == t.userns.id() && t.caps[1] & !caps == 0) || ptrace_cap(c, t.userns.id())
}

/// How a process looks into another one (Linux PTRACE_MODE_*). ATTACH asks Yama too, once ptrace(2) is there (`ptrace::scope_allows`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PtraceMode {
    /// Files of /proc: the filesystem ids and the effective capabilities.
    ReadFs, AttachFs,
    /// System calls: the real ids and the permitted capabilities.
    ReadReal, AttachReal,
}

/// Linux `__ptrace_may_access`: may `c` look into `t`? The one answer for every way into another process, in the caller's
/// RUN_QUEUE hold.
/// - The own thread group: always.
/// - The caller's uid and gid are the target's real, effective AND saved ones (a set-user-ID program that the caller started
///   has only the real one), or the caller has CAP_SYS_PTRACE in the target's user namespace.
/// - The target is dumpable: it hasn't changed ids or executed a set-ID or unreadable image since its last ordinary exec.
///   Or the caller has CAP_SYS_PTRACE in the user namespace the image belongs to.
/// - `caps_within`.
/// - Landlock: a confined caller only looks into who is confined at least as much.
/// - To attach, or to take something out: the Yama scope.
pub(crate) fn may_access(rq: &runqueue::RunQueue, c: &task::Task, t: &task::Task, mode: PtraceMode) -> bool {
    if t.tgid == c.tgid { return true; }
    let (u, g, caps) = match mode {
        PtraceMode::ReadFs | PtraceMode::AttachFs => (c.fsuid, c.fsgid, c.caps[0]),
        PtraceMode::ReadReal | PtraceMode::AttachReal => (c.uid, c.gid, c.caps[1]),
    };
    let ids_ok = t.uid == u && t.euid == u && t.suid == u && t.gid == g && t.egid == g && t.sgid == g;
    ptrace_gate(rq, c, t, ids_ok) && caps_within(caps, c, t) && crate::landlock::covers(&c.landlock, &t.landlock)
        && (matches!(mode, PtraceMode::ReadFs | PtraceMode::ReadReal) || crate::ptrace::scope_allows(rq, c, t))
}

/// Linux `ptrace_may_access`: may `caller` look into `target` (both thread ids)? 0, -EPERM, or -ESRCH for a target that is gone.
pub fn ptrace_may_access(caller: Pid, target: Pid, mode: PtraceMode) -> isize {
    let rq = RUN_QUEUE.lock();
    let c = match rq.find_pid(caller) { Some(t) => t, None => return ESRCH };
    let t = match rq.find_pid(target) { Some(t) => t, None => return ESRCH };
    if may_access(&rq, c, t, mode) { 0 } else { EPERM }
}

/// [`ptrace_may_access`] of the calling thread for a system call that takes something out of `target` (pidfd_getfd).
pub fn ptrace_attach_check(target: Pid) -> isize { ptrace_may_access(current_pid(), target, PtraceMode::AttachReal) }

/// The same for a system call that only looks (setns with a pidfd, get_robust_list).
pub fn ptrace_read_real_check(target: Pid) -> isize { ptrace_may_access(current_pid(), target, PtraceMode::ReadReal) }

/// [`ptrace_may_access`] for a file of /proc/<target>: 0, -EACCES or -ESRCH.
pub fn ptrace_read_check(caller: Pid, target: Pid) -> isize { proc_answer(ptrace_may_access(caller, target, PtraceMode::ReadFs)) }

/// The same for what `lock_trace` guards on Linux, /proc/<pid>/syscall.
pub fn ptrace_attach_fscreds_check(caller: Pid, target: Pid) -> isize { proc_answer(ptrace_may_access(caller, target, PtraceMode::AttachFs)) }

fn proc_answer(r: isize) -> isize { if r == EPERM { EACCES } else { r } }

/// Does someone with the filesystem user id `fsuid`, in the process of thread `who`, have the owner's rights on a file of
/// /proc/<target>? The owner is the one that stat shows, so root for a target that isn't dumpable. The own process always has
/// them. Without the capability to override, which the caller looks at.
pub fn proc_owner_or_self(who: Pid, fsuid: u32, target: Pid) -> bool {
    crate::tgid_of(who) == crate::tgid_of(target) || proc_dump_owner(target).0 == fsuid
}

/// True when the calling thread is privileged (euid 0) — the gate for the
/// Leandros-private debug/bring-up syscalls (SYS_SPAWN, SYS_DBG_SERIAL_WRITE).
pub fn current_is_root() -> bool {
    RUN_QUEUE.lock().find_pid(current_pid()).map(|t| t.euid == 0 && t.userns.id() == 0).unwrap_or(false)
}
