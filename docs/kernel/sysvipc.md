# System V IPC

Shared memory segments (`shmget`, `shmat`, `shmdt`, `shmctl`), with Linux's numbers, 64-bit structures, permission rules, errors and `/proc` files on both architectures. This is the memory that PostgreSQL, X11's MIT-SHM and `fakeroot` ask for by key. POSIX message queues are a different thing ([../servers/vfs.md](../servers/vfs.md)), and so are the kernel's own ports ([ipc.md](ipc.md)).

## Overview

| Item | Value | Where |
|---|---|---|
| Objects, identifiers, permissions, namespaces | one table per kind and IPC namespace | [servers/vfs/src/sysvipc/](../../servers/vfs/src/sysvipc) |
| System calls: arguments, structures, mapping | | [kernel/src/sysvipc.rs](../../kernel/src/sysvipc.rs) |
| Memory of a segment | an `mm::shmem::ShmObj` | [mm/src/shmem.rs](../../mm/src/shmem.rs) |
| Limits (`/proc/sys/kernel`) | `shmmax` (2^64 − 2^24 − 1 bytes), `shmall` (half of the memory, in pages), `shmmni` (4096) | `sysvipc/ctl.rs` |
| Lists | `/proc/sysvipc/shm` | `proc_show` |

## How it works

### Identifiers

An identifier is `sequence number * 32768 + slot`. The search for a free slot takes the lowest one. When it goes back to a slot at or below the last one it gave out, the table's sequence number moves on, so an identifier kept from a removed object never names the object that has its slot now: it is `EINVAL`. The `*_STAT` commands name a slot, whatever the sequence number, and return the identifier; this is what `ipcs` uses.

### Permissions

`Perm::allows` is Linux's `ipcperms`: owner or creator, else group (file-system group or a supplementary one), else other, each with its three mode bits; what the mode does not grant needs `CAP_IPC_OWNER` in the user namespace that owns the IPC namespace. Changing (`IPC_SET`) and removing (`IPC_RMID`) are for the owner, the creator or `CAP_SYS_ADMIN` there. User and group ids go through the caller's user namespace in both directions.

### Namespaces

Every IPC namespace has its own objects and limits; a new one starts with the default limits, not with its creator's. When the last task leaves a namespace, `sched::ns` runs the hooks registered with `add_ns_gone_hook`, in any context and possibly under the run queue. The hook here only sets a bit and queues a work item, which removes the tables. Namespace numbers are used again, so every use of a namespace first looks at the bit (`settle`): a new namespace never finds the objects of the one that had its number before.

### Shared memory

A segment's memory is the same object that is behind `mmap(MAP_SHARED | MAP_ANONYMOUS)` ([memory.md](memory.md#shared-anonymous-memory)), so there is no second page cache: pages come zeroed on the first touch, are counted in `Shmem:` and `RssShmem`, and are shared by fork, `mprotect` splits, `mremap` and futexes like those. Two things are added. The object has a size, and an access behind it (a mapping that `mremap` made longer) is `SIGBUS`. And it has a `Sysv` record: every VMA holds the object through a `ShmMap`, whose creation, clone and drop count `shm_nattch` and note the time and the process, exactly where Linux calls `shm_open` and `shm_close`. That is why a segment split by `mprotect` counts as three attaches here as there. `exit` and `execve` drop the VMAs before the parent can see the process end, so `shm_nattch` is right when `waitpid` returns.

`shmat` takes the counted hold under the table lock, releases it, and maps under the address-space lock. A read-only attach is marked so that `mprotect` cannot make it writable. `shmdt(addr)` removes every piece that lies where the attachment at `addr` had put it, in bounded holds.

`IPC_RMID` takes the key away, sets `SHM_DEST` in the mode and drops the table's reference: from then on only the mappings keep the memory. The entry stays visible (and can be attached by identifier, as on Linux) until the last detach. That happens inside an address-space hold, where the table's lock must not be taken, so the object only raises a flag and the next use of the table removes the entry.

`/proc/<pid>/maps` shows `/SYSV<key> (deleted)` with the identifier as the inode.

### Locking

One spin lock per kind. No user copy, address-space lock, run-queue lock or large allocation happens under it; new objects are made before it is taken and old ones are dropped after it is released. Every allocation can fail, with `ENOMEM`.

## Differences from Linux

- `kernel.shmall` is half of the memory by default; Linux has no real limit there. A segment outlives its processes, there is no swap, and no memory cgroup controller yet that could be charged ([namespaces.md](namespaces.md#cgroup-v2)), so nothing else would stop a program that creates segments and leaves them.
- `SHM_EXEC` together with write access is `EINVAL`, as for `mmap` (W^X).
- `SHM_HUGETLB` is `ENOMEM`: there are no huge page pools.
- `SHM_LOCK` only sets the mode bit; nothing is ever swapped out.
- `kernel.shm_rmid_forced` does not exist.
- Inside a pid namespace, `shm_cpid` and `shm_lpid` of a process that is gone read 0.

## Code and tests

`sysvtest` ([userland/sysvtest](../../userland/sysvtest)) runs in the `regress` suite and alone as `sysvipc`. The same program passes on Linux; the checks that need another user or a new namespace are skipped without root.

## See also

- [memory.md](memory.md#shared-anonymous-memory) — the object behind a segment
- [namespaces.md](namespaces.md) — IPC namespaces
- [../servers/vfs.md](../servers/vfs.md) — POSIX message queues
