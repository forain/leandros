# IPC

Ports are the kernel's message-passing primitive: bounded queues with one owner, named by a 32-bit id. There are three operations: `send` (enqueue without waiting), `recv` (wait on a port you own) and `call` (send, then wait on a private reply port). The servers are ports with a *handler*, which runs in the sender's context instead of queueing the message. New programs find the server ports in the auxiliary vector that `execve` builds.

| Item | Value | Where |
|---|---|---|
| Port id | `(generation << 20) \| (slot + 1)`, always below `0xFFF0_0000` | [ipc/src/port.rs](../../ipc/src/port.rs) |
| Ports at once | `MAX_LIVE_PORTS` = 65536 in a table that grows | `port.rs` |
| Ports that programs create | a quarter of the table; one user 1024 | `USER_LIMITS` |
| Queue | 16 slots (`QUEUE_DEPTH`); 4 for a thread's reply port (`REPLY_QUEUE_DEPTH`); one slot stays empty | `port.rs` |
| Message | `tag: u64`, `reply_port: u32`, 440 bytes of inline `data`, `has_cap` and `cap` words: 472 bytes | [ipc/src/message.rs](../../ipc/src/message.rs) |
| Ownership | only the owner may `recv`; whoever has the id may `send` | `recv_as` |
| System calls | `SYS_IPC_SEND` 511, `SYS_IPC_RECV` 512, `SYS_IPC_CALL` 513, `SYS_PORT_CREATE` 514 | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |

Tasks share no memory unless they map it (`MAP_SHARED`, memfd, DRM buffers; [memory.md](memory.md)).

## How it works

### Ports

`port::create(owner_pid)` takes a slot of the port table. The id's low 20 bits are the slot and the high bits the slot's generation, so an id that outlived its port (a server that answers a caller who has gone) never matches the slot's next owner. Free slots are reused in FIFO order. A slot holds the owner, a queue of messages and an optional handler. The table has one lock, `PORT_TABLE`, which the watchdog knows by name. New slots and queues are allocated with the lock released, and `send` never allocates.

`port::send` enqueues and wakes the tasks that wait on the port, unless the owner is the sender itself (it runs, so nobody can wait). A full queue is `EAGAIN`, an unknown port `EBADF`.

`recv` blocks in three steps ([scheduler.md](scheduler.md#blocking-the-three-phase-protocol)): publish the blocked state, then look at the queue, then give up the CPU. A send between the look and the sleep therefore finds the task blocked and wakes it. A port that is closed while its owner waits wakes it with `EBADF`.

When a task ends, `release_by_owner(pid)` closes every port it owns and wakes their waiters.

### `call` and reply ports

`sys_call(port, msg)`:

1. takes the caller's reply port, which is created at the first use and kept in the task;
2. writes it into `msg.reply_port` and sends;
3. receives on the reply port.

A server answers by sending to `msg.reply_port`. A message that was never stamped has `u32::MAX` there and gets no answer.

### Direct handlers: servers run in the caller's context

A port can have a handler (`port::register_handler`). A send to such a port queues nothing: it releases the table lock, calls `handler(&msg, caller_pid, port)` on the sender's own kernel stack, and delivers the returned message to `msg.reply_port`. The VFS, f2fs, DRM, evdev and PipeWire servers work this way ([../servers/README.md](../servers/README.md#a-server-is-a-port-with-a-direct-handler)). A handler can also have a filter that decides which messages built by user code (`SYS_IPC_SEND`, `SYS_IPC_CALL`) may reach it; senders inside the kernel are never filtered.

The client inside the kernel is `servers::vfs::call_port` ([servers/vfs/src/lib.rs](../../servers/vfs/src/lib.rs)), used for every operation on a mounted file system. The handler has answered by the time `send` returns, so `call_port` first takes the reply without touching the run queue and sleeps only if there is none.

So the servers are port endpoints by design, each with its own state and reached only by message, but in the current build they are crates linked into the kernel and the message is a function call. The reasons and the costs (deep kernel stacks, no access to user memory under a server's locks) are in [../servers/README.md](../servers/README.md#synchronous-in-caller-dispatch-rather-than-server-threads) and [invariants.md](invariants.md).

### Auxv service discovery

`execve` writes the server ports into the auxiliary vector of every new program, so there is no name service and no round trip at start. The private tags:

| Tag | Value | Contents |
|---|---|---|
| `AT_LEANDROS_VFS_PORT` | 256 | VFS server |
| `AT_LEANDROS_NET_PORT` | 257 | net server; always `u32::MAX`, because sockets are reached by system calls |
| `AT_LEANDROS_AUDIO_PORT` | 258 | PipeWire server |

The start-up code of `leandros-libc` ([userland/libc/src/start.rs](../../userland/libc/src/start.rs)) reads them into `get_vfs_port()`, `get_net_port()` and `get_audio_port()`; [servers/libc-shim](../../servers/libc-shim/src/lib.rs) does the same. DRM has no tag: it is reached through `/dev/dri/*` as on Linux. musl ignores tags it does not know.

The whole vector: `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`, `AT_RANDOM`, `AT_PAGESZ`, `AT_UID`, `AT_EUID`, `AT_GID`, `AT_EGID`, the three ports, `AT_ENTRY`, `AT_BASE`, `AT_SECURE`, `AT_HWCAP`, `AT_EXECFN`, `AT_RSEQ_FEATURE_SIZE`, `AT_RSEQ_ALIGN`, `AT_SYSINFO_EHDR` (the vDSO), `AT_NULL`. `prctl(PR_GET_AUXV)` answers `EINVAL`. The stack layout is in [processes.md](processes.md#execve); why these tags are enough for musl's dynamic linker is in [../design/k3-elf-design.md](../design/k3-elf-design.md).

## Design decisions

### A full table says so

Every thread that reaches a server through `call_port` holds one port, its reply port, from its first call until it ends, and `call_port` is on the path of every `open` and `stat`. The limit of the table is therefore a limit on threads, and a failed `port::create` reaches the program as `ENOMEM` from a call that allocates nothing. With a fixed table of 64 ports this once looked like a memory leak for two investigations.

- The table grows, and its limit (65536) is 16 times the task table; it only exists so that `SYS_PORT_CREATE` in a loop runs out before kernel memory does.
- When `port::create` fails, `report_table_full` prints once per boot: `[IPC] port::create failed: <reason>, N/65536 ports live -- every caller turns this into ENOMEM`.
- `PORT_STATS` (a constant, off) prints each new maximum of live ports.
- The general rule is in [memory.md](memory.md#enomem-must-name-its-cause) and [invariants.md](invariants.md#an-errno-names-its-cause-and-a-full-table-says-so).

### Auxv instead of a name service

A name service would be one more server to start before anything can find anything, and one more round trip at every program start. The kernel knows the ports when it builds the image, and the auxiliary vector is the usual place for what the kernel tells a new program.

## Limitations

- `AT_LEANDROS_NET_PORT` is never set.
- The capability word of `Message` and `ipc::Channel` (a pair of ports) are unused, and the `capability` crate is not linked ([README.md](README.md#crate-map)). Large payloads travel by pointer, because servers run in the caller's address space ([syscalls.md](syscalls.md#one-path-resolver)), or by shared mappings.

## Code and tests

| What | Where |
|---|---|
| Ports, the table, `release_by_owner`, `report_table_full` | [ipc/src/port.rs](../../ipc/src/port.rs) |
| Message format | [ipc/src/message.rs](../../ipc/src/message.rs) |
| `Channel` | [ipc/src/channel.rs](../../ipc/src/channel.rs) |
| `sys_send`, `sys_recv`, `sys_call`, the auxiliary vector | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| `call_port` | [servers/vfs/src/lib.rs](../../servers/vfs/src/lib.rs) |
| Wait channels, `unblock_port` | [sched/src/lib.rs](../../sched/src/lib.rs) |

`racetest` creates ports with `SYS_PORT_CREATE` and drives send and receive under contention. Every suite that touches a mounted file system exercises `call_port`.
