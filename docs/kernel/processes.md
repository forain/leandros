# Processes

A LeandrOS process is a POSIX-shaped thread group, not a bare scheduler task: a TGID with threads under it, created by `fork`/`clone`, replaced by `execve`, torn down as a unit by `exit_group` or a fatal signal, and reaped by `wait4`/`waitid`. This page covers the process model, the ELF loader and `execve`, exit and reaping, and the per-process attributes the kernel keeps (credentials, root, priority). Threads and futexes have their own page, [threads-and-futex.md](threads-and-futex.md); signal delivery is in [signals.md](signals.md).

## Overview

| Concept | Where it lives | Notes |
|---|---|---|
| Task (one per thread) | `sched::task::Task` in [sched/src/task.rs](../../sched/src/task.rs) | pid, tgid, ppid, pgid, sid, credentials, signal mask, cwd/root, kernel stack, `Arc<AddressSpace>` |
| Thread group / process | `tgid` field; the leader is the task with `pid == tgid` | Signal dispositions, shared pending set, exit status, stop/continue bookkeeping live on the leader |
| Process creation | `fork_current` / `clone_thread` in [sched/src/clone.rs](../../sched/src/clone.rs), dispatched by `sys_clone_or_fork` in [kernel/src/syscall.rs](../../kernel/src/syscall.rs) | |
| Program loading | [elf/src/lib.rs](../../elf/src/lib.rs) (`load`, `load_lazy`) and `sys_execve` | ET_EXEC, ET_DYN, PT_INTERP, `#!` scripts |
| Exit / group teardown | `exit`, `exit_group`, `exit_group_signal`, `dethread_current_group` in [sched/src/lib.rs](../../sched/src/lib.rs) | |
| Reaping | `wait_scan` + the `EXIT_LOG` side table in [sched/src/lib.rs](../../sched/src/lib.rs) | |
| Permission rules | [sched/src/cred.rs](../../sched/src/cred.rs) | kill, setpgid, setreuid, setpriority, setrlimit |

Limits: `runqueue::MAX_TASKS` = 32768 tasks (threads), `MAX_PROCESSES` = 16384 thread groups (4096/2048 until lane taskmax, 2026-12-06, for the farm host; raised from 1024/512 by lane procmax, 2026-10-12, for an in-guest parallel `cargo build`). Per-process tables in the servers (tty termios and timer tables) and the zombie exit-record pool are sized to `MAX_PROCESSES`; the VFS fd tables and the socket tables are allocated per process on demand (lane fdmax), and the console status flags (`STDIO_FLAGS`) and `/proc/<pid>/exe` paths (`EXE_PATHS`) are tgid-keyed heap maps holding only the processes that have one (lane fdgaps; they were 24 KiB and 536 KiB static arrays). `fork_admission` (in `sched/src/lib.rs`) checks the limits before a fork allocates anything and `admit_locked` checks them again under the hold that enqueues the child. `fork`/`clone` return `EAGAIN`, as on Linux, when the task table is full, when a new process would pass `MAX_PROCESSES` (live leaders plus unwaited zombie records, which count as Linux zombies do), or when a non-root caller passes its `RLIMIT_NPROC`. `RLIMIT_NPROC` defaults to `MAX_PROCESSES` and counts the tasks of the caller's real uid, threads included; root is exempt. A full task table also prints `[SCHED] task table FULL: N/32768 tasks … this is runqueue::MAX_TASKS, not RAM` once per boot; the table's memory grows with use, and a growth that finds no memory is `EAGAIN` with a line of its own. A kernel-stack allocation failure (128 KiB, order 5) still returns `ENOMEM`. `/proc/sys/kernel/threads-max` reports `MAX_TASKS`; `pid_max` is writable, with Linux's 4194304 as default and ceiling. Pids count up to it, then start again at 300 and skip every number still in use as a pid, thread group, process group, session or unwaited zombie.

Nothing scales with these constants on a hot path. Task walks go through the run queue's occupancy bitmap (`RunQueue::live_slots`), pid lookups through an authoritative pid index, `min_vruntime` through the runnable hint set, and `FUTEX_WAKE` through per-address hash buckets. So each costs the live (or runnable, or same-bucket) count. See [scheduler.md](scheduler.md).

## How it works

### Thread groups and the TGID key

A process is a TGID with threads under it. Everything that POSIX says is per-process is keyed by the TGID, never by the raw pid of whichever thread happened to make the call:

- VFS fd tables, socket tables, epoll instance ownership, POSIX timer tables, console termios, stdio flags (with `console.sharedflags=1` they belong to the console's open file, as on Linux), `/proc/<pid>/exe` paths (`EXE_PATHS`), and signal dispositions. Sockets of every kind are inherited, inet and listening ones included: the child is one more holder of each socket's open file description (see [../servers/networking.md](../servers/networking.md#shared-sockets)). The console's status flags (`fcntl(0, F_SETFL, O_NONBLOCK)`) belong to its open file description on Linux, so a fork child starts with its parent's and exec keeps them. A later change stays with the process that made it, unless the kernel command line has `console.sharedflags=1`: then all processes on the system console, and all on the console of the login session, share one set, as on Linux, and a program that ends with `O_NONBLOCK` set leaves it to the shell.
- The servers canonicalise at their single IPC entry point: `vfs::handle`, `net_server::handle` and `tty_server::handle` all start with `let caller_pid = sched::tgid_of(caller_pid)`.
- Per-thread state stays keyed by pid: the signal mask, the futex wait slot, the alternate signal stack, the TLS base, the restart block.

Resolving `tgid_of` used to take `RUN_QUEUE` and scan every task slot. It is now two lock-free structures: a per-CPU `CURRENT_TGID` published at dispatch (the common case, the caller's own tgid), and an open-addressed pid→tgid side table (`PID_TGID`, `4 × MAX_TASKS` slots) written only from `RunQueue::enqueue`/`remove`. Removal shifts later entries of the chain back instead of writing a zero: zeroing mid-chain would strand them and the symptom would be a silently *wrong* tgid via the `unwrap_or(pid)` fallback, not a crash. See [Design decisions](#tgid-lookup-is-lock-free-not-cached-per-call-site).

### fork and clone

`sys_clone_or_fork` splits on `CLONE_VM`:

- **`CLONE_VM` clear (`fork`)**: `fork_current` copies the parent's saved `UserFrame` to the child's kernel stack, sets the child's return value to 0, and clones the address space copy-on-write (see [memory.md](memory.md) for lazy CoW). The child inherits the parent's TLS base, signal mask, dispositions (`SIG_IGN` survives `fork`, per POSIX), credentials, cwd, root, umask, nice value and rlimits.
- **`CLONE_VM` set**: `clone_thread` shares the caller's `Arc<AddressSpace>`. With `CLONE_THREAD` the child joins the caller's group (pthread); without it the child is a *vfork-style* new process (musl's and Rust std's `posix_spawn` fast path, `clone(CLONE_VM|CLONE_VFORK|SIGCHLD)`) that borrows the address space until it `execve`s or exits.

Before the child is enqueued (the `before_enqueue` hook), the per-process kernel state it needs is duplicated so another CPU cannot dispatch it into a syscall against a table that does not exist yet: `VFS_FORK_DUP`, `NET_FORK_DUP` and `epoll_fork_dup`, all through `fork_dup_tables` (which also drops the child's descriptors for sockets the net server does not copy). The fork paths first check `vfs::fd_table_slot_free()` (always true now that fd tables are allocated on demand); if enqueue then fails, `undo_unborn_child` releases the tables the child already took (this leaked four tables per 20-terminal run before it was added). The parent is identified by `tgid_of(current_pid())`, because a `fork` issued from a tokio worker thread otherwise names a pid no fd table matches and the child inherits an empty table.

`CLONE_VFORK` parks the parent on `VFORK_WAIT_CHANNEL` (three-phase, so a release that lands between the check and the park is not lost) until `vfork_complete` runs at the child's successful `execve` or exit. Signals do not interrupt this wait, as on Linux. Before 2026-09-16 the parent yield-spun, burning one CPU for every spawn's exec window.

`CLONE_PARENT` makes the new process a sibling: it gets the parent and the exit signal of the caller's process (the signal in the flags is not looked at), read in the `RUN_QUEUE` hold that enqueues it, so a parent that ends meanwhile hands both to the same new one. An init, of a PID namespace or the first process, gets `EINVAL`: nobody would collect its siblings.

`CLONE_PARENT_SETTID`, `CLONE_CHILD_SETTID`, `CLONE_CHILD_CLEARTID` and `CLONE_SETTLS` are honoured; the tid words are written through the VMA tables before the child becomes runnable (no user-memory access under `RUN_QUEUE`, see [invariants.md](invariants.md)), after `sys_clone_or_fork` has prefaulted them with no lock held. The `CLONE_PARENT_SETTID` story is in [threads-and-futex.md](threads-and-futex.md#clone_parent_settid-and-the-musl-thread-list-lock).

Parentage: a child's `ppid` is the *thread* that forked it. Everything that cares about the parent *process* goes through the tgid: `getppid` reports the leader's parent as a tgid, `wait_scan` matches children forked from any thread of the caller, and the `EXIT_LOG` record stores `parent_tgid` resolved at exit time (the forking thread may itself die first).

### The ELF loader

[elf/src/lib.rs](../../elf/src/lib.rs) maps ELF64 images; it applies no relocations. Two entry points:

- `load(bytes, as, bias)` — eager: maps every `PT_LOAD` and copies segment data. Used for initrd/ramfs binaries and as a fallback.
- `load_lazy(header, as, file_cap, bias)` — demand-paged: needs only the ELF header and program-header table; each `PT_LOAD` becomes a file-backed lazy VMA whose pages the fault handler reads on first touch, zero-filling past `p_filesz` (BSS). This replaced reading and copying the whole image at exec time — 397 MB for MAME.

Both return an `ElfInfo` with the biased entry point, `AT_PHDR`/`AT_PHENT`/`AT_PHNUM` values, `e_type`, and the file range of any `PT_INTERP` string.

Address-space layout chosen by `sys_execve`:

| Region | Address | Why |
|---|---|---|
| ET_EXEC image | its own `p_vaddr` (bias 0) | byte-identical to the original static userland |
| ET_DYN main image (PIE, static-PIE, dynamic) | `MAIN_DYN_BASE` = `0x20_0000` (2 MiB) | the same address ET_EXEC images always loaded at, so image + `brk` heap layout is unchanged |
| Dynamic interpreter (`/lib/ld-musl-<arch>.so.1`) | `INTERP_BASE` = `0x3000_0000` (768 MiB) | above any realistic `brk` heap, 256 MiB below the `mmap` bump at 1 GiB where ld.so's library mappings land |
| `mmap` bump (no hint) | from `0x4000_0000` | |
| User stack | top `0x7fff_ffff_f000`, 8 MiB | matches Linux's default `ulimit -s` |
| Signal-return trampoline | `0x7fff_ff00_0000` | see [signals.md](signals.md#signal-frames) |

With a `PT_INTERP`, the kernel maps the interpreter at `INTERP_BASE` and enters at *its* entry point; ld.so self-relocates using `AT_BASE`, processes the main program from the auxv and jumps to `AT_ENTRY`. Static and static-PIE binaries have no interpreter: the kernel enters their own entry and `AT_BASE` stays 0 (musl's `rcrt1` self-relocates from `AT_PHDR`). The heap start is captured from the main image *before* the interpreter load, which would otherwise move it after `INTERP_BASE`. The interpreter itself is demand-paged through the deduplicated, inode-keyed private-mmap registry (one entry for every dynamic process, no open-file slot held); the eager whole-file read (~1 MiB of libc per exec) is only the fallback.

A symbolisation tip that follows from the layout: a PIE main image's PC minus `0x200000` is its file offset, e.g. `eu-addr2line -e cosmic-comp $((pc - 0x200000))`.

### execve

`sys_execve` runs in this order:

1. **Resolve the path** through the shared resolver (so `./prog` and `prog` name the same file as every other path syscall; chroot confinement applies).
2. **`#!` scripts**, as Linux's `binfmt_script`: `argv[0]` is dropped and `[interpreter, optional-arg, script-path]` goes in front of `argv[1..]`; nesting repeats the rewrite up to `SHEBANG_MAX_DEPTH` (`ELOOP` past it). Execute permission is checked at every level (`exec_permitted`); a missing file still reports `ENOENT`, not `EACCES`, and any other failure to reach it its own errno (`ELOOP`, `ENOTDIR`, …). Each file is opened once (`ExecProbe`), into a private descriptor table that no other thread can reach: the file whose mode and set-ID bits are checked is the one that is loaded, whatever a sibling does with `dup2`. The ELF interpreter (`open_elf_interp`) goes through the same open and the same checks: execute permission, noexec, and no set-ID program runs with another loader than the one checked; a missing one is `ENOENT`, a damaged one `ELIBBAD`. Devices and message queues are `EACCES` before their open has any effect. A file named by a descriptor (`execveat` with `AT_EMPTY_PATH`, `/proc/self/fd/N` and paths below it) or by `/proc/<pid>/exe` is on the mount that descriptor was opened through, or that program run from: path and mount come from one lookup (`FdPlace`, `sched::exe_path_of`) and travel together (`KPath::via`). The mount's flags as they are now apply to the exec, and to a write open (`EROFS`); a descriptor opened by such a path belongs to that mount too. Where the path ends on another mount, further down or behind a symlink, that one's flags count instead; what began outside the caller's mount namespace stays nosuid. A mount that is gone or of another mount namespace counts as nosuid, as in Linux `mnt_may_suid`. A file that is open for writing is `ETXTBSY` (`vfs::exec_text_busy`; descriptors of a memfd do not count). The other direction too: from the exec to the end of the last process that runs it, a program cannot be opened for writing or truncated (`fscore::textbusy`; not for a memfd or a program from the initrd). While the exec loads the program the hold is in the `Task` (`sched::exec_text_set`), since a thread whose process ends meanwhile does not unwind; then in the `EXE_PATHS` entry. The new address space is there too whenever the exec may wait (`ExecParked`: the ELF interpreter, the arguments, the other threads, the close-on-exec descriptors); while the exec changes it, a kill waits (`ksync::must_finish`), so that no half-changed one is freed. The ELF interpreter is held while it loads, as on Linux, and a program run through an overlay is held on its layer too.
3. **Find the image**: demand-paged path first (`exec_header_held` → `vfs::steal_mounted_file` → `exec_file_register`). The image is backed by inode, through the same registry as file mappings (`MMAP_FILES`), and the open file is released; `EXEC_FILES` (64 slots, each pinning an open file of the mount) is only the fallback when the inode registry cannot take it; then the eager read of the open file; then `get_file_data_by_path`; then the initrd.
4. **Build the new address space** privately — image and interpreter are loaded *before* argv/envp are collected. Each `execve` collects them into buffers of its own (`ExecArgs`), without a lock: a page of the caller that takes long to come holds up nobody else. The buffers count as anonymous memory of the caller until the new image exists.
5. **Collect argv/envp** (`EXEC_ARG_MAX`, a quarter of the 8 MiB stack, for both together, and 128 KiB for one string; `E2BIG` past either) with fault-checked reads, and **reserve the user stack** as a lazy 8 MiB VMA; only the pages holding argv/envp/auxv plus a 4-page prefault below the initial SP are populated. Nothing is mapped below it, so running off the bottom faults outside any VMA and raises `SIGSEGV`. Until 2026-09-26 all 8 MiB were allocated eagerly at every exec.
6. **Write the initial stack**: argc, argv, envp, then the auxv — `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`, `AT_RANDOM`, `AT_PAGESZ`, `AT_UID`/`AT_EUID`/`AT_GID`/`AT_EGID`, the private server-port tags (`AT_LEANDROS_VFS_PORT` = 256, `…_NET_PORT` = 257, the audio port; see [ipc.md](ipc.md) for auxv service discovery), `AT_ENTRY`, `AT_BASE`, `AT_SECURE`, `AT_HWCAP`, `AT_EXECFN`, `AT_SYSINFO_EHDR` (the vDSO), the two rseq entries, `AT_NULL`. `AT_RANDOM` points at 16 bytes from the kernel's CSPRNG. The tags are emitted uniformly for ET_EXEC too; musl ignores the extras.
7. **Point of no return**: `dethread_current_group()` terminates every other thread (see below), then the close-on-exec sweeps (`VFS_EXEC_CLOEXEC`, `NET_EXEC_CLOEXEC`, `epoll_exec_cloexec`, socket-alias pruning), `exec_commit_ids` (the new ids and the dumpable flag), `vfork_complete`, `set_exe_path`, `reset_handlers_on_exec` (caught handlers revert to `SIG_DFL`; `SIG_IGN`, the mask and pending signals survive), `exec_timers` (the timers of `timer_create(2)` end with their pending signals, `alarm`/`setitimer` go on), `clear_child_tid` zeroed, and finally `replace_address_space`, which never returns.

The de-thread must precede the close-on-exec sweep, as Linux's `de_thread` precedes `do_close_on_exec`. With the order reversed, closing a `SOCK_CLOEXEC` signal socketpair woke a tokio worker parked in `epoll_wait` on it, whose read of the already-closed end failed `EBADF` before the kill reached it — brush's "Bad read on self-pipe: EBADF" panic whenever it ran `exec <cmd>` (greetd's session wrapper).

The descriptors go while the process still has its old ids and dumpable flag, as on Linux. From `exec_commit_ids` to the switch in `replace_address_space` the ids belong to the new image and the program and memory still to the old one: `exec_change_begin` marks that, and every check of the rights to look into the process takes its generation with `exec_seq_settled`, which waits for the end (Linux holds `exec_update_lock`). What is read under a generation counts only while it is still the current one. Nothing in that part may fail or wait for another process.

Because `replace_address_space` never returns, nothing still alive in `sys_execve`'s frame is ever dropped. The eager ELF buffer (hundreds of MB for large binaries) and argv/envp buffers are dropped explicitly before the swap, and the new `Box<AddressSpace>` is unboxed in an inner scope — keeping the `Box` leaked one 56-byte slab object per exec.

### Non-leader execve: taking over the leader's pid

When a non-leader thread calls `execve`, `dethread_current_group` → `take_over_leader` does what Linux `de_thread` does: it reaps every other sibling first, then exchanges pids with the leader under one `RUN_QUEUE` hold. The caller becomes `tgid` and inherits the leader-only state — signal dispositions, the shared pending set and its payload slots, the leader's thread-pending signals, ppid/pgid/sid, credentials, stop/continue bookkeeping, `reply_port`. Children whose `ppid` named the old tid are re-parented, `CURRENT_PID[cpu]` is republished, and the old leader's `Task` retires under the caller's old tid as a plain thread exit. An on-CPU leader is parked with `stop_pending`, never marked Zombie (its own CPU would reap a `pid == tgid` Zombie as a *process* exit). If the leader is already gone (the main thread called `pthread_exit`), the caller is promoted in place and the side table and `CURRENT_TGID` are republished.

### Exit and group teardown

- `exit(code)` ends the *calling thread*. It is the right primitive for a thread returning from its start routine.
- `exit_group(code)` ends the *process*: `claim_group_exit` makes exactly one thread the owner (the leader's `group_exit_owner`), `reparent_children` hands live children to init, `run_group_kill` loops `kill_next_group_member` until every sibling has actually stopped (opening an IRQ window while it waits, because the other CPU may be waiting on *this* one for a TLB-shootdown acknowledgement), and `run_exit_teardown` releases each reaped sibling's fds, sockets, epoll instances, VT and evdev grabs. If the owner is not the leader, it also runs the leader's teardown and sends the parent's `SIGCHLD`, which only the leader's own `exit` would otherwise have sent.
- `exit_group_signal(signo)` is the only path for a default-action kill: it stamps `term_signal` on every thread **before** the group kill (a sibling logged to `EXIT_LOG` first would otherwise lose it), then exits with code `128 + signo` for the serial exit log while the wait status carries the real signal.
- A thread that finds the group already dying (`AlreadyDying`) just marks itself Zombie and leaves the CPU: no fd teardown, no `clear_child_tid`, no `SIGCHLD`.
- **A group kill waits for a sibling that is already inside `exit()`.** `kill_next_group_member` used to reap any non-running sibling; a member that had entered `exit` but was not yet a Zombie was therefore zombied mid-exit, and its `clear_child_tid` write, the futex wake on that TID word, `thread_children_on_exit`, `clear_comm` and the pidfd wake never ran. A `pthread_join` in another process on a shared-memory TID word then waited forever. Such a member is now treated like a klock holder: the loop answers `Deferred`, the member finishes its own exit (it cannot return to user mode, so waiting is safe), and only a member that is already a Zombie, such as a delayed leader, is reaped by the killer (`61a67f46`, lane groupkillexit; `pthreadtest gkexit`, red before the fix, uses an `exithold` knob to park a thread inside `exit`). The same holds for a leader whose pid a sibling's `execve` takes over (`take_over_leader`; `exithold <tgid> <us> l`, `pthreadtest killunwind`, `killunwind_exec_leader_exit`).
- **A group kill waits for a sibling that others depend on** (`ksync::pinned`): one that holds or awaits a sleeping lock, is in a `must_finish_begin` section, or sleeps on a `KSemaphore`/`KWaitQueue`, whose list names a node on its kernel stack. The look at a member and its mark as dead are not one step for a CPU that picks threads, so an off-CPU member is looked at again after the mark. A stop and a cgroup freeze follow the same rules. `/proc/leandros_asfree` counts violations (`kill_stale_nodes`, `kill_pinned_reaped`, both must stay 0; `pthreadtest killwait`).
- The count of held and awaited sleeping locks belongs to the task's run-queue slot (`SchedSlot::klocks`), and a mutex records its owner's slot and slot generation (`ksync::Holder`). It used to be indexed by `pid % 4096`, so a thread that slept for long inside a lock kept an unrelated process from exiting, stopping or finishing an `execve` (`pthreadtest killwait`: `killwait_other_pid`).
- Waits for a file lock (`flock`, `F_SETLKW`) end on a signal; the kernel IPC receive ends when the process is killed.

On the way out, `release_exiting_address_space` drops the last thread's address space *before* the task is marked Zombie (after the `clear_child_tid` write): it detaches TTBR0/CR3 under `RUN_QUEUE`, sets `page_table = 0`, then drops the space once `busy` clears. This matches Linux, where `exit_mm` runs before `exit_notify`, and it closed a measurement window in which `sysinfo` read straight after `wait4` still counted the dead child's 8–15 MiB.

### Threads killed inside a system call

The killer frees a sleeping sibling's kernel stack in place, so no destructor on that stack runs: buffers, references, counters and flags of the call it slept in are lost. Only siblings that hold or wait for a sleeping lock, or are in a `ksync::must_finish_begin` section, are let out first.

`sched.killunwind=1` (the default, [sched/src/killunwind.rs](../../sched/src/killunwind.rs)) works as Linux does: sending SIGKILL or another signal whose default action ends the process (not one that dumps core on Linux), or the first thread to call `exit_group`, sets the leader's `group_dying` and wakes every thread, also the one noted as owner, which need not be the one that has the signal (`sig_work_locked`); a wait returns an error, the stack unwinds, and at the return to user mode each thread runs its own `exit()` with the exit code and signal of the group (`group_exit_code`, `term_signal`). Nobody waits for the others, and the last thread does the process's part. A stop or a cgroup freeze does not hold a dying process, and it cannot clone. A thread inside `exit()` has no signals any more (`killunwind::past_signals`), so its closes are not cut short: a FUSE file is flushed. A server that never answers does not keep the process: `signal::ending_signal_pending()` stays true inside the `exit()` of a process, so FUSE gives up in the end. Written pages, which the FLUSH must not overtake, have 10 s when the process ends by itself and 1 s after a fatal signal, and a FLUSH has 10 s; a daemon that has not answered anything since another wait ran out gets no second one from a killed process. An NFS mount gives up in the same way ([nfs.md](../servers/nfs.md)): its client asks `killunwind::in_exit()`, which tells a killed process from one that ends by itself. If all threads are there when SIGKILL comes, the process keeps its exit status. Only `execve` still waits: it wakes its siblings, they park at their return to user mode, and its loop takes them there; a kill during that wait ends the `execve`. A page fault from user mode counts in the same way while it reads a file, waits for the file system or fetches shared pages (`killunwind::FaultMark`). Rules for a wait in a system call:

- It ends on `has_deliverable_signal()` (interruptible) or `signal::fatal_signal_pending()` (killable), and it looks **after** the `prepare` step: the kill is published before the sleepers are woken, so a later look sees it and an earlier sleeper is woken. A wait that looks too early is saved: until the thread has been told of the kill, its sleeps return at once, at most 16 times (`RunQueue::end_wait_if_dying`; not the sleeping locks).
- It never retries in the kernel after an interruption without asking `fatal_signal_pending()`.
- Only a wait whose end is certain (a device command, another thread's critical section) may ignore a kill.

With the option nothing is reaped inside a system call: a wait that ignores the kill keeps its process, as on Linux. `dying` lines in `/proc/leandros_killunwind` name such threads, their system call and the time since the kill, and an `execve` that waits for one logs it every 5 s. `/proc/leandros_killunwind` counts the threads reaped in place in either mode (`in_place_blocked`, `in_place_ready`, `in_place_stopped`, `in_place_fault`), lists the last of them, and takes `on` and `off` from root. `pthreadtest killunwind` checks that objects leak with the mode off and none do with it on.

Memory: a killed thread needs some to get out. It has the reserve like every task being killed (`killunwind::dying`), also inside `exit()`, and a copy to or from user memory fails instead of waiting for a page. The OOM killer keeps its victim while threads of it end or free memory grows, and chooses another process after 2 s without either.

An `execve` that loses against another thread ending the process returns from `sys_execve` first (`EXEC_LOST`), so the new image and the argument buffers are given back; `exec_lost` then ends the thread. A thread that the `execve` had already removed while it ran in user mode has not closed a descriptor table of its own (`unshare(CLONE_FILES)`): the last thread of the process does (`drop_tables_left` in `exit()`; `pthreadtest killunwind`, `killunwind_exec_tables`).

What goes when the option becomes the only way: the in-place reap in `kill_next_group_member` for everything but an `execve`, and `must_finish` sections whose only purpose is that reap. A `must_finish` section that keeps a *signal* from cutting a sequence short stays.

### Reaping: wait4, waitid and the exit log

`wait4`/`waitid` select by pid, any child, or process group (`WaitSel`), and by what changed (`WaitWhat`: exited, stopped, continued — `WUNTRACED`/`WCONTINUED`, `WEXITED`/`WSTOPPED`). They block on the poll wait-channel tagged `poll_class::WAIT` + the caller's tgid, rather than spinning; `log_exit` requests that wake on every exit.

The scheduler reaps a zombie's run-queue slot as soon as it can (only the owning CPU's loop may physically recycle it), so a waiter can arrive after the task is gone. `log_exit` therefore records every exit in `EXIT_LOG` as an `ExitRecord { pid, status, parent_tgid, pgid, is_process, consumed }`. `wait_scan` reports a zombie still in its slot in place (marking it reported, so the later log record is born consumed) and otherwise falls back to the log. This is what closes both the reaper-vs-waiter race and the `SIGCHLD` → `wait4(WNOHANG)` race: a child is waitable the moment it is a zombie.

`EXIT_LOG` has two parts. Unconsumed process records go to a pool of `MAX_PROCESSES` slots that is never overwritten; a record leaves it only when a waiter consumes it. Thread exits and records that are already consumed go to a 256-entry ring, which only `get_exit_code` reads. Until 2026-10-12 everything shared that one ring, and a burst of more than 256 exits before the parent's `wait4` overwrote unconsumed records. A parallel build does this easily, because each rustc exits with a dozen threads. The parent's `wait4` then returned `ECHILD` for a child that had exited normally, and cargo reported "could not execute process". Unwaited records count toward the process limit, so a parent that never waits gets `EAGAIN` from `fork` before the pool can fill. A parent whose `SIGCHLD` is `SIG_IGN` or has `SA_NOCLDWAIT` gets its children reaped at exit, as on Linux, so its records are born consumed. When a parent dies, `reparent_children` hands its unwaited records to init, together with its live children. `procmax`'s `burst` case covers this path: 400 children that each start two threads all exit before any `wait4`. A zombie whose slot is already recycled is still a zombie to userspace while its record sits in the pool: `pidfd_open`/`pidfd_send_signal` and pidfd readiness (`process_exit_state`) look its pid up there, and `setpgid` into a group whose only member is such a zombie finds the group through the record's `pgid` (`exit_logged_pgid`). Both lookups walk the pool's occupancy bitmap (`ExitLog::any_pending`), so they cost the number of unwaited zombies.

Wait status encoding (`ExitStatus::wait_status`): a normal exit is `(code & 0xff) << 8`; a signal death puts `signo` in the low seven bits. `WCOREDUMP`'s 0x80 bit is set when a [core file](signals.md#core-files) was written (`si_code` is then `CLD_DUMPED`). `waitid`'s `si_code`/`si_status` are derived from the same `ExitStatus`, never by hand; they used to disagree (`si_code` was hardcoded to `CLD_EXITED`).

### pidfds

`pidfd_open(pid, flags)` installs a VFS descriptor (`VnodeKind::PidFd { pid }`) naming a process by tgid; the descriptor needs no pool or teardown. `EINVAL` for a non-leader thread or unknown flags (only `PIDFD_NONBLOCK`), `ESRCH` once the process has been reaped; pidfds are always close-on-exec.

- **Readiness.** `POLLIN` once no thread of the group is still running (`sched::process_exit_state`, Linux `thread_group_exited`), `POLLIN|POLLHUP` once a waiter has consumed the exit. The exit is a targeted wake on `poll_class::PIDFD` + tgid: immediate when the leader exits, deferred to the tick for any other thread (the leader can `pthread_exit` first), backed by `log_exit`. The epoll edge seq is simply "exited", so an `EPOLLET` registration fires once.
- **Why it has to be exact.** tokio — brush's runtime — opens a pidfd for every child it spawns and, when that works, reaps from it: it waits for `EPOLLIN`, then calls `waitpid(pid, WNOHANG)`. Readiness before the child is waitable would spin that loop; readiness after would hang the pipeline. Both conditions are the same "leader is a zombie and no thread is live" test `wait_scan` uses.
- `waitid(P_PIDFD, fd, …)` waits for the named child (`ECHILD` if it is not ours) and answers `EAGAIN` on an `O_NONBLOCK` pidfd instead of blocking.
- `pidfd_send_signal(fd, sig, info, 0)` is `kill`/`rt_sigqueueinfo` through the pidfd: a zombie accepts and drops it, a reaped process is `ESRCH`.
- `clone(CLONE_PIDFD)` installs the child's pidfd in the parent after the fork (the child's copy of the table never holds it, as on Linux) and writes it through `parent_tid`; with `CLONE_PARENT_SETTID` or `CLONE_THREAD` it is `EINVAL`. `clone3` returns the pidfd through its own `pidfd` field.
- `pidfd_getfd(fd, targetfd, 0)` duplicates another process's descriptor, close-on-exec: an epoll fd becomes a new epoll handle for the caller on the same instance (`epoll_dup_into`), everything else (sockets, resolved from their `SockAlias` entry, and every VFS kind) goes through the SCM_RIGHTS transfer path (`net_server::dup_fd_across`); it asks the common ptrace access rule ([namespaces.md](namespaces.md#ptrace-and-proc-access-gate)), and again when the target executes a new image meanwhile.

### Process groups, sessions and orphans

Tasks carry `pgid` and `sid`; `setpgid`/`setsid`/`getsid` follow Linux's rules (own process or own child, same session, no session leaders), enforced in [sched/src/cred.rs](../../sched/src/cred.rs). `kill(0, sig)`, `kill(-pgid, sig)` and `killpg` deliver once per process in the group (`kill_pgrp`). When a process exits, `reparent_children` re-parents its children to init and collects candidate groups that may have just become orphaned; an orphaned group with a stopped member gets `SIGHUP` + `SIGCONT`, the POSIX orphaned-process-group rule. Terminal-side job control (foreground group, `^Z`, `SIGTTIN`/`SIGTTOU`, `tcsetpgrp`) is in [../servers/tty-and-vt.md](../servers/tty-and-vt.md); the signal side (the `Stopped` state) is in [signals.md](signals.md#job-control-stops).

### Credentials, root and priority

- **Credentials**: real/effective/saved uid and gid plus supplementary groups per task, with `setresuid`/`setresgid` and the Linux permission rules in [sched/src/cred.rs](../../sched/src/cred.rs). Capability sets are kept per thread (permitted, effective, inheritable, bounding, ambient; [sched/src/caps.rs](../../sched/src/caps.rs)), and a privileged operation asks for its capability in the user namespace that owns the object ([namespaces.md](namespaces.md)). Accounts, `/etc/shadow`, `/bin/login`, the PID-1 getty loop and permission enforcement are described in [../servers/security.md](../servers/security.md).
- **`chroot(2)`** (root only) is real confinement: symlink resolution and fd-to-path resolution are both confined to the jail rather than escaping through the mount table. If the caller's cwd is outside the new root, it is re-anchored at the root.
- **Priorities**: `setpriority`/`getpriority` back `nice(1)`. `setpriority` clamps to -20..19 and follows Linux `set_one_prio` (EPERM unless the caller owns the target or is root; EACCES for lowering the nice value past `RLIMIT_NICE`, 0 by default). `getpriority` returns `20 - nice`, the Linux ABI (musl undoes the bias). The nice value sets the task's EEVDF weight; see [scheduler.md](scheduler.md).
- **Thread names**: `prctl(PR_SET_NAME)` stores the calling thread's name (up to 15 bytes) in a tid-keyed table in `sched` (`set_comm`/`comm_of`), and `PR_GET_NAME` returns it (it used to answer "leandros" for everyone). The same table backs `/proc/<pid>/comm`, `stat`'s `(comm)` and `status`'s `Name:`. An unnamed thread is its executable's basename; a forked child inherits its parent's explicit name; `execve` and exit clear it. Kernel threads name themselves at spawn.
- **Argument area**: `execve` records where it laid out the argument and environment strings on the new stack (`sched::set_arg_area`, per thread group, inherited across fork). `/proc/<pid>/cmdline` and `environ` read those bytes back from the process's own memory, so they show the real argv and an in-place retitle. See [../servers/vfs.md](../servers/vfs.md#proc).
- **Start time**: `Task::start_ns` is a thread group's creation time; `/proc/<pid>/stat` field 22 reports it in clock ticks.
- **`/proc/<pid>/exe`** is synthesised by the VFS server (there is no separate proc server) from the tgid-keyed `EXE_PATHS` table for any pid, not just the `self` alias. It resolves inside `readlink(2)` only — nothing `open`s or `execve`s that path, which is why greetd's session worker must call `std::env::current_exe()` before it forks rather than handing the magic path to `execv`. See [../servers/vfs.md](../servers/vfs.md).

### Kernel threads: pid 1 is reserved, returning is clean

A kernel thread (`kthread::spawn`, the `kexit` canary, drivers such as `btusb`) is a `Task` flagged `kthread` with session and process group 0. Two rules came out of lane kexit (2026-10-27):

- **pid 1 belongs to init.** `alloc_pid` hands pids out in order, and a kernel thread spawned before `/bin/init` (btusb on the laptop) took pid 1; init became pid 3, and when that thread returned, pid 1 was gone, so `ps -e`, `ps aux`, `ps -u root`, `/proc/1/stat` and sudotest's start time all failed. `alloc_kthread_pid` never returns pid 1 while it is unclaimed; the first non-kernel task gets it. The permanent canary in `kernel/src/init.rs` (`kexit0`, `kexit1`, which take pids 2 and 3) makes a regression visible in every boot, and `pstest` case `test_kthread_exit` checks `/proc/1/stat`, `ps -e` and the absence of a kernel zombie.
- **Returning is `kthread_exit()`.** `kthread_main` ends in it: the task becomes a born-reaped zombie with no exit-log entry and no process-exit hooks, and `exit()` diverts for kernel threads. A returning kernel thread therefore leaves no process behind.

### Cheaper fork and exec (December 2026)

Measured in-guest (x86_64 KVM, `scripts/forkexec/`, notes in [../development/perf/forkexec.md](../development/perf/forkexec.md)): `fork`+`exit`+`wait` 57 to 41 us, `vfork` 40 to 27 us, `fork`+`exec`+`wait` of a tiny static binary from tmpfs 117 to 67 us, of the 1.7 MiB perfab binary 179 to 72 us.

- **Lazy tmpfs exec.** An image on tmpfs maps its read-only segments lazily and copy-on-write from the file's pages instead of copying them eagerly; the first touch faults them in.
- **fork** zeroes only the top page of the child's kernel stack (it cleared all 128 KiB), reads the parent's inherited ids in one run-queue hold, scans the address space skipping untouched ranges, and compacts the parent's VMA table first (a thread-churned parent used to cost every child 1 MiB).
- **wait.** A `wait4`/`waitid`/`pidfd` waiter is woken inside the exiting task's own run-queue hold, not at the next 100 Hz tick (`fork`+`wait` went from 10 ms to immediate).
- **Per-task fs/credential snapshot (`fsctx`).** Root, cwd, mount namespace, credentials and capabilities are published per slot in a lock-free snapshot, so a path syscall takes no run-queue lock; `sched.fsctx=0` falls back. Path operations also skip the run-queue hold while no non-initial namespace, chroot or strict-links state exists.

### ptrace

[sched/src/ptrace.rs](../../sched/src/ptrace.rs). Off (`ENOSYS`) unless the command line has `yama.ptrace_scope=<n>`, with Linux Yama's meaning: 0 the classic rule, 1 only descendants and processes that name the tracer with `prctl(PR_SET_PTRACER)`, 2 only `CAP_SYS_PTRACE`, 3 nobody. Implemented is what strace and gdb need: `TRACEME`, `ATTACH`, `SEIZE`, `DETACH`, `CONT`, `SYSCALL`, `SINGLESTEP`, `KILL`, `INTERRUPT`, `LISTEN`, `SETOPTIONS` (syscall marking, fork/vfork/clone/exec/vfork-done/exit events, `EXITKILL`), `GETEVENTMSG`, `GETSIGINFO`/`SETSIGINFO`, `GETSIGMASK`/`SETSIGMASK`, `GET_SYSCALL_INFO`, `PEEKTEXT`/`PEEKDATA`/`POKETEXT`/`POKEDATA`, `GETREGSET`/`SETREGSET` (general and floating point registers; aarch64 also TLS and the system call number), and on x86_64 `PEEKUSER`/`POKEUSER`, `GETREGS`/`SETREGS`, `GETFPREGS`/`SETFPREGS`. Not there: hardware breakpoints and watchpoints (a debugger is told that there is no free slot and watches memory in single steps), the AVX halves (`NT_X86_XSTATE`), seccomp events, `/proc/<pid>/mem`, `process_vm_readv`/`writev`; a request that is not implemented is `EIO`.

- **Who may.** `may_attach` runs in the `RUN_QUEUE` hold that makes the link: not one's own process, a kernel thread, an exiting or already traced thread; real ids equal to all ids of the target or `CAP_SYS_PTRACE` over its user namespace; dumpable or that capability over its memory's namespace; no more permitted capabilities than the tracer; then the scope. The link keeps the tracer's credentials of that moment. Every other request is answered `ESRCH` to anyone but the tracer *thread*. Every access to its memory asks for dumpable or the capability again, takes the address space in the hold that answered, and leaves mapped devices and pages without any access right alone (Linux gets at the latter).
- **execve.** From the look at the file's set-ID bits to the commit of the new credentials `Task::exec_guard` makes an attach wait. Under a tracer without `CAP_SYS_PTRACE` set-ID bits give nothing and the permitted capabilities do not grow.
- **Stops.** A trace stop is `TaskState::Stopped` with `Link::stopped` (`t` in `/proc/<pid>/stat`). Only the tracer, its end, or a kill ends it; SIGCONT and the cgroup thaw do not. A traced thread is never parked in place by a group stop: it runs to its return to user mode and stops there for its tracer.
- **The end.** With `sched.killunwind=1` each thread of a process that ends stops in `PTRACE_EVENT_EXIT` if its tracer asked for that, whichever thread or signal ends the process, and stays until the tracer lets it go or is gone, or another SIGKILL comes (Linux ignores that one). Not so: the siblings an `execve` ends, a process that the OOM killer chose. Without the option only a thread that ends by itself, or takes the fatal signal, reports; not after SIGKILL.
- **Registers.** Only a register whose value differs from the one shown is checked and stored, and if one may not have its value none is stored (Linux stores the ones before it). x86_64: segment registers cannot change; `rip`, `fs_base` and `gs_base` have to be user addresses (Linux takes any `rip` and lets the return fail); of `eflags` only the program's own bits are taken; `MXCSR` must not have bits the CPU lacks. aarch64: a PSTATE that is not EL0 with interrupts on is `EINVAL`, and only NZCV, TCO, DIT, SSBS and BTYPE are taken. At the entry of a system call the tracer can change number and arguments (seccomp judges the new call) or cancel it with number -1; at the exit it can change the result. A signal stop shows an interrupted call that will be repeated as Linux does, and what the tracer leaves there decides: gdb's calls into the program depend on it.
- **Memory.** A store into a read-only page of a private mapping, a breakpoint, goes through the copy-on-write promotion with the protection unchanged (`AddressSpace::debug_store`): the file and other processes never see it, a later fork keeps it. Shared mappings are written only where the program may write.
- **Single step.** `Link::step` says that the CPU is asked for it: TF in the saved frame on x86_64; on aarch64 `SPSR.SS` there, and `MDSCR_EL1.SS`, which the thread sets as the last thing before it returns to user mode and the scheduler clears when it switches away. Every stop, system call and start of a signal handler takes it back first. A system call is one step and ends in SIGTRAP; a step with a signal ends at the handler's first instruction. If the tracer is gone when the trap comes, nobody hears of it.
- **Exit event.** For `exit`, `exit_group` and the thread a signal ends; the threads that end with it only show up in `wait`.
- **Reports.** `wait4`/`waitid` look at the tracees of the caller's process first. A tracee whose tracer is not its parent, or that is not a group leader, leaves its box in the tracer's `dead_tracees` when it dies. The parent is told of a death at once; Linux waits until the tracer has collected it.
- **Cost.** An untraced thread pays for none of this: the system call path tests the word next to the seccomp filter pointer that it reads anyway.

## Design decisions

### Fatal signals and faults end the whole thread group

**Choice.** Every default-action kill and every fatal user fault goes through `exit_group_signal`, never `exit`.

**Why.** `exit` reaps only the calling thread, and `deliver_signal_process` deliberately prefers a *blocked* thread as the delivery target (so the signal also wakes it) — in a tokio program that is almost always a worker parked in `epoll_wait`, not the leader. A process routinely survived its own `kill -9`: measured on aarch64, `kill -9` of brush terminated the target 1 time in 8 before the fix (`8b1f76a`) and 8/8 after. x86-64 scored 6/6 both ways; the defect is arch-independent, only the race window differs. Fatal user faults had the same shape and were fixed the same way (`ed75cc7`).

### One owner runs the group kill, and the address space is reference-counted per thread

**Choice.** `claim_group_exit` elects a single owner; every `CLONE_THREAD` sibling holds its own reference to the shared `AddressSpace`, which is freed only when the *last* thread's `Task` drops — and the scheduler drops it only after that thread is off its CPU and the CPU is back on the kernel page table.

**Why.** Two threads in `exit_group` at once (two fatal signals, or a sibling that faulted because its page tables were on the way out) each marked the other Zombie and spun with IRQs masked for the other to leave its CPU — the `[WDOG]` wedge behind `kill -9` of a multithreaded process. And when only the leader owned the address space, a non-leader running the group kill could reap the leader while it and other siblings were still executing on those tables on other CPUs: a freed page-table root under a live CPU (`6b206f0`). `killmt` exercises eleven modes of this, including siblings spinning on other CPUs at the moment of the kill.

**Refuted on the way.** Freeing an off-CPU Blocked sibling's kernel stack in place was suspected of corruption; it is safe, because `on_cpu == None` is set by the task's own CPU only after `cpu_switch_to` returned onto the scheduler stack, and the kill loop checks it and removes the slot in the same `RUN_QUEUE` hold (`parked_mix` 200/200, flat memory). What the census did find was that `AddressSpace::drop` never freed the intermediate page tables — about 68 KiB per small process, hundreds of pages per compositor — now fixed with `arch_free_user_page_tables` on both arches (`bf51e25`).

### execve takes over the leader's pid instead of promoting the caller

**Choice.** Linux `de_thread` semantics: the exec'ing thread becomes the leader *under the leader's pid*.

**Why.** The previous design promoted the caller to a new single-thread group under its own pid, and went wrong three ways at once (proven with `killmt exec_worker`, which reported an exit status of 0 to the parent while the process was still exec'ing): the kill loop reaped the old leader as a *process* (whole fd table torn down, the parent handed a spurious exit), the side table and this CPU's cached tgid still said "old leader" until the next dispatch, and once they caught up the new image found an empty fd table under its new key. Everything per-process is keyed by the tgid, and keeping the tgid is what keeps all of it valid (`bf51e25`).

**Refuted.** A suspected ~121 KiB-per-exec leak on this path ("order-5 blocks 601→374") was fragmentation plus a measurement window, not a leak: a plain exec and a takeover exec both leak nothing by buddy census. The window (an address space dropped later by the reaping CPU) was then closed in the kernel by `release_exiting_address_space`.

### A zombie stays a zombie, whatever else the exit path does

**Choice.** `exit()` sets `Task.zombie_marked` at the Zombie transition, and everything outside the dispatcher reads `Task::eff_state()` (Zombie while the mark is set): `/proc/<pid>/stat`, the task brief, the `wait` scan, the pidfd exit check and the group-exit notice. `exit()` also re-asserts Zombie right before its final yield, so the dispatch loop reaps the task at that switch-out.

**Why.** After the transition `exit()` still runs a tail that takes sleeping locks (the orphan-pgrp scan, the pidfd wake and the `SIGCHLD` notice must all follow the Zombie state, so the tail cannot be moved earlier). A contended lock parks the task through `block_on_port_until`, which overwrote Zombie with Blocked; a later wake left it Ready and it was never reaped. `/proc` then showed it running, `kill(pid, 0)` and `wait` disagreed with the pidfd, and a parent could hang. A Zombie moved to Blocked is counted as `zomb_blocked` in `/proc/rqhold`. Guard: `syscalltest pidfd_zombie_contend` (2000 forks whose children open pipes and sockets while four threads churn the same tables).

**The same rule at the other end of the life.** The dispatcher may recycle a zombie's run-queue slot before the parent waits, so a process with a logged but unconsumed exit record (`exit_logged_zombie`) is still a zombie to every observer: `/proc/<pid>/stat` reads `Z` and `kill(pid, 0)` succeeds (the signal is discarded), as on Linux, where the task is `EXIT_ZOMBIE` before the pidfd is published. Once a `wait` has consumed the exit the pid is gone for `kill`, `/proc` and `pidfd_open` alike (`reaped_zombie`), even while the slot lingers until the dispatch loop removes it (lanes exitorder, zombblock, serfix).

### The last members of a group leaving while the leader is parked

**Symptom.** If every non-leader thread exited while the leader was parked off-CPU (a delayed leader), the leader's slot, kernel stack and address space leaked and the parent received neither `SIGCHLD` nor a `wait4` result.

**Cause.** The dispatch loop marked its own pending address-space drop (`AS_DROP_TGID`) before checking whether the removal left the group settled, so the settle check always saw the mark and never reaped the leader.

**Fix (lanes lateleader, lateleader2).** The group is re-checked after a removed member's drop is done, and only when a drop is pending (otherwise it is settled in the same hold); a settled leader clears the mark and logs it; the parent is notified exactly once, using the parent recorded in the exit log (`exit_logged_parent`, since reparenting may have changed it). `/proc/leandros_asfree` counts the rechecks and settle reaps (`ll_recheck_reaps`, `ll_settle_reaps`), and its root-only knobs `exitrace <tgid> <n> <w|l>` and `dropdelay <tgid> <us>` reproduce the race on demand for `pthreadtest late_leader`.

### Exit-log side table rather than delaying the reaper

**Choice.** The scheduler reaps zombies eagerly and records exit codes in `EXIT_LOG`; `wait` falls back to it.

**Why.** Only the owning CPU's scheduler loop may physically free a task slot (its kernel stack may still be in use until it switches away), so the reaper cannot simply wait for the parent. Recording the exit and letting `wait_scan` consult both the live zombie and the log removes the race between the reaper and the waiter without coupling the two.

**Limitation (fixed 2026-10-12).** The log used to be one 256-entry ring shared with thread exits, so an unwaited child's status could be overwritten. Unconsumed process records now have their own pool, walked through an occupancy bitmap, so a `wait4` costs the number of pending zombies rather than the pool size. Thread exits keep the ring.

### TGID lookup is lock-free, not cached per call site

**Choice.** `tgid_of` reads `CURRENT_TGID[cpu]` for the caller and the `PID_TGID` side table for anyone else; epoll instances additionally cache `owner_tgid` at create.

**Why (measured).** On a live COSMIC session on x86_64/KVM, `tgid_of` — `RUN_QUEUE.lock()` plus a linear scan — was 10.6% of running guest CPU, called from the epoll ownership check on every `epoll_wait` (`f7c4577`, `eb9422e`). After the side table it left the profile entirely. Caching the tgid in the epoll instance is also *more* correct than resolving it: `tgid_of` falls back to the pid itself when a task is gone, so once the thread that called `epoll_create1` exited, its still-open epoll fd used to fail `EBADF` for every surviving sibling.

### Raw TID reaching a TGID-keyed table is a recurring bug class

At least seven instances were found and fixed (`install_dmabuf_vmo`, eventfd/timerfd refcounts, `vfs_get_node_kind`, `tmpfile_owner_of` in `77f170d`, the POSIX timer table, `sys_fcntl`'s stdio `F_GETFL`, `sys_execve`'s `steal_mounted_file`). The rule that ended it is structural: canonicalise once at each server's IPC choke point, and make every `pub fn` that bypasses `handle()` canonicalise itself. The inverse mistake is real too: teardown helpers called on *every* thread exit must stay gated to leader exits (`if sched::tgid_of(pid) == pid`), or a worker thread's exit would wipe process-wide console/timer state out from under its siblings.

### Exec, fatal signals and clone racing a group exit

Several races between a non-leader `execve` (which de-threads the group), a fatal signal and a concurrent `clone` were closed on 2026-10-24 (lanes killexec, killexec2, fatalsig, faultclaim, exitexec). The common shape: a decision to end the group was made in one `RUN_QUEUE` hold and *claimed* in a later one, and the de-thread slipped into the gap.

- **A fatal signal is never dropped with a reaped sibling.** `kill_next_group_member_except` scans the reaped member's unblocked pending set: `SIGKILL` first, else the lowest signal whose action is `SIG_DFL` and whose default terminates (`signal::default_terminates`). It becomes the exec'ing thread's `forced_exit`, so the exec fails with that signal (`WTERMSIG`). Blocked, handled, ignored, stop and default-ignore signals stay with the thread, as thread-directed signals do on Linux.
- **The claim is made in the deciding hold.** `claim_fatal_signal_locked` runs in the `RUN_QUEUE` hold that dequeues a default-kill signal (`check_and_deliver_signals`) and in the hold in which `fault_signal` decides a user fault gets no handler. Either that thread owns the group exit and a racing exec loses its claim and dies, or a non-leader exec already owns it and the signal becomes the exec's `forced_exit`.
- **A `tgkill` at a sibling the de-thread already marked `group_killed`** with a default-kill signal goes to the exec's owner instead of being lost.
- **`clone`/`fork` checks for a group exit in the hold that enqueues the child**, like Linux's `copy_process` returning `-ERESTARTNOINTR` on a pending fatal signal. Without it a second `clone` in flight while another thread exec'd joined the group after the sibling kill loop had looked past it, and the exec finished with a thread of the old image still running.
- **What an exec holds outside the process is in its `Task`**: the private descriptor table with the file and the pin of a memory file (`sched::exec_kept_swap`), as the address space being filled (`exec_image_swap`). The reaper cannot sleep, so it queues them for `drain_map_holds` (every 100 ms, and at every umount).
- Guards: `killmt proclife` (`exec_kill`, `exec_exit`, `exec_sibterm`, `exec_sibfault`, `exec_umount`) in the regress suite.

## Limitations and open work

- **At most 64 threads in the system can have a descriptor table of their own** (`unshare(CLONE_FILES)`, `CLOSE_RANGE_UNSHARE`, `CLONE_FILES` without `CLONE_THREAD`; `sched::fdkey`); the next `unshare` gets ENOMEM. The table goes with its last user: a thread that a group kill removes while it runs on a CPU cannot close it, so the killer does (`drop_tables_left`), and an `execve` by such a thread keeps it for the new image. A table that others share is copied while the caller still names it (`fd_copy_own`, `FD_RENAME`), so it cannot be closed or change its key during the copy.
- The non-leader `execve` takeover window is closed for fatal signals (above); what remains open is only the ordinary race that a group exit begun elsewhere in the same instant fails the exec with the signal, which is Linux's behaviour too.

## Code and tests

| What | Where |
|---|---|
| Task, states, `SigInfo`, `ExitStatus` constants | [sched/src/task.rs](../../sched/src/task.rs) |
| fork, clone, vfork | [sched/src/clone.rs](../../sched/src/clone.rs) |
| exit, exit_group, de-thread, wait, `EXIT_LOG`, `PID_TGID`, `EXE_PATHS` | [sched/src/lib.rs](../../sched/src/lib.rs) |
| Credentials and permission rules | [sched/src/cred.rs](../../sched/src/cred.rs) |
| ELF loader | [elf/src/lib.rs](../../elf/src/lib.rs) |
| `sys_execve`, `sys_clone_or_fork`, `sys_wait4`, `sys_waitid`, `sys_pidfd_*`, `sys_chroot`, `sys_setpriority` | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| Original design record for ET_DYN/PT_INTERP/auxv | [../design/k3-elf-design.md](../design/k3-elf-design.md) |

Regression suites (see [../development/testing.md](../development/testing.md)): `forktest`, `waittest`, `sigchldtest`, `racetest` (lifecycle, `wait4`/`waitid`, `SIGCHLD`, process-group waits); `killmt` (eleven `kill -9` and exec modes including `exec_worker`, `exec_plain`, `fork_exit`, `parked_mix`, `leader_kills`, with a median-of-chunks free-memory leak bound of 8 MiB that tolerates compositor churn); `exectest` (`#!` scripts, exec permission); `syscalltest` (the pidfd family); `memtest` (`lost_kib_per_death`); `jobtest` (job control on a pty); `vfstest` (`chroot_confines_symlink_resolution`); the dynamic-linking ladder `hello-dyn`, `hello-dyn-rs` and `dlopen-host` packed by `scripts/mkfs-f2fs-populated.py`.

## See also

- [threads-and-futex.md](threads-and-futex.md) — `CLONE_VM` threads, futexes, the pthreads split
- [signals.md](signals.md) — delivery, frames, job-control stops
- [memory.md](memory.md) — address spaces, CoW fork, demand paging
- [scheduler.md](scheduler.md) — run queue, EEVDF weights, the `Stopped` state in the scheduler
- [ipc.md](ipc.md) — auxv service discovery
- [../servers/security.md](../servers/security.md) — accounts, login, permission enforcement
- [../servers/tty-and-vt.md](../servers/tty-and-vt.md) — terminal job control
