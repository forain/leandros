# The server layer

What a Linux program would call the kernel's subsystems (files, sockets, terminals, `/proc`, display and input devices) is implemented as **servers**: crates under [`servers/`](../../servers) that answer IPC messages and are linked into the kernel. This page says how a server is wired in, which servers exist, the rules they share, and how their resources are released when a process dies.

## Overview

| Server | Crate | Serves | Page |
|---|---|---|---|
| `vfs` | [`servers/vfs`](../../servers/vfs) | descriptor tables, the mount table, device nodes, pipes, eventfd, timerfd, signalfd, inotify, file locks, block device nodes | [vfs.md](vfs.md), [block-devices.md](block-devices.md) |
| `fscore` | [`servers/fscore`](../../servers/fscore) | a library, not a server: the walk, caches, page cache and mount API under every file system | [fscore.md](fscore.md) |
| `f2fs` | [`servers/f2fs`](../../servers/f2fs) | `/`, `/home` and any f2fs volume | [f2fs.md](f2fs.md) |
| `xfs`, `fat`, `ext4`, `fuse`, `overlay` | [`servers/xfs`](../../servers/xfs), [`fat`](../../servers/fat), [`ext4`](../../servers/ext4), [`fuse`](../../servers/fuse), [`overlay`](../../servers/overlay) | mounts of these types | [filesystems.md](filesystems.md) |
| `nfs` | [`servers/nfs`](../../servers/nfs) | NFS 4.2 mounts (off by default) | [nfs.md](nfs.md) |
| `memfs`, `procfs`, `sysfs` | [`servers/memfs`](../../servers/memfs), [`procfs`](../../servers/procfs), [`sysfs`](../../servers/sysfs) | tmpfs and `/dev`; `/proc`; `/sys` | [vfs.md](vfs.md) |
| `xattr` | [`servers/xattr`](../../servers/xattr) | a library: extended attributes, ACLs and the permission check | [filesystems.md](filesystems.md#extended-attributes-and-posix-acls) |
| `net` | [`servers/net`](../../servers/net) | IPv4 and IPv6, AF_UNIX, netlink, nftables, `/proc/net` | [networking.md](networking.md) |
| `tty` | [`servers/tty`](../../servers/tty) | termios, job control, PTYs, virtual terminals, POSIX timers | [tty-and-vt.md](tty-and-vt.md) |
| `drm` | [`servers/drm`](../../servers/drm) | `/dev/dri/card0`, `/dev/dri/renderD128` | [../graphics/drm-kms.md](../graphics/drm-kms.md) |
| `evdev` | [`servers/evdev`](../../servers/evdev) | `/dev/input/eventN` | [../input.md](../input.md) |
| `pipewire` | [`servers/pipewire`](../../servers/pipewire) | `/run/pipewire/pipewire-0` | [../audio.md](../audio.md) |

There is no process server: process groups, sessions and credentials live in the scheduler, and `/proc` is generated when it is read. [`servers/libc-shim`](../../servers/libc-shim) is a user-space helper, and `servers/*-tests` are host test crates.

## How it works

### A server is a port with a direct handler

Each server registers an IPC port and attaches a handler to it (`ipc::port::register_handler`, [`ipc/src/port.rs`](../../ipc/src/port.rs)). A send to such a port **calls the handler synchronously on the sending task's own thread**, with the caller's pid, and posts the reply to the caller's reply port. There is no server thread, no queue and no context switch.

Consequences:

- **The caller's identity is free.** A handler can read the caller's credentials, cwd, chroot root and umask straight from the scheduler.
- **Kernel pointers work across servers.** The kernel resolves a path into kernel memory ([vfs.md](vfs.md#path-resolution)) and passes a pointer; the caller stays blocked for the whole round trip, so the buffer outlives every reader.
- **Re-entrancy is real.** A loop device's I/O re-enters the VFS on the same thread. Hence the lock rules below.
- **A server is a library.** Where a message would add nothing, servers are called as functions (typed `open` and `stat`, poll queries, the console line discipline).

Ports need no name service: the kernel puts the server port ids into every task's ELF auxiliary vector. See [../kernel/ipc.md](../kernel/ipc.md).

### One descriptor table

Programs make real Linux syscalls; the dispatcher in [`kernel/src/syscall.rs`](../../kernel/src/syscall.rs) translates each into a call of the owning server ([syscalls](../kernel/syscalls.md)). Every descriptor of a process is an entry of **one** table, the VFS's, whatever it names. A socket or an epoll instance lives in another table and its entry names a *handle*; handles lie above every descriptor number and are never descriptors themselves.

| Number | Meaning |
|---|---|
| `0 .. nr_open` | descriptors |
| `0x0100_0000 ..` | socket handles (`vfs::SOCK_HANDLE_BASE` + slot in the process's socket table) |
| `0x0200_0000 ..` | epoll handles (`vfs::EPOLL_HANDLE_BASE` + index) |

### Layering seams

Servers sit below the device layer: the VFS and the tty server must not depend on the `drivers` crate. A device is handed to them instead:

- **tables registered at boot**: the block backend reaches the VFS as a `DiskOps` table registered from [`kernel/src/init.rs`](../../kernel/src/init.rs); without one, block calls answer `ENXIO`;
- **`extern "C"` symbols** between the VT layer and the framebuffer console;
- **function hooks**: the scheduler cannot call the VFS, so the kernel registers the exit-teardown hook with it.

## Design decisions

### Synchronous in-caller dispatch rather than server threads

- **Why.** It removes a context switch and a wake-up from every file and socket operation, and every handler has the caller's credentials without a protocol for passing them. Credentials and chroot were added later without changing a single message.
- **Cost.** A handler may not block on something that only the caller's own progress releases, and any call out of a server may re-enter it.

### Leaf locks, and nothing held across re-entry or user memory

- Every server lock is a leaf, or has a documented order (in the VFS: one process's fd table, then the table map, then leaf locks; see [vfs.md](vfs.md#locking-the-fd-tables)).
- Nothing is held across a call into another server or a touch of user memory. User memory is copied with fault-safe copies, never dereferenced. See [../kernel/invariants.md](../kernel/invariants.md).
- Paths that can run in interrupt context (console output) only `try_lock` and count a drop when they lose.

### Tables grow with use and say when they are full

Tables are allocated as they are used, up to a ceiling that only bounds a runaway. A full table returns the errno Linux would (`EMFILE` per process, `ENFILE` for a shared table, `ENOSPC` for tmpfs and ptys) and prints one line on the serial console the first time. The Ctrl-T task dump and `/proc/kobjcount` show how full they are ([debugging](../development/debugging.md)). Each user gets a share of the tables that all users have in common ([vfs.md](vfs.md#shares-of-common-tables)).

| Table | Ceiling |
|---|---|
| processes / tasks | 16384 / 32768 (`fork` answers `EAGAIN`) |
| descriptors per process | `RLIMIT_NOFILE` (soft 1024, hard 524288; `nr_open` 1048576) |
| open file descriptions | 1048576 |
| pipes | 131072, 16 KiB each |
| eventfds / timerfds | 262144 / 65536 |
| epoll instances / interests per instance | 1048576 / 1048576 |
| AF_UNIX connections | 8192 |
| PTY pairs | 4096 |
| tmpfs pool entries | 32768 (pages: half of RAM) |
| f2fs open files per mount | 16384 |
| file locks, device opens | 65536 each |
| evdev clients | 80 (fixed; a full pool refuses the open) |

## Resource lifecycle

Server-side resources are released on **every** way out of a task.

- `sched::exit` is the one funnel for all of them: the exit syscalls, a fatal signal, a fatal fault. The kernel registers `vfs_close_all_for` as its teardown hook, which releases the descriptor table, sockets, tty handles and epoll instances.
- Per-process tables are keyed by the **thread-group id**, never by the pid of the thread that happened to call.
- `fork` copies the descriptor and socket tables and takes a reference on every object; if the child cannot be started, the copies are released again.
- `execve` closes the close-on-exec descriptors **after** the other threads of the group are gone, as Linux does.
- Objects are counted per **open file description**, so a pipe end, a socket or an epoll registration dies with its last reference: another descriptor, a child, or an `SCM_RIGHTS` message in flight.

## Limits

- User programs may send only to ports the kernel has opened for them (`user_send_allowed`, deny by default). The remaining privilege gaps are in [security.md](security.md#open-gaps).

## Code and tests

- Port dispatch: [`ipc/src/port.rs`](../../ipc/src/port.rs). Server wiring: [`kernel/src/init.rs`](../../kernel/src/init.rs). Syscall translation and teardown: [`kernel/src/syscall.rs`](../../kernel/src/syscall.rs).
- Lifecycle tests: `killmt` (kill with many threads), `forktest`, `exectest`, `scmtest` (descriptors in flight), `vfstest` (`fd_layout`), `fdmaxtest`. See [testing](../development/testing.md).

## Pages in this section

- [vfs.md](vfs.md): descriptors, path resolution, mounts and their flags, tmpfs, pipes, inotify and fanotify, file locks, `/dev`, `/proc`, `/sys`.
- [fscore.md](fscore.md): what every file system shares: the request handler, caches, page cache, mount API, synthetic trees, modules, knobs.
- [filesystems.md](filesystems.md): the list of file systems; FAT, ext4, xfs, FUSE; extended attributes and ACLs.
- [f2fs.md](f2fs.md): the root file system.
- [block-devices.md](block-devices.md): disks, partitions, loop devices, discard, `/dev/root`, USB and SD storage.
- [nfs.md](nfs.md): the NFS 4.2 client.
- [networking.md](networking.md): TCP/IP, IPv6, AF_UNIX, netlink, nftables.
- [netctl.md](netctl.md): the `/dev/netctl` network control protocol.
- [bluetooth.md](bluetooth.md): Bluetooth.
- [tty-and-vt.md](tty-and-vt.md): terminals, PTYs, virtual terminals.
- [security.md](security.md): accounts, credentials, permission enforcement.

## See also

- [../kernel/ipc.md](../kernel/ipc.md): ports, messages and reply ports.
- [../kernel/syscalls.md](../kernel/syscalls.md): the Linux syscall layer in front of these servers.
- [../kernel/event-loop.md](../kernel/event-loop.md): how readiness feeds poll, select and epoll.
