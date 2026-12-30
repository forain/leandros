# Kernel invariants

The hard rules the kernel depends on, each with its reason. Breaking most of them gives no error: the machine freezes without output, answers wrongly, or corrupts memory that fails much later somewhere else. They are checked in review and, where possible, by a test or a build step. The project-wide principles behind them are in [overview/design-principles.md](../overview/design-principles.md).

## The rules at a glance

| # | Rule | Enforced by |
|---|---|---|
| 1 | [Never touch user memory under an IRQ-off spinlock](#never-touch-user-memory-under-an-irq-off-spinlock) | Review; `uptrtest`; fault-tolerant `uaccess` copies |
| 2 | [Publish `Blocked` before checking the condition](#publish-blocked-before-checking-the-condition) | The shared three-phase helpers; `smpwaketest`, `racetest` |
| 3 | [Never yield, park or sleep while holding a `spin::Mutex`](#never-yield-park-or-sleep-while-holding-a-spinmutex) | `[KSYNC] sleep in atomic context`; `ksync.atomic_sleep=strict` in the test harness |
| 4 | [IRQ context and tick hooks are `try_lock`-only](#irq-context-and-tick-hooks-are-try_lock-only) | Review; the watchdog names the lock; `ktest=gpulock` |
| 5 | [No file I/O under a filesystem or address-space lock](#no-file-io-under-a-filesystem-or-address-space-lock) | Prefault before the lock; unlocked fault reads |
| 6 | [No `unsafe` globals beyond boot and per-CPU state](#no-unsafe-globals-beyond-boot-and-per-cpu-state) | Review |
| 7 | [Checked arithmetic at memory boundaries](#checked-arithmetic-at-memory-boundaries) | Review |
| 8 | [Time conversions never make a wait early](#time-conversions-never-make-a-wait-early) | `timertest`, `polltest` |
| 9 | [Kernel stacks are 128 KiB, guarded, and policed](#kernel-stacks-are-128-kib-guarded-and-policed) | `check-stack-frames.py` (build), guard page, canary |
| 10 | [The kernel uses no FP/SIMD](#the-kernel-uses-no-fpsimd) | Soft-float target specs |
| 11 | [Detach a task's page table before it can be freed](#detach-a-tasks-page-table-before-it-can-be-freed) | Scheduler switch-back path; `killmt exec_root` |
| 12 | [Debug output is gated and off by default](#debug-output-is-gated-and-off-by-default) | `const …: bool = false` flags |
| 13 | [An errno names its cause, and a full table says so](#an-errno-names-its-cause-and-a-full-table-says-so) | `enomem_site`, ungated "FULL" lines |
| 14 | [Fatal faults end the whole thread group](#fatal-faults-end-the-whole-thread-group) | Arch fault handlers; `killmt` |
| 15 | [Both architectures, release builds, real round trips](#both-architectures-release-builds-real-round-trips) | Project practice |
| 16 | [Every readiness change issues a matching poll wake](#every-readiness-change-issues-a-matching-poll-wake) | `epolltest` (both `epoll.ready` modes) |
| 17 | [Every write that creates signal work kicks the signal hint](#every-write-that-creates-signal-work-kicks-the-signal-hint) | Sampled re-check; `miss` in `/proc/rqhold`; `sigtest sigfast` |
| 18 | [A fault kill and a forgotten guard must leave the lock accounting balanced](#a-fault-kill-and-a-forgotten-guard-must-leave-the-lock-accounting-balanced) | `force_release_held()`; `spin_held` in `/proc/lockstat`; `scmtest`, `privtest` |
| 19 | [User memory is reached only through `uaccess`](#user-memory-is-reached-only-through-uaccess) | SMAP/PAN (`pan=strict`); `check-user-copies.py` (build); `privtest`, `uaccesstest`, `syscalltest uaccess_readonly` |
| 20 | [An exiting task stays a zombie, and a group kill never reaps a member inside `exit()`](#an-exiting-task-stays-a-zombie-and-a-group-kill-never-reaps-a-member-inside-exit) | `syscalltest pidfd_zombie_contend`, `pthreadtest gkexit`, `late_leader` |
| 21 | [A process's memory is freed by its owner, observers hold only a `Weak`](#a-processs-memory-is-freed-by-its-owner-observers-hold-only-a-weak) | `memtest wait_releases_memory_exactly`, `/proc/leandros_asfree` |
| 22 | [A sleeping lock must not strand a granted sleeper behind a spinner](#a-sleeping-lock-must-not-strand-a-granted-sleeper-behind-a-spinner) | `blkstealtest.py`, the 20 s bounded wait |
| 23 | [A timer mode flip must be recoverable, and a console line is written whole](#a-timer-mode-flip-must-be-recoverable-and-a-console-line-is-written-whole) | `deadtimertest.py`, `conlosstest.py` |
| 24 | [What a descriptor names keeps its name for ever](#what-a-descriptor-names-keeps-its-name-for-ever) | Review |
| 25 | [A named `root=` never falls back to a guess](#a-named-root-never-falls-back-to-a-guess) | `rootstricttest.py` |

## Never touch user memory under an IRQ-off spinlock

**Rule.** No read or write of a user pointer while holding `RUN_QUEUE` or any other spinlock. System calls run with interrupts masked, so every kernel `spin::Mutex` is such a lock. Read user arguments before taking the lock and write results after releasing it, or use a copy that cannot fault: `AddressSpace::read_user_buf`/`write_user_buf`, or `sched::uaccess::copy_{from,to}_user` after a prefault ([memory.md](memory.md#how-the-kernel-touches-user-memory)).

**Why.** A user page may be absent. The page fault needs the scheduler lock; the CPU spins on a lock it holds with interrupts off, every other CPU queues behind it, and the machine freezes with no panic and no output. An unresolvable fault under a server lock leaves that lock held for ever.

**How to apply.** In a new system call or server path, look for user-pointer accesses between a `.lock()` and the drop of its guard.

## Publish `Blocked` before checking the condition

**Rule.** Every blocking wait is: prepare (publish `Blocked` on a wait channel), check the condition again, then commit (yield) or cancel ([scheduler.md](scheduler.md#blocking-the-three-phase-protocol)). A waker sets the condition first and wakes second. A waiter on a linked queue also checks, under the queue lock, that it is still linked after it has published itself.

**Why.** Check-then-block loses the wake when the waker runs between the check and the park, and the waiter sleeps for ever. `recv`, port calls, poll/epoll, `wait4`, futexes and the sleeping locks all use the same helpers.

## Never yield, park or sleep while holding a `spin::Mutex`

**Rule.** No `yield_now`, no blocking primitive and no bare `irq_window()` (it is a scheduling point) inside a `spin::Mutex` critical section. A long wait that must hold such a lock brackets its windows with `preempt_disable()` … `preempt_enable_no_resched()`, which takes ticks but defers the switch.

**Why.** A task that leaves the CPU keeps the mutex; every other acquirer spins with interrupts masked and cannot be descheduled, so nothing wakes the holder.

**Enforced by.** The sleeping primitives of `sched::ksync` refuse to park in atomic context (a `KSpinLock`, a tracked lock, a plain `spin::Mutex`, preemption off): they spin with interrupt windows and report `[KSYNC] sleep in atomic context (...) at file:line` once. With `ksync.atomic_sleep=strict`, which the test harness sets, the kernel panics at that site.

## IRQ context and tick hooks are `try_lock`-only

**Rule.** Interrupt handlers and tick hooks may only `try_lock` (a bounded `try_lock_spin` counts), allocate only from the atomic pool, never touch `VIRTIO_GPU` or the framebuffer console, and log only through the raw UART.

**Why.** A tick can arrive on a CPU that holds any lock, and a spinlock taken twice on one CPU deadlocks it. The framebuffer flush follows the same rule: a console print on a CPU that holds `VIRTIO_GPU` puts its rectangle back instead of taking the lock again (`ktest=gpulock`).

## No file I/O under a filesystem or address-space lock

**Rule.** A fault on a file-backed page reads from a filesystem, so it must never happen while a filesystem lock is held. System calls prefault every user buffer they pass to a filesystem, and the fault path reads file pages with the address space's `busy` flag released ([memory.md](memory.md#demand-paging-and-the-fault-path)). The same holds for block I/O: the f2fs request path runs under its lock without device I/O, reads a missing block with the lock dropped and runs the request again ([filesystems.md](../servers/filesystems.md#performance-on-slow-media)).

**Why.** A fault inside a filesystem under its own lock enters the filesystem again and deadlocks. A read under `busy` stalls every sibling thread's faults and memory calls for as long as the device takes.

**Corollary.** A task that holds or awaits a sleeping lock is never reaped in place by a group kill and is not stopped: the lock would stay owned by a dead task ([processes.md](processes.md#threads-killed-inside-a-system-call)).

## No `unsafe` globals beyond boot and per-CPU state

**Rule.** Shared mutable state is a lock (`spin::Mutex`, `TrackedMutex`, `KSpinLock`) or an atomic. A `static mut` must fit one of these categories and say which in a comment:

- written before any secondary CPU starts (`BOOT_INFO`, `BOOT_CMDLINE`, boot-parser arrays, early page tables, MMIO base addresses);
- a per-CPU array indexed only by its own CPU with interrupts masked (scheduler contexts, the x86 TSS/GDT and fault stacks, per-CPU system call data, console staging buffers);
- a buffer with synchronisation of its own (the persistent-log ring, DMA-visible driver statics).

## Checked arithmetic at memory boundaries

**Rule.** Address and size arithmetic on values from user space or firmware uses `checked_add` or a saturating form and refuses overflow: VMA ends, `mmap`/`mprotect`/`munmap` ranges, `ptr + len` of a user buffer, slab orders, DTB and ACPI offsets, the extents of ELF, module and kexec images.

**Why.** A wrapped `ptr + len` makes an out-of-range buffer look valid; a wrapped table offset reads arbitrary memory during boot. Neither crashes.

## Time conversions never make a wait early

**Rule.** Convert a timeout to an absolute deadline in nanoseconds on the clock it is compared against, and round **up** wherever units get coarser. A wake may be late, never early. Absolute deadlines (`TIMER_ABSTIME`, `FUTEX_WAIT_BITSET`, `TFD_TIMER_ABSTIME`) are taken as absolute.

**Why.** A sleep truncated to zero passes every correctness test and turns back-off loops into busy loops and watchdog timeouts into early aborts. Details: [time.md](time.md).

## Kernel stacks are 128 KiB, guarded, and policed

**Rule.** Every task has a 128 KiB kernel stack (`sched::KERNEL_STACK_ORDER` = 5, defined once). No single frame may exceed **48 KiB**. Large structures are built on the heap in place (`Box::new_uninit()`), never as stack temporaries; `Box::new(Big { .. })` builds the value on the stack first.

**Why.** Every server and filesystem runs on the caller's kernel stack, so call chains are deep, and one oversized frame overflows it.

**Enforced by.**

- **Guard:** each task and CPU stack is mapped in its own slot of a kernel virtual region ([mm/src/kstack.rs](../../mm/src/kstack.rs)) with nothing mapped below it, so an overflow faults and is reported (on x86-64 through the double-fault stack).
- **Build:** `scripts/check-stack-frames.py` reads the `.stack_sizes` section of the linked kernel and fails the build above the budget.
- **Canary:** the word `"STACK_OK"` at the bottom of every stack is checked on every system call return. A damaged one prints `*** KERNEL STACK OVERFLOW *** pid=… syscall=…` and kills the task.

## The kernel uses no FP/SIMD

**Rule.** Both kernel targets are soft-float ([targets/](../../targets)). Only the context switch touches vector registers; it saves and restores the user's full FP/SIMD state.

**Why.** The trap frame saves no vector state, so kernel code that used a vector register would corrupt the user's on any trap ([arch-aarch64.md](arch-aarch64.md#a-soft-float-kernel)).

## Detach a task's page table before it can be freed

**Rule.** After every switch back to the scheduler the CPU loads the kernel page table (x86-64: the boot CR3; AArch64: a permanent all-zero user root) before the task can be reaped. An exiting thread's address space is released only when no CPU can have it loaded and its `busy` flag is clear. `execve` loads the kernel page table before its slot names the new address space, in the same `RUN_QUEUE` hold, and waits for `busy` before it drops the old one.

**Why.** A CPU with freed page tables loaded faults on its next TLB miss or walks tables that now belong to another process.

## Debug output is gated and off by default

**Rule.** Tracing on hot paths lives behind `const …: bool = false` flags (`SYSCALL_TRACE*`, `DBG_ENOMEM`, `DBG_MMAP`, `PORT_STATS`, `HOLD_PROFILE` and others), switched on in a local build and committed `false`. Diagnostics that fire only on a real anomaly stay on (`[WDOG]`, `[BUDDY] BAD FREE`, the "table FULL" lines, `ENOSYS` logging). Diagnostics from interrupt context write the raw UART.

**Why.** A serial line costs about 0.19 s; on a hot path it changes the timing enough to hide the race under investigation.

## An errno names its cause, and a full table says so

**Rule.** A failure that returns a generic errno for a specific limit must be traceable to that limit. Every `ENOMEM` of the memory, address-space and exec paths goes through `enomem_site("…")`, and every fixed-size kernel table reports itself full in one ungated line, once (`[IPC] port::create failed …`, `[SCHED] task table FULL …`).

**Why.** `ENOMEM` from a full table looks like a memory leak and is hunted as one ([memory.md](memory.md#enomem-must-name-its-cause)).

## Fatal faults end the whole thread group

**Rule.** A fatal user fault or fatal signal ends the thread group through `exit_group_signal`, never a single-thread `exit`. The wait status reports the signal (`WIFSIGNALED`). Exactly one owner runs the group teardown.

**Why.** Ending only the faulting thread can free page tables under siblings that still run on other CPUs, or leave a "killed" process alive. Details: [processes.md](processes.md#fatal-signals-and-faults-end-the-whole-thread-group).

## Both architectures, release builds, real round trips

**Rule.** Every kernel change is built in release mode and booted on **both** x86-64 and AArch64, and its tests run on both. A change to hand-written entry or exception assembly is verified with a round trip that depends on a return value, not only a boot. The Limine base revision is never lowered below 6 ([boot.md](boot.md#the-limine-protocol-and-the-revision-6-invariant)).

**Why.** Debug builds differ in timing. A fault in shared code often shows on one architecture only, and an emulator is not the architecture: TCG forgives what HVF and real hardware do not. Practice: [development/conventions.md](../development/conventions.md), [development/methodology.md](../development/methodology.md).

## Every readiness change issues a matching poll wake

**Rule.** Whenever an object's poll answer can change, its producer issues a poll wake whose tag (and, for keyed objects, exact key) equals what the object's own poll probe reports. A producer that cannot name its object wakes with `POLL_TAG_ALL`.

**Why.** The epoll ready list probes only what a recorded wake names ([event-loop.md](event-loop.md#the-epoll-ready-list)). A change without a wake, or with another key, is a hang. `epoll.ready=0` is the control when a stall is suspected.

## Every write that creates signal work kicks the signal hint

**Rule.** Code that sets `signal_pending`, `shared_signal_pending`, `stop_pending`, `saved_sigmask` or `group_exit_owner`, or unmasks a signal, does so under `RUN_QUEUE` and calls `Task::sig_kick` (or `RunQueue::sig_kick_group` for fields of the leader) in the same hold.

**Why.** The system call return skips the signal check without the lock when the thread's hint is 0 ([signals.md](signals.md#the-lock-free-signal-hint)). A missing kick delays the signal until something else sets the hint. One fast return in 1024 checks under the lock; `# sigfast … miss N` in `/proc/rqhold` must stay 0.

## A fault kill and a forgotten guard must leave the lock accounting balanced

**Rule.** Whatever ends a task or releases a lock, the per-CPU record of held locks must come out right:

1. A kernel-mode fault that kills the task releases every tracked lock its CPU holds (`force_release_held()`) before the exit path runs. Plain `spin::Mutex` and sleeping locks are not covered.
2. A release that drops no guard (`force_unlock`, `mem::forget` of a guard) also decrements the held-lock count.

**Why.** (1) The exit path takes locks the dying thread may still hold, and every CPU then spins on them. (2) A CPU whose count never returns to zero "holds a spin lock" for ever, so every sleeping wait on it spins with interrupts masked. `/proc/lockstat` prints `spin_held <sum> <switch violations> <sleep violations>`; a sum that stays non-zero on an idle machine is this fault.

## User memory is reached only through `uaccess`

**Rule.** Kernel code, in-kernel servers and drivers read and write the current task's user memory only through `sched::uaccess` (`copy_from_user`, `copy_to_user`, `read_bytes`, `write_bytes`, `read_user`, `write_user`, or a `UserAccess` window), with no filesystem, tty or driver lock held across the copy: copy in, work on a kernel buffer, copy out. The result of a copy is never dropped: a store that fails is `EFAULT` (or the call is repeated), not success.

- **Raw copies are counted.** `copy_raw` and `copy_raw_nofault` check neither address. `scripts/user-copies.allow` lists how often each function uses them or makes a pointer of an argument, with the place where the range is checked; `scripts/check-user-copies.py` fails the build if there are more (`--stale` prints entries that allow more than the tree has). New code uses the checking helpers and needs no entry.
- **Page-table copies are counted too** (`walk=N` in the same list). `AddressSpace::read_user_buf`/`write_user_buf` take no page fault, so memory that is mapped but not yet touched is `EFAULT` there. They are for another task's memory and for code that may not fault; the entry says who brings the pages in.

**Why.** Under `pan=strict` a raw access is a hardware fault ([memory.md](memory.md#smepsmap-and-pan-are-on-uaccess-is-the-only-way-in)). A bad pointer under a lock ends the caller with the lock held. A path that gives up on an absent page answers `EFAULT` for valid memory the program has not touched yet (`uaccesstest`, `untouched_*`).

## An exiting task stays a zombie, and a group kill never reaps a member inside `exit()`

**Rule.** Once `exit()` has made a task a zombie, nothing in the rest of `exit()` changes that for any observer (`Task::zombie_marked`, `eff_state()`). A group kill, and an `execve` that takes over the leader, wait for a thread that is inside `exit()` until it is a zombie.

**Why.** The tail of `exit()` takes sleeping locks; a task shown as blocked there is never reaped. A thread reaped in the middle of its exit skips the `clear_child_tid` store and its futex wake, and a `pthread_join` on that word waits for ever. Details: [processes.md](processes.md#a-zombie-stays-a-zombie-whatever-else-the-exit-path-does).

## A process's memory is freed by its owner, observers hold only a `Weak`

**Rule.** Exit and exec close the address space themselves (`closed` under `busy`, then `release_contents()`), whatever the reference count. Code that looks at another process's address space holds a `Weak` while it waits and a strong reference only while it holds `busy`.

**Why.** A `/proc` reader that waits with a strong reference delays the free past `wait4`, and the parent sees memory of a child that is gone. Details: [memory.md](memory.md#teardown-is-the-owners-decision-not-the-last-arcs).

## A sleeping lock must not strand a granted sleeper behind a spinner

**Rule.** If a lock hands ownership to a sleeping waiter, an arrival that cannot sleep and finds that the new owner has not run yet can take the lock back, and its own wait is bounded.

**Why.** The sleeper may be ready on the very CPU that spins with preemption off, so the grant is never used. `IoMutex` queues non-sleepers with `max_bypass: 16`, takes back a hand-off that has not run, and gives up after 20 s with `EIO`. See [scheduler.md](scheduler.md#kernel-threads-sleeping-locks-and-deferred-work).

## A timer mode flip must be recoverable, and a console line is written whole

**Rule.** A sequence that leaves a per-CPU timer in a state only an interrupt can end has a self-check that restores it (`check_alive`). A console line is staged and written under one hold of the console lock, never byte by byte from another path.

**Why.** A host stall between the two writes of the x86 one-shot-to-periodic flip leaves the CPU without a tick ([time.md](time.md#a-stalled-one-shot-to-periodic-flip-must-not-kill-the-tick-x86-64)). A diagnostic written byte by byte splices into a user's line and looks like lost output ([arch-aarch64.md](arch-aarch64.md)).

## What a descriptor names keeps its name for ever

**Rule.** An object in a pool whose slots are used again (pipe rings, ptys, message queues, eventfds, timerfds, epoll instances, device opens) is named by an id that no later object gets: `SlotId`, `RingId`, `EpollInstance::id`. All 64 bits count: never pack or cast the id. Whoever keeps it beyond one hold of the pool's lock looks it up again and accepts that the object is gone. An id without that property (a namespace, a mounted file) is used only with a reference taken under the descriptor table's lock (`NsHold`, `FileRef`). From taking an entry out of a table until its references are dropped, a task is not ended (`ksync::MustFinish`). The same holds for processes: a pid alone is no identity, so signals sent later and pidfds compare the start time too.

**Why.** Threads share a descriptor table, so any descriptor can be closed and its slot reused while a call works with it.

## A named `root=` never falls back to a guess

**Rule.** If the command line names a root, the kernel resolves that device or reports an error; unknown forms and duplicate PARTUUIDs are refused. Details: [boot.md](boot.md#choosing-the-root-root-is-strict).

## See also

- [overview/design-principles.md](../overview/design-principles.md): the project-wide principles
- [memory.md](memory.md), [scheduler.md](scheduler.md), [ipc.md](ipc.md): where each rule is implemented
- [development/debugging.md](../development/debugging.md): recognising a violation from `[WDOG]` lines and Ctrl-T
- [development/testing.md](../development/testing.md): the tests named above
