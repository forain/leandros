# Signals

The kernel delivers POSIX signals with Linux's ABI on both architectures: `rt_sigframe`s with FP/SIMD state, `sigaltstack`, fault `siginfo`, `SA_RESTART` and the restart block, signals for a process and for a thread, queued real-time signals, job-control stops and core files. musl installs handlers and returns through `rt_sigreturn` unchanged.

## Reference

| Piece | Where |
|---|---|
| Delivery, frames, `sigaction`, `sigprocmask`, `sigaltstack`, stops, restart record | [sched/src/signal.rs](../../sched/src/signal.rs) |
| `deliver_signal`, `deliver_signal_process`, `kill_pgrp` | [sched/src/lib.rs](../../sched/src/lib.rs) |
| `SigInfo`, `SI_*`, `CLD_*`, `SEGV_*` codes, `SYNCHRONOUS_MASK` | [sched/src/task.rs](../../sched/src/task.rs) |
| Queue of real-time signals | [sched/src/rtq.rs](../../sched/src/rtq.rs) |
| Rights of `kill(2)` | [sched/src/cred.rs](../../sched/src/cred.rs) |
| Core files | [sched/src/coredump.rs](../../sched/src/coredump.rs), [kernel/src/coredump.rs](../../kernel/src/coredump.rs) |
| Syscalls (`kill`, `tgkill`, `rt_sigaction`, `rt_sigreturn`, `rt_sigsuspend`, `rt_sigtimedwait`, `rt_sigqueueinfo`, `pause`, `restart_syscall`) | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| Hooks at the return to user mode | [arch/aarch64/src/exception_asm.s](../../arch/aarch64/src/exception_asm.s), [arch/x86_64/src/syscall.rs](../../arch/x86_64/src/syscall.rs), [arch/x86_64/src/idt.rs](../../arch/x86_64/src/idt.rs) |

Signals 1 to 64 are bit masks: `signal_pending` and `signal_mask` per thread, `shared_signal_pending` and the dispositions on the leader. A standard signal has one pending instance with one `SigInfo`; real-time signals (32 to 64) queue, each instance with its own payload.

## How it works

### Generation and targeting

- **For a process** (`kill(pid)`, `kill(-pgid)`, `kill(-1)`, timers, `SIGCHLD`): `deliver_signal_process` sets the bit in the leader's `shared_signal_pending` and wakes a thread that has the signal unmasked, a blocked one by preference. Whichever such thread next returns to user space takes it; a signalfd read or `sigtimedwait` on any thread can consume it. `SIGKILL` and `SIGSTOP` go straight to the chosen thread. A process that sends itself one of these two does not come back from the call. A thread id given to `kill` names its process.
- **For a thread** (`tgkill`, `tkill`, `raise()`, `pthread_kill`, `SIGEV_THREAD_ID` timers, faults): `deliver_signal` to that thread only.
- **Threads inside `exit`** take no signal (`can_take_signal`). A thread that enters `exit` passes on what it was picked for (`hand_on_signals`), and a `SIGKILL` sent to such a thread with `tgkill` goes to one that stays, so it ends the process. On Linux that `tgkill` has no effect; here kernel senders name threads too and their kill must not get lost.
- **Signals sent later** name their target for good, because numbers are given out again: a timer's thread by number and start time, `mq_notify` by `ProcRef`, a terminal's foreground group by group and session (`deliver_process_when`, `deliver_thread_when`).
- **Rights.** `kill(2)` follows Linux's `kill_ok_by_cred`: the sender's real or effective uid matches the target's real or saved uid, or the sender has `CAP_KILL` in the target's user namespace; a process may always signal its own thread group, and `SIGCONT` goes to any process of the sender's session. The check and the lookup are one `RUN_QUEUE` hold. The kernel's own senders (terminal, `SIGCHLD`, timers) are not checked.
- **`SIGKILL` and `SIGSTOP`** cannot be blocked, caught or ignored: `sigprocmask` and the masks of `ppoll` and `pselect6` drop them silently, `sigaction` answers `EINVAL`. (The libc blocks every signal around `fork`; a mask taken as given would make `kill -9` report success and do nothing.)
- **Zombies.** A process that has exited and has not been waited for accepts `kill` and discards the signal. After a `wait` has taken it, `kill`, `killpg` and the `kill(-1, …)` sweep answer `ESRCH`.
- Every delivery also wakes the poll channel, so a thread in `poll`, `epoll_wait`, `wait4` or `nanosleep` looks for a signal ([event-loop.md](event-loop.md)).

### Delivery path

`check_and_deliver_signals(frame_ptr)` runs at every return to user space from a syscall, interrupt or fault, at the first return of a new task and at the jump into an executed program. It goes on until nothing is due: every pending signal gets its handler frame before user code runs, and what the mask restored after `sigsuspend` or `ppoll` lets through is taken in the same pass.

A signal for a thread that runs in user mode on another CPU sends that CPU the reschedule IPI (`kick_user_mode`). A thread inside a system call looks by itself on its way out.

For each pending, unmasked signal:

1. **Synchronous signals first.** `SIGILL`, `SIGTRAP`, `SIGBUS`, `SIGFPE` and `SIGSEGV` are taken before anything else, as Linux does; otherwise a handler for another signal would return to the faulting instruction.
2. **Disposition.**
   - `SIG_IGN`, or `SIG_DFL` for `SIGCHLD`, `SIGCONT`, `SIGURG`, `SIGWINCH`: discard.
   - `SIG_DFL` of a stop signal: stop the group ([below](#job-control-stops)).
   - `SIG_DFL` otherwise: `exit_group_signal(sig)` ends the whole thread group ([processes.md](processes.md)), with a [core file](#core-files) where the signal asks for one.
   - A handler: build a frame, block `sa_mask` and the signal itself (unless `SA_NODEFER`), honour `SA_RESETHAND`, and return into the handler. The mask changes only here, never for a signal that is ignored. A frame that finds no memory for its stack page waits for the OOM killer.
3. **Restart** of the interrupted syscall ([below](#syscall-restart)).

Blocking syscalls ask `has_deliverable_signal()` whether to return `EINTR`: a pending, unmasked signal that would run a handler or end the process. An ignored `SIGCHLD` interrupts nothing. Callers that park ask `has_deliverable_signal_locked` inside the `RUN_QUEUE` hold that marks them `Blocked`.

### The lock-free signal hint

Nearly every return to user space has no signal work, so it takes no lock. Each task has `Task::sig_hint` ("this thread may have signal work"), read through a per-CPU pointer (`CURRENT_SIGHINT`). `check_and_deliver_signals` looks at it together with everything else that may be due on the way out (restart record, rseq, deferred kicks, CPU-time limits and timers: `signal::nothing_due`) and returns at once when nothing is.

The invariant, at every release of `RUN_QUEUE`: if the thread has signal work, its hint is not 0. Signal work is `stop_pending`, a saved `sigsuspend` mask, an unmasked pending signal of the thread or the process, or a group exit owned by another thread. The hint is cleared only under the lock, by a hold that found all of that false.

**Any new writer** of `signal_pending`, `signal_mask`, `shared_signal_pending`, `stop_pending`, `saved_sigmask` or `group_exit_owner` must call `Task::sig_kick` (or `RunQueue::sig_kick_group` for fields on the leader) in the same hold. One fast return in 1024 checks under the lock and counts work it finds with the hint at 0: `/proc/rqhold` ends with `# sigfast ret_fast N ret_slow N intr_fast N intr_slow N miss N miss_pid P`, and `miss` must stay 0.

### Signal frames

Both architectures build Linux's `rt_sigframe` on the user stack or the alternate stack.

- **x86-64:** `pretcode`, then `ucontext` and `mcontext` in musl's layout, a 128-byte `siginfo_t`, a 512-byte FXSAVE area that `uc_mcontext.fpregs` points at, and 256 bytes for the upper halves of YMM0–15; 1736 bytes in all. `SA_RESTORER` gives the return address. MXCSR is masked with the CPU's `MXCSR_MASK` before it is loaded.
- **AArch64:** the `ucontext` is followed by an `fpsimd_context` record (`FPSIMD_MAGIC`, 528 bytes: q0–q31, fpsr, fpcr). The handler returns through a trampoline that the kernel maps at `0x7fff_ff00_0000` (`SIGRET_TRAMPOLINE_VA`) in every executed address space, since AArch64 has no `SA_RESTORER`.

`rt_sigreturn` restores the general registers, the FP/SIMD record and `uc_sigmask`. The saved processor state is user memory, so it is not taken as it is: AArch64 keeps only the condition flags, x86-64 only the bits of `SAFE_RFLAGS_MASK`. A forged frame cannot ask for a privileged mode. Test: `sigtest handler_preserves_vector_regs`.

### sigaltstack

The alternate stack is per thread (`Task::altstack_sp/size/flags`), and `SA_ONSTACK` delivers on it. `SS_ONSTACK`, and `EPERM` for a change while on it, come from the live user stack pointer. `MINSIGSTKSZ` is 2048.

### siginfo

- **Faults** deliver a `_sigfault` payload: `si_addr` with `SEGV_MAPERR`/`SEGV_ACCERR`, `BUS_ADRALN`/`BUS_ADRERR`, `ILL_ILLOPC`, `FPE_INTDIV`/`FPE_FLTINV`, `TRAP_BRKPT`/`TRAP_TRACE`. As Linux's `force_sig_fault` does, a fault whose signal is `SIG_DFL`, `SIG_IGN` or blocked ends the process, because the instruction would only fault again; so a handler that faults again does not recurse. `siglongjmp` out of a fault handler works.
- **Every other sender** must state the origin; `deliver_signal` has no default `SigInfo`. `SI_USER` carries the sender's tgid and uid, `SI_TKILL` for `tkill` and `tgkill`, `SI_QUEUE` for `rt_sigqueueinfo`, `SI_TIMER` with `si_timerid`, `si_overrun` and `si_value`. `SIGCHLD` carries `CLD_EXITED`, `CLD_KILLED`, `CLD_DUMPED`, `CLD_STOPPED` or `CLD_CONTINUED` with the child's pid, uid and status.

### Real-time signal queue

Further instances of a real-time signal wait in one fixed pool. They are charged to the real user of the receiving process within `RLIMIT_SIGPENDING` (default 4096, a quarter of the pool) and to the creators of its user namespaces; all namespaces of one user share one allowance of 4096, and the last quarter of the pool is kept for root of the initial namespace. Above the limit `sigqueue` and `timer_create` answer `EAGAIN` and a `kill` arrives without its payload. A POSIX timer reserves its place when it is created. `SigQ` in `/proc/<pid>/status` shows the count. A fixed pool under the run-queue lock needs no allocation when a timer posts from an interrupt.

### Inheritance across fork, threads and exec

- `fork()` and `pthread_create()` inherit the caller's mask.
- A new process also inherits the dispositions; a new thread shares them.
- `execve` resets caught handlers to `SIG_DFL` and keeps `SIG_IGN`, the mask and pending signals.

### Syscall restart

A syscall can return Linux's restart codes internally; user space never sees them.

| Code | Meaning | Used by |
|---|---|---|
| `-ERESTARTSYS` (-512) | restart if the handler has `SA_RESTART` or no handler runs, else `EINTR` | blocking pipe and socket reads and writes, console read, `wait4`, `waitid`, untimed `FUTEX_WAIT` |
| `-ERESTARTNOHAND` (-514) | restart only if no handler runs | absolute `clock_nanosleep` |
| `-ERESTART_RESTARTBLOCK` (-516) | `EINTR` if a handler runs; otherwise go on through `restart_syscall` | relative `nanosleep`, timed futex waits, `poll`, `ppoll`, `select`, `pselect6` |

The dispatcher records `(nr, a0)` per CPU (`note_syscall_restart`) and puts `EINTR` in the frame. The `check_and_deliver_signals` that follows consumes the record and, if the rules say restart, moves the frame back onto the syscall instruction (x86-64: `rax = nr, rip -= 2`; AArch64: `x8 = nr, x0 = a0, elr -= 4`). For the restart block the target is `restart_syscall` (x86-64 219, AArch64 128), which goes on from `Task::restart_block`: an absolute deadline and, for `ppoll` and `pselect6`, the temporary mask and the pointer for the time left.

A wait restarted after stop and continue keeps its **original absolute deadline**. Linux does the same for `nanosleep` and futexes, but restarts `ppoll`, `pselect6` and `select` with the time that was left, so there a stop makes the wait longer.

`epoll_wait`, `epoll_pwait2`, `rt_sigtimedwait` and `sigsuspend` return `EINTR` and are not restarted, as on Linux.

### sigsuspend, pause, sigtimedwait and temporary masks

`rt_sigsuspend` installs a temporary mask and keeps the caller's in `Task::saved_sigmask`. The signal that ends the wait is delivered under the temporary mask, and the handler frame's `uc_sigmask` puts the old one back. `ppoll`, `pselect6`, `epoll_pwait` and `epoll_pwait2` with a mask do the same (`masked_timed_wait`); with any other result the caller's mask is restored at once and a signal it lets through is taken in the same return. `pause()` keeps the current mask. `rt_sigsuspend(NULL)` is `EFAULT`. `rt_sigtimedwait` returns `EINTR` when another handled signal arrives.

### Core files

A signal whose default action is "core" writes an ELF core file when the soft `RLIMIT_CORE` is at least a page (it starts at 0) and the process is dumpable.

- **Name and rights.** `/proc/sys/kernel/core_pattern` names the file. It is written with the rights of the thread that took the signal, mode 0600, created anew and never through a link; an old file of that name is unlinked first.
- **Content.** The notes gdb reads (registers of every thread, `siginfo`, with the reason if seccomp ended the process, auxiliary vector, mapped files), anonymous memory, written private file mappings and the first page of mapped ELF files. Nothing under `MADV_DONTDUMP`; untouched pages are holes.
- **Holding still.** The thread that takes the signal claims the end of the process and is the writer (`Task::core_by`). The others park on their way to user mode or, when they end themselves, at the head of `exit()` until the file is written; one that sleeps in a system call is left there. A thread that has not left its CPU after 2 s is left out. Another process that shares the memory (`CLONE_VM` without `CLONE_THREAD`) is not stopped, as on Linux.
- **`SIGKILL`** ends the dump and wakes all threads.
- **No file** for a fault inside the kernel on a bad user pointer, for a thread confined by Landlock, for a process without a free descriptor, or on a file system without owners and modes. `core_pattern` takes no pipe (`|…` is `EINVAL`), and there is no `/proc/<pid>/coredump_filter`.

Tests: `proctest core_dump`, `core_pattern`.

### Job-control stops

- `SIGSTOP`, `SIGTSTP`, `SIGTTIN` and `SIGTTOU` at `SIG_DFL` stop **the whole thread group** (`do_signal_stop`): the receiving thread stops itself, siblings off a CPU become `Stopped`, siblings on a CPU get `stop_pending` and a reschedule IPI. A stop discards a pending `SIGCONT`.
- `SIGCONT` resumes every stopped thread when it is sent. `SIGKILL` also ends a stop, and then kills.
- The parent gets `SIGCHLD` with `CLD_STOPPED` or `CLD_CONTINUED` unless it set `SA_NOCLDSTOP`, and `waitpid(WUNTRACED)`, `waitpid(WCONTINUED)` and `waitid(WSTOPPED|WCONTINUED)` see each change once.
- A background read or write on a terminal raises `SIGTTIN` or `SIGTTOU` from inside the syscall, and an orphaned process group with a stopped member gets `SIGHUP` and `SIGCONT`. The terminal side is in [../servers/tty-and-vt.md](../servers/tty-and-vt.md).

<a id="a-stopped-thread-loses-channel-wakes-on-purpose"></a>
A thread that was `Blocked` when stopped becomes `Stopped`, and wakes that arrive during the stop are not recorded. `SIGCONT` makes it `Ready`; it returns from its yield as a spurious wake, and every blocking primitive checks its condition and parks again. The alternative, a stop flag consulted by every wake path, would spread job control over a dozen places.

Ctrl-T shows a stopped task as state `T`.

## Limits

- Core files: no pipe in `core_pattern`, no `coredump_filter` (see above).
- `SIGEV_THREAD` has no kernel meaning.
- A standard signal has one pending instance, as POSIX allows; a POSIX timer counts an expiry that meets its pending signal as an overrun.

## Tests

See [../development/testing.md](../development/testing.md).

| Test | Checks |
|---|---|
| `sigtest` | `sigaction` round trip, delivery and return, `sigprocmask`, `sigpending`, `SIG_IGN`, `raise()`, `handler_preserves_vector_regs`, `user_registers_survive_task_switches`, futex and restart cases, `timed_wait_stop_resumes_remainder`, `test_ppoll_pselect_sigmask`, signalfd cases, `faultvma`. Modes: `futex N`, `futexab N`, `stoprem`, `pollmask`, `sigfd`, `sigfast [N]` |
| `sigtest sigfast` | the `RUN_QUEUE` holds of `signal.rs` are skipped (reads `/proc/rqhold` around 200 000 `gettid` calls), and no signal is lost when the hint is set from another CPU |
| `sigtest2` | inheritance of mask and dispositions, fault `siginfo` and `siglongjmp`, default kills while blocked or inside a handler, stop, continue, kill while stopped |
| `sigchldtest`, `waittest` | `SIGCHLD` payloads, wait status |
| `jobtest` | job control on a pty |
| `timertest` | `SIGALRM` to `pause`, `sigsuspend`, `sigwaitinfo`; `SA_RESTART` on a blocked read; `si_value`; `SIGEV_THREAD_ID` |
| `syscalltest` `ret_*` | time from `kill` to the handler of a computing thread, two signals at one return, the restored mask of `sigsuspend` |
| `killmt` | `kill -9` of multithreaded processes; `self_kill`, `exit_kill` |
| `proctest` | `core_dump`, `core_pattern` |

## See also

- [processes.md](processes.md): `exit_group`, wait status, process groups, threads killed inside a system call
- [threads-and-futex.md](threads-and-futex.md#signals): futexes and signals
- [time.md](time.md#posix-timers-and-itimers): timer signals
- [event-loop.md](event-loop.md): signalfd, and how signals wake pollers
