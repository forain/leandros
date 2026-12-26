# System calls

LeandrOS began with a ten-call native ABI built around IPC ports. It has since grown a **Linux syscall personality**: the dispatcher answers the real Linux syscall numbers of each architecture, so musl's Linux platform layer and stock `*-unknown-linux-musl` binaries — Mesa, D-Bus, COSMIC, Firefox — run without source patches. This page covers the register conventions, the original native table and where it went, the per-architecture numbering, the private calls that remain, the dispatcher's structure, the single path resolver, and the errno conventions.

## Overview

| Item | Value |
|---|---|
| Dispatcher | `syscall_dispatch` → `dispatch` → `dispatch_inner` in [kernel/src/syscall.rs](../../kernel/src/syscall.rs) (~22k lines) |
| Linux numbers named | 263 on AArch64, 289 on x86-64 (`mod nr`, one per architecture) |
| Private calls | 510–523, 590 and 591, identical on both architectures |
| Unknown number | `ENOSYS`, logged unconditionally: `[SYSCALL] ENOSYS nr=… pid=…` |
| Interrupt state | IRQs masked for the whole call ([scheduler.md](scheduler.md#preemption-and-the-kernels-interrupt-model)) |

## How it works

### Register conventions

Both follow Linux:

| Arch | Entry | Number | Arguments | Return |
|---|---|---|---|---|
| AArch64 | `svc #0` → `exc_el0_sync` | `x8` | `x0`–`x5` | `x0` |
| x86-64 | `syscall` (STAR/LSTAR/FMASK MSRs) | `rax` | `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9` | `rax` |

The trap stubs save a `UserFrame` on the kernel stack and pass its address as `frame_ptr`, which signal delivery, `rt_sigreturn`, `clone` and `execve` use. On x86-64 the entry switches to a per-CPU kernel stack with `swapgs` ([arch-x86_64.md](arch-x86_64.md#syscall-entry-and-per-cpu-stacks)); on AArch64 the exception vector already runs on `SP_EL1` ([arch-aarch64.md](arch-aarch64.md#exception-vectors-and-the-el1-fault-path)). Return values are `-errno` in the Linux style.

### The original native ABI

The first ABI was ten calls, numbered from 0:

| Number | Name | Args | Returns |
|---|---|---|---|
| 0 | `send` | port, msg_ptr | 0 / errno |
| 1 | `recv` | port, msg_ptr | 0 / errno |
| 2 | `call` | port, msg_ptr | 0 / errno |
| 3 | `map_mem` | virt, size, flags | 0 / errno |
| 4 | `unmap_mem` | virt, size | 0 |
| 5 | `yield` | — | 0 |
| 6 | `exit` | code | — |
| 7 | `spawn` | entry_va, stack_va, priority | pid / errno |
| 8 | `clock_gettime` | dest_ptr | 0 / errno |
| 9 | `wait` | pid, status_ptr | 0 / errno |

Those numbers collided with Linux's (0 is `read` on x86-64), so when the personality arrived the native calls moved. Today's mapping: the IPC primitives are private calls 511–513; `map_mem`/`unmap_mem` became `mmap`/`munmap`/`mprotect`/`brk`; `yield`, `exit`, `clock_gettime` and `wait` are `sched_yield`, `exit`/`exit_group`, `clock_gettime` and `wait4`/`waitid` at their Linux numbers; `spawn` survives as private call 510.

### Private calls

| Number | Name | Purpose |
|---|---|---|
| 510 | `SYS_SPAWN` | Start a task at an entry point and stack in the caller's address space |
| 511 / 512 / 513 | `SYS_IPC_SEND` / `RECV` / `CALL` | Port IPC ([ipc.md](ipc.md)) |
| 514 | `SYS_PORT_CREATE` | Create a port owned by the caller (servers create theirs kernel-side; this exists so `racetest` can exercise the raw blocking path) |
| 515–520, 523 | `SYS_BLKDEV_COUNT/INFO/NAME`, `SYS_PCIDEV_COUNT/INFO`, `SYS_USBDEV_COUNT/INFO` | Device enumeration behind `lsblk`, `lspci`, `lsusb` (Linux does this through sysfs and ioctls) |
| 521 / 522 | `SYS_MOUNTS_COUNT/INFO` | The live mount table for `mount`/`lsblk` |
| 590 | `SYS_DBG_SERIAL_WRITE` | Gated debug: write a short user string straight to the serial transmitter, framed, so a checkpoint survives a compositor owning the console |
| 591 | `SYS_SECPROBE` | Root-only probe `privtest` uses to check, from inside the kernel, that hardware hardening is active (`ENOSYS` on x86-64) |

Everything else uses Linux numbers. Programs written for LeandrOS reach the private calls through `leandros-libc`; ported software never needs them.

### The Linux personality and per-architecture numbers

The two architectures have genuinely different numbers for the same call — `mincore` is 232 on AArch64 and 27 on x86-64, `clock_gettime` 113 and 228, `mmap` 222 and 9 — and AArch64 lacks the legacy calls entirely (no `open`, `stat`, `fork`, `poll`; only the `*at` and `p*` forms). The tables are two `cfg`-gated `mod nr` blocks, and the dispatcher matches on the constant names, so the match arms are shared and only the numbers differ. Getting a number backwards is a class of bug this project has paid for more than once; the defence is that every suite runs on both architectures.

Coverage, by area (each links to the page that owns the semantics):

- memory: `mmap`, `munmap`, `mprotect`, `brk`, `mremap`, `mincore`, `madvise`, `membarrier` (global and private expedited, `SYNC_CORE` on AArch64), `get_mempolicy`/`set_mempolicy`/`mbind` for one node ([memory.md](memory.md));
- processes and threads: `clone` (incl. `CLONE_PIDFD`, `CLONE_VFORK` with or without `CLONE_VM`), `clone3`, `fork`/`vfork` (x86-64), `execve`, `exit`, `exit_group`, `wait4`, `waitid` (incl. `P_PIDFD`), `pidfd_open`/`pidfd_send_signal`/`pidfd_getfd`, `set_tid_address`, `rseq`, `prctl`, credentials, `chroot`, `pivot_root`, priorities and rlimits ([processes.md](processes.md), [threads-and-futex.md](threads-and-futex.md));
- signals: `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`, `sigaltstack`, `kill`/`tkill`/`tgkill`, `rt_sigqueueinfo`, `signalfd` ([signals.md](signals.md));
- time: `clock_gettime`, `adjtimex`/`clock_adjtime`, `clock_nanosleep`, `nanosleep`, POSIX timers, `timerfd`, `restart_syscall` ([time.md](time.md));
- I/O and files: the full VFS surface, `openat`/`faccessat2`/`renameat2`/`utimensat`, xattrs, `getdents64`, pipes, `eventfd`, `inotify`, `fanotify` (notification groups, `FAN_REPORT_FID`/`DIR_FID`/`NAME` info records, `FAN_OPEN_EXEC_PERM`, `FAN_DENY_ERRNO`), `name_to_handle_at`/`open_by_handle_at` (the same FID handle format as fanotify), `memfd_create`, `close_range`, `sendfile`, `splice`/`tee`/`vmsplice` ([servers/vfs.md](../servers/vfs.md));
- event loops: `poll`/`ppoll`, `select`/`pselect6`, `epoll_*` ([event-loop.md](event-loop.md));
- sockets: AF_UNIX, AF_INET (TCP/UDP/ICMP), `SCM_RIGHTS`, `sendmmsg`/`recvmmsg`, UDP GSO ([servers/networking.md](../servers/networking.md));
- misc: `uname`, `getrandom`, `reboot`, `getcpu`, `getrusage` and `wait4`'s `rusage` (user/system split, maxrss carried across execve, minflt/majflt where a fault is major only when it reached a device, nvcsw/nivcsw; `RUSAGE_THREAD` is the thread's own), `unshare` and `setns` ([namespaces.md](namespaces.md)), `capget`/`capset`.

Deliberate non-implementations answer the way Linux would for the caller: root-only operations the kernel does not implement (`acct`, `swapon`, `iopl`/`ioperm`) return `EPERM` to an unprivileged caller, as Linux's capability check would, and `ENOSYS` to root. `kexec_file_load` (x86-64 320, AArch64 294) and `reboot(LINUX_REBOOT_CMD_KEXEC)` are implemented and root-only ([boot.md](boot.md#kexec-leandros-to-leandros)); `kexec_load` (the segment-list form) is not.

### Options without an implementation

`setsockopt`, `prctl`, `madvise` and `fcntl` take an option number, and Linux has more of them than this kernel. [`lib/abi-noop`](../../lib/abi-noop) names each one with a verdict: implemented, accepted without effect (with the reason why that is harmless: a hint, or something that does not exist here) or refused with the errno of a Linux without the feature. A program then takes the fallback it has. The last arm of each call asks this table; a new option goes into the table or gets an arm of its own. A number that no table knows is accepted, and refused with `abi.lax=0` on the command line. `/proc/kmemstat` counts each answer (lines `abi <call> <name> <level> <number> <count>`), which shows what the programs of a running system really ask for.

### Dispatcher structure

`syscall_dispatch` (called by the trap stubs) wraps `dispatch`, which wraps `dispatch_inner`:

1. **`dispatch_inner`** gets its descriptor arguments translated (`fd_handle_args`, which `dispatch` calls just before and whose hold on a socket it ends just after: a socket or epoll descriptor is an entry of the process's one fd table naming a net-server or epoll *handle* above every descriptor number, and the per-kind code routes by the handle; a raw handle number from userspace is `EBADF`. `not_a_socket` makes socket calls on non-sockets answer `ENOTSOCK`, not `EBADF`, because libpulse and others branch on the difference), and matches the number. Calls that create a socket or epoll fd publish the new handle at the lowest free descriptor (`publish_handle`); close/dup/dup2/F_DUPFD act on the descriptor and its handle together.
2. **`dispatch`** records the syscall per CPU and per pid for the watchdog and Ctrl-T (`note_syscall_enter/exit`), runs the gated tracers (`SYSCALL_TRACE`, `…_EINVAL`, `…_EACCES`, `…_EBADF`, `SC_STATS`), **checks the kernel-stack canary** (an overflow is named at the syscall that caused it and the task is killed — [invariants.md](invariants.md#kernel-stacks-are-128-kib-guarded-and-policed)), fires expired POSIX timers, and services a VT switch requested from IRQ context.
3. **`syscall_dispatch`** converts the internal restart codes: `ERESTARTSYS` (−512), `ERESTARTNOHAND` (−514) and `ERESTART_RESTARTBLOCK` become `EINTR` in the frame and are recorded so the signal pass can rewind and re-execute the call (or `restart_syscall`, which resumes the stored absolute deadline) exactly when Linux would ([signals.md](signals.md)).

### One path resolver

Every path-taking syscall funnels through one resolver ([kernel/src/syscall.rs](../../kernel/src/syscall.rs)):

- **`resolve_user_path(ptr)`** copies the user string (prefaulted read-only), rejects the empty path with `ENOENT` (Linux's answer for `open("")`; `AT_EMPTY_PATH` is handled separately), joins a relative path onto the task's cwd, normalises `.`/`..`, and returns a `KPath` — an absolute, NUL-terminated path in **kernel** memory.
- **`resolve_at_path(dirfd, ptr)`** implements the `*at()` family: `AT_FDCWD` and absolute paths go through the cwd path; a relative path with a real dirfd is joined onto the absolute path that descriptor was opened by (the same `VFS_FD_PATH` query that answers `readlink("/proc/self/fd/N")`), falling back to cwd-relative behaviour when the descriptor names no path rather than failing.
- **chroot confinement** lives in the same place: an absolute path is anchored at the jail root, `..` can never climb above it, and a dirfd's host-absolute path is translated back into the jail's view before joining (otherwise the root prefix would be applied twice).
- `symlink(2)`'s *target* is copied verbatim (`read_user_cstr_kpath`), never resolved, so `ln -s ../x l` stays relative to the link's directory.

The servers receive the `KPath` pointer in place of the user pointer. That works because kernel memory is mapped in every address space and the caller stays blocked in `call_port` for the whole round trip, so the buffer outlives every server that reads it. Symlink following and per-component permission checks happen in the VFS and f2fs resolution that consumes the path ([servers/vfs.md](../servers/vfs.md)). Paths follow Linux's limits: `PATH_MAX` = 4096 bytes per path string (NUL included), `NAME_MAX` = 255 per component, `ENAMETOOLONG` beyond; the servers accept host-absolute paths up to `HOST_PATH_MAX` = 8192 (a jail root plus a full path). Alias mounts (a chroot's `/proc`, `/dev`, bind mounts) and `openat2`'s `RESOLVE_*` walk are described in [servers/vfs.md](../servers/vfs.md#path-resolution).

`clone3` translates `struct clone_args` (size-versioned: `EINVAL` below 64 bytes, `E2BIG` above a page or for unknown non-zero fields) onto the clone path: flags, `pidfd`, `child_tid`, `parent_tid`, `exit_signal`, `stack`+`stack_size` and `tls`; `set_tid` picks the child's pid: with `CAP_CHECKPOINT_RESTORE` or `CAP_SYS_ADMIN` in the initial user namespace (EPERM otherwise), one level (EINVAL for more), EEXIST when a live task, group, session or zombie uses it. `CLONE_INTO_CGROUP` starts the child in the cgroup whose directory the `cgroup` descriptor names (`cgroupfs::start_in`): the rights are those of a write to its `cgroup.procs` (EACCES, ENOENT outside of the cgroup namespace), EBUSY for a cgroup that hands out controllers, ENODEV for a removed one, EAGAIN over its `pids.max`; a caller that is moved between the check and the enqueue is checked again. With `CLONE_THREAD` only the caller's own cgroup is allowed (EOPNOTSUPP). `CLONE_CLEAR_SIGHAND` gives the child default actions; ignored signals stay ignored. `CLONE_PIDFD` reserves the descriptor before the child exists, so a full table fails the clone with `EMFILE` and no child. The exit signal (clone's CSIGNAL byte, clone3's `exit_signal`) is what the parent gets when the child exits, and 0 sends nothing. A child whose exit signal is not SIGCHLD is a clone child: only `__WCLONE` or `__WALL` waits see it, as on Linux. An orphan reports to init with SIGCHLD. `PR_SET_PDEATHSIG` fires when the thread that created the process exits, also in another thread's `execve`, or when its whole parent process does. That thread's children then become the process's own.

### errno conventions

- **An errno names its cause.** `ENOMEM` in the memory, address-space and exec paths goes through `enomem_site` ([memory.md](memory.md#enomem-must-name-its-cause)); fixed tables report themselves full in one line.
- **Match Linux exactly**, including which error wins when several apply (search permission before `EEXIST` before write permission for creation, `EINTR` for interrupted timed waits regardless of `SA_RESTART`, `ENOTSOCK` vs `EBADF`). See [overview/design-principles.md](../overview/design-principles.md).
- **`ENOSYS` is never silent.** It is the most common way a ported binary dies with no output, so every unknown number is logged.
- **A stub that lies is worse than `ENOSYS`.** `mincore` once returned success for any address ("pretend all pages resident"); Mesa uses `mincore` to test whether a pointer is dereferenceable, took the integer 3 for a `wl_surface*`, and crashed in libwayland at address `0x1B`. It now returns `ENOMEM` when any page in the range is unmapped.

## Design decisions

### Real Linux numbers, not a custom scheme

*Choice:* implement Linux's syscall numbers and structure layouts per architecture. *Why:* it lets musl's `platform::linux` work unmodified and lets a stock musl cross-compile run with no port work beyond building it — which is how Mesa, D-Bus, PipeWire, COSMIC and Firefox run here without source patches ([overview/design-principles.md](../overview/design-principles.md)). *Alternative rejected:* a LeandrOS-specific ABI with a translation layer in libc. That would need a patched libc for every language runtime (Rust's std, Go, Mesa's own raw syscalls) and would never be bug-compatible with what those programs were tested against. *Cost:* two numbering tables to keep straight, and Linux's semantics to match edge case by edge case.

### The dispatcher is one big match

The match arms read like Linux's `syscall_64.tbl` grouped by subsystem, and each arm is a direct call. The alternative — a table of function pointers — would not survive the per-architecture differences in argument order (`clone`'s TLS and child-tid arguments are swapped between x86-64 and AArch64, for instance) without wrappers anyway.

### One resolver for every path syscall

Before the resolver existed only `open`, `chdir`, `execve` and `pivot_root` resolved anything; every other path syscall forwarded the raw user string, so the VFS saw `a.txt`, matched nothing and answered `ENOENT` — `cd /tmp; ls a.txt` failed while `ls /tmp/a.txt` worked. Ignoring `dirfd` broke every TOCTOU-safe traversal (GNU fts, `uucore::safe_traversal`): `rm /tmp/a/f` from another cwd did `unlinkat(dirfd, "f")` and got `ENOENT` on a file that existed. `renameat` honouring its dirfds, not just its paths, was the difference between a clean COSMIC session log and a storm of `ENOENT`s from atomic state-file writes. Having one resolver means chroot confinement and `AT_*` handling are implemented once.

### File handles are classed per filesystem

`name_to_handle_at`/`open_by_handle_at` encode a handle the way the owning filesystem does, as Linux does (lanes fhandle, fhgeneric, fhlink, kernfsfh):

- **f2fs and tmpfs** by inode number. A handle decodes through the filesystem (f2fs `i_pino`/`i_name` and a real `i_generation`, kept to 31 bits so it cannot depend on the clock; the tmpfs pool), so a renamed file reopens, a deleted one gives `ESTALE`, a generation mismatch gives `ESTALE`, and a handle to a hard link survives unlinking the name it recorded. `AT_HANDLE_FID` returns identity only.
- **xfs, sysfs, FAT and fuse**, like every mount served by `fscore`, by inode number and generation through the volume itself (`Serve::ino_path`). A fuse handle holds only while the kernel knows the node.
- **procfs, devpts, mqueue, overlayfs** (Linux: without `nfs_export`): `name_to_handle_at` answers `EOPNOTSUPP`.
- **cgroup2** by its registered ids, which are never reused ([namespaces.md](namespaces.md#cgroup-v2)).

The path table remains only as the fallback. The FID records of `fanotify` carry the same handle, generation included; an inode mark records the generation, so the event of a deleted inode has it too.

### Probed syscalls that answer ENOSYS on purpose, and statx mount ids

Kernel keyrings and `statmount`/`listmount` answer `ENOSYS` without a log line, as a Linux built without `CONFIG_KEYS` (or older than 6.8) does; podman, crun and systemd helpers probe them once and fall back to `/proc/self/mountinfo`. `statx` reports `STATX_MNT_ID` (`stx_mnt_id` at offset 144), the id `/proc/self/mountinfo` shows for the mount of that `st_dev`: libglnx's `chase` (flatpak, ostree) refuses a `statx` without it. A bind mount shares its source's id, which only makes mount-crossing checks lenient.

### Linux AIO (`aio=1`)

`io_setup`, `io_submit`, `io_getevents`, `io_pgetevents`, `io_cancel` and `io_destroy` exist with the boot option `aio=1`; without it they answer `ENOSYS` and programs use threads. A read or write of a regular file opened with `O_DIRECT` is done by a worker thread of the process, so several run at once; everything else runs inside `io_submit`, in the caller, as on Linux. `io_cancel` answers `EINVAL`. Files and block devices only; no `IOCB_CMD_POLL`. The ring lies in the process at the address that is the context's id and has Linux's layout, so libaio and QEMU read events from it without a call; the kernel believes nothing in it but the head. `/proc/sys/fs/aio-max-nr` limits all contexts together (one user: half of it), `/proc/sys/fs/aio-nr` is what is taken. A ring that the program unmaps, moves or maps over loses its events (`EINVAL`, as on Linux), and `io_destroy` leaves alone what is mapped there instead.

### Worker threads

I/O that goes on after the call that asked for it is done by threads of the process itself, named `iou-wrk` ([kernel/src/iowork.rs](../../kernel/src/iowork.rs)). They never run user code, block every signal but `SIGKILL` and `SIGSTOP`, count as threads in `/proc` and against `RLIMIT_NPROC`, and act with the credentials of the thread that asked. A process has up to four per CPU (32 at most), and one more that watches descriptors; one without work for 5 s ends. A process that ends takes them along: `exit_group`, a kill and `execve` stop them where they wait; `exit_group` and `execve` first wait for the writes that `io_submit` has accepted, and the threads of a killed process do those that none has begun before they end, as Linux waits for them (with `sched.killunwind=0` some can be lost). io_uring requests not begun are given up, as on Linux. After the `exit` of its last own thread they finish what is queued. The child of a `vfork` gets none: there its transfers run in the call. What is queued or waits for a descriptor takes at most 64 MiB of kernel memory, one user half of it: beyond that a transfer of a file runs in the call, and a request that would have to wait for a descriptor ends with `ENOMEM`.

### io_uring (`io_uring=1`)

`io_uring_setup`, `io_uring_enter` and `io_uring_register` exist with the boot option `io_uring=1`; without it they answer `ENOSYS`.

| | There is |
|---|---|
| Operations | `NOP`, `READ`, `WRITE`, `READV`, `WRITEV`, `FSYNC` (with `DATASYNC`; always the whole file), `POLL_ADD` (once), `POLL_REMOVE`, `ASYNC_CANCEL` (by `user_data`) |
| Setup flags | `CQSIZE`, `CLAMP` |
| Request flags | `ASYNC` (without effect) |
| Enter flags | `GETEVENTS`, `EXT_ARG`; `SQ_WAKEUP` and `SQ_WAIT` have no effect |
| Register | `EVENTFD`, `UNREGISTER_EVENTFD`, `PROBE` |

Anything else is `EINVAL`: no links, registered files or buffers, timeouts, socket operations, multishot or `SQPOLL`. Transfers of files at an offset and `FSYNC` are done by the workers. A pipe, socket or the like is tried in the call, and if it would block, again when it is ready; terminals and devices answer `EOPNOTSUPP`, and so do several buffers on a datagram socket. All rings together have 64 MiB, one user half of it (`ENOMEM`).

Different from Linux: a request that waits for a descriptor is cancelled (`ECANCELED`) when that descriptor is closed, a write that waited and then finds no reader gets `EPIPE` without `SIGPIPE`, and `io_uring_enter` answers `EBUSY` while as many requests run or have completions without room as the completion queue has entries.

## Limitations and open work

- The vDSO answers the clock calls without a system call where the counter allows it ([time.md](time.md)); on AArch64 a one-page `rt_sigreturn` trampoline is mapped at `0x7fff_ff00_0000` instead (musl installs handlers without `SA_RESTORER`).
- Not implemented: `kexec_load`, kernel keyrings, `statmount`/`listmount`, process accounting and swap. Open work is on the [project board](https://github.com/users/forain/projects/1).

## Code and tests

| What | Where |
|---|---|
| Dispatcher, numbering, private calls, resolver, `mmap`, `execve` | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| Linux AIO | [kernel/src/aio.rs](../../kernel/src/aio.rs), test `abitest aio` |
| io_uring, worker threads | [kernel/src/uring.rs](../../kernel/src/uring.rs), [kernel/src/iowork.rs](../../kernel/src/iowork.rs), test `abitest uring` |
| Entry stubs | [arch/x86_64/src/syscall.rs](../../arch/x86_64/src/syscall.rs), [arch/aarch64/src/exception_asm.s](../../arch/aarch64/src/exception_asm.s) |
| Userspace wrappers for private calls | [userland/libc](../../userland/libc) |

Every regression suite is, in effect, a syscall conformance test; `uptrtest` drives 26 syscalls against lazy, file-backed, CoW and stack buffers plus deliberate `EFAULT` cases; `vfstest` covers the resolver (`*at` with real dirfds, chroot confinement, symlinks across mounts); `nettest` and `proctest` are C sources compiled unchanged for a Linux host and for LeandrOS, so every expectation in them has been checked against Linux. See [development/testing.md](../development/testing.md).

## See also

- [ipc.md](ipc.md) — the native IPC calls
- [processes.md](processes.md) — `clone`, `execve`, `wait4`
- [modules.md](modules.md) — `init_module` / `finit_module` / `delete_module` (module loading and unloading)
- [servers/README.md](../servers/README.md) — where most of the Linux surface is implemented
- [arch-x86_64.md](arch-x86_64.md), [arch-aarch64.md](arch-aarch64.md) — the entry paths
