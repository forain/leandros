# The event loop: poll, select and epoll

`poll`, `select` and `epoll` are what every event loop of the desktop sleeps in (tokio, calloop, mio, Wayland, D-Bus). The kernel implements them itself, with Linux's semantics. Readiness is always computed by the object that owns the descriptor. Waiters sleep on one wait channel, producers announce changes with wakes that name the object, and a sleeping loop costs nothing. This page also covers the descriptors that exist to feed event loops: eventfd, timerfd, signalfd and inotify.

| Piece | Where |
|---|---|
| `poll`, `ppoll`, `select`, `pselect6`, `epoll_create1`, `epoll_ctl`, `epoll_wait`, `epoll_pwait`, `epoll_pwait2`, the ready list, deadlines | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| The wait channel, tags and keys, `PollSet`, `PollListen`, `WakeRing`, deferred wakes | [sched/src/lib.rs](../../sched/src/lib.rs) |
| Readiness of files (`VFS_POLL`): pipes, eventfd, timerfd, signalfd, inotify, ptys, DRM, evdev, VT | [servers/vfs/src/lib.rs](../../servers/vfs/src/lib.rs), [pipe.rs](../../servers/vfs/src/pipe.rs) |
| Open file descriptions | [servers/vfs/src/ofd.rs](../../servers/vfs/src/ofd.rs) |
| Readiness of sockets (`NET_POLL`) | [servers/net/src/lib.rs](../../servers/net/src/lib.rs) |
| Limit of registrations per user | [sched/src/share.rs](../../sched/src/share.rs) |
| Counters (`/proc/wakestat`) | [sched/src/gdwake.rs](../../sched/src/gdwake.rs), [sched/src/idlestat.rs](../../sched/src/idlestat.rs) |

## Options and files

| Name | Default | Effect |
|---|---|---|
| `epoll.ready=0` | on | `epoll_wait` asks every registration again after every wake (the reference implementation) |
| `epoll.kids=0` | on | a nested epoll registration is asked as a whole instead of through its own snapshot |
| `poll.ready=0` | on | `poll` and `ppoll` ask every descriptor again after every wake |
| `vfs.inotify=0` | on | inotify off |
| `sched.wakestat=1` | off | the table of wake outcomes in `/proc/wakestat` |
| `/proc/sys/fs/epoll/max_user_watches` | 4 % of RAM | registrations of one user in all their instances (`ENOSPC` beyond) |
| `/proc/pollfds` | | every task that sleeps in one of these calls, with its descriptors, wake tags and `revents` |
| `/proc/wakestat` | | counters per wake site; lines `# epoll ...` and `# epollx ...` ([debugging.md](../development/debugging.md#procfs-counters)) |

## How it works

### Readiness comes from the object

A descriptor is first translated to what it names: a file is asked by its number, a socket by its net-server handle, an epoll descriptor by its epoll handle (`EPOLL_FD_BASE`). Each question goes to the owner and the answer is masked with the requested events; `POLLERR`, `POLLHUP` and `POLLNVAL` are always reported.

- **Files** (`VFS_POLL`): pipe fill and the number of open ends, eventfd counter, timerfd expiry, signalfd pending set, pty buffers, DRM events, evdev queues, VT changes.
- **Sockets** (`NET_POLL`): data and room, the peer, listener backlog, shutdown state, `SO_ERROR`.
- **Console**: descriptor 0 is readable when a key, serial data or a reply of the terminal is pending; 1 and 2 are always writable. A pty or `/dev/tty0` on these numbers is asked as a file.
- **Nested epoll descriptors** are readable when their own list has a ready event, and never writable. Nesting goes four deep (`EPOLL_MAX_NEST`); beyond that they report not ready.

Pipes follow Linux exactly. A write end is writable only when at least `PIPE_BUF` (4096) bytes are free. An end that several descriptors hold reports end of file, `POLLHUP` or `EPIPE` only when the last of them is closed. An empty pipe without a writer is `POLLHUP` without `POLLIN`; a pipe without a reader has `POLLERR` beside `POLLOUT`. `select` takes `POLLHUP` and `POLLERR` for readable and `POLLERR` for writable. A pty whose other side is closed reports a hangup.

### The wait loop

`poll`, `select` and `epoll_wait` have one shape:

1. **Ask** every interest. For epoll each interest is copied out of the instance under its lock and the lock is released before the question, which calls into the VFS or the net server. Results are written to user memory without a lock; then the edge state is committed under the lock again, matched by descriptor and description, because another thread's `epoll_ctl` may have changed the entry meanwhile.
2. **Return** on events, at the deadline, or for a signal that can be delivered (`EINTR`, or a restart for poll and select; [signals.md](signals.md#syscall-restart)).
3. **Sleep** in three steps on `POLL_WAIT_CHANNEL`: publish the blocked state, the deadline and the wake filter in one hold of the run queue; ask once more; then give up the CPU. The second question catches a change that came between the first one and the sleep.

A woken waiter asks again and returns or sleeps again. Every blocking primitive of the kernel checks again after it wakes, which is what makes a needless wake safe.

### Wakes name their object

A lost wake is a hang, so the rules here are conservative.

- **Tags.** A producer wakes with `wake_poll_tagged(poll_tag(class, index))`. The tag is one bit of a 64-bit mask, chosen by a hash of the object. A sleeper's mask is the OR of its interests' tags, and a wake skips every sleeper whose mask does not have the bit. A collision only wakes one sleeper too many.
- **Keys.** 64 bits fill up: a D-Bus daemon with 45 clients had nearly all of them set and was woken by almost every wake of the system. `poll_key(class, index)` is the full 64-bit hash, whose low six bits choose the tag bit. Objects that wake by key (connected AF_UNIX sockets per direction, pipes per end, eventfds, timerfds, inet sockets, GPU syncobjs, evdev devices, DRM, process exits, signals, an epoll instance) report their keys in their answer (`POLL_REPLY_KEYS`). A sleeper's `PollSet` holds the mask, the bits that only keyed interests explain, and up to 512 fingerprints of 16 bits (`POLL_FP_MAX`). A keyed wake reaches such a sleeper only when a fingerprint matches.
- **Foreign tags** (`POLL_REPLY_FOREIGN`). Objects that are only ever woken by bit or by broadcast (ptys, pidfds, inotify, `/dev/tty0`, device-server descriptors, AF_UNIX listeners) add their bit without making the whole mask unrefined. The kinds are listed; a new kind stays unrefined.
- **Broadcast is the fallback.** `POLL_TAG_ALL` reaches every sleeper, and a sleeper with that mask is reached by every wake. A producer that has no tag and an interest that cannot be hashed must use it, never something narrower: a forgotten site then wakes too many, never too few. A sleep whose mask would be 0 uses it as well. A sleep that waits only for a deadline (`nanosleep`) uses `POLL_MASK_TIMED_ONLY`, which only broadcasts and the deadline service reach.
- **Input** wakes the waiters of the device that the event came from, and for a key that goes to a text terminal those of its pty.
- **Signals** wake the tag of the thread group; `sigsuspend`, `sigtimedwait` and signalfd use it.
- **`epoll_ctl`** wakes the instance's own sleepers, by the instance's key, when the new descriptor is already ready. Otherwise it widens their filters by the new descriptor's tag and asks the descriptor once more, because a change between the first question and the widening reached nobody.
- **A level change wakes at once; a change of the edge counter alone is deferred.** A pipe write that makes the pipe non-empty must wake now. A write that only advanced the counter matters only to an edge-triggered interest; it sets a pending bit (`request_poll_wake_tagged`, or with its key `request_poll_wake_key`) that the next tick pays, so a burst of writes becomes at most 100 wakes a second.

There is no periodic safety wake (`POLL_SAFETY_WAKE` is false). `idletest` checks that an idle system takes no wake per tick, which proves that no producer is silent.

### The epoll ready list

As with Linux's `ep_poll_callback`, an `epoll_wait` asks again only the registrations that a wake can concern.

- **Listener** (`sched::PollListen`). From a thread's first `epoll_wait` on an instance until it sleeps in something else, every wake that passes the thread's filter is recorded in its `WakeRing` (8 exact keys; more, and wakes by bit, are ORed into a tag word), whether the thread sleeps, runs or is in user space. `poll_listen_park` sleeps only if the ring is empty, in the same hold of the run queue.
- **Snapshot** (`EpCache`, kept per thread). For each registration: descriptor, description, change counter, armed state, last tag, and whether it was ready. It holds while the same instance and listener are in use.
- **A pass** (`epoll_wait_ready`) compares the instance with the snapshot. Candidates are new or changed registrations, those that were ready last time, those without a tag or with the broadcast tag, and those that a recorded key or bit names. Only candidates are asked. When the reason of a wake is unknown (an empty ring after a real sleep), everything is asked.
- **Nested instances** have a snapshot of their own (`EpKids`): the registrations of an inner instance are compared each pass and asked only when a wake names one. A compositor that nests the instances of its Wayland and input libraries spent most of its epoll time here before. An instance nested twice is asked as a whole.
- **`poll` and `ppoll`** use a listener for the time of one call: ask once, then ask only what a recorded wake names.

Invariants:

- While a listener is on, every matching wake is in its ring.
- A registration is asked under a filter that covered it, asked again after a new filter is installed, or asked under the broadcast filter.
- Events committed in a pass are always returned.
- Of several threads that wait on one instance, one reports a one-shot event or an edge (`ep_fired`). A thread that was held up after its question does not report an edge older than the last one reported, and an event of a registration that `epoll_ctl` replaced meanwhile is not reported.
- **`epoll_ctl` never widens a listener's filter.** A new or re-armed registration reaches the listener through the comparison of the next pass. (Widening once turned listeners into broadcast for good; `epolltest foreign_add_does_not_widen` guards it.)

The ready list depends on every change of readiness being announced by a wake whose tag or key matches the object's answer. No full pass saves a silent producer, so a new pollable object needs both: the wake, and a tag or key that matches its answer.

Cost: `epolltest bench` (41 descriptors, one ready) takes about 10 µs of kernel time per round trip on AArch64, against about 51 µs with `epoll.ready=0`.

### The epoll wait snapshot

The snapshot belongs to one thread and is kept in a cell of its scheduler slot, outside the run-queue lock. Each one carries a magic number and an owner tag, checked on entry and after every sleep. A failure names its class in the log:

| Line | Meaning |
|---|---|
| `[EPOLL] torn wait snapshot (magic)` | memory corruption or a use after free |
| `[EPOLL] foreign wait snapshot owner slot ...` | a snapshot in the wrong thread's cell |
| `[EPOLL] bad wait snapshot vectors` | implausible lengths |

Such a snapshot is logged and leaked, not used. `epolltest churn` is the stress test.

### Deadlines

A timed waiter's deadline is in its task (`Task::poll_deadline`) and in a min-heap index, and `register_poll_deadline` arms the CPU's one-shot timer for it. `poll_deadline_service`, from the one-shot interrupt or the tick, turns expired timerfds into edges, wakes the waiters whose deadline is due or who wait for an expired timerfd (by key, at most 16 per pass, else by bit), and computes the next deadline. The timer side is in [time.md](time.md#the-tick-and-one-shot-deadlines).

### epoll semantics

- **Limits.** The tables of instances, of interests per instance and of epoll descriptors grow with use (ceilings: 1 Mi instances, 1 Mi interests in an instance, 16 Mi descriptors). One user has at most `max_user_watches` registrations. Unlike on Linux a slot counts until its instance goes: the instance keeps the memory, and its next `ADD` takes the slot again.
- **An instance belongs to the thread group.** Every thread of the process can use the descriptor, and so can its duplicates and fork copies.
- **A registration is keyed by descriptor and open file description**, as on Linux. It lives until the last reference to the description anywhere is gone, not until the descriptor is closed (`epoll_ofd_released`). If the owner's descriptor no longer names the description, the question goes to a duplicate, a fork child or the receiver of an `SCM_RIGHTS` message that still holds it. epoll never reports `POLLNVAL`.
- **Level and edge.** A level interest fires whenever a ready bit is set. An `EPOLLET` interest fires only when the object's event counter (`seq`) has advanced since the last delivery; the first readiness always fires. Every pollable object has a counter: pipes, eventfds (each write), timerfds (each expiry; an interval timer that nobody reads is one edge), pidfds, sockets (TCP when queue lengths or readiness change, UDP and ICMP per datagram, listeners per connection), the console, and a nested epoll instance (what becomes ready in it). An object without a counter stays level also under `EPOLLET`.
- **`EPOLLONESHOT`** disarms the interest when it fires; `epoll_ctl(MOD)` arms it again.
- **Errors of `epoll_ctl`** come in Linux's order: `EFAULT`, `EBADF`, `EPERM` (regular files, directories, `/dev/null`, `/dev/zero`, `/dev/fb0`, block devices; procfs and sysfs files, dmabufs and memfds stay pollable), `EINVAL` (not an epoll descriptor, or the instance itself), `ELOOP` (a cycle, or nesting too deep), then `EEXIST` or `ENOENT`; `ENOSPC` at the limit. `EPOLLEXCLUSIVE` follows Linux's `EINVAL` rules. The first 32 refusals are logged as `[EPOLL] ctl err=...`.
- **Lifetime.** Epoll descriptors are shared across `fork`, honour close-on-exec, and are closed by `execve` and `close_range`. An instance is freed with its last descriptor; an `epoll_wait` that sleeps keeps its instance until it returns (`EpHold`). A nested registration follows the instance: when the inner descriptor's number is closed but the instance lives on through a duplicate, the registration moves to a surviving number. Socket calls on an epoll descriptor answer `ENOTSOCK`.
- **`struct epoll_event`** is 12 bytes and packed on x86-64, 16 bytes on AArch64, as on Linux.

### poll and select

A negative `pollfd.fd` is skipped with `revents = 0`, and `poll(NULL, 0, ms)` is a sleep. `ppoll` and `pselect6` install their signal mask for the wait (`sigsetsize` must be 8). `ppoll`, `pselect6` and `select` write the remaining time back, except for a zero timeout. With nothing ready, a signal wins over a deadline that has passed, as on Linux. A regular file is always ready and a closed descriptor is `POLLNVAL`. `select`'s `exceptfds` means `POLLPRI`, which only V4L2 decoder and media nodes report (their events).

### eventfd, timerfd, signalfd, inotify

All four are VFS objects in pools whose names are never given twice, so a duplicated descriptor cannot come to name another object after a close. All honour `O_NONBLOCK` and close-on-exec at creation.

- **eventfd** (up to 262144): a counter, and an event counter that every write advances, so that an edge-triggered waker that is never read still fires once per write. `EFD_SEMAPHORE` reads take one at a time.
- **timerfd** (up to 65536): see [time.md](time.md#timerfd).
- **signalfd** is readable while a signal of its mask is pending for the thread or the process. A read takes each such signal as a 128-byte `signalfd_siginfo` with the fields a handler would get. The mask belongs to the open file description, so duplicates and fork copies see a change.
- **inotify**: see [../servers/vfs.md](../servers/vfs.md#inotify).

## Design decisions

### One wait channel with targeted wakes, not wait queues per object

All of these calls, and the plain timed sleeps (`wait4`, `nanosleep`), sleep on `POLL_WAIT_CHANNEL`, and a woken sleeper asks its interests again. This reuses the kernel's three-step blocking protocol unchanged, and needs no registration of each waiter with each object at every `epoll_ctl` and every sleep, with the lifetime problems that brings. The channel id is outside the range of real ports, so IPC wakes never touch pollers.

A wait queue per epoll instance was measured and dropped. When the desktop was slow, the herd of woken pollers looked like the cause; the real costs were a scan of all interest slots under a global lock per woken task and a task lookup under the run-queue lock. With those gone the wakes themselves cost under 1 % of the CPU. What did become necessary later, with thousands of small pipe writes a second on four CPUs, was to wake fewer tasks. That was done as tags and keys on the same channel, and then as the ready list, so that a woken task asks less.

### Edge-triggered epoll by event counters

Several runtimes register descriptors edge-triggered and never read them (mio's eventfd waker), and some objects are always ready (a pipe at end of file, a writable socket). A model of transitions either misses a second wake on an eventfd that is already readable, or spins. A counter that the producer advances on every event fires exactly once per event.

### Registrations follow open file descriptions

Registrations keyed by descriptor number broke when a description outlived its number: after `fork`, `dup` or `SCM_RIGHTS` the registration vanished with the first descriptor or reported a stale state for ever, and a reused number inherited another's registration. The table of descriptions (up to 1 Mi; an id carries a generation above the slot number) is referenced by every descriptor and socket entry. The expectations of `polltest` were first run on a Linux host.

### Blocking, not spinning

Every call here sleeps instead of yielding in a loop, so an idle system is idle. Dropping `O_NONBLOCK` at the creation of an eventfd or the like would undo that for its reader: a read that should return `EAGAIN` would wait in the kernel instead of letting the loop look at its other descriptors.

## Limitations

- A socket that is in flight in an `SCM_RIGHTS` message reports nothing until it is received. Its question adds the broadcast tag meanwhile, so no wake is lost.
- A pipe holds 16 KiB (Linux: 64 KiB).

## Tests

| Test | What it covers |
|---|---|
| `polltest` | real readiness for all three calls, timeouts, pipe rules, Linux's `poll` semantics for regular files, duplicates, negative and closed descriptors, `epoll_ctl` errors, sharing across `fork`, `close_range`, descriptors in flight |
| `epolltest` | level and edge, `EPOLLONESHOT`, signalfd, inotify, nested instances (twelve variants with threads and processes), TCP edges, that unrelated traffic does not wake, the ready list (bursts, ring overflow, `DEL` while asleep); run it also with `epoll.ready=0` |
| `epolltest cost` (suite `epollcost`), `epolltest bench`, `costbench` | questions per call and per stray wake for a compositor-shaped set; kernel time per round trip |
| suite `epolledge` | no edge of any kind of descriptor is lost |
| `epolltest race` (suite `epollracerep`, by hand), `epolltest churn` | a wake that is lost now and then; the snapshot under stress |
| `udptest` | edges of UDP, ICMP and TCP listeners |
| `wakepolltest`, `smpwaketest` | re-arming eventfds, blocking wakes of pipes and sockets, a herd of pollers |
| `idletest` | an idle system takes no wakes |
| `evtest2 herd` | an input event wakes only the waiters of its device |

Ctrl-T on the console prints a census of the epoll tables (`[EPOLL] ...`).

## See also

- [time.md](time.md): clocks, one-shot deadlines, timerfd
- [signals.md](signals.md): how signals wake sleepers and restart poll and select
- [threads-and-futex.md](threads-and-futex.md): the other wait primitive
- [scheduler.md](scheduler.md): the run queue and the blocking protocol
- [../servers/vfs.md](../servers/vfs.md): descriptor tables, pipes, open file descriptions
- [../servers/networking.md](../servers/networking.md): readiness of sockets
