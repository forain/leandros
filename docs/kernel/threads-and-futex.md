# Threads and futexes

The kernel has two thread primitives: `clone` with `CLONE_VM` (a thread that shares the caller's address space) and `futex`. Mutexes, condition variables and thread-specific data are built on them by the libc, as on Linux; unmodified musl pthreads run on both architectures, static and dynamic. Robust lists, PI lock words (without priority inheritance), `futex_waitv` and rseq are implemented.

## Reference

Syscalls: `clone`, `clone3`, `futex`, `futex_waitv` (449), `set_tid_address`, `set_robust_list`, `get_robust_list`, `rseq`, `exit`, `exit_group`, `gettid`, `tgkill`, `tkill`.

### What a thread shares and what it owns

| Shared by the thread group | Per thread |
|---|---|
| Address space (`Arc<AddressSpace>`) | Kernel stack, saved registers, FP/SIMD state |
| Descriptor tables, sockets, epoll instances | TLS base (`tpidr_el0` / FS base), user GS base |
| Signal dispositions, process-directed pending signals | Signal mask, thread-directed pending signals, alternate signal stack |
| pid (the TGID), ppid, pgid, sid, exit status | tid, futex wait slot, restart block, `clear_child_tid`, robust list head, rseq registration |
| POSIX timers, path of the program | nice value, scheduling policy, CPU affinity |

Working directory, root and umask are shared under `CLONE_FS`, which every `pthread_create` passes: tasks of one group (`Task::fs_id`) see each other's `chdir`, `chroot` and `umask`, and `unshare(CLONE_FS)` takes a thread out. Without `CLONE_FS` (fork) the child gets copies.

### Futex operations

| Op | Value | Behaviour |
|---|---|---|
| `FUTEX_WAIT` | 0 | relative timeout on the monotonic clock |
| `FUTEX_WAKE` | 1 | wake up to `val` waiters of the key, longest waiter first |
| `FUTEX_REQUEUE`, `FUTEX_CMP_REQUEUE` | 3, 4 | wake `val`, move up to the limit to `uaddr2`; CMP compares `val3` first (`EAGAIN`) |
| `FUTEX_WAKE_OP` | 5 | change `*uaddr2`, wake `val` waiters of `uaddr`, and `val2` of `uaddr2` if the old value compares. The change is made before the wakes, with no lock held |
| `FUTEX_LOCK_PI`, `FUTEX_UNLOCK_PI`, `FUTEX_TRYLOCK_PI`, `FUTEX_LOCK_PI2` | 6, 7, 8, 13 | Linux's lock word, without priority inheritance |
| `FUTEX_WAIT_BITSET` | 9 | **absolute** deadline on `CLOCK_MONOTONIC`, or on `CLOCK_REALTIME` with `FUTEX_CLOCK_REALTIME`; the mask in `val3` stays with the waiter (0: `EINVAL`) |
| `FUTEX_WAKE_BITSET` | 10 | wake up to `val` waiters whose mask shares a bit with `val3`; plain waiters have all bits |
| `FUTEX_WAIT_REQUEUE_PI`, `FUTEX_CMP_REQUEUE_PI` | 11, 12 | a condition variable with a PI mutex |
| anything else | | `ENOSYS` |

An unaligned word is `EINVAL` and one outside user space `EFAULT`, also for the wakes. A wake count of 0 or less releases one waiter, as on Linux. Where the kernel exchanges a word itself (`FUTEX_UNLOCK_PI`, `FUTEX_CMP_REQUEUE_PI`, `FUTEX_WAKE_OP`) it tries a bounded number of times; a word that never holds still gives `EAGAIN`.

`futex_waitv` waits on up to 128 32-bit futexes, private or shared, with an absolute timeout on `CLOCK_MONOTONIC` or `CLOCK_REALTIME`, and returns the index of one that was woken (the last if several). All slots are registered before the values are read, and a wake that reaches one of them goes before an error found at a later entry.

## How it works

### Creating a thread

`sys_clone_or_fork` ([kernel/src/syscall.rs](../../kernel/src/syscall.rs)) sends a `CLONE_VM` clone to `clone_thread` in [sched/src/clone.rs](../../sched/src/clone.rs). The child gets its own kernel stack with a copy of the parent's user frame (return value 0, the stack pointer replaced by `child_stack` if given), a reference to the address space, and:

- **TLS.** The caller's live TLS base, replaced by `CLONE_SETTLS` when given. The base is read from the register, for `fork` too, since user mode can set it without a system call. A vfork-style `clone(CLONE_VM|CLONE_VFORK)` without `CLONE_SETTLS` depends on the inherited base (musl's `posix_spawn`). On x86-64 `CLONE_SETTLS` and `ARCH_SET_FS` refuse a non-canonical base with `EPERM`.
- **tgid.** The parent's with `CLONE_THREAD`, its own pid without.
- **Signals.** The creator's mask; dispositions stay on the leader.
- **tid words.** `CLONE_PARENT_SETTID` and `CLONE_CHILD_SETTID` are stored before the child can run; a page that is not there is brought in as a fault would. A store that lacks memory fails the clone with `ENOMEM`; an address that may not be stored to is ignored, as on Linux. `CLONE_CHILD_CLEARTID` is recorded as `clear_child_tid`.

<a id="clone_parent_settid-and-the-musl-thread-list-lock"></a>
`CLONE_PARENT_SETTID` is load-bearing: musl's `pthread_create` takes the new thread's tid from that store, not from the return value of `clone`, and its thread-list lock is keyed on the tid. With the flag ignored every thread has tid 0, the lock's count goes wrong, and the first `fork` from another thread hangs. Test: `spawnwedge` (also `thread_tid_visible`).

When a thread exits, the kernel writes 0 to `clear_child_tid` and wakes one waiter of that word, which is what `pthread_join` waits for. The wake is done even if the store fails.

### The futex table and the three-phase wait

[sched/src/futex.rs](../../sched/src/futex.rs) keeps one `FUTEX_TABLE`. A plain wait takes one slot per task, so there is always one free. Waiters are chained per key in 256 hash buckets in order of arrival, so a wake walks one bucket.

Linux compares the user word under the bucket lock. Here a read of user memory can fault, and user memory is never touched under a kernel spin lock ([invariants.md](invariants.md)). So the wait registers first and looks second:

1. **Prepare.** Take `FUTEX_TABLE`, claim a slot, drop the lock. From now on every wake on the key sees the waiter.
2. **Check.** Read `*uaddr` with no lock held and compare.
3. **Commit.** Take `FUTEX_TABLE` again. If a wake has claimed the slot (`woken`), return 0. If the value moved, return `EAGAIN`. Otherwise mark the task `Blocked` under `RUN_QUEUE`, still inside the hold, and yield.

A wake claims slots instead of freeing them; the waiter frees its own slot on every way out, and `remove_waiter` does it for a thread that is killed while it waits. A claimed slot is invisible to further wakes, so one `FUTEX_WAKE(1)` never uses up two waiters. The return value is 0 if and only if a wake claimed the waiter, and `ETIMEDOUT` only when none did and the deadline has passed. Lock order: `FUTEX_TABLE` → `RUN_QUEUE`.

Behind the plain slots are 16384 more for waits that need more than one or carry more: a mask other than `FUTEX_BITSET_MATCH_ANY`, `FUTEX_WAIT_REQUEUE_PI`, and `futex_waitv` (one per futex). With none free such a call is `ENOMEM`; a user other than root gets at most 8192 (in a user namespace the user is the one who made the outermost namespace).

When writing a futex test: a `FUTEX_WAKE` against a word that did not change is dropped by design, so change the value and then wake, and take the waiter's snapshot of the value before the peer is released.

### Keying

The key is `FutexKey` (`futex_key`, like Linux's `get_futex_key`). A futex with `FUTEX_PRIVATE_FLAG`, or in a private mapping, is keyed by (thread group, address): every process maps its libc and heap at the same addresses, so the address alone would let one process wake another's waiter. In a shared mapping the key is (object, offset), for a shared anonymous object, a tmpfs or memfd object or a file in the page cache, so mappings at different addresses meet. Only device memory and files without cached pages are keyed by physical address. A waiter holds no reference on the object; the identities of anonymous and tmpfs objects are serial numbers that are never used again.

### Timeouts

The timeout of `FUTEX_WAIT` is a relative interval. That of `FUTEX_WAIT_BITSET` is an absolute instant; with `FUTEX_CLOCK_REALTIME` it is translated to the monotonic clock, and again after a step of the clock. A deadline already past is answered without parking, value check first (`EAGAIN` if the word moved, else `ETIMEDOUT`).

<a id="futex_wait_bitset-is-an-absolute-deadline"></a>
The absolute reading matters: Rust's standard library uses the bitset form with `now + timeout` under every timed wait, so a relative reading makes each of them last the uptime longer.

A timed waiter also records its deadline in `Task::poll_deadline`, so the deadline service ([time.md](time.md#the-tick-and-one-shot-deadlines)) releases it when no wake comes.

### Signals

`futex_wait_intr` decides between woken, timed out and interrupted inside the `FUTEX_TABLE` hold that frees the slot, so a wake that claimed the waiter wins over a signal that came at the same time. The rest follows Linux:

| Case | Result |
|---|---|
| Untimed wait, signal with a handler or a fatal one | restarted with `SA_RESTART` or when no handler runs, else `EINTR` |
| Timed wait, a handler runs | `EINTR`, with or without `SA_RESTART` |
| Timed wait, no handler runs (stop and continue, another thread took the signal) | restart on the **original absolute deadline** through the restart block |
| Ignored signal | register, check and park again |

`FUTEX_WAIT_BITSET` answers the same way. Linux was measured for the second row: it never restarts a timed `FUTEX_WAIT` once a handler ran.

### PI futexes

musl uses `FUTEX_LOCK_PI` for every `PTHREAD_PRIO_INHERIT` mutex and probes the call when the attribute is set; libpulse aborts if that fails. The kernel implements Linux's lock word: owner tid in bits 0..29, `FUTEX_OWNER_DIED` in bit 30, `FUTEX_WAITERS` in bit 31.

- `LOCK_PI` sets `FUTEX_WAITERS` before any verdict and parks expecting exactly that word, so an unlock in between becomes a retry, never a lost wake. `EDEADLK` if the caller owns the lock. `ESRCH` only if the word still names an owner that is no longer in the task table.
- `UNLOCK_PI` writes the tid of the longest waiter into the word, or 0 when nobody waits. It writes only while the word names the caller or the waiter it wrote there last; if that waiter was killed before it ran and another task took the lock, the unlock is done.
- **A task that ends** (exit, kill or `execve`) gives up its PI locks: whoever waits for one is woken, and the first there takes the lock with `FUTEX_OWNER_DIED` in the word. The table keeps the owner per locker; with no locker queued the end of a task costs one load.
- **Requeue.** `FUTEX_CMP_REQUEUE_PI` turns waiters of `FUTEX_WAIT_REQUEUE_PI` into lockers of the word at `uaddr2`; each returns 0 when it owns the lock. A plain waiter, or one that named another lock, stops it with `EINVAL`.

Differences from Linux: the owner's priority is not raised. After a requeue to a free lock the first locker is woken and takes it, so a third thread may get in first. A `FUTEX_WAKE` on a waiter that was not requeued makes it return `EAGAIN` (Linux refuses the wake). A signal before the requeue follows the `FUTEX_WAIT` rules, after it the call returns `EAGAIN`.

### Robust lists

`set_robust_list` registers a thread's list of held robust mutexes. When the thread exits, is killed or executes a program, [sched/src/robust.rs](../../sched/src/robust.rs) walks the list (at most 2048 entries): every lock word that still names the thread gets `FUTEX_OWNER_DIED`, and one waiter is woken, whose lock call returns `EOWNERDEAD`. For a thread killed by a group exit or an `execve`, the thread that remains walks its list while the address space is still there.

### Restartable sequences (rseq)

`rseq(area, len, flags, sig)` registers a `struct rseq` per thread ([sched/src/rseq.rs](../../sched/src/rseq.rs)). Errors: `EINVAL` for a length under 32, an area that is not 32-byte aligned, or a second, different area; `EBUSY` for the same area again; `EPERM` for a wrong signature. `RSEQ_FLAG_UNREGISTER` needs the same area, length and signature. `AT_RSEQ_FEATURE_SIZE` (28) and `AT_RSEQ_ALIGN` (32) are in every auxiliary vector.

- **CPU fields.** `cpu_id_start` and `cpu_id` name the CPU the thread runs on; `node_id` is 0. `mm_cid` is the lowest free id of the thread group, taken at dispatch and given back at switch-back, so N concurrent threads see ids below N. More than 32 concurrent threads fall back to `32 + cpu`.
- **Abort.** If `rseq_cs` is set and the interrupted PC is inside the critical section, the thread goes on at `abort_ip`, after the 4 bytes before it were checked against the signature. An unreadable or malformed area or descriptor is `SIGSEGV`. `rseq_cs` is cleared either way. Flags in the descriptor and the area are ignored, as on current Linux.
- **Cost.** Dispatch sets a per-CPU flag for a thread that has an area, and the return path reads it once. Threads without a registration, which is every musl thread, pay only that. Signal delivery runs the same fix-up before it builds the handler frame.
- **Lifetime.** `fork` inherits the calling thread's registration; a `CLONE_VM` child starts without one; `execve` clears it.

## Limits

- No priority inheritance for PI futexes.
- `futex_wake`, `futex_wait` and `futex_requeue` (454 to 456) and NUMA futexes are not implemented.
- The slots for masks, requeue-PI and `futex_waitv` are limited to 16384 for the system and 8192 per user; Linux has no such limit.
- A `FUTEX_CLOCK_REALTIME` deadline is not translated again for a clock step that happens while the waiter is stopped.

## Code and tests

| What | Where |
|---|---|
| Futex table, wait, wake, requeue, keys | [sched/src/futex.rs](../../sched/src/futex.rs) |
| `sys_futex`, `futex_wait_timed`, PI futexes, `sys_clone_or_fork`, `sys_set_tid_address` | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| `clone_thread` | [sched/src/clone.rs](../../sched/src/clone.rs) |
| Robust lists, rseq | [sched/src/robust.rs](../../sched/src/robust.rs), [sched/src/rseq.rs](../../sched/src/rseq.rs) |
| Restart block, `CLEARTID` wake at exit | [sched/src/lib.rs](../../sched/src/lib.rs) |

| Test | Checks |
|---|---|
| `futextest` | keys and `key_reuse`, robust lists, `wake_bitset`, `wake_op`, `busy_word`, `requeue_pi`, `waitv`, `waitv_error`, `waitv_limit`, `waitv_killed`, `pi_handoff`, `pi_dead_owner`, `pi_owner_killed`, `pi_unlock_killed`, `pi_owner_execs`, `requeue_pi_owner_killed`, `requeue_pi_dead_owner` |
| `pthreadtest` | create and join, contended mutex, condition variable, TSD destructors, cleanup handlers |
| `smpwaketest` | no lost wake under SMP load |
| `spawnwedge` | `CLONE_PARENT_SETTID`, fork and `posix_spawn` from threads |
| `sigtest` (`futex N`, `futexab N`, `stoprem`) | `futex_wait_restart_stress`, `futex_timed_signal_stress`, `futex_wait_bitset_signal`; a timed wait keeps its deadline over stop and continue |
| `wakepolltest`, `timertest futex_wait_relative_3ms` | absolute and past deadlines, short relative waits |
| `syscalltest` | rseq: registration, `cpu_id`, abort at a signal and at preemption, `SIGSEGV` for a bad signature, lifetime; `uaccess_readonly` for the tid words |

## See also

- [processes.md](processes.md): fork, clone, `exit_group`
- [signals.md](signals.md#syscall-restart): the restart rules the futex paths use
- [time.md](time.md): clocks and the deadline service
- [../userland/libc.md](../userland/libc.md): musl pthreads
