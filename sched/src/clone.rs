//! Process cloning — `fork()` and related primitives.
//!
//! # AArch64 fork
//!
//! `fork_current(frame_ptr)` takes a pointer to the `UserFrame` that the EL0
//! synchronous exception handler saved on the *parent's* kernel stack before
//! calling `syscall_dispatch`.  The frame contains the complete user-register
//! state at the moment of the `svc #0` instruction.
//!
//! The child task is given its own kernel stack with an identical `UserFrame`
//! copied to the top.  Its `CpuContext` has `lr = ret_to_user_fork`, so the
//! first time the scheduler picks the child it restores all user registers from
//! the frame and `eret`s into user space with `x0 = 0` (fork returns 0 in the
//! child).
//!
//! # x86-64
//!
//! The x86-64 SYSCALL path saves a full `UserFrame` on the kernel stack
//! before calling `syscall_dispatch`. `fork_current` copies this frame to the
//! child's kernel stack and sets up the child's context to return via
//! `fork_ret_to_user`.

use crate::task::{self, SigAction, DEFAULT_SIGACTION};

/// Report a full task table once per boot. `fork`/`clone` return EAGAIN here
/// with any amount of physical memory free, and userspace only ever sees the
/// errno — brush prints "Out of memory (os error 12)" and nothing else, which
/// has already sent one investigation looking for a memory leak that was not
/// there. Once is enough: the table stays full, so an ungated print would be
/// one line per failed spawn on a console that costs ~0.19 s per line.
fn report_task_table_full() {
    use core::sync::atomic::{AtomicBool, Ordering};
    static REPORTED: AtomicBool = AtomicBool::new(false);
    extern "C" {
        fn arch_serial_putc(c: u8);
        fn print_number(n: u32);
    }
    let (len, cap) = super::task_census();
    if mm::tasktab::grow_fails() != 0 && cap < crate::runqueue::MAX_TASKS {
        // A failed grow (out of memory), not MAX_TASKS: say so with its own
        // once-per-boot latch, and leave REPORTED for a real MAX_TASKS hit.
        static OOM_REPORTED: AtomicBool = AtomicBool::new(false);
        if OOM_REPORTED.swap(true, Ordering::Relaxed) { return; }
        for &b in b"\n[SCHED] task table full at " {
            unsafe { arch_serial_putc(b) };
        }
        unsafe { print_number(len as u32) };
        for &b in b" tasks: growing it failed (out of memory); fork/clone return EAGAIN\n" {
            unsafe { arch_serial_putc(b) };
        }
        return;
    }
    if REPORTED.swap(true, Ordering::Relaxed) {
        return;
    }
    for &b in b"\n[SCHED] task table FULL: " {
        unsafe { arch_serial_putc(b) };
    }
    unsafe { print_number(len as u32) };
    for &b in b"/" {
        unsafe { arch_serial_putc(b) };
    }
    unsafe { print_number(cap as u32) };
    for &b in b" tasks -- fork/clone now return EAGAIN; this is runqueue::MAX_TASKS, not RAM\n" {
        unsafe { arch_serial_putc(b) };
    }
}

/// `fork_admission` refused: say which limit, once per boot each. A full task
/// table gets the line above; the process limit (live processes plus
/// unwaited zombies) gets its own. RLIMIT_NPROC refusals stay silent, as on
/// Linux — they are a per-user policy, not a kernel table running out.
fn report_limit_hit() {
    use core::sync::atomic::{AtomicBool, Ordering};
    let (len, cap) = super::task_census();
    if len >= cap { report_task_table_full(); return; }
    let procs = super::process_count();
    let zombies = super::zombie_records();
    if procs + zombies < crate::runqueue::MAX_PROCESSES { return; }
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if REPORTED.swap(true, Ordering::Relaxed) { return; }
    extern "C" {
        fn arch_serial_putc(c: u8);
        fn print_number(n: u32);
    }
    let put = |s: &[u8]| for &b in s { unsafe { arch_serial_putc(b) }; };
    put(b"\n[SCHED] process limit reached: ");
    unsafe { print_number(procs as u32) };
    put(b" processes + ");
    unsafe { print_number(zombies as u32) };
    put(b" unwaited zombies = runqueue::MAX_PROCESSES -- fork now returns EAGAIN\n");
}

/// One serial line per fork of a non-trivial address space (> 1 MiB resident):
/// pages shared copy-on-write, pages copied outright, and the clone's wall
/// time. Small forks (shells, init) stay silent.
/// AS-lock holds (chunks) the most recent fork's clone took.
static FORK_HOLDS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

fn report_large_fork(tgid: u32, ns: u64) {
    use core::sync::atomic::Ordering;
    let shared = mm::cow::LAST_SHARED_PAGES.load(Ordering::Relaxed);
    let copied = mm::cow::LAST_COPIED_PAGES.load(Ordering::Relaxed);
    let private_rw = mm::cow::LAST_PRIVATE_RW_PAGES.load(Ordering::Relaxed);
    if shared + copied < 256 { return; }
    extern "C" { fn kernel_stat_line(p: *const u8, len: usize); }
    struct Buf { b: [u8; 160], n: usize }
    impl core::fmt::Write for Buf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let k = s.len().min(self.b.len() - self.n);
            self.b[self.n..self.n + k].copy_from_slice(&s.as_bytes()[..k]);
            self.n += k;
            Ok(())
        }
    }
    // One line, routed like the other periodic stats (klog-only on the Pi).
    let mut w = Buf { b: [0; 160], n: 0 };
    let _ = core::fmt::Write::write_fmt(&mut w, format_args!(
        "[FORK] tgid={} shared_pages={} private_rw_pages={} copied_pages={} clone_us={} holds={}\n",
        tgid, shared, private_rw, copied, ns / 1000, FORK_HOLDS.load(Ordering::Relaxed)));
    unsafe { kernel_stat_line(w.b.as_ptr(), w.n) };
}

/// Copy the signal-disposition table of thread group `parent_tgid` into a
/// freshly built child process. A short RUN_QUEUE hold of its own, after the
/// child exists, so the 2 KiB table is copied straight into the child's
/// heap allocation rather than staged through a stack temporary.
fn inherit_signal_actions(child: &mut task::Task, parent_tgid: u32) {
    let rq = super::RUN_QUEUE.lock();
    if let Some(leader) = rq.find_pid(parent_tgid) {
        child.signal_actions = leader.signal_actions;
    }
}

/// A child whose tables exist (`before_enqueue`) but which is in no run queue yet. Dropped as it is, it gives them back.
struct Unborn<U: FnOnce(u32)> { pid: u32, undo: Option<U> }

impl<U: FnOnce(u32)> Unborn<U> {
    fn new(pid: u32, undo: U) -> Self { crate::ksync::must_finish_begin(); Self { pid, undo: Some(undo) } }
    /// It is in the run queue.
    fn born(mut self) { self.undo = None; }
}

impl<U: FnOnce(u32)> Drop for Unborn<U> {
    fn drop(&mut self) {
        if let Some(u) = self.undo.take() { u(self.pid); }
        crate::ksync::must_finish_end();
    }
}

/// Perform a POSIX `fork()`.
///
/// `frame_ptr` — virtual address of the `UserFrame` saved on the parent's
/// kernel stack by the exception entry stub.
///
/// `before_enqueue` runs with the child's PID after the child task is fully
/// constructed but **before** it is made runnable.  The kernel uses it to
/// duplicate the parent's VFS fd table: on SMP another CPU can dispatch the
/// child the instant it is enqueued, and if the child's first syscall
/// (`pipe()`, `open()`) beats the fd-table clone, the VFS creates a fresh
/// empty table and hands the child fd 0/1 for regular files — aliasing
/// stdin/stdout.  A negative result fails the fork with that errno.
///
/// `undo` gives back what `before_enqueue` took, when it or anything after it
/// fails.  From the one to the other, or to the child in the run queue, a kill
/// of the parent's group waits for this thread: nobody else knows the child.
///
/// Returns the child PID (> 0) to the parent, or a negative `errno` on error:
/// * `-12` ENOMEM  — OOM or run queue full
/// * `-38` ENOSYS  — architecture not supported
pub fn fork_current(frame_ptr: usize, before_enqueue: impl FnOnce(u32) -> isize, undo: impl FnOnce(u32)) -> isize {
    fork_current_with(frame_ptr, ForkOpts::default(), before_enqueue, undo)
}

/// clone3's own wishes for the new process.
#[derive(Clone, Copy, Default)]
pub struct ChildStart {
    /// CLONE_INTO_CGROUP: the cgroup it starts in.
    pub into: Option<crate::cgroup::StartIn>,
    /// CLONE_CLEAR_SIGHAND: no handlers of the creator, see [`clear_handlers`].
    pub clear_sighand: bool,
    /// The thread never goes to user mode but runs this function of the kernel with this argument ([`spawn_io_worker`]).
    pub entry: Option<(extern "C" fn(usize) -> !, usize)>,
}

/// A thread of the calling process that runs `entry(arg)` in the kernel, for I/O that a call has begun and does not wait for
/// (Linux: `create_io_thread`). It is an ordinary thread to a kill, a stop, an execve and the limits, and has the creator's
/// memory, descriptors and credentials; only SIGKILL and SIGSTOP reach it. `entry` calls `signal::check_and_deliver_signals`
/// with [`io_worker_frame`] where it holds nothing, and ends with `exit(0)`. `frame_ptr`: the caller's. The caller makes the
/// descriptor table a shared one first (`vfs::fd_table_shared`). Returns the thread's id or a negative errno.
pub fn spawn_io_worker(frame_ptr: usize, entry: extern "C" fn(usize) -> !, arg: usize) -> isize {
    // CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_UNTRACED.
    const FLAGS: usize = 0x100 | 0x200 | 0x400 | 0x800 | 0x1_0000 | 0x80_0000;
    let me = super::current_pid();
    let start = ChildStart { entry: Some((entry, arg)), ..ChildStart::default() };
    let r = clone_thread(FLAGS, None, 0, 0, 0, 0, frame_ptr, 0, start, |child| {
        if crate::fdkey::any() { crate::fdkey::inherit(me, child); }
        super::set_comm(child, b"iou-wrk");
        0
    }, |child| { super::clear_comm(child); let _ = crate::fdkey::drop(child); });
    r
}

/// The caller's process runs in the memory of another one (a vfork child).
pub fn borrows_mm() -> bool {
    let rq = super::RUN_QUEUE.lock();
    rq.find_pid(super::current_pid()).and_then(|t| rq.find_pid(t.tgid)).map_or(true, |l| l.mm_borrowed)
}

/// The user frame of the calling worker: zeros where the program counter and the stack pointer are.
pub fn io_worker_frame() -> usize {
    let me = super::current_pid();
    super::RUN_QUEUE.lock().find_pid(me).map_or(0, |t| t.kernel_stack + super::KERNEL_STACK_SIZE - crate::context::UserFrame::ON_STACK)
}

/// The calling thread is about to `exit`. True: only [`spawn_io_worker`] threads of its process stay, which now have to end.
pub fn leaves_io_workers() -> bool { leave() == (true, true) }

/// The calling thread is about to end. Is it the last one of the program, not counting [`spawn_io_worker`] threads? Of
/// several that ask at once exactly one is.
pub(crate) fn leaves_last() -> bool { leave().0 }

/// [`leaves_last`], and are there workers?
fn leave() -> (bool, bool) {
    let mut rq = super::RUN_QUEUE.lock();
    let me = super::current_pid();
    let Some(t) = rq.find_pid_mut(me).filter(|t| !t.io_worker) else { return (false, false) };
    t.leaving = true;
    let tgid = t.tgid;
    let mut workers = false;
    for i in rq.thread_slots(tgid) {
        let Some(t) = rq.get(i) else { continue };
        if t.tgid != tgid || t.pid == me || t.exiting || t.state == super::TaskState::Zombie { continue; }
        if t.io_worker { workers = true; } else if !t.leaving { return (false, workers); }
    }
    (true, workers)
}

/// Linux `flush_signal_handlers`: every signal has its default action, but one that is ignored stays so.
fn clear_handlers(child: &mut task::Task) {
    for act in child.signal_actions.iter_mut() {
        *act = SigAction { handler: if act.handler == 1 { 1 } else { 0 }, ..DEFAULT_SIGACTION };
    }
}

/// The clone(2)/clone3(2) options a copy-the-address-space fork honours.
#[derive(Clone, Copy)]
pub struct ForkOpts {
    /// What clone3 can ask for besides.
    pub start: ChildStart,
    /// CLONE_VFORK: the parent sleeps until the child execs or exits.
    pub vfork: bool,
    /// The child's user stack pointer (0 = the parent's, the fork default).
    pub child_stack: usize,
    /// CLONE_SETTLS: the child's TLS base instead of the parent's.
    pub tls: Option<u64>,
    /// CLONE_UNTRACED: a tracer of the parent does not get the child.
    pub untraced: bool,
    /// The signal the parent gets when the child exits (SIGCHLD; 0 = none).
    pub exit_signal: u8,
    /// clone3 `set_tid`: the child's pid, already reserved by the caller
    /// (`reserve_pid`).
    pub set_tid: Option<u32>,
    /// CLONE_FS: share cwd, root and umask with the parent.
    pub share_fs: bool,
    /// CLONE_PARENT: the child is the caller's sibling, see [`join_siblings`].
    pub sibling: bool,
    /// CLONE_NEWUSER: the pre-created user namespace id for the child (0 = inherit).
    pub userns: crate::ns::NsId,
    /// CLONE_NEWPID: the pre-created pid namespace id for the child (0 = pid_for_children).
    pub pidns: crate::ns::NsId,
    /// CLONE_NEWNET / CLONE_NEWIPC: pre-created ids for the child (0 = inherit).
    pub netns: crate::ns::NsId,
    /// Pre-created cgroup namespace for CLONE_NEWCGROUP (0 = inherit).
    pub cgns: crate::ns::NsId,
    pub ipcns: crate::ns::NsId,
    /// Mount namespace for the child; 0 = inherit the parent's.
    pub mntns: crate::ns::NsId,
    pub utsns: crate::ns::NsId,
    /// CLONE_PARENT_SETTID: the word in the parent's memory that gets the child's tid (0 = none). It and
    /// `set_ctid` should be present: they are stored under a spin lock at first; an address that cannot be stored to is ignored, as on Linux.
    pub ptid: usize,
    /// CLONE_CHILD_SETTID: the word in the child's memory that gets its tid (0 = none).
    pub set_ctid: usize,
    /// CLONE_CHILD_CLEARTID: the word that is set to 0 when the child ends (0 = none).
    pub clear_ctid: usize,
}

impl Default for ForkOpts {
    fn default() -> Self {
        ForkOpts { start: ChildStart::default(), vfork: false, untraced: false, child_stack: 0, tls: None, exit_signal: 17, set_tid: None, share_fs: false, sibling: false, userns: 0, pidns: 0, netns: 0, ipcns: 0, utsns: 0, mntns: 0, cgns: 0, ptid: 0, set_ctid: 0, clear_ctid: 0 }
    }
}

/// The real parent of the calling process, as its leader has it (a thread's own `ppid` names the thread that made it).
/// 0: none, the first process.
pub fn parent_of_caller() -> u32 {
    let rq = super::RUN_QUEUE.lock();
    rq.find_pid(super::current_pid()).map_or(0, |t| rq.find_pid(t.tgid).unwrap_or(t).ppid)
}

/// Under RUN_QUEUE, just before `child` is enqueued: CLONE_PARENT gives it the parent of `caller`'s process (one that ended
/// since has handed the caller to another parent under this lock), and it ends with the signal the caller's process ends with.
fn join_siblings(rq: &crate::runqueue::RunQueue, caller: u32, child: &mut task::Task) {
    let Some(t) = rq.find_pid(caller) else { return };
    let l = rq.find_pid(t.tgid).unwrap_or(t);
    child.ppid = l.ppid;
    child.parent_exec_id = l.parent_exec_id;
    child.exit_signal = l.exit_signal;
}

/// Under RUN_QUEUE, just before `child` is enqueued: CLONE_FS makes it a
/// member of `parent`'s filesystem-context group (giving the parent one if
/// it has none), with the group's cwd/root/umask as of this instant — a
/// sibling's chdir between the gather and now would otherwise be missed.
fn join_fs_group(rq: &mut crate::runqueue::RunQueue, parent: u32, child: &mut task::Task) {
    let Some(p) = rq.find_pid_mut(parent) else { return };
    if p.fs_id == 0 { p.fs_id = super::new_fs_id(); }
    child.fs_id = p.fs_id;
    child.cwd = p.cwd.clone();
    child.root = p.root.clone();
    child.umask = p.umask;
    child.fs_at = p.fs_at;
}

/// The tid words that clone stores in the caller's memory: (address or 0, value). Linux stores them when nothing can fail
/// any more and before the child runs, and ignores an address that cannot be stored to. That moment is a hold of
/// RUN_QUEUE, where no page can be brought in; if one is missing or was written back, the hold is given up for it.
struct TidWords { words: [(usize, u32); 2], tries: u32 }

impl TidWords {
    fn new(words: [(usize, u32); 2]) -> Self {
        let mut t = TidWords { words, tries: 0 };
        // A word in two pages is stored whole or not at all: both must be writable.
        if t.words.iter().any(|w| w.0 % mm::buddy::PAGE_SIZE > mm::buddy::PAGE_SIZE - 4) { t.keep_writable(); }
        t
    }
    fn keep_writable(&mut self) {
        for w in self.words.iter_mut().filter(|w| w.0 != 0) {
            if super::with_current_address_space_mut(|a| a.range_writable(w.0, 4)) != Some(true) { w.0 = 0; }
        }
    }
    /// With RUN_QUEUE held, in the hold that enqueues the child. False: let go of it, call [`Self::page_in`], start over.
    /// Each word is for itself: one that cannot be stored to does not keep the other from being stored.
    fn store(&mut self) -> bool {
        for w in self.words.iter_mut().filter(|w| w.0 != 0) {
            if crate::uaccess::write_user_u32_nofault(w.0, w.1) { w.0 = 0; }
        }
        self.words.iter().all(|w| w.0 == 0)
    }
    /// Make the pages present and writable, as the caller's own store would; forget a word whose memory may not be written.
    /// False: there is no memory for a page, or it went away again each time. A store that would have worked is never left
    /// out without a word: the clone fails with ENOMEM.
    #[must_use]
    fn page_in(&mut self) -> bool {
        // Reading a file may sleep, and a thread killed meanwhile has a half made child to give back.
        let _finish = crate::ksync::MustFinish::new();
        self.tries += 1;
        for &(va, _) in &self.words { super::prefault_current_range(va, 4, false); }
        if self.tries > 1 {
            // Not there after an ordinary prefault: now like a real store, which waits for memory.
            for w in self.words.iter_mut().filter(|w| w.0 != 0) {
                match super::prefault_user_range_why(w.0, 4, true) {
                    Ok(()) => {}
                    // Of the machine, or a cgroup at its limit with nothing to end.
                    Err(super::NoPage::Memory) => return false,
                    // A page past the end of its file, a read error: Linux ignores the failed store.
                    Err(super::NoPage::Access) => w.0 = 0,
                }
            }
        }
        self.keep_writable();
        self.tries < 64
    }
}

/// Store `bytes` at `va` in memory of the child's own (CLONE_CHILD_SETTID). Linux does it as the child's first user access:
/// that brings the page in and waits for memory, and only an address the child may not store to is ignored. True: stored, or
/// ignored for that reason. False: no memory for the page; the fork fails.
#[must_use]
fn store_in_child(walks: &mut crate::aswalk::ForkMark, child: &alloc::sync::Arc<mm::vmm::AddressSpace>, va: usize, bytes: &[u8; 4]) -> bool {
    use mm::vmm::{Fault, FaultPlan};
    const PAGE: usize = mm::buddy::PAGE_SIZE;
    // SAFETY: nobody else can reach the child's space: it is in no slot and never ran.
    let space = || unsafe { &mut *(alloc::sync::Arc::as_ptr(child) as *mut mm::vmm::AddressSpace) };
    let (mut tries, mut end) = (0, 0);
    while tries < 8 {
        let mut short = false;
        if !mm::failinj::fail(mm::failinj::CHILD_TID) && space().write_user_buf(va, bytes) { return true; }
        if !space().range_writable(va, bytes.len()) { return true; }
        // Reading a file may sleep, and a thread killed meanwhile has a half made child to give back.
        let _finish = crate::ksync::MustFinish::new();
        let (first, last) = (va & !(PAGE - 1), (va + 3) & !(PAGE - 1));
        for page in (first..=last).step_by(PAGE) {
            match space().plan_user_page_fault(page, true) {
                FaultPlan::Done(Fault::Segv | Fault::Bus) => return true,
                FaultPlan::Done(Fault::Handled) => {}
                FaultPlan::Done(Fault::Oom) => short = true,
                FaultPlan::Read(mut p) => {
                    mm::vmm::file_retain(p.cap);
                    let mut read = None;
                    walks.paused(child, || {
                        read = match mm::vmm::file_fill(&p) {
                            Some(n) => Some((alloc::vec::Vec::new(), n)),
                            None => p.bounce().map(|mut b| {
                                let n = if p.len == 0 { 0 } else { mm::vmm::file_read(p.cap, p.pos, b.as_mut_ptr(), p.len) };
                                (b, n)
                            }),
                        };
                    });
                    let f = read.map(|(b, n)| space().install_file_fault(&p, &b, n));
                    mm::vmm::file_release(p.cap);
                    match f {
                        Some(Fault::Segv | Fault::Bus) => return true,
                        Some(Fault::Handled) => {}
                        Some(Fault::Oom) | None => short = true,
                    }
                }
                // Only for shared memory, which is stored to through the parent.
                FaultPlan::Vmo(_) | FaultPlan::Mkwrite(_) => {}
            }
            if short { break; }
        }
        if !short { tries += 1; continue; }
        // What a fault of the child would do: room in the cgroup at its limit first, then in the machine; at most 5 s.
        let now = super::monotonic_ns();
        if end == 0 { end = now + 5_000_000_000; }
        if now > end || crate::signal::fatal_signal_pending() { return false; }
        let mut again = false;
        walks.paused(child, || {
            again = crate::oom::refused_by_limit().unwrap_or_else(crate::oom::on_fault_oom);
            if again { crate::kthread::msleep(1); }
        });
        if !again { return false; }
    }
    false
}

/// Will the hold of RUN_QUEUE that was to enqueue a child of `parent` refuse it?
fn refused_locked(rq: &crate::runqueue::RunQueue, parent: u32, new_process: bool, pidns: crate::ns::NsId) -> bool {
    super::group_exiting_locked(rq, parent) || super::admit_locked(rq, new_process) != 0
        || (pidns != 0 && crate::ns::pid_dead_in_chain(pidns))
}

/// A copy-on-write copy of the parent's address space, with the mark that tells which walks over all address spaces it is up to
/// date with, and the number of holds of the parent's lock it took. Nothing is locked before or after.
/// Err: the errno of the fork. -12: no memory; what was copied is free again.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn copy_parent(parent_pid: super::Pid) -> Result<(mm::vmm::AddressSpace, crate::aswalk::ForkMark, usize), isize> {
    // ── The child's page-table root ───────────────────────────────────────
    let child_pt = unsafe { super::arch_alloc_page_table_root() };
    if child_pt == 0 {
        return Err(-12);
    }

    // ── Clone the parent's address space (COW) ────────────────────────────
    // A mutable pointer is required (not just `&`): sharing a page
    // copy-on-write means downgrading the *parent's* own page-table
    // entries to read-only too, and marking its own VmaRegions as
    // CoW-tracked, not just the child's.  Exclusive access for the
    // whole clone comes from the per-address-space busy flag, NOT the
    // run-queue lock: the clone walks and remaps every VMA and ends in
    // a TLB-shootdown broadcast, far too long to pin every other CPU's
    // scheduler loop (see sched::lock_leader_address_space).  It also
    // serializes against concurrent page faults and mm syscalls by
    // other threads of the parent, which the old
    // pointer-with-lock-dropped scheme raced with on SMP.
    //
    // Distinguish "no such task" (-3) from "kernel task without an
    // address space" (-38) before taking the lock, since the lock
    // helper folds both into None.
    let parent_tgid_for_quiesce;
    {
        let rq = super::RUN_QUEUE.lock();
        match rq.find_pid(parent_pid).and_then(|t| rq.find_pid(t.tgid)) {
            Some(leader) => {
                if leader.address_space.is_none() {
                    drop(rq);
                    mm::buddy::free(child_pt, 0);
                    return Err(-38); // kernel task → can't fork
                }
                parent_tgid_for_quiesce = leader.pid;
            }
            None => {
                drop(rq);
                mm::buddy::free(child_pt, 0);
                return Err(-3); // ESRCH
            }
        }
    }
    // Stop-the-world across the CoW clone: sibling threads with stale
    // writable TLB entries must not run between the PTE downgrades and
    // the final broadcast shootdown (see quiesce_thread_group's doc).
    let quiesced =
        super::quiesce_thread_group(parent_tgid_for_quiesce, parent_pid);
    let as_raw_ptr: *mut mm::vmm::AddressSpace =
        match super::lock_leader_address_space(parent_pid) {
            Some(p) => p,
            None => {
                if quiesced { super::unquiesce_thread_group(); }
                mm::buddy::free(child_pt, 0);
                return Err(-3); // ESRCH — task vanished since the check above
            }
        };

    crate::prof::stamp(46);
    let clone_t0 = super::monotonic_ns();
    // Chunked: drop the AS lock (and open an IRQ window) every
    // CLONE_CHUNK_PAGES pages. Siblings stay quiesced for the whole loop,
    // so only a foreign locker can touch the AS in between; the lock
    // epoch catches that and the clone restarts (a dropped partial
    // child undoes its own refcounts). From the third attempt on only a
    // change of the VMAs does that: others may lock this address space
    // all the time (`/proc`). Pages they touch in between are copied as
    // they are found; what a walk over all address spaces did meanwhile
    // is done to the child again, by a mark taken before the copy.
    const CLONE_CHUNK_PAGES: usize = 2048;
    let mut as_raw_ptr = as_raw_ptr;
    let mut root = child_pt;
    let mut restarts = 0u32;
    let mut holds = 0usize;
    let mut redo = false;
    let mut vanished = false;
    let mut early_mark = None;
    let cloned = 'outer: loop {
        let lenient = restarts >= 2;
        drop(early_mark.take());
        if lenient { early_mark = Some(crate::aswalk::ForkMark::take(unsafe { &*as_raw_ptr })); }
        let mut cur = match unsafe { mm::cow::clone_as_begin(&*as_raw_ptr, root) } { Some(c) => c, None => break 'outer None };
        let stale = loop {
            match unsafe { mm::cow::clone_as_step(&mut *as_raw_ptr, &mut cur, CLONE_CHUNK_PAGES) } {
                Ok(true) => {
                    holds += cur.steps;
                    break 'outer Some(unsafe { mm::cow::clone_as_finish(&*as_raw_ptr, cur) });
                }
                Ok(false) => {}
                // A pinned page had no frame to be copied into: fail the fork (ENOMEM);
                // dropping the half-built child undoes its references and frees its root.
                Err(mm::cow::CloneErr::Oom) => { drop(cur); break 'outer None; }
                Err(mm::cow::CloneErr::Shape) => { holds += cur.steps; restarts += 1; break cur; }
            }
            let epoch = unsafe { (*as_raw_ptr).lock_epoch.load(core::sync::atomic::Ordering::Relaxed) };
            let shape = unsafe { (*as_raw_ptr).shape() };
            unsafe { super::unlock_address_space(as_raw_ptr); }
            super::irq_window();
            // Being killed: nobody will see the child or this answer.
            if super::signal::fatal_signal_pending() { holds += cur.steps; drop(cur); vanished = true; break 'outer None; }
            as_raw_ptr = match super::lock_leader_address_space(parent_pid) {
                Some(p) => p,
                None => { holds += cur.steps; drop(cur); vanished = true; break 'outer None; }
            };
            let changed = if lenient { unsafe { (*as_raw_ptr).shape() != shape } }
                else { unsafe { (*as_raw_ptr).lock_epoch.load(core::sync::atomic::Ordering::Relaxed) != epoch.wrapping_add(1) } };
            redo = restarts < 3 && mm::failinj::fail(mm::failinj::FORK_REDO);
            let changed = changed || redo;
            if changed {
                holds += cur.steps; restarts += 1; break cur;
            }
        };
        // Restart: the child given up frees its root with everything else, so a fresh one is needed. It is taken first: then it is
        // always another page, and whoever still uses the old one is found at once, not only when the page is not given out again.
        root = unsafe { super::arch_alloc_page_table_root() };
        drop(stale);
        // Out of memory: what the child given up has just returned may do.
        if root == 0 { root = unsafe { super::arch_alloc_page_table_root() }; }
        if root == 0 {
            unsafe { super::unlock_address_space(as_raw_ptr); }
            if quiesced { super::unquiesce_thread_group(); }
            return Err(-12);
        }
        // Test only: the copy never ends on the page it began with, so that whoever still uses that one uses a free page.
        if redo && root == child_pt {
            let other = unsafe { super::arch_alloc_page_table_root() };
            if other != 0 { mm::buddy::free(root, 0); root = other; }
        }
    };
    if vanished {
        if quiesced { super::unquiesce_thread_group(); }
        return Err(-3); // ESRCH — the task exited while the clone was unlocked
    }
    // Still under the parent's `busy`: which walks over all address spaces the child is up to date with.
    let walks = early_mark.unwrap_or_else(|| crate::aswalk::ForkMark::take(unsafe { &*as_raw_ptr }));
    unsafe { super::unlock_address_space(as_raw_ptr); }
    if quiesced { super::unquiesce_thread_group(); }
    FORK_HOLDS.store(holds, core::sync::atomic::Ordering::Relaxed);
    report_large_fork(parent_tgid_for_quiesce, super::monotonic_ns().saturating_sub(clone_t0));
    // `None`: the copy given up has freed its root and every page of its own when it was dropped. A second free here would be
    // a double free, which corrupts the buddy free list.
    cloned.map(|a| (a, walks, holds)).ok_or(-12)
}

/// [`copy_parent`], and if the limit of a cgroup refused a page of it: make room there and copy again, for up to 5 s. The copy
/// itself cannot: it runs with the parent's address space locked and the other threads stopped. First only page cache goes; if that
/// was not enough, the policy of the limit decides (`oom::memcg_step`), as Linux does for the page tables of a fork.
/// Short of memory in the whole machine a fork fails at once.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn copy_parent_at_limit(parent_pid: super::Pid) -> Result<(mm::vmm::AddressSpace, crate::aswalk::ForkMark, usize), isize> {
    mm::memcg::forget_refusal();
    let (mut end, mut laps, mut ended) = (0, 0, 0);
    loop {
        let r = copy_parent(parent_pid);
        if !matches!(r, Err(-12)) { return r; }
        let Some((cg, need)) = crate::oom::take_refusal() else { return r };
        // The copy given up freed its tables, so there is room for the refused page again. What it takes to get past the same
        // place is room for all tables: about as many as the parent has. If that did not do (copies of pinned pages, others that
        // took the room), a little more each time.
        let need = need + super::proc_page_tables(parent_pid) + 1 + 64 * laps;
        laps += 1;
        if laps == 1 {
            end = super::monotonic_ns() + 5_000_000_000;
            ended = crate::oom::memcg_victim_gone(cg);
            // Whatever an earlier look found.
            mm::memcg::cache_gives(cg);
            mm::memcg::make_cache_room_of(cg, need);
        }
        // After the first refusal the count above, which is a guess, ends nobody.
        while laps > 1 {
            if super::signal::fatal_signal_pending() || super::monotonic_ns() > end { return r; }
            crate::kthread::msleep(1);
            if !mm::memcg::full(cg, need) { break; }
            // One more process has ended: copy again before the next one has to, the guess may be too high. Its last pages come
            // back a little after its address space is gone.
            let v = crate::oom::memcg_victim_gone(cg);
            if v != 0 && v != ended {
                ended = v;
                crate::kthread::msleep(10);
                break;
            }
            if !crate::oom::memcg_step(cg, need) { return r; }
        }
    }
}

/// [`fork_current`] with clone flags applied (see [`ForkOpts`]).
pub fn fork_current_with(frame_ptr: usize, opts: ForkOpts, before_enqueue: impl FnOnce(u32) -> isize, undo: impl FnOnce(u32)) -> isize {
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        let _ = (frame_ptr, opts, before_enqueue, undo);
        return -38; // ENOSYS on other architectures
    }

    {
        use crate::context::{CpuContext, UserFrame};

        if frame_ptr == 0 { return -38; }

        crate::prof::stamp(45);
        let parent_pid = super::current_pid();
        if parent_pid == 0 { return -38; }
        let pidns_target = match crate::pidns::fork_target(parent_pid, false, opts.pidns) { Ok(t) => t, Err(e) => return e };

        // Task, process and RLIMIT_NPROC limits: EAGAIN before any work.
        let adm = super::fork_admission(true, opts.start.into);
        if adm != 0 { if adm != -12 { report_limit_hit(); } return adm; }
        // ptrace(2): the event this fork is, and the box for a child that is traced as well.
        let trace_ev = if opts.untraced { 0 } else { crate::ptrace::fork_kind(opts.vfork, opts.exit_signal) };
        let mut trace_box = match crate::ptrace::fork_prepare(trace_ev) { Ok(b) => b, Err(e) => return e };
        // Every pid below pid_max in use: EAGAIN before any work.
        let child_pid = match opts.set_tid { Some(p) => p, None => match super::try_alloc_pid() { Some(p) => p, None => return -11 } };

        // ── Step 1: allocate child kernel stack ───────────────────────────────
        let stack_base_virt = match super::alloc_user_kstack() {
            Some(a) => a,
            None    => return -12, // ENOMEM
        };
        let stack_size = super::KERNEL_STACK_SIZE;

        // ── Steps 2 and 3: copy the parent's address space (COW) ──────────────
        let (child_as, mut walks, holds) = match copy_parent_at_limit(parent_pid) {
            Ok(c) => c,
            Err(e) => {
                super::free_kstack(stack_base_virt);
                return e;
            }
        };

        // The root the copy ended with: a copy that was begun anew has another one than the first.
        let child_pt = child_as.root();

        crate::prof::stamp(47);
        if crate::prof::on() { crate::prof::CTR[13].fetch_add(mm::cow::LAST_SHARED_PAGES.load(core::sync::atomic::Ordering::Relaxed) as u64, core::sync::atomic::Ordering::Relaxed); crate::prof::CTR[14].fetch_add(holds as u64, core::sync::atomic::Ordering::Relaxed); }
        // ── Step 4: copy UserFrame to top of child kernel stack ───────────────
        // The frame base becomes the child's kernel SP (ctx.sp on aarch64),
        // so it must stay 16-byte aligned: with SCTLR_EL1.SA=1 real hardware
        // (HVF) takes an SP-alignment fault on any SP-based access whose SP
        // isn't 16-byte aligned, and the raw UserFrame size (280) is not a
        // multiple of 16. QEMU TCG doesn't model this check, which masked the
        // bug. 288 also matches exception_asm.s's `sub sp, sp, #288` frame.
        const FRAME_SIZE: usize = UserFrame::ON_STACK;
        let frame_offset    = stack_size - FRAME_SIZE;
        let child_frame_ptr = (stack_base_virt + frame_offset) as *mut UserFrame;

        unsafe {
            core::ptr::copy_nonoverlapping(
                frame_ptr      as *const UserFrame,
                child_frame_ptr,
                1,
            );
        }

        // ── Step 5: build child CpuContext ────────────────────────────────────
        let mut child_ctx = CpuContext::zeroed();

        #[cfg(target_arch = "aarch64")]
        {
            extern "C" { fn ret_to_user_fork(); }
            unsafe {
                (*child_frame_ptr).x[0] = 0;           // fork returns 0 to child
                (*child_frame_ptr).pt = child_pt as u64; // child must use its own page table
                if opts.child_stack != 0 { (*child_frame_ptr).sp_el0 = opts.child_stack as u64; }
            }
            child_ctx.gregs[11] = ret_to_user_fork as *const () as u64; // LR
            child_ctx.sp = (stack_base_virt + frame_offset) as u64;
        }

        #[cfg(target_arch = "x86_64")]
        {
            extern "C" { fn fork_ret_to_user(); }
            unsafe {
                (*child_frame_ptr).rax = 0; // Return 0 to child
                if opts.child_stack != 0 { (*child_frame_ptr).rsp = opts.child_stack as u64; }
            }

            // Initial child RSP for context switch:
            // CpuContext::cpu_switch_to will 'ret' to the target address on the stack.
            // We place 'fork_ret_to_user' right below the UserFrame.
            let child_ksp_virt = (child_frame_ptr as usize).wrapping_sub(8);
            unsafe {
                let p = child_ksp_virt as *mut u64;
                p.write(fork_ret_to_user as *const () as u64);
            }
            child_ctx.rsp = child_ksp_virt as u64;
        }

        // ── Step 6: gather parent credentials ────────────────────────────────
        let (rlimits, affinity, policy);
        // One run-queue hold for all the inherited ids (this used to be nine).
        let (pmm, caps, puser, oom_adj, persona, pnet, pipc, pmnt, putsns) = {
            let rq = super::RUN_QUEUE.lock();
            match rq.find_pid(parent_pid) {
                Some(t) => (t.mm_userns.id(), t.caps, t.userns.id(), t.oom_score_adj, (t.persona, t.audit),
                            t.netns.id(), t.ipcns.id(), t.mntns.id(), t.utsns.id()),
                None => (0, crate::caps::ROOT_CAPS, 0, 0, (0, crate::audit::NONE), 0, 0, 0, 0),
            }
        };
        let pmnt = if opts.mntns != 0 { opts.mntns } else { pmnt };
        let putsns = if opts.utsns != 0 { opts.utsns } else { putsns };
        let pcgns = super::RUN_QUEUE.lock().find_pid(parent_pid)
            .map(|t| t.cgns.id()).unwrap_or(0);
        let pcgns = if opts.cgns != 0 { opts.cgns } else { pcgns };
        let pnet = if opts.netns != 0 { opts.netns } else { pnet };
        let pipc = if opts.ipcns != 0 { opts.ipcns } else { pipc };
        let (caps, puser) = if opts.userns != 0 { (crate::caps::userns_root_caps(caps[3]), opts.userns) } else { (caps, puser) };
        let (heap_start, heap_end, pid, parent_tgid, pgid, sid, uid, gid, euid, egid, suid, sgid, cwd,
             nice, (umask, fs_at), root, signal_mask, groups, altstack, no_new_privs) = {
            let rq = super::RUN_QUEUE.lock();
            if let Some(t) = rq.find_pid(parent_pid) {
                let leader = rq.find_pid(t.tgid).unwrap_or(t);
                rlimits = leader.rlimits;
                affinity = t.affinity;
                    policy = t.sched;
                let (hs, he) = leader.address_space.as_ref()
                    .map(|a| (a.heap_start, a.heap_end))
                    .unwrap_or((0, 0));
                (hs, he, t.pid, t.tgid, t.pgid, t.sid,
                 t.uid, t.gid, t.euid, t.egid, t.suid, t.sgid, t.cwd.clone(),
                 t.priority, (t.umask, t.fs_at), t.root.clone(), t.signal_mask, (t.ngroups, t.groups),
                 (t.altstack_sp, t.altstack_size, t.altstack_flags),
                 (t.no_new_privs, t.fsuid, t.fsgid, t.dumpable))
            } else {
                // `child_as` owns `child_pt` and is dropped on this return,
                // which frees it; an explicit free here would double it.
                super::free_kstack(stack_base_virt);
                return -3;
            }
        };

        // A new mount namespace has copies of the mounts: what the parent holds is not on them.
        let (cwd, root) = if opts.mntns != 0 { (super::own_fs_path(cwd), super::own_fs_path(root)) } else { (cwd, root) };

        // fork() duplicates the whole process, TLS included — unlike
        // clone_thread's fresh `child_tls`, the child must keep running with
        // the exact same TLS base the parent had at the moment of the fork
        // syscall. child_ctx started at CpuContext::zeroed(), so without
        // this the child's first #[thread_local] access (errno, etc.) reads
        // through a null TLS base and faults.
        //
        // The live register is the only source of truth on both architectures:
        // user mode sets it without the kernel noticing (`msr tpidr_el0` on
        // AArch64, `wrfsbase` on x86-64, where CR4.FSGSBASE is on). Linux
        // saves the register first, too (`current_save_fsgs`). A copy kept in
        // the Task gave the child a stale or null TLS base.
        let tls_base = opts.tls.unwrap_or_else(crate::context::current_tls_base);
        #[cfg(target_arch = "x86_64")]
        { child_ctx.fs_base = tls_base; child_ctx.gs_base = crate::context::current_gs_base(); }
        #[cfg(target_arch = "aarch64")]
        { child_ctx.tpidr_el0 = tls_base; }

        crate::prof::stamp(48);
        // ── Step 7: build and enqueue child task ──────────────────────────────

        let mut child = task::Task::new_kernel(
            child_pid, 0, stack_base_virt, stack_size, child_pt,
        );
        child.ctx           = child_ctx;
        child_as.owner_tgid.store(child_pid as usize, core::sync::atomic::Ordering::Relaxed);
        child.address_space = Some(alloc::sync::Arc::new(child_as));
        child.ppid          = pid;
        child.tgid          = child_pid;
        child.pgid          = pgid;
        child.sid           = sid;
        child.affinity      = affinity;
        child.uid           = uid;
        child.gid           = gid;
        child.euid          = euid;
        child.caps          = caps;
        child.oom_score_adj = oom_adj; (child.persona, child.audit) = persona;
        child.userns        = crate::ns::NsRef::get(puser);
        child.mm_userns     = crate::ns::NsRef::get(pmm);
        child.pidns         = crate::ns::NsRef::get(pidns_target);
        child.pidns_child   = crate::ns::NsRef::get(pidns_target);
        child.netns         = crate::ns::NsRef::get(pnet);
        child.ipcns         = crate::ns::NsRef::get(pipc);
        child.mntns         = crate::ns::NsRef::get(pmnt);
        child.utsns         = crate::ns::NsRef::get(putsns);
        child.cgns          = crate::ns::NsRef::get(pcgns);
        child.egid          = egid;
        child.suid          = suid;
        child.sgid          = sgid;
        child.ngroups       = groups.0;
        child.groups        = groups.1;
        (child.no_new_privs, child.fsuid, child.fsgid, child.dumpable) = no_new_privs;
        child.rlimits       = rlimits;
        child.heap_start    = heap_start;
        child.heap_end      = heap_end;
        // The child starts in the parent's cwd (a shared, immutable Arc;
        // `set_cwd` in either one swaps in its own). `Task::new_kernel` puts
        // every task at "/", so without this `cd /tmp; prog a.txt` resolved
        // to "/a.txt" in the child.
        child.cwd           = cwd;
        // POSIX: a child inherits the parent's nice value. `Task::new_*` builds
        // every task at nice 0, so without this a `nice -n 10 sh -c ...` lost
        // the niceness at the first fork — i.e. for everything the shell
        // actually ran.
        (child.sched, child.priority) = policy.child(nice);
        child.weight        = child.sched.weight(child.priority);
        // umask is inherited too. Task::new_* hardcodes 0o022, so a child of a
        // process that had set its own mask silently reverted to the default.
        child.umask         = umask;
        // A chrooted parent's children stay in the jail.
        child.root          = root;
        child.fs_at         = fs_at;
        // POSIX fork(2): the child inherits the calling *thread's* signal
        // mask and the process's signal dispositions; only the pending set
        // starts empty (which `Task::new_kernel` already guarantees).
        //
        // Both used to be reset here. The mask reset broke the standard
        // "block SIGTERM/SIGINT in main, then spawn workers + signalfd"
        // pattern (tokio's signal driver, D-Bus daemons): every child and
        // worker came up with an empty mask, so the signal the parent had
        // carefully blocked killed the child instead of reaching the
        // signalfd. The disposition reset meant a SIG_IGN set by the parent
        // (a `nohup`-style SIGHUP, Rust std's SIGPIPE) never reached the
        // child, and a handler installed before fork was silently gone in a
        // child that did not exec.
        child.set_signal_mask(signal_mask);
        inherit_signal_actions(&mut child, parent_tgid);
        if opts.start.clear_sighand { clear_handlers(&mut child); }
        // sigaltstack(2): "A child created via fork(2) inherits a copy of its
        // parent's alternate signal stack settings" — the child's memory is a
        // copy, so the same address is valid there. (A CLONE_VM thread starts
        // with none; see clone_thread. execve resets it; see
        // reset_handlers_on_exec.)
        child.altstack_sp    = altstack.0;
        child.altstack_size  = altstack.1;
        child.altstack_flags = altstack.2;
        // rseq(2): fork inherits the calling thread's registration (same
        // address in the copied memory); a CLONE_VM child does not (see
        // clone_thread, which leaves it unregistered).
        child.rseq           = crate::rseq::current_registration();
        child.vfork_pending  = opts.vfork;

        // On another table than its own the child would write to pages that belong to somebody else: no child is better.
        let own = child.address_space.as_ref().map_or(0, |a| a.root());
        #[cfg(target_arch = "aarch64")]
        let framed = unsafe { (*child_frame_ptr).pt as usize };
        #[cfg(not(target_arch = "aarch64"))]
        let framed = own;
        if child.page_table != own || framed != own {
            crate::irqctx::raw_log("[FORK] the child's page table is not that of its address space; refused, parent ");
            crate::irqctx::raw_dec(parent_pid as u64);
            crate::irqctx::raw_log("\n");
            assert!(!crate::irqctx::strict_boot(), "fork: a child on a wrong page table");
            drop(child);
            super::free_kstack(stack_base_virt);
            return -12;
        }

        // The child is a new process (its tgid == child_pid); inherit the
        // parent's /proc/self/exe path until it execs.
        super::inherit_exe_path(parent_tgid, child_pid);

        // Give the caller its chance to set up per-child kernel state (VFS
        // fd table) while the child is still invisible to other CPUs.
        let unborn = Unborn::new(child_pid, undo);
        let e = before_enqueue(child_pid);
        if e < 0 {
            drop(child);
            super::free_kstack(stack_base_virt);
            return e;
        }
        if crate::asfree::any_armed() { crate::asfree::fork_hold(parent_tgid); crate::killcheck::fork_point(parent_tgid); }

        // The tid words. The parent's is stored after the copy, so the child does not see it in memory that is not shared.
        let own = (opts.ptid, child_pid);
        let mut shared = (0, 0);
        if opts.set_ctid != 0 {
            // The child's own view: 1 when it is about to become a namespace init.
            let v = if pidns_target != 0 && crate::ns::pid_init(pidns_target) == 0 { 1 } else { child_pid };
            let mut stored = true;
            if let Some(a) = child.address_space.as_ref() {
                // Shared memory is stored to through the parent: a file's page may need its filesystem first, and the
                // walks over all address spaces do not find the child yet.
                match a.find(opts.set_ctid).map(|r| r.map_flags & mm::vmm::MAP_SHARED != 0) {
                    Some(true) => shared = (opts.set_ctid, v),
                    Some(false) => stored = store_in_child(&mut walks, a, opts.set_ctid, &v.to_ne_bytes()),
                    None => {}
                }
            }
            if !stored {
                drop(child);
                super::free_kstack(stack_base_virt);
                return -12;
            }
        }
        child.clear_child_tid = opts.clear_ctid;
        let mut words = TidWords::new([own, shared]);

        crate::prof::stamp(49);
        child.exit_signal = opts.exit_signal;
        let (mut protected, mut zaps) = (false, 0u32);
        let mut rq = loop {
            let rq = super::lock_rq_room(1);
            use crate::aswalk::{Kind, FORKS_REDONE};
            let protect = !protected && walks.missed(Kind::Protect);
            let zap = zaps < 8 && walks.missed(Kind::Zap);
            if !(protect || zap) {
                if refused_locked(&rq, parent_pid, true, pidns_target) || words.store() { break rq; }
                drop(rq);
                let mut ready = false;
                match child.address_space.as_ref() {
                    Some(a) => walks.paused(a, || ready = words.page_in()),
                    None => ready = words.page_in(),
                }
                if !ready {
                    drop(child);
                    super::free_kstack(stack_base_virt);
                    return -12;
                }
                continue;
            }
            // A write-back or a truncate went through all processes while this child was in none of them. Do to the
            // whole child what the walk did to its pages. After that no write-back has anything to do in it; a truncate
            // begun since can have left private copies past a newer end, so that one is looked for again (bounded).
            drop(rq);
            if zap { walks.renew(Kind::Zap); }
            if let Some(a) = child.address_space.as_ref() {
                // SAFETY: nobody else can reach the child's space: it is in no slot and never ran.
                let a = unsafe { &mut *(alloc::sync::Arc::as_ptr(a) as *mut mm::vmm::AddressSpace) };
                if protect { a.wrprotect_all_cached(); }
                if zap { a.zap_all_refaultable(); }
            }
            protected |= protect;
            zaps += zap as u32;
            if protect { FORKS_REDONE[Kind::Protect as usize].fetch_add(1, core::sync::atomic::Ordering::Relaxed); }
            if zap { FORKS_REDONE[Kind::Zap as usize].fetch_add(1, core::sync::atomic::Ordering::Relaxed); }
        };
        if opts.share_fs { join_fs_group(&mut rq, parent_pid, &mut child); }
        if let Some(p) = rq.find_pid(parent_pid) {
            child.seccomp.inherit_from(&p.seccomp);
            child.landlock = p.landlock.clone();
            child.exec_id = p.exec_id;
            child.parent_exec_id = p.exec_id;
        }
        if opts.sibling { join_siblings(&rq, parent_pid, &mut child); }
        crate::ptrace::fork_link(&mut rq, parent_pid, &mut child, trace_ev, &mut trace_box);
        if super::group_exiting_locked(&rq, parent_pid) {
            // Lane exitexec: see `group_exiting_locked`.
            drop(rq);
            drop(child);
            super::free_kstack(stack_base_virt);
            return -4; // EINTR: the caller never returns to user space
        }
        if super::admit_locked(&rq, true) != 0 {
            // Lost a race for the last slot to another CPU's fork. Dropping
            // the child (after the lock) releases its address space and
            // `child_pt`; the kernel stack is not owned by the Task.
            drop(rq);
            drop(child);
            report_task_table_full();
            super::free_kstack(stack_base_virt);
            return -11; // EAGAIN
        }
        // Re-check under the RUN_QUEUE hold: zap sets pid_dead before it takes
        // the lock, so every child is either seen by zap's collect or refused.
        if pidns_target != 0 && crate::ns::pid_dead_in_chain(pidns_target) {
            drop(rq);
            drop(child);
            super::free_kstack(stack_base_virt);
            return -12; // ENOMEM
        }
        let e = crate::cgroup::join_parent(&rq, parent_pid, &mut child, opts.start.into);
        if e != 0 {
            drop(rq);
            drop(child);
            super::free_kstack(stack_base_virt);
            return e; // EAGAIN: pids.max
        }
        let killed = crate::cgroup::killed(&child);
        crate::pidns::claim_init(pidns_target, child_pid);
        if !rq.enqueue(child) {
            if pidns_target != 0 { crate::ns::set_pid_dead(pidns_target); }
            drop(rq);
            report_task_table_full();
            // A failed `enqueue` drops the `Box<Task>` it was handed, which
            // drops the child's address-space Arc and frees `child_pt`. The
            // kernel stack is not owned by the Task (the reaper frees it
            // explicitly), so it — and only it — is freed here.
            super::free_kstack(stack_base_virt);
            return -11; // EAGAIN
        }
        // The caller's cgroup is being killed: a child nobody has listed goes with it.
        if killed { let _ = super::post_signal_process(&mut rq, child_pid, 9, crate::task::SigInfo::KERNEL); }
        drop(rq);
        unborn.born();
        crate::cgroup::freeze_started(child_pid, opts.start.into);
        drop(walks); // the child is where a walk finds it; the wait below may last for ever
        super::wake_up_an_idle_cpu();
        crate::prof::stamp(50);

        // CLONE_VFORK without CLONE_VM: the child has its own copy of the
        // memory, but the parent still waits for its exec or exit (Linux).
        crate::ptrace::fork_event(frame_ptr, trace_ev, child_pid);
        if opts.vfork {
            vfork_wait(child_pid);
            crate::ptrace::vfork_done(frame_ptr, child_pid);
        }

        child_pid as isize
    }
}

/// Park the calling (parent) task until `child_pid` stops borrowing its
/// address space: the child exec'd or exited (`vfork_complete` / the exit
/// paths wake VFORK_WAIT_CHANNEL). Three-phase so a release that lands
/// between the check and the park is not lost. Signals do not interrupt this
/// wait — Linux holds them too while the child borrows the address space —
/// but a kill does (`TASK_KILLABLE`): the space lives on with the child.
fn vfork_wait(child_pid: u32) {
    let pending = |child_pid| {
        let rq = super::RUN_QUEUE.lock();
        match rq.find_pid(child_pid) {
            Some(t) => t.vfork_pending,
            None    => false, // already reaped — definitely done
        }
    };
    while pending(child_pid) {
        super::block_on_port_prepare(super::VFORK_WAIT_CHANNEL);
        if !pending(child_pid) || (!super::current_sig_quiet() && super::signal::fatal_signal_pending()) { super::block_on_port_cancel(); break; }
        super::block_on_port_commit();
    }
}

/// Spawn a new thread sharing the current process's virtual address space.
///
/// `ptid` is the `CLONE_PARENT_SETTID` word: the child's tid is stored there,
/// in the shared address space, before the child becomes runnable. musl's
/// `pthread_create` relies on it for `new->tid` — it never assigns the
/// clone() return value itself — and `__tl_lock` keys the thread-list lock on
/// `__pthread_self()->tid`. A thread left with tid 0 treats a free lock
/// (value 0) as one it already holds recursively, bumping the process-wide
/// `tl_lock_count` without acquiring; when that thread exits (`pthread_exit`
/// takes the lock and leaves it for the kernel's CLEARTID to release) the
/// count stays high, the next real `__tl_lock`/`__tl_unlock` pair by the
/// main thread decrements the count instead of storing 0, and the lock is
/// held by the main thread forever. The first `fork()` from another thread
/// then parks in `__tl_lock` holding `__malloc_lock`, and the process wedges
/// — cosmic-comp's first keybinding spawn.
///
/// `before_enqueue` and `undo` mirror `fork_current`'s: the first runs
/// with the child's PID after construction but before the child is made
/// runnable, so the caller can duplicate per-process kernel-side state (the
/// VFS fd table) with no window for the child to run a syscall against a
/// table that doesn't exist yet. Only used for the non-`CLONE_THREAD`
/// (vfork-style) case in practice — see the call in `clone_thread`'s body.
pub fn clone_thread(
    flags:       usize,
    set_tid:     Option<u32>,
    child_stack: usize,
    #[allow(unused_variables)]
    tls:         usize,
    ptid:        usize,
    ctid:        usize,
    frame_ptr:   usize,
    mntns:       crate::ns::NsId,
    start:       ChildStart,
    before_enqueue: impl FnOnce(u32) -> isize,
    undo:        impl FnOnce(u32),
) -> isize {
    #[allow(dead_code)]
    const CLONE_SETTLS:         usize = 0x0008_0000;
    const CLONE_THREAD:         usize = 0x0001_0000;
    const CLONE_PARENT:         usize = 0x0000_8000;
    const CLONE_VM:             usize = 0x0000_0100;
    const CLONE_PARENT_SETTID:  usize = 0x0010_0000;
    const CLONE_CHILD_SETTID:   usize = 0x0100_0000;
    const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
    const CLONE_VFORK:          usize = 0x0000_4000;
    const CLONE_FS:             usize = 0x0000_0200;
    const CLONE_UNTRACED:       usize = 0x0080_0000;

    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        let _ = (flags, set_tid, child_stack, tls, ptid, ctid, frame_ptr);
        return -38; // ENOSYS
    }

    {
        use crate::context::{CpuContext, UserFrame};

        if frame_ptr == 0 { return -38; }

        let parent_pid = super::current_pid();
        if parent_pid == 0 { return -38; }
        let pidns_target = match crate::pidns::fork_target(parent_pid, flags & CLONE_THREAD != 0, 0) { Ok(t) => t, Err(e) => return e };

        // Task, process and RLIMIT_NPROC limits: EAGAIN before any work.
        let adm = super::fork_admission(flags & CLONE_THREAD == 0, start.into);
        if adm != 0 { if adm != -12 { report_limit_hit(); } return adm; }
        let trace_ev = if flags & CLONE_UNTRACED != 0 { 0 } else { crate::ptrace::fork_kind(flags & CLONE_VFORK != 0, flags as u8) };
        let mut trace_box = match crate::ptrace::fork_prepare(trace_ev) { Ok(b) => b, Err(e) => return e };
        let child_pid = match set_tid { Some(p) => p, None => match super::try_alloc_pid() { Some(p) => p, None => return -11 } };

        // ── Allocate child kernel stack ───────────────────────────────────────
        let stack_base_virt = match super::alloc_user_kstack() {
            Some(a) => a,
            None    => return -12, 
        };
        let stack_size = super::KERNEL_STACK_SIZE;

        // ── Copy parent's UserFrame to top of child kernel stack ──────────────
        // Round up to keep the child's kernel SP 16-byte aligned — see the
        // matching comment in fork_current (SCTLR_EL1.SA fault under HVF).
        const FRAME_SIZE: usize = UserFrame::ON_STACK;
        let frame_offset    = stack_size - FRAME_SIZE;
        let child_frame_ptr = (stack_base_virt + frame_offset) as *mut UserFrame;

        unsafe {
            core::ptr::copy_nonoverlapping(
                frame_ptr as *const UserFrame,
                child_frame_ptr,
                1,
            );
        }

        // ── Build child CpuContext ────────────────────────────────────────────
        let mut child_ctx = CpuContext::zeroed();
        // Real Linux clone() always inherits the caller's *current* TLS base
        // into the child; CLONE_SETTLS only *overrides* it with a caller-
        // supplied one, it's never the difference between "some TLS" and
        // "no TLS" (see the same step in fork_current,
        // which covers the CLONE_VM-clear fork() case). Forcing 0 here for
        // any clone() that omits CLONE_SETTLS broke vfork()-style spawns —
        // musl's Command::spawn() posix_spawn fast path calls
        // clone(CLONE_VM|CLONE_VFORK|SIGCHLD) with no TLS args at all,
        // expecting the child to keep running with the parent's live TLS
        // block (e.g. for errno) until it execve()s or _exit()s. Zeroing it
        // null-derefs on the child's very first thread-local access.
        // The register, not a copy in the Task: see `current_tls_base`.
        let child_tls = if flags & CLONE_SETTLS != 0 { tls as u64 } else { crate::context::current_tls_base() };

        #[cfg(target_arch = "aarch64")]
        {
            extern "C" { fn ret_to_user_fork(); }
            unsafe {
                (*child_frame_ptr).x[0] = 0;
                if child_stack != 0 { (*child_frame_ptr).sp_el0 = child_stack as u64; }
            }
            child_ctx.gregs[11] = ret_to_user_fork as *const () as u64; // LR
            child_ctx.sp        = (stack_base_virt + frame_offset) as u64;
            child_ctx.tpidr_el0 = child_tls;
        }

        #[cfg(target_arch = "x86_64")]
        {
            extern "C" { fn fork_ret_to_user(); }
            unsafe {
                (*child_frame_ptr).rax = 0;
                if child_stack != 0 { (*child_frame_ptr).rsp = child_stack as u64; }
            }

            // Initial child RSP for context switch
            let child_ksp = (child_frame_ptr as usize).wrapping_sub(8);
            unsafe {
                let p = child_ksp as *mut u64;
                p.write(fork_ret_to_user as *const () as u64);
            }
            child_ctx.rsp = child_ksp as u64;
            child_ctx.fs_base = child_tls;
            // A thread starts with its creator's GS base, as on Linux.
            child_ctx.gs_base = crate::context::current_gs_base();
        }
        if let Some((entry, arg)) = start.entry {
            // SAFETY: the new thread's own frame, which nobody else sees yet.
            #[cfg(target_arch = "aarch64")]
            unsafe { (*child_frame_ptr).elr_el1 = 0; (*child_frame_ptr).sp_el0 = 0; }
            // SAFETY: as above.
            #[cfg(target_arch = "x86_64")]
            unsafe { (*child_frame_ptr).rip = 0; (*child_frame_ptr).rsp = 0; }
            let c = CpuContext::new_task_with_arg(entry as *const () as usize, arg, child_frame_ptr as usize);
            #[cfg(target_arch = "aarch64")]
            { child_ctx.gregs = c.gregs; child_ctx.sp = c.sp; }
            #[cfg(target_arch = "x86_64")]
            { let (fs, gs) = (child_ctx.fs_base, child_ctx.gs_base); child_ctx = c; child_ctx.fs_base = fs; child_ctx.gs_base = gs; }
        }

        // ── Collect parent credentials and page table ─────────────────────────
        let (rlimits, affinity, policy);
        let pmm = super::RUN_QUEUE.lock().find_pid(parent_pid).map(|t| t.mm_userns.id()).unwrap_or(0);
        let (caps, puser) = super::RUN_QUEUE.lock().find_pid(parent_pid)
            .map(|t| (t.caps, t.userns.id())).unwrap_or((crate::caps::ROOT_CAPS, 0));
        let (oom_adj, persona) = super::RUN_QUEUE.lock().find_pid(parent_pid).map(|t| (t.oom_score_adj, (t.persona, t.audit))).unwrap_or((0, (0, crate::audit::NONE)));
        let (pnet, pipc) = super::RUN_QUEUE.lock().find_pid(parent_pid)
            .map(|t| (t.netns.id(), t.ipcns.id())).unwrap_or((0, 0));
        let pmnt = super::RUN_QUEUE.lock().find_pid(parent_pid).map(|t| t.mntns.id()).unwrap_or(0);
        // CLONE_NEWNS|CLONE_VM (not a thread): the child starts in the new tree.
        let pmnt = if mntns != 0 { mntns } else { pmnt };
        let putsns = super::RUN_QUEUE.lock().find_pid(parent_pid).map(|t| t.utsns.id()).unwrap_or(0);
        let pcgns = super::RUN_QUEUE.lock().find_pid(parent_pid)
            .map(|t| t.cgns.id()).unwrap_or(0);
        let (page_table, parent_tgid, pgid, sid, uid, gid, euid, egid, suid, sgid, heap_start, heap_end,
             cwd, leader_as, nice, (umask, fs_at), root, signal_mask, groups,
             no_new_privs) = {
            let rq = super::RUN_QUEUE.lock();
            match rq.find_pid(parent_pid) {
                Some(t) => {
                    let leader = rq.find_pid(t.tgid).unwrap_or(t);
                    rlimits = leader.rlimits;
                    affinity = t.affinity;
                    policy = t.sched;
                    let (hs, he) = leader.address_space.as_ref()
                        .map(|a| (a.heap_start, a.heap_end))
                        .unwrap_or((0, 0));
                    // Cheap Arc clone (refcount bump) — handed to every
                    // child below, CLONE_THREAD siblings included (see the
                    // note at the assignment).
                    (t.page_table, t.tgid, t.pgid, t.sid,
                     t.uid, t.gid, t.euid, t.egid, t.suid, t.sgid, hs, he, t.cwd.clone(),
                     leader.address_space.clone(), t.priority, (t.umask, t.fs_at), t.root.clone(),
                     t.signal_mask, (t.ngroups, t.groups),
                     (t.no_new_privs, t.fsuid, t.fsgid, t.dumpable))
                }
                None => {
                    super::free_kstack(stack_base_virt);
                    return -3; // ESRCH
                }
            }
        };


        // The tid words (CLONE_PARENT_SETTID, CLONE_CHILD_SETTID) are stored before the child is enqueued, so neither side
        // can observe a stale one: under CLONE_VM the parent's store is the child's view too. The child's own number is
        // 1 when it is about to become a namespace init, and comes second, as on Linux.
        let mut words = TidWords::new([
            (if flags & CLONE_PARENT_SETTID != 0 { ptid } else { 0 }, child_pid),
            (if flags & CLONE_CHILD_SETTID != 0 { ctid } else { 0 },
             if pidns_target != 0 && crate::ns::pid_init(pidns_target) == 0 { 1 } else { child_pid }),
        ]);

        // ── Build and enqueue child task ──────────────────────────────────────
        let mut child = task::Task::new_kernel(
            child_pid, 0, stack_base_virt, stack_size, page_table,
        );
        child.ctx        = child_ctx;
        child.ppid       = parent_pid;
        child.tgid       = if flags & CLONE_THREAD != 0 { parent_tgid } else { child_pid };
        // Every child aliases the same Arc — not a copy: the whole point of
        // CLONE_VM is that parent and child share one address space until
        // the child execve()s or exits.
        //
        // Vfork-style children (CLONE_VM without CLONE_THREAD — musl/std's
        // Command::spawn fast path) get their own tgid above, so they can't
        // ride the leader's tgid lookup (see lock_leader_address_space);
        // without their own reference any real page fault the child takes
        // hit "no address space for faulting task" and killed it.
        //
        // CLONE_THREAD siblings hold a reference too, and that is what keeps
        // `kill -9` of a threaded process from tearing the page tables out
        // from under a thread still executing on another CPU. Only the
        // leader used to own the space; a non-leader thread running the
        // group kill (`exit_group` from whichever thread the signal landed
        // on) could reap the leader while it, and other siblings, were still
        // running on those tables — a freed root under a live CPU. The
        // space is now freed when the *last* thread's Task drops, which the
        // scheduler only does once that thread is off its CPU (x86_64: and
        // the CPU has reloaded the kernel CR3; aarch64: it walks the zero root,
        // see `reap_close_space`).
        child.address_space = leader_as;
        child.pgid       = pgid;
        child.sid        = sid;
        child.affinity   = affinity;
        child.uid        = uid;  child.gid  = gid;
        child.euid       = euid; child.egid = egid;
        child.caps       = caps;
        child.oom_score_adj = oom_adj; (child.persona, child.audit) = persona;
        child.userns     = crate::ns::NsRef::get(puser);
        child.mm_userns  = crate::ns::NsRef::get(pmm);
        child.pidns      = crate::ns::NsRef::get(pidns_target);
        child.pidns_child = crate::ns::NsRef::get(pidns_target);
        child.netns      = crate::ns::NsRef::get(pnet);
        child.ipcns      = crate::ns::NsRef::get(pipc);
        child.mntns      = crate::ns::NsRef::get(pmnt);
        child.utsns      = crate::ns::NsRef::get(putsns);
        child.cgns       = crate::ns::NsRef::get(pcgns);
        child.suid       = suid; child.sgid = sgid;
        child.ngroups    = groups.0; child.groups = groups.1;
        (child.no_new_privs, child.fsuid, child.fsgid, child.dumpable) = no_new_privs;
        child.rlimits    = rlimits;
        child.heap_start = heap_start;
        child.heap_end   = heap_end;
        // See fork_current: the cwd is inherited.
        child.cwd        = cwd;
        // See fork_current: nice is inherited. On Linux it is per-thread, so a
        // new thread starts at its creator's value rather than the group's.
        (child.sched, child.priority) = policy.child(nice);
        child.weight     = child.sched.weight(child.priority);
        child.umask      = umask;
        child.root       = root;
        child.fs_at      = fs_at;
        // A new thread starts with its creator's signal mask (POSIX
        // pthread_create), and so does a vfork-style child (fork semantics).
        // Dispositions live on the thread-group leader, so a CLONE_THREAD
        // sibling's own table is never consulted and stays at the default;
        // a non-CLONE_THREAD child is a new process and copies them like
        // fork_current does.
        child.set_signal_mask(signal_mask);
        if flags & CLONE_THREAD == 0 {
            inherit_signal_actions(&mut child, parent_tgid);
            if start.clear_sighand { clear_handlers(&mut child); }
        } else {
            child.signal_actions = [DEFAULT_SIGACTION; 64];
        }
        if start.entry.is_some() {
            child.io_worker = true;
            child.set_signal_mask(!(1 << (crate::signal::SIGKILL - 1) | 1 << (crate::signal::SIGSTOP - 1)));
        }
        child.vfork_pending = flags & CLONE_VFORK != 0;
        if flags & CLONE_CHILD_CLEARTID != 0 {
            child.clear_child_tid = ctid;
        }

        // Give the caller its chance to set up per-child kernel state (VFS
        // fd table) while the child is still invisible to other CPUs — same
        // SMP race fork_current's doc comment describes: another CPU could
        // otherwise dispatch the child immediately and lose the race against
        // its own first fd-allocating syscall.
        // A non-CLONE_THREAD clone is a new process (own tgid) — inherit the
        // parent's /proc/self/exe path; CLONE_THREAD siblings share it by tgid.
        if flags & CLONE_THREAD == 0 {
            super::inherit_exe_path(parent_tgid, child_pid);
        }
        let unborn = Unborn::new(child_pid, undo);
        let e = before_enqueue(child_pid);
        if e < 0 {
            drop(child);
            super::free_kstack(stack_base_virt);
            return e;
        }

        // A new process reports its exit with the CSIGNAL byte (SIGCHLD for
        // fork/vfork, anything for clone, 0 for none); a thread never does.
        child.mm_borrowed = flags & CLONE_THREAD == 0 && flags & CLONE_VM != 0;
        child.exit_signal = if flags & CLONE_THREAD == 0 { (flags & 0xff) as u8 } else { 0 };
        let mut rq = loop {
            let rq = super::lock_rq_room(1);
            if refused_locked(&rq, parent_pid, flags & CLONE_THREAD == 0, pidns_target) || words.store() { break rq; }
            drop(rq);
            if !words.page_in() {
                drop(child);
                super::free_kstack(stack_base_virt);
                return -12;
            }
        };
        if flags & CLONE_FS != 0 { join_fs_group(&mut rq, parent_pid, &mut child); }
        if let Some(p) = rq.find_pid(parent_pid) {
            child.seccomp.inherit_from(&p.seccomp);
            child.landlock = p.landlock.clone();
            child.exec_id = p.exec_id;
            child.parent_exec_id = if flags & CLONE_THREAD == 0 { p.exec_id } else { p.parent_exec_id };
        }
        if flags & (CLONE_PARENT | CLONE_THREAD) == CLONE_PARENT { join_siblings(&rq, parent_pid, &mut child); }
        crate::ptrace::fork_link(&mut rq, parent_pid, &mut child, trace_ev, &mut trace_box);
        if super::group_exiting_locked(&rq, parent_pid) {
            // Lane exitexec: see `group_exiting_locked`.
            drop(rq);
            drop(child);
            super::free_kstack(stack_base_virt);
            return -4; // EINTR: the caller never returns to user space
        }
        if super::admit_locked(&rq, flags & CLONE_THREAD == 0) != 0 {
            drop(rq);
            drop(child);
            report_task_table_full();
            super::free_kstack(stack_base_virt);
            return -11; // EAGAIN
        }
        // Re-check under the RUN_QUEUE hold: zap sets pid_dead before it takes
        // the lock, so every child is either seen by zap's collect or refused.
        if pidns_target != 0 && crate::ns::pid_dead_in_chain(pidns_target) {
            drop(rq);
            drop(child);
            super::free_kstack(stack_base_virt);
            return -12; // ENOMEM
        }
        let e = crate::cgroup::join_parent(&rq, parent_pid, &mut child, start.into);
        if e != 0 {
            drop(rq);
            drop(child);
            super::free_kstack(stack_base_virt);
            return e; // EAGAIN: pids.max
        }
        let killed = crate::cgroup::killed(&child);
        crate::pidns::claim_init(pidns_target, child_pid);
        if !rq.enqueue(child) {
            if pidns_target != 0 { crate::ns::set_pid_dead(pidns_target); }
            drop(rq);
            report_task_table_full();
            super::free_kstack(stack_base_virt);
            return -11; // EAGAIN
        }
        // The caller's cgroup is being killed: a child nobody has listed goes with it.
        if killed && flags & CLONE_THREAD == 0 { let _ = super::post_signal_process(&mut rq, child_pid, 9, crate::task::SigInfo::KERNEL); }
        drop(rq);
        unborn.born();
        crate::cgroup::freeze_started(child_pid, start.into);
        super::wake_up_an_idle_cpu();

        // CLONE_VFORK: suspend the parent until the child execve()s or
        // exits. Under CLONE_VM the child shares this address space — musl's
        // posix_spawn even runs it on a buffer inside the parent's stack
        // frame — so letting the parent run early means both sides corrupt
        // each other's stack. No EINTR here: vfork isn't restartable.
        crate::ptrace::fork_event(frame_ptr, trace_ev, child_pid);
        if flags & CLONE_VFORK != 0 {
            vfork_wait(child_pid);
            crate::ptrace::vfork_done(frame_ptr, child_pid);
        }

        child_pid as isize
    }
}
