# System V IPC

Shared memory segments (`shmget`, `shmat`, `shmdt`, `shmctl`), semaphore sets (`semget`, `semop`, `semtimedop`, `semctl`) and message queues (`msgget`, `msgsnd`, `msgrcv`, `msgctl`), with Linux's numbers, 64-bit structures, permission rules, errors and `/proc` files on both architectures. This is what PostgreSQL, X11's MIT-SHM and `fakeroot` ask for by key. POSIX message queues are a different thing ([../servers/vfs.md](../servers/vfs.md)), and so are the kernel's own ports ([ipc.md](ipc.md)).

## Overview

| Item | Value | Where |
|---|---|---|
| Objects, identifiers, permissions, namespaces | one table per kind and IPC namespace | [servers/vfs/src/sysvipc/](../../servers/vfs/src/sysvipc) |
| System calls: arguments, structures, mapping | | [kernel/src/sysvipc.rs](../../kernel/src/sysvipc.rs) |
| Memory of a segment | an `mm::shmem::ShmObj` | [mm/src/shmem.rs](../../mm/src/shmem.rs) |
| Limits (`/proc/sys/kernel`) | `shmmax` (2^64 − 2^24 − 1 bytes), `shmall` (half of the memory, in pages), `shmmni` (4096) | `sysvipc/ctl.rs` |
| Semaphore limits | `/proc/sys/kernel/sem`: 32000 in a set (at most 65536), 1024000000 in all, 500 operations in a call (at most 32000), 32000 sets | `sysvipc/ctl.rs` |
| Queue limits | `msgmax` (8192 bytes in a message), `msgmnb` (16384 bytes in a new queue), `msgmni` (32000 queues) | `sysvipc/ctl.rs` |
| Lists | `/proc/sysvipc/{shm,sem,msg}` | `proc_show` |

## How it works

### Identifiers

An identifier is `sequence number * 32768 + slot`. The search for a free slot takes the lowest one. When it goes back to a slot at or below the last one it gave out, the table's sequence number moves on, so an identifier kept from a removed object never names the object that has its slot now: it is `EINVAL`. The `*_STAT` commands name a slot, whatever the sequence number, and return the identifier; this is what `ipcs` uses.

### Permissions

`Perm::allows` is Linux's `ipcperms`: owner or creator, else group (file-system group or a supplementary one), else other, each with its three mode bits; what the mode does not grant needs `CAP_IPC_OWNER` in the user namespace that owns the IPC namespace. Changing (`IPC_SET`) and removing (`IPC_RMID`) are for the owner, the creator or `CAP_SYS_ADMIN` there. User and group ids go through the caller's user namespace in both directions.

### Namespaces

Every IPC namespace has its own objects and limits; a new one starts with the default limits, not with its creator's. When the last task leaves a namespace, `sched::ns` runs the hooks registered with `add_ns_gone_hook`, in any context and possibly under the run queue. The hook here only sets a bit and queues a work item, which removes the tables. Namespace numbers are used again, so every use of a namespace first looks at the bit (`settle`): a new namespace never finds the objects of the one that had its number before. The files in `/proc/sys/kernel` and `/proc/sysvipc` belong to the namespace of whoever opened them, also when another task reads or writes.

### Shared memory

A segment's memory is the same object that is behind `mmap(MAP_SHARED | MAP_ANONYMOUS)` ([memory.md](memory.md#shared-anonymous-memory)), so there is no second page cache: pages come zeroed on the first touch, are counted in `Shmem:` and `RssShmem`, and are shared by fork, `mprotect` splits, `mremap` and futexes like those. Two things are added. The object has a size, and an access behind it (a mapping that `mremap` made longer) is `SIGBUS`. And it has a `Sysv` record: every VMA holds the object through a `ShmMap`, whose creation, clone and drop count `shm_nattch` and note the time and the process, exactly where Linux calls `shm_open` and `shm_close`. That is why a segment split by `mprotect` counts as three attaches here as there. `exit` and `execve` drop the VMAs before the parent can see the process end, so `shm_nattch` is right when `waitpid` returns.

`shmat` takes the counted hold under the table lock, releases it, and maps under the address-space lock. A read-only attach is marked so that `mprotect` cannot make it writable. `shmdt(addr)` removes every piece that lies where the attachment at `addr` had put it, in bounded holds.

`IPC_RMID` takes the key away, sets `SHM_DEST` in the mode and drops the table's reference: from then on only the mappings keep the memory. The entry stays visible (and can be attached by identifier, as on Linux) until the last detach. That happens inside an address-space hold, where the table's lock must not be taken, so the object only raises a flag and the next use of the table removes the entry.

`/proc/<pid>/maps` shows `/SYSV<key> (deleted)` with the identifier as the inode.

### Semaphores

`semop` does all of its operations or none: they are tried in order on the values themselves and taken back when one of them is not possible. If the call has to wait, it queues an entry that lives on its kernel stack. Whoever changes a semaphore then *performs* the waiting calls that have become possible, oldest first, and wakes their threads, which find their result. A woken thread therefore never competes with a newcomer, and a wake is never wasted. An entry remembers the operation it is stuck at and the value its semaphore had, so a pass over the queue costs one comparison for every thread that cannot go on. Wakes are sent after the lock is released, 32 at a time (`Wakes`); with more, the pass goes on after them. The pass also lets go of the lock, and lets interrupts in, after some 65536 operations tried, so many long calls in one queue do not keep the other sets waiting.

Every System V call is a `must_finish` section ([scheduler.md](scheduler.md)) from its first allocation to its last user copy (the `Caller` value holds it): when the process is killed, a waiting thread wakes, takes its entry out and only then goes away, and a thread in the middle of a copy gives its memory back. A signal, a group stop and an exit of the process all end the wait with `EINTR`, which is never restarted. When a result and a signal come together, the result wins, because the semaphores have been changed already. `IPC_RMID` gives every waiter `EIDRM` before the set goes.

**`SEM_UNDO`.** The adjustments are kept in the set, one array per *undo list*, and are allocated before the call can wait, so that whoever completes the call needs no memory. A list belongs to a process: threads made by `pthread_create` (`CLONE_SYSVSEM`) share it. Three cases have an entry of their own: a thread made without that flag, a process made with it (it shares its parent's list), and a thread that called `unshare(CLONE_SYSVSEM)`. The entry of a new task is reserved before the task exists (`clone_place`), so a clone that cannot have one fails instead of running without. The last owner's exit applies the list, limits the values to 0 and 32767, and lets waiting threads go on; a change of the IPC namespace does the same, and `execve` keeps the list: the caller's, which becomes the one of the process, while those of the threads it ends are applied. `SETVAL` and `SETALL` clear the adjustments of the semaphores they set.

### Message queues

Messages go from hand to hand, in the same way. A waiting receiver's entry says which types it takes (`Want`: any, one type, all but one, or the lowest up to a value) and how long a message may be; a message that comes in is put into the first entry that wants it, and a receiver whose buffer is too small gets `E2BIG` while the message goes on to the next one. A waiting sender's entry holds its message; whoever makes room moves it into the queue, oldest first, and a message that does not fit yet does not hold up smaller ones behind it. The queue is full when either its bytes or its number of messages would pass `msg_qbytes`, so empty messages are limited too.

`msgsnd` copies the message in before it takes the lock and `msgrcv` copies it out after it has released it; a message whose copy to user space fails is lost, as on Linux. A signal gives `EINTR` if a handler runs, else the call starts again. `IPC_SET` makes everybody who waits check the permissions again, and senders the room; a limit above `msgmnb` needs `CAP_SYS_RESOURCE`.

### Kernel memory

Semaphore sets, undo arrays, long lists of operations and messages take kernel memory, most of which no process owns. All namespaces together may use a sixteenth of the memory (`Charge`), and one user a quarter of that; beyond it the calls fail with `ENOMEM`. Inside a user namespace the share is that of the user who made the outermost one, so further namespaces and mapped users give no more; a namespace that the superuser made has a share of its own. The superuser outside of them has no share, only the common limit.

### Locking

One spin lock per kind. No user copy, address-space lock, run-queue lock or large allocation happens under it; new objects are made before it is taken and old ones are dropped after it is released. Every allocation can fail, with `ENOMEM`.

## Differences from Linux

- `kernel.shmall` is half of the memory by default; Linux has no real limit there. A segment outlives its processes, there is no swap, and the memory limit of cgroups is off by default (`memcg=1`, [namespaces.md](namespaces.md#cgroup-v2)), so nothing else would stop a program that creates segments and leaves them.
- `kernel.sem` takes no more than 65536 semaphores in a set and 32000 operations in a call (`EINVAL`); Linux takes any number. All semaphores have one lock, so these bound how long a call can hold it.
- `IPC_SET` that takes away the write permission of a sender waiting for room ends its call at once with `EACCES`; on Linux that comes when there is room.
- `SHM_EXEC` together with write access is `EINVAL`, as for `mmap` (W^X).
- `SHM_HUGETLB` is `ENOMEM`: there are no huge page pools.
- `SHM_LOCK` only sets the mode bit; nothing is ever swapped out.
- `kernel.shm_rmid_forced` does not exist.
- Inside a pid namespace, `shm_cpid`, `shm_lpid` and `GETPID` of a process that is gone read 0.
- If every thread of a process leaves its undo list with `unshare`, one after the other, the list is applied when the process ends, not when the last one leaves. A process with one thread applies it at once, as on Linux.

## Code and tests

`sysvtest` ([userland/sysvtest](../../userland/sysvtest)) runs in the `regress` suite and alone as `sysvipc`. The same program passes on Linux; the checks that need another user or a new namespace are skipped without root.

## See also

- [memory.md](memory.md#shared-anonymous-memory) — the object behind a segment
- [namespaces.md](namespaces.md) — IPC namespaces
- [../servers/vfs.md](../servers/vfs.md) — POSIX message queues
