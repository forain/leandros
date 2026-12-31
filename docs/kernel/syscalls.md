# System calls

The kernel answers the real Linux system-call numbers of each architecture, with Linux's structure layouts and error codes. musl and stock `*-linux-musl` programs (Mesa, D-Bus, COSMIC, Firefox) therefore run without source patches. A few private calls remain for port IPC and for listing devices. This page covers the entry conventions, the numbering, the dispatcher, the path resolver, the error conventions, and the asynchronous I/O calls (Linux AIO and io_uring, both behind a boot option).

| Item | Value |
|---|---|
| Dispatcher | `syscall_dispatch` → `dispatch` → `dispatch_inner` in [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| Linux numbers named | 282 on AArch64, 309 on x86-64 (`mod nr`, one per architecture) |
| Private calls | 510 to 523, 590 and 591, the same on both architectures |
| Unknown number | `ENOSYS`, always logged: `[SYSCALL] ENOSYS nr=… pid=…` |
| Interrupts | masked for the whole call ([scheduler.md](scheduler.md#preemption-and-the-kernels-interrupt-model)) |

## Kernel command line

| Option | Default | Effect |
|---|---|---|
| `aio=1` | off | Linux AIO (`io_setup` and the others); `ENOSYS` without it |
| `io_uring=1` | off | io_uring; `ENOSYS` without it |
| `abi.lax=0` | lax | an option number that no table knows is refused instead of accepted |

## How it works

### Entry

Both architectures follow Linux:

| | Entry | Number | Arguments | Return |
|---|---|---|---|---|
| AArch64 | `svc #0` | `x8` | `x0` to `x5` | `x0` |
| x86-64 | `syscall` | `rax` | `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9` | `rax` |

The entry code saves a `UserFrame` on the kernel stack and passes its address on; signal delivery, `rt_sigreturn`, `clone` and `execve` use it. On x86-64 the entry switches to a per-CPU kernel stack ([arch-x86_64.md](arch-x86_64.md#syscall-entry-and-per-cpu-stacks)); on AArch64 the exception vector already runs on the kernel stack ([arch-aarch64.md](arch-aarch64.md#exception-vectors-and-the-el1-fault-path)). A result is `-errno`, as on Linux.

### Numbers

The two architectures have different numbers for the same call (`mmap` is 222 on AArch64 and 9 on x86-64), and AArch64 has no legacy calls (`open`, `stat`, `fork`, `poll`; only the `*at` and `p*` forms). The numbers are two `mod nr` blocks, and the dispatcher matches on the names, so the arms are shared. Every suite runs on both architectures, which is the defence against a wrong number.

What is implemented, with the page that describes it:

| Area | Calls | Page |
|---|---|---|
| Memory | `mmap`, `munmap`, `mprotect`, `brk`, `mremap`, `mincore`, `madvise`, `mlock` and its family, `membarrier`, `get_mempolicy`, `set_mempolicy`, `mbind` (one node) | [memory.md](memory.md) |
| Processes and threads | `clone`, `clone3`, `fork` and `vfork` (x86-64), `execve`, `exit`, `exit_group`, `wait4`, `waitid`, `pidfd_open`, `pidfd_send_signal`, `pidfd_getfd`, `set_tid_address`, `rseq`, `prctl`, credentials, priorities, limits, `getrusage` | [processes.md](processes.md), [threads-and-futex.md](threads-and-futex.md) |
| Signals | `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`, `sigaltstack`, `kill`, `tkill`, `tgkill`, `rt_sigqueueinfo`, `signalfd` | [signals.md](signals.md) |
| Time | `clock_gettime`, `adjtimex`, `clock_adjtime`, `clock_nanosleep`, `nanosleep`, POSIX timers, `timerfd`, `restart_syscall` | [time.md](time.md) |
| Files | the whole VFS surface with the `*at` calls, extended attributes, pipes, `eventfd`, `inotify`, `fanotify`, `name_to_handle_at`, `open_by_handle_at`, `memfd_create`, `close_range`, `sendfile`, `splice`, `tee`, `vmsplice`, the mount calls | [../servers/vfs.md](../servers/vfs.md) |
| Event loops | `poll`, `ppoll`, `select`, `pselect6`, `epoll_*` | [event-loop.md](event-loop.md) |
| Sockets | AF_UNIX, AF_INET and AF_INET6, `SCM_RIGHTS`, `sendmmsg`, `recvmmsg` | [../servers/networking.md](../servers/networking.md) |
| System V IPC | `shm*`, `sem*`, `msg*` | [sysvipc.md](sysvipc.md) |
| Namespaces and sandboxes | `unshare`, `setns`, `chroot`, `pivot_root`, `capget`, `capset`, `seccomp`, `landlock_*`, `bpf` (cgroup device programs) | [namespaces.md](namespaces.md) |
| Modules, kexec | `init_module`, `finit_module`, `delete_module`; `kexec_file_load` and `reboot(LINUX_REBOOT_CMD_KEXEC)` | [modules.md](modules.md), [boot.md](boot.md#kexec-leandros-to-leandros) |
| Asynchronous I/O | Linux AIO, io_uring | below |

**Calls that are not implemented** answer as Linux would for the caller. `acct`, `swapon`, `iopl` and `ioperm` are `EPERM` for an unprivileged caller and `ENOSYS` for root. Kernel keyrings (`add_key`, `keyctl`), `statmount` and `listmount` answer `ENOSYS` without a log line, as a Linux without them does; podman, crun and systemd probe them once and fall back to `/proc/self/mountinfo`. `kexec_load` (the form with a segment list) does not exist.

### Private calls

| Number | Name | Purpose |
|---|---|---|
| 510 | `SYS_SPAWN` | start a task at an entry point and stack in the caller's address space |
| 511, 512, 513 | `SYS_IPC_SEND`, `RECV`, `CALL` | port IPC ([ipc.md](ipc.md)) |
| 514 | `SYS_PORT_CREATE` | create a port that the caller owns (for `racetest`) |
| 515 to 520, 523 | `SYS_BLKDEV_COUNT/INFO/NAME`, `SYS_PCIDEV_COUNT/INFO`, `SYS_USBDEV_COUNT/INFO` | device lists for `lsblk`, `lspci`, `lsusb` |
| 521, 522 | `SYS_MOUNTS_COUNT/INFO` | the mount table for `mount` and `lsblk` |
| 590 | `SYS_DBG_SERIAL_WRITE` | debugging: write a short string straight to the serial port, also when a compositor owns the console |
| 591 | `SYS_SECPROBE` | root only: `privtest` asks from inside the kernel whether hardware hardening is active (`ENOSYS` on x86-64) |

Programs written for LeandrOS reach them through `leandros-libc` ([userland/libc](../../userland/libc)); ported software never needs them. The first ABI of the kernel had ten native calls numbered from 0, which collided with Linux's numbers; these private calls and the Linux calls replaced it.

### Options without an implementation

`setsockopt`, `prctl`, `madvise` and `fcntl` take an option number, and Linux has more of them than this kernel. [lib/abi-noop](../../lib/abi-noop) names each one with a verdict: implemented, accepted without effect (with the reason why that is harmless), or refused with the errno of a Linux without the feature. The last arm of each call asks this table, so a new option goes into the table or gets an arm of its own. A number that no table knows is accepted, or refused with `abi.lax=0`. `/proc/kmemstat` counts each answer (lines `abi <call> <name> <level> <number> <count>`), which shows what the programs of a running system really ask for.

### The dispatcher

1. **`syscall_dispatch`** (called from the entry code) turns the internal restart codes (`ERESTARTSYS`, `ERESTARTNOHAND`, `ERESTART_RESTARTBLOCK`) into `EINTR` in the frame and records them, so that the signal pass can run the call again exactly when Linux would ([signals.md](signals.md)).
2. **`dispatch`** records the call per CPU and per process for the watchdog and Ctrl-T, runs the tracers that are switched on, checks the canary of the kernel stack ([invariants.md](invariants.md#kernel-stacks-are-128-kib-guarded-and-policed)), fires expired POSIX timers and serves a pending VT switch. It also translates the descriptor arguments: a socket or epoll descriptor is an entry of the process's one descriptor table that names a handle of the net server or of epoll, and the code for each kind goes by the handle. A raw handle number from user space is `EBADF`. Socket calls on something that is not a socket answer `ENOTSOCK`, not `EBADF`; libpulse and others depend on the difference.
3. **`dispatch_inner`** is one `match` on the number. Each arm is a direct call. A table of function pointers would need wrappers anyway, because some calls have their arguments in another order on each architecture (`clone`).

### One path resolver

Every call that takes a path goes through one resolver in [kernel/src/syscall.rs](../../kernel/src/syscall.rs):

- **`resolve_user_path(ptr)`** copies the string, refuses the empty path with `ENOENT`, joins a relative path onto the task's working directory, removes `.` and `..`, and returns a `KPath`: an absolute path in kernel memory.
- **`resolve_at_path(dirfd, ptr)`** is for the `*at` calls. A relative path with a real `dirfd` is joined onto the path that the descriptor was opened by.
- **`chroot`** is applied in the same place: an absolute path starts at the task's root, `..` never climbs above it, and a descriptor's path is translated back into the root's view before the join.
- The target of `symlink(2)` is copied as it is and never resolved.

The servers get the `KPath` in place of the user pointer. Kernel memory is mapped in every address space and the caller waits for the whole call, so the buffer outlives every server that reads it. Symbolic links and the permission of each component are handled by the VFS and the file systems ([../servers/vfs.md](../servers/vfs.md#path-resolution)). Limits are Linux's: `PATH_MAX` 4096 bytes, `NAME_MAX` 255, `ENAMETOOLONG` beyond. Mount namespaces add to this ([namespaces.md](namespaces.md#mount-namespaces)).

One resolver means that `dirfd`, `chroot` and the `AT_*` flags are implemented once. Before it existed, each call treated paths its own way, and most ignored `dirfd`.

### clone3

`clone3` reads `struct clone_args` by its size (`EINVAL` below 64 bytes, `E2BIG` above a page or for unknown fields that are not zero) and goes the way of `clone`.

- `set_tid` chooses the child's pid: with `CAP_CHECKPOINT_RESTORE` or `CAP_SYS_ADMIN` in the initial user namespace (`EPERM`), one level (`EINVAL` for more), `EEXIST` when the number is in use.
- `CLONE_INTO_CGROUP` starts the child in the cgroup whose directory the descriptor names. The rights are those of a write to its `cgroup.procs` (`EACCES`; `ENOENT` outside of the cgroup namespace); `EBUSY` for a cgroup that hands out controllers, `ENODEV` for a removed one, `EAGAIN` over its `pids.max`. With `CLONE_THREAD` only the caller's own cgroup is allowed (`EOPNOTSUPP`).
- `CLONE_CLEAR_SIGHAND` gives the child default actions; ignored signals stay ignored.
- `CLONE_PIDFD` reserves the descriptor before the child exists, so a full table fails the call with `EMFILE` and no child.
- The exit signal is what the parent gets when the child ends; 0 sends nothing. A child whose exit signal is not `SIGCHLD` is seen only by a wait with `__WCLONE` or `__WALL`.

### Error conventions

- **Match Linux exactly**, including which error wins when several apply ([../overview/design-principles.md](../overview/design-principles.md)).
- **An errno names its cause.** `ENOMEM` goes through `enomem_site` ([memory.md](memory.md#enomem-must-name-its-cause)), and a full table says so in one log line.
- **`ENOSYS` is never silent**, except for the probed calls above: it is the most common way a ported program dies without a word.
- **A stub that lies is worse than `ENOSYS`.** `mincore` once answered success for any address; Mesa uses it to test a pointer and crashed on an invalid one.

### File handles are classed per filesystem

`name_to_handle_at` and `open_by_handle_at` encode a handle the way the owning file system does, as on Linux:

- **f2fs and tmpfs** by inode number and generation. A renamed file opens again, a deleted one is `ESTALE`, and a handle to a hard link survives the removal of the name it was made from. `AT_HANDLE_FID` returns the identity only.
- **xfs, sysfs, FAT, fuse** and every other mount served through `fscore`, by inode number and generation through the volume (`Serve::ino_path`). A fuse handle holds only while the kernel knows the node.
- **procfs, devpts, mqueue, overlayfs:** `EOPNOTSUPP`.
- **cgroup2** by its ids, which are never used again ([namespaces.md](namespaces.md#cgroup-v2)).

The records of `fanotify` carry the same handles.

`statx` reports `STATX_MNT_ID`, the id that `/proc/self/mountinfo` shows; flatpak and ostree refuse a `statx` without it. A bind mount in the first namespace shares the id of its source.

### Worker threads

I/O that goes on after the call that asked for it is done by threads of the process itself, named `iou-wrk` ([kernel/src/iowork.rs](../../kernel/src/iowork.rs)). They never run user code, block every signal but `SIGKILL` and `SIGSTOP`, count as threads in `/proc` and against `RLIMIT_NPROC`, and act with the credentials of the thread that asked.

- A process has up to four per CPU (32 at most) and one more that watches descriptors. One without work for 5 s ends.
- `exit_group` and `execve` first wait for the writes that `io_submit` has accepted; the threads of a killed process still do those that none has begun (with `sched.killunwind=0` some can be lost). io_uring requests that were not begun are given up, as on Linux.
- The child of a `vfork` gets none: its transfers run inside the call.
- What is queued or waits for a descriptor takes at most 64 MiB of kernel memory, one user half of it. Beyond that a file transfer runs inside the call, and a request that would have to wait for a descriptor ends with `ENOMEM`.

### Linux AIO (`aio=1`)

`io_setup`, `io_submit`, `io_getevents`, `io_pgetevents`, `io_cancel` and `io_destroy`. A read or write of a regular file opened with `O_DIRECT` is done by a worker thread, so several run at once; everything else runs inside `io_submit`, as on Linux. `io_cancel` answers `EINVAL`. Files and block devices only; no `IOCB_CMD_POLL`. The ring lies in the process at the address that is the context's id and has Linux's layout, so libaio and QEMU read events from it without a call; the kernel believes nothing in it but the head. `/proc/sys/fs/aio-max-nr` limits all contexts together (one user: half of it); `/proc/sys/fs/aio-nr` is what is taken.

### io_uring (`io_uring=1`)

`io_uring_setup`, `io_uring_enter` and `io_uring_register`.

| | Supported |
|---|---|
| Operations | `NOP`, `READ`, `WRITE`, `READV`, `WRITEV`, `FSYNC` (with `DATASYNC`; always the whole file), `POLL_ADD` (once), `POLL_REMOVE`, `ASYNC_CANCEL` (by `user_data`) |
| Setup flags | `CQSIZE`, `CLAMP` |
| Request flags | `ASYNC` (without effect) |
| Enter flags | `GETEVENTS`, `EXT_ARG`; `SQ_WAKEUP` and `SQ_WAIT` have no effect |
| Register | `EVENTFD`, `UNREGISTER_EVENTFD`, `PROBE` |

Anything else is `EINVAL`: no links, registered files or buffers, timeouts, socket operations, multishot or `SQPOLL`. Transfers of files at an offset and `FSYNC` are done by the workers. A pipe, socket or the like is tried in the call and, if it would block, again when it is ready. Terminals and devices answer `EOPNOTSUPP`, and so do several buffers on a datagram socket. All rings together have 64 MiB, one user half of it (`ENOMEM`).

Different from Linux: a request that waits for a descriptor is cancelled (`ECANCELED`) when that descriptor is closed, and `io_uring_enter` answers `EBUSY` while as many requests run, or have completions without room, as the completion queue has entries.

## Design decision: real Linux numbers

The alternative was an ABI of our own with a translation layer in the C library. That needs a patched library for every language runtime (Rust's std, Go, Mesa's raw system calls) and is never bug-compatible with what those programs were tested against. The cost of the choice is two tables of numbers, and Linux's behaviour to match case by case.

## Other facts

- The vDSO answers the clock calls without a system call where the counter allows it ([time.md](time.md)). On AArch64 a one-page `rt_sigreturn` trampoline is mapped at `0x7fff_ff00_0000`, because musl installs handlers without `SA_RESTORER`.
- Not implemented: `kexec_load`, kernel keyrings, `statmount` and `listmount`, process accounting, swap.

## Code and tests

| What | Where |
|---|---|
| Dispatcher, numbers, private calls, resolver | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| Linux AIO | [kernel/src/aio.rs](../../kernel/src/aio.rs), test `abitest aio` |
| io_uring, worker threads | [kernel/src/uring.rs](../../kernel/src/uring.rs), [kernel/src/iowork.rs](../../kernel/src/iowork.rs), test `abitest uring` |
| Entry code | [arch/x86_64/src/syscall.rs](../../arch/x86_64/src/syscall.rs), [arch/aarch64/src/exception_asm.s](../../arch/aarch64/src/exception_asm.s) |
| Wrappers for the private calls | [userland/libc](../../userland/libc) |

Every regression suite is a test of system calls. `uptrtest` drives calls against buffers that are valid but not yet mapped, and against deliberate `EFAULT` cases. `vfstest` covers the resolver. `nettest` and `proctest` are C sources that are compiled unchanged for a Linux host and for LeandrOS, so their expectations have been checked against Linux. See [../development/testing.md](../development/testing.md).
