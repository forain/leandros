# Processes

A LeandrOS process is a POSIX thread group: a TGID with threads under it, created by `fork`/`clone`, replaced by `execve`, ended as a unit by `exit_group` or a fatal signal, and reaped by `wait4`/`waitid`. This page covers the process model, the ELF loader and `execve`, exit and reaping, pidfds, ptrace and the attributes the kernel keeps per process. All of it is implemented and tested on both architectures. Threads and futexes are in [threads-and-futex.md](threads-and-futex.md), signal delivery in [signals.md](signals.md).

## Limits and options

| What | Value |
|---|---|
| Tasks (threads) in the system | `runqueue::MAX_TASKS` = 32768; `/proc/sys/kernel/threads-max` reports it |
| Processes (thread groups) | `MAX_PROCESSES` = 16384, counting live leaders and unwaited zombies |
| `RLIMIT_NPROC` | defaults to `MAX_PROCESSES`; counts the tasks of the caller's real uid, threads included; root is exempt |
| `pid_max` | writable, default and ceiling 4194304. Pids count up to it, then start again at 300 and skip every number still in use as a pid, thread group, process group, session or unwaited zombie |
| Kernel stack per task | 128 KiB ([invariants.md](invariants.md#kernel-stacks-are-128-kib-guarded-and-policed)) |
| User stack | 8 MiB, demand-paged |
| `argv` + `envp` | 2 MiB together (`EXEC_ARG_MAX`), 128 KiB for one string; `E2BIG` past either |
| `#!` nesting | 4 levels (`SHEBANG_MAX_DEPTH`), then `ELOOP` |
| Threads with a descriptor table of their own | 64 in the system (`sched::fdkey`); the next `unshare(CLONE_FILES)` is `ENOMEM` |

`fork`/`clone` answer `EAGAIN` when the task table is full, when a new process would pass `MAX_PROCESSES`, or when a non-root caller passes `RLIMIT_NPROC` (`fork_admission` before anything is allocated, `admit_locked` again in the hold that enqueues the child). A full task table prints `[SCHED] task table FULL` once per boot. No memory for the kernel stack is `ENOMEM`.

| Kernel command line | Default | Effect |
|---|---|---|
| `sched.killunwind=0\|1` | 1 | Killed threads leave their system call by themselves ([below](#threads-killed-inside-a-system-call)); root can switch it in `/proc/leandros_killunwind` |
| `yama.ptrace_scope=<n>` | absent: `ptrace` is `ENOSYS` | Enables [ptrace](#ptrace) with Linux Yama's scopes 0 to 3 |
| `sched.fsctx=0\|1` | 1 | Path system calls read root, cwd, mount namespace and credentials from a lock-free per-task snapshot |
| `console.sharedflags=1` | off | The console's status flags (`O_NONBLOCK`) belong to its open file and are shared by all processes on it, as on Linux; otherwise a change stays with the process that made it |

Nothing on a hot path scales with the table sizes: task walks use the run queue's occupancy bitmap, pid lookups an index, and the per-process maps (names, argument areas, program paths, descriptor tables) have 16384 hash chains, so a fork costs the same with 1000 or 16000 processes (`taskmaxtest forkscale`). See [scheduler.md](scheduler.md).

## How it works

### Thread groups and the TGID key

Every thread is a `Task` ([sched/src/task.rs](../../sched/src/task.rs)); the leader is the task with `pid == tgid`. Signal dispositions, the shared pending set, the exit status and the stop/continue state live on the leader.

- **Keyed by TGID:** descriptor tables, socket tables, epoll ownership, POSIX timers, console termios and stdio flags, `/proc/<pid>/exe` paths, signal dispositions. The servers canonicalise at their one IPC entry point: `vfs::handle`, `net_server::handle` and `tty_server::handle` start with `sched::tgid_of(caller_pid)`. A function that bypasses `handle()` must do the same; a raw thread id that reaches such a table finds an empty entry.
- **Keyed by thread id:** the signal mask, the futex wait slot, the alternate signal stack, the TLS base, the restart block. Teardown that runs on every thread exit but frees process state is gated on `tgid_of(pid) == pid`.
- **`tgid_of` takes no lock:** the caller's own tgid is published per CPU at dispatch (`CURRENT_TGID`), anyone else's comes from an open-addressed side table (`PID_TGID`) written only when a task is enqueued or removed.
- A child's `ppid` is the thread that forked it; `getppid`, `wait` and the exit record go through that thread's tgid.

### fork and clone

`sys_clone_or_fork` ([kernel/src/syscall.rs](../../kernel/src/syscall.rs)) splits on `CLONE_VM`; the work is in [sched/src/clone.rs](../../sched/src/clone.rs).

- **Without `CLONE_VM` (`fork`):** `fork_current` copies the parent's user frame, returns 0 in the child and clones the address space copy-on-write ([memory.md](memory.md#copy-on-write-fork)). The child inherits TLS base, signal mask and dispositions, credentials, cwd, root, umask, nice value, rlimits and every descriptor, sockets included ([networking](../servers/networking.md#shared-sockets)).
- **With `CLONE_VM`:** `clone_thread` shares the address space. With `CLONE_THREAD` the child is a thread of the caller's group; without it, it is a new process that borrows the memory until it calls `execve` or exits (`posix_spawn` in musl and Rust std).
- **`CLONE_VFORK`** parks the parent until the child's `execve` succeeds or it exits. Signals do not interrupt this wait.
- **`CLONE_PARENT`** makes a sibling with the caller's parent and exit signal; an init (of the system or of a PID namespace) gets `EINVAL`.
- **`CLONE_PIDFD`** returns a [pidfd](#pidfds). `clone3` also takes `CLONE_INTO_CGROUP` and `CLONE_CLEAR_SIGHAND`.
- **Tid words** (`CLONE_PARENT_SETTID`, `CLONE_CHILD_SETTID`, `CLONE_CHILD_CLEARTID`) are stored when nothing can fail any more and before the child can run. A page that is not there is brought in as a fault would do it; without memory the store waits up to 5 s for room and then fails the clone with `ENOMEM`; an address that may not be stored to is ignored, as on Linux. See [threads-and-futex.md](threads-and-futex.md#clone_parent_settid-and-the-musl-thread-list-lock).
- **Per-process kernel tables** (descriptors, sockets, epoll) are duplicated by `fork_dup_tables` before the child is enqueued, so no CPU runs it without them; `undo_unborn_child` gives them back if the enqueue fails.
- **A group that is ending takes no new member:** the check is in the hold that enqueues the child.
- The first return of a child to user mode, like that of a new program, passes the same exit path as every return: a signal, stop or switch that is due is taken there.

Costs and measurements: [development/perf/forkexec.md](../development/perf/forkexec.md).

### The ELF loader

[elf/src/lib.rs](../../elf/src/lib.rs) maps ELF64 images and applies no relocations. Extents and offsets of the image are checked before use.

- `load_lazy(header, as, file_cap, bias)` is the normal path: each `PT_LOAD` becomes a file-backed, demand-paged mapping; the part past `p_filesz` is zero-filled.
- `load(bytes, as, bias)` maps and copies everything. It serves initrd binaries and is the fallback.
- A segment with both `PF_W` and `PF_X` is mapped without write ([W^X](memory.md#wx-is-enforced-at-both-entry-points)); a store into a segment without the write bit is `SIGSEGV`.

| Region | Address |
|---|---|
| `ET_EXEC` image | its own `p_vaddr` |
| `ET_DYN` main image (PIE, static-PIE, dynamic) and `brk` heap | `MAIN_DYN_BASE` = `0x20_0000` |
| Dynamic loader (`/lib/ld-musl-<arch>.so.1`) | `INTERP_BASE` = `0x3000_0000` |
| `mmap` without a hint | from `0x4000_0000` |
| Signal-return trampoline | `0x7fff_ff00_0000` ([signals.md](signals.md#signal-frames)) |
| User stack | 8 MiB below `0x7fff_ffff_f000` |

With a `PT_INTERP` the kernel maps the loader at `INTERP_BASE` and enters it; the loader relocates itself with `AT_BASE` and jumps to `AT_ENTRY`. Static and static-PIE programs are entered directly with `AT_BASE` 0. To symbolise a PIE: file offset = PC − `0x200000`. The design record is [design/k3-elf-design.md](../design/k3-elf-design.md).

### execve

`sys_execve` and `execveat` run in this order:

1. **Resolve the path** with the shared resolver (chroot applies). With `vfs.mnttree=1` a program is found and opened in one walk of its path.
2. **Open and check the file once** (`ExecProbe`), into a descriptor table private to this call, so the file whose mode and set-ID bits are checked is the file that is loaded. Checked: execute permission (`exec_permitted`), `noexec` and `nosuid` of the mount the path ends on (a mount that is gone or belongs to another mount namespace counts as `nosuid`), and `ETXTBSY` if the file is open for writing. A device or message queue is `EACCES`. A file named by a descriptor (`AT_EMPTY_PATH`, `/proc/self/fd/N`) or by `/proc/<pid>/exe` is on the mount it was opened through.
3. **`#!` scripts** as Linux's `binfmt_script`: `[interpreter, optional-arg, script-path]` replace `argv[0]`. Every level is checked like step 2.
4. **Build the new address space** privately: the image, then the ELF interpreter (`open_elf_interp`, same checks as step 2; missing is `ENOENT`, damaged `ELIBBAD`). Images on a mounted volume and on tmpfs are demand-paged and backed by inode; nothing is copied.
5. **Collect `argv`/`envp`** into buffers of this call with fault-checked reads and no lock held, **reserve the stack** and populate only the pages that hold the strings plus four below the initial stack pointer.
6. **Write the initial stack:** argc, argv, envp and the auxv: `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`, `AT_RANDOM` (16 bytes from the kernel's CSPRNG), `AT_PAGESZ`, `AT_UID`, `AT_EUID`, `AT_GID`, `AT_EGID`, the server ports `AT_LEANDROS_VFS_PORT` (256), `AT_LEANDROS_NET_PORT` (257) and `AT_LEANDROS_AUDIO_PORT` ([ipc.md](ipc.md)), `AT_ENTRY`, `AT_BASE`, `AT_SECURE`, `AT_HWCAP`, `AT_EXECFN`, `AT_RSEQ_FEATURE_SIZE`, `AT_RSEQ_ALIGN`, `AT_SYSINFO_EHDR` (the vDSO), `AT_NULL`.
7. **Point of no return**, in this order: robust futexes and PI locks of the old image are given up; `dethread_current_group` ends every other thread; close-on-exec descriptors are closed (VFS, sockets, epoll); `exec_commit_ids` sets the new ids and the dumpable flag; `vfork_complete` releases a vfork parent; the program path and argument area are recorded; caught signal handlers return to `SIG_DFL` (`SIG_IGN`, the mask and pending signals stay); `timer_create` timers end (`alarm`/`setitimer` go on); `replace_address_space` switches memory and never returns.

Rules that hold this together:

- **Threads end before descriptors close**, as Linux's `de_thread` precedes `do_close_on_exec`. Otherwise closing a close-on-exec socket wakes a sibling that then reads a closed descriptor.
- **A non-leader that calls `execve` takes over the leader's pid** (`take_over_leader`): it reaps its siblings, waits for a leader that is inside its own `exit()`, then exchanges pids with the leader in one `RUN_QUEUE` hold and inherits the leader-only state. Everything keyed by the tgid stays valid. A thread with a descriptor table of its own keeps it for the new image.
- **`replace_address_space` loads the kernel page table before the task's slot names the new space**, in the same `RUN_QUEUE` hold, as `exit` does; no CPU has a page table loaded that its slot does not name. Test: `killmt exec_root` (suite `execroot`).
- **From `exec_commit_ids` to the switch of memory** the ids belong to the new image and the memory to the old one. `exec_change_begin` marks this, and every check of the right to look into the process waits for its end (`exec_seq_settled`; Linux holds `exec_update_lock`). Nothing in that part may fail or wait for another process.
- **`ETXTBSY` in both directions:** from the exec until the last process that runs a program ends, it cannot be opened for writing or truncated (`fscore::textbusy`; not a memfd or an initrd program).
- **An `execve` that loses** against a kill or another thread's `exit_group` returns through `EXEC_LOST`, so the new image, the argument buffers and its private descriptor table are freed, and then the thread ends. What a killed exec holds outside the process is recorded in its `Task` and released by `drain_map_holds`.
- Because `replace_address_space` never returns, `sys_execve` drops its buffers explicitly before the call.

### Exit and group teardown

- `exit(code)` ends the calling thread. `exit_group(code)` ends the process. `exit_group_signal(signo)` is the path of every default-action kill and fatal fault; the wait status then carries the signal.
- `claim_group_exit` makes exactly one thread the owner of the group exit. The owner hands live children to init (`reparent_children`), ends its siblings and releases each one's descriptors, sockets, epoll instances and device grabs. If the owner is not the leader it does the leader's part too, `SIGCHLD` included.
- The last thread releases the address space before the task becomes a zombie (`release_exiting_address_space`), so memory is free when `wait4` returns ([memory.md](memory.md#teardown-is-the-owners-decision-not-the-last-arcs)).
- An orphaned process group with a stopped member gets `SIGHUP` and `SIGCONT`.
- A parent that ignores `SIGCHLD` or set `SA_NOCLDWAIT` has its children reaped at exit.
- Worker threads the kernel runs for a program (AIO, io_uring) end with its last thread, whatever ends it.

### Threads killed inside a system call

With `sched.killunwind=1` (the default, [sched/src/killunwind.rs](../../sched/src/killunwind.rs)) the kernel works as Linux does. SIGKILL, another signal whose default action ends the process, or the first `exit_group` sets the leader's `group_dying` and wakes every thread. Each wait returns an error, the stack unwinds, and at the return to user mode each thread runs its own `exit()` with the group's exit code and signal. Nobody waits for the others; the last thread does the process's part. A process that sends itself SIGKILL or SIGSTOP does not return from the call.

Rules for a wait in a system call:

- It ends on `has_deliverable_signal()` (interruptible) or `signal::fatal_signal_pending()` (killable), and it looks **after** it has published itself as a sleeper: the kill is published before sleepers are woken.
- It never retries in the kernel after an interruption without asking `fatal_signal_pending()`.
- Only a wait whose end is certain (a device command, another thread's critical section) may ignore a kill.

Details:

- A stop or a cgroup freeze does not hold a dying process, and it cannot clone.
- A thread inside `exit()` has no signals any more, so its closes are not cut short. A file server that never answers does not keep the process: FUSE and NFS give up (a FLUSH has 10 s; written pages have 10 s at a normal end and 1 s after a fatal signal).
- A dying thread may use the memory reserve, and a user copy fails instead of waiting for a page. The OOM killer keeps its victim while its threads end or free memory grows, and picks another after 2 s without either.
- `execve` is the one caller that still waits for its siblings: they park at their return to user mode and its loop reaps them. A kill during that wait ends the `execve`.
- `/proc/leandros_killunwind` lists dying threads with their system call and the time since the kill, counts threads reaped in place (`in_place_*`), and takes `on` and `off` from root.

With `sched.killunwind=0` the killer frees a sleeping sibling's kernel stack in place, so nothing on that stack is released. Only a sibling that others depend on is let out first (`ksync::pinned`): one that holds or awaits a sleeping lock, is in a `ksync::must_finish_begin` section, sleeps on a `KSemaphore` or `KWaitQueue`, or is already inside `exit()`. `/proc/leandros_asfree` counts violations (`kill_stale_nodes`, `kill_pinned_reaped`; both must stay 0).

Tests: `pthreadtest` (`killunwind`, `killwait`, `gkexit`, `late_leader`), `killmt`.

### Reaping: wait4, waitid and the exit log

`wait4`/`waitid` select by pid, any child, process group or pidfd, and by what changed (exited, stopped, continued). They sleep on a wait channel of the caller's tgid and are woken inside the exiting task's own run-queue hold. `SIGCHLD` is sent before `wait4` can return the child.

The scheduler recycles a zombie's slot as soon as its CPU has left it, so every exit is also recorded in `EXIT_LOG` ([sched/src/lib.rs](../../sched/src/lib.rs)); `wait_scan` reports a zombie in its slot or else its record. A child is waitable the moment it is a zombie.

- **Unwaited process records** sit in a pool of `MAX_PROCESSES` slots that is never overwritten. They count toward the process limit, so a parent that never waits gets `EAGAIN` from `fork` before the pool fills. A dying parent's records go to init.
- **Thread exits and consumed records** go to a ring of 256 entries.
- **Wait status** (`ExitStatus::wait_status`): a normal exit is `(code & 0xff) << 8`, a signal death has the signal in the low seven bits, and bit `0x80` is set when a [core file](signals.md#core-files) was written. `waitid`'s `si_code` and `si_status` come from the same value.

Tests: `waittest`, `sigchldtest`, `racetest`, `procmax` (`burst`: 400 children exit before any `wait4`).

### pidfds

`pidfd_open(pid, flags)` gives a descriptor that names one process for good (pid and start time). `EINVAL` for a non-leader thread or a flag other than `PIDFD_NONBLOCK`, `ESRCH` once the process is reaped. Pidfds are close-on-exec.

| Call | Behaviour |
|---|---|
| `poll`/`epoll` | `POLLIN` when no thread of the group is running any more, `POLLIN\|POLLHUP` once a waiter has consumed the exit. This is the same test `wait` uses, so a reader that waits for `EPOLLIN` and then calls `waitpid(WNOHANG)` (tokio) neither spins nor hangs |
| `waitid(P_PIDFD)` | waits for that child; `ECHILD` if it is not the caller's; `EAGAIN` on a non-blocking pidfd |
| `pidfd_send_signal` | as `kill`/`rt_sigqueueinfo`; a zombie accepts and drops the signal, a reaped process is `ESRCH` |
| `clone(CLONE_PIDFD)` | the pidfd is installed in the parent only and written through `parent_tid`; `EINVAL` with `CLONE_PARENT_SETTID` or `CLONE_THREAD`. If the word cannot be stored the call is `EFAULT` and no child is made. `clone3` has a `pidfd` field |
| `pidfd_getfd` | duplicates another process's descriptor, close-on-exec, under the ptrace access rule ([namespaces.md](namespaces.md#ptrace-and-proc-access-gate)) |

Test: `syscalltest` (the pidfd cases).

### Process groups, sessions and credentials

- **Groups and sessions:** `setpgid`/`setsid`/`getsid` follow Linux's rules ([sched/src/cred.rs](../../sched/src/cred.rs)). `kill(0)`, `kill(-pgid)` and `killpg` deliver once per process. Terminal job control is in [servers/tty-and-vt.md](../servers/tty-and-vt.md), stops in [signals.md](signals.md#job-control-stops).
- **Credentials:** real, effective and saved uid and gid plus supplementary groups per task, and capability sets per thread ([sched/src/caps.rs](../../sched/src/caps.rs)). A privileged operation asks for its capability in the user namespace that owns the object ([namespaces.md](namespaces.md)). Accounts and login: [servers/security.md](../servers/security.md).
- **`chroot(2)`** confines symlink and descriptor-to-path resolution; a cwd outside the new root moves to the root.
- **Priority:** `setpriority` clamps to -20..19 with Linux's permission rules (`EACCES` below `RLIMIT_NICE`, 0 by default); `getpriority` returns `20 - nice`. The nice value is the task's weight in the [scheduler](scheduler.md).
- **Thread name:** `prctl(PR_SET_NAME)`, up to 15 bytes, behind `/proc/<pid>/comm`, `stat` and `status`. An unnamed thread has its program's basename; a fork child inherits the name; `execve` resets it; a zombie keeps it until its parent has waited.
- **`/proc/<pid>/exe`** names the program by the path it was run by, in the mount namespace it was run in. It follows a rename of the file or of a directory above it, and gets ` (deleted)` when the file is removed or replaced.
- **`/proc/<pid>/cmdline` and `environ`** read the argument area that `execve` recorded from the process's own memory, so they show an in-place retitle ([servers/vfs.md](../servers/vfs.md#proc)).
- **Start time:** `Task::start_ns`, field 22 of `/proc/<pid>/stat`.

### Kernel threads

A kernel thread (`sched::kthread::spawn`, which answers `None` without memory) is a task flagged `kthread` with session and process group 0.

- **pid 1 belongs to init:** a kernel thread never gets it, whenever it starts.
- **Returning is `kthread_exit()`:** the task is reaped at once and leaves no zombie, exit record or exit hook.

Every boot spawns two canaries (`kexit0`, `kexit1`); test `test_kthread_exit` in `ps` checks `/proc/1/stat` and that no kernel zombie is left.

### ptrace

[sched/src/ptrace.rs](../../sched/src/ptrace.rs). Off (`ENOSYS`) unless the command line has `yama.ptrace_scope=<n>`: 0 the classic rule, 1 only descendants and processes that named the tracer with `prctl(PR_SET_PTRACER)`, 2 only `CAP_SYS_PTRACE`, 3 nobody.

**Implemented** (what strace and gdb need): `TRACEME`, `ATTACH`, `SEIZE`, `DETACH`, `CONT`, `SYSCALL`, `SINGLESTEP`, `KILL`, `INTERRUPT`, `LISTEN`, `SETOPTIONS` (syscall marking; fork, vfork, clone, exec, vfork-done and exit events; `EXITKILL`), `GETEVENTMSG`, `GETSIGINFO`/`SETSIGINFO`, `GETSIGMASK`/`SETSIGMASK`, `GET_SYSCALL_INFO`, `PEEKTEXT`/`PEEKDATA`/`POKETEXT`/`POKEDATA`, `GETREGSET`/`SETREGSET` (general and floating-point registers; on aarch64 also TLS and the system call number), and on x86-64 `PEEKUSER`/`POKEUSER`, `GETREGS`/`SETREGS`, `GETFPREGS`/`SETFPREGS`.

**Not implemented:** hardware breakpoints and watchpoints (a debugger is told there is no free slot and single-steps instead), the AVX halves (`NT_X86_XSTATE`), seccomp events. An unknown request is `EIO`.

- **Who may attach** (`may_attach`, decided in the `RUN_QUEUE` hold that makes the link): not one's own process, a kernel thread, an exiting or already traced thread; real ids equal to all ids of the target, or `CAP_SYS_PTRACE` over its user namespace; the target dumpable, or that capability; no more permitted capabilities than the tracer; then the scope. Every other request is `ESRCH` to anyone but the tracer thread.
- **execve:** an attach waits from the look at the file's set-ID bits to the commit of the new credentials (`Task::exec_guard`). Under a tracer without `CAP_SYS_PTRACE` set-ID bits give nothing.
- **Stops:** a trace stop is `TaskState::Stopped` (`t` in `/proc/<pid>/stat`). Only the tracer, its end or a kill ends it; SIGCONT and a cgroup thaw do not.
- **End of a process:** each thread stops in `PTRACE_EVENT_EXIT` if its tracer asked for it, and stays until the tracer lets it go or is gone, or another SIGKILL comes (Linux ignores that one). Not so the siblings an `execve` ends, nor a victim of the OOM killer.
- **Registers:** a change that is not allowed stores nothing (Linux stores the registers before it). x86-64: segment registers cannot change; `rip`, `fs_base` and `gs_base` must be user addresses; only the program's own `eflags` bits are taken. aarch64: only NZCV, TCO, DIT, SSBS and BTYPE of PSTATE are taken. At a system call's entry the tracer can change number and arguments (seccomp judges the new call) or cancel it with -1; at the exit it can change the result.
- **Memory:** every access asks for the right again and leaves mapped devices alone. Reads reach pages without access rights (not `MADV_GUARD_INSTALL` guards). A store into a private mapping, read-only or without rights, goes to a private copy of the page with the protection unchanged (`AddressSpace::debug_store`), so a breakpoint never reaches the file or another process. A shared mapping is written only where the tracee may write.
- **Single step:** TF on x86-64; `SPSR.SS` with `MDSCR_EL1.SS` on aarch64. A system call is one step; a step with a signal ends at the handler's first instruction.
- **Reports:** `wait4`/`waitid` look at the caller's tracees first. The parent is told of a tracee's death at once; Linux waits until the tracer has collected it.
- **Cost:** an untraced thread pays nothing; the system call path tests a word it reads anyway.
- **Another process's memory** (`process_vm_readv`/`process_vm_writev`, `/proc/<pid>/mem`): the same switch and the rule for attaching. Without the switch the calls are `ENOSYS` and only one's own `mem` opens. The calls keep to the rights of the pages and end at the first forbidden one with a partial result. `mem` passes over them, as a debugger needs: a write to a private page makes the process its own copy; a shared mapping that the process may not write is `EIO`. An open `mem` belongs to its address space: after `execve` or exit it reads and writes 0 bytes.

Tests: the `ptrace_*` cases of `exectest`, `ptracetest.py`.

## Design decisions

### Fatal signals and faults end the whole thread group

Every default-action kill and every fatal user fault goes through `exit_group_signal`, never `exit`. `exit` ends one thread, and a process signal is preferably delivered to a blocked thread, which is rarely the leader: with a single-thread exit a multithreaded process survived its own `kill -9`.

Exactly one owner runs the group exit (`claim_group_exit`). Each thread holds its own reference to the shared address space, and it is freed only after the last thread is off its CPU and that CPU is back on the kernel page table. Test: `killmt` (kill and exec modes, with siblings running on other CPUs at the moment of the kill).

### A zombie stays a zombie, whatever else the exit path does

`exit()` sets `Task.zombie_marked` when the task becomes a zombie, and everything outside the dispatcher reads `Task::eff_state()`: `/proc/<pid>/stat`, `wait`, the pidfd check. The tail of `exit()` still takes sleeping locks, and a contended one would otherwise show the task as blocked or ready and it would never be reaped (`zomb_blocked` in `/proc/rqhold` counts such parks).

The same holds after the slot is recycled: while the exit record is unconsumed the process is a zombie to every observer (`Z` in `/proc/<pid>/stat`, `kill(pid, 0)` succeeds, `setpgid` finds its group). Once a `wait` has consumed the exit the pid is gone for `kill`, `/proc` and `pidfd_open` alike.

When the last non-leader threads leave while the leader is parked off its CPU, the group is checked again after the removed member's address-space drop is done, and the parent is told exactly once. `/proc/leandros_asfree` counts these (`ll_recheck_reaps`, `ll_settle_reaps`) and has root-only controls that stretch the races for the tests (`exithold`, `exechold`, `exitrace`, `dropdelay`, `killgone`). Tests: `syscalltest pidfd_zombie_contend`, `pthreadtest late_leader`.

### Exec, fatal signals and clone racing a group exit

A decision to end the group is claimed in the `RUN_QUEUE` hold that makes it, so an `execve` by a non-leader cannot slip between decision and claim.

- **A fatal signal is never lost with a reaped sibling.** When the exec reaps a thread that has an unblocked SIGKILL or a pending signal whose default action ends the process, that signal becomes the exec's `forced_exit` and the exec fails with it.
- **`claim_fatal_signal_locked`** runs in the hold that dequeues a default-kill signal or decides a fault gets no handler. Either that thread owns the group exit and a racing exec dies, or the exec owns it and gets the signal.
- **A fatal `tgkill`** at a thread that is already gone wakes the whole group; one at a sibling the exec has already marked goes to the exec.
- **`clone`/`fork`** look for a group exit in the hold that enqueues the child.

Test: `killmt proclife` (`exec_kill`, `exec_exit`, `exec_sibterm`, `exec_sibfault`, `exec_umount`, `exit_kill`, `self_kill` and others).

### The exit log, not a delayed reaper

Only the CPU that owns a task's slot may free it, because the kernel stack may be in use until the switch away. So the reaper cannot wait for the parent, and the parent cannot rely on the slot. Recording the exit and letting `wait` read both removes the race without coupling the two.

## Code and tests

| What | Where |
|---|---|
| Task, states, exit status | [sched/src/task.rs](../../sched/src/task.rs) |
| fork, clone, vfork | [sched/src/clone.rs](../../sched/src/clone.rs) |
| exit, group kill, de-thread, wait, exit log, tgid table | [sched/src/lib.rs](../../sched/src/lib.rs) |
| Killed threads | [sched/src/killunwind.rs](../../sched/src/killunwind.rs), [sched/src/killcheck.rs](../../sched/src/killcheck.rs) |
| Program paths | [sched/src/exepath.rs](../../sched/src/exepath.rs) |
| Credentials, capabilities | [sched/src/cred.rs](../../sched/src/cred.rs), [sched/src/caps.rs](../../sched/src/caps.rs) |
| ptrace | [sched/src/ptrace.rs](../../sched/src/ptrace.rs) |
| Another process's memory | [kernel/src/process_vm.rs](../../kernel/src/process_vm.rs), `mem_spec` in [servers/procfs/src/lib.rs](../../servers/procfs/src/lib.rs) |
| ELF loader | [elf/src/lib.rs](../../elf/src/lib.rs) |
| `sys_execve`, `sys_clone_or_fork`, wait, pidfd, `chroot`, `setpriority` | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |

Test programs ([development/testing.md](../development/testing.md)): `forktest`, `waittest`, `sigchldtest`, `racetest` (life cycle, waits, `SIGCHLD`); `killmt` (kills and execs of multithreaded processes, memory given back); `pthreadtest`; `exectest` (`#!` scripts, permissions, W^X segments, ptrace); `syscalltest` (pidfds, `uaccess_readonly` for stores that must answer `EFAULT`); `procmax` and `taskmaxtest` (limits and scaling); `jobtest` (job control on a pty).

## See also

- [threads-and-futex.md](threads-and-futex.md): threads, futexes
- [signals.md](signals.md): delivery, frames, stops, core files
- [memory.md](memory.md): address spaces, copy-on-write fork, demand paging
- [scheduler.md](scheduler.md): run queue, weights
- [namespaces.md](namespaces.md): PID and user namespaces, the access rule for looking into a process
