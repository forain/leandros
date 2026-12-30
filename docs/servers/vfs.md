# The VFS server

[`servers/vfs`](../../servers/vfs) owns every process's descriptor table and the mount table, and decides for each path which file system answers it. It also implements the objects that exist only as descriptors (pipes, eventfd, timerfd, signalfd, inotify, fanotify, pidfd, message queues), the device nodes, file locks, and the parts of `/proc` and `/sys` that describe its own state. File systems themselves are separate crates on [fscore](fscore.md); see [filesystems.md](filesystems.md).

## Overview

| Area | Where | Summary |
|---|---|---|
| descriptor tables | `FD_TABLES` in [`lib.rs`](../../servers/vfs/src/lib.rs) | one table per process, each with its own lock; bounded by `RLIMIT_NOFILE` |
| open file descriptions | [`ofd.rs`](../../servers/vfs/src/ofd.rs) | what `dup`, `fork` and `SCM_RIGHTS` copies share; holds flags and position |
| path resolution | `resolve_user_path`, `resolve_at_path` in [`kernel/src/syscall.rs`](../../kernel/src/syscall.rs) | one resolver for every path syscall; symlinks and permissions in the file system's walk |
| mounts | `fscore::registry`, [`mnt.rs`](../../servers/vfs/src/mnt.rs), [`alias.rs`](../../servers/vfs/src/alias.rs) | the mount table, per-mount flags, mount namespaces |
| tmpfs | [`servers/memfs`](../../servers/memfs); pool in [`tmppool.rs`](../../servers/vfs/src/tmppool.rs) | every tmpfs mount is a memfs instance; the built-in roots and memfds use the VFS's own pool |
| pipes and FIFOs | [`pipe.rs`](../../servers/vfs/src/pipe.rs) | up to 131072 rings of 16 KiB, one lock each |
| notifications | [`inotify.rs`](../../servers/vfs/src/inotify.rs) | inotify and fanotify |
| file locks | [`plock.rs`](../../servers/vfs/src/plock.rs) | `fcntl`, OFD and `flock` locks |
| devices | [`cdev.rs`](../../servers/vfs/src/cdev.rs), [`devtmpfs.rs`](../../servers/vfs/src/devtmpfs.rs), [`block.rs`](../../servers/vfs/src/block.rs) | `/dev`, device numbers, [block devices](block-devices.md) |
| `/proc`, `/sys` | [`servers/procfs`](../../servers/procfs), [`servers/sysfs`](../../servers/sysfs), providers in the VFS | generated when read |

## Descriptors

One table holds every descriptor of a process, whatever it names: a file, a pipe, a socket, an epoll instance. So every kind takes the lowest free number and counts against `RLIMIT_NOFILE` (soft 1024, hard 524288; `/proc/sys/fs/nr_open` 1048576). An entry is a 32-byte `VnodeKind`. Sockets and epoll instances live in other servers; their entry names a *handle* that the kernel translates before routing ([README.md](README.md#one-descriptor-table)). A new kind of kernel object joins the same way: a `VnodeKind`, and a handle range if it keeps its own table.

The console on fd 0, 1 and 2 is served by the kernel's fast paths and its termios lives in the [tty server](tty-and-vt.md).

### Locking the fd tables

Each table has its own lock; `FD_TABLES` is only the map from process to table, and each CPU caches the table it used last.

- **Order**: one table lock, then the map, then leaf locks (pipes, tmpfs, `ofd`). No path holds two table locks: `fork` copies the parent's entries under the parent's lock and publishes the child's table whole.
- **Exit** removes the table from the map and marks it dead under its lock, so a late caller installs nothing.
- **"Is this still open?"** is a count per object (one per table entry plus one per queued `SCM_RIGHTS` copy), so `close` does not scan other tables.
- Tables shared with `CLONE_FILES` are copied before a task leaves them (`unshare`, `execve`).

### Open file descriptions

Every descriptor created from nothing gets a description ([`ofd.rs`](../../servers/vfs/src/ofd.rs)); every copy shares it. Ids carry a generation, so a reused slot never matches a stale id. The description holds:

- the **status flags** (`O_NONBLOCK`, `O_APPEND`, `O_DIRECT`): `F_SETFL` and `FIONBIO` change every descriptor of it, for sockets too;
- the **file position**, shared by all copies. `read`, `write`, `lseek` and `getdents64` hold a sleeping lock of the description from reading the position to storing the new one (Linux `f_pos_lock`), so two threads never get the same bytes. It is skipped while only one task can reach the description and never taken for pipes, sockets, terminals and devices;
- the **mount it was opened through**, which decides `noexec` for `mmap` and the mount flags of later calls.

A call looks its descriptor up once and keeps the open file: when another thread closes the number meanwhile, the call finishes on the old file. epoll keys registrations by (description, number), and a description dies with its last reference, wherever that is: another descriptor, a child, or an `SCM_RIGHTS` message in flight.

What a descriptor may do with file contents is decided in one place (`mode_allows`): access mode 3 needs read and write permission at open and then allows neither, `O_TRUNC` needs write permission in every mode, and `fchmod`, `fchown` and similar calls refuse an `O_PATH` descriptor. A program that is running cannot be opened for writing (`ETXTBSY`).

### Shares of common tables

Tables that all users share give each user a part ([`sched/src/share.rs`](../../sched/src/share.rs)): tmpfs pool slots 5/8 for named files and 1/8 for nameless ones, pipes 1/4 (and buffers for 1/8 of RAM), ptys, file locks and socket nodes 1/4, 1024 IPC ports. The last part of each table is for `CAP_SYS_ADMIN` and `CAP_SYS_RESOURCE` in the initial user namespace. The payer is the real user, or the creator of the outermost user namespace. Errors: `ENOSPC` (tmpfs, ptys, socket nodes), `ENFILE` (pipes), `ENOLCK` (locks), `ENOMEM` (ports). Suite `shares`.

## Path resolution

**One resolver serves every path syscall.** It copies the user string, resolves it against the cwd or the `dirfd`, normalises `.` and `..`, applies chroot confinement and alias mounts, and hands the VFS an absolute path in kernel memory (`KPath`).

- **Limits** are Linux's: `PATH_MAX` 4096 including the NUL, `NAME_MAX` 255 (`ENAMETOOLONG`). Server-side buffers hold `HOST_PATH_MAX` = 8192, because a jail root plus a path can be longer.
- **`dirfd`**: the resolver asks the VFS for the path the descriptor was opened by (`VFS_FD_PATH`, also what `readlink /proc/self/fd/N` shows) and joins onto it.
- **Empty path** is `ENOENT`; `AT_EMPTY_PATH` is handled by the calls that take it.
- **chroot**: an absolute path starts at the jail root and `..` stops there. Paths reported back (`getcwd`, `/proc/self/cwd`, ...) have the jail stripped.
- **`openat2`**: `RESOLVE_BENEATH`, `RESOLVE_IN_ROOT`, `RESOLVE_NO_SYMLINKS`, `RESOLVE_NO_MAGICLINKS` and `RESOLVE_NO_XDEV` by a component walk in the kernel; `RESOLVE_CACHED` resolves normally. Unknown bytes in `struct open_how` are `E2BIG`.
- **Symlink targets** are stored verbatim.

**Symlinks and permissions are handled by the file system's walk**, the only place that sees inodes. It checks search permission on every directory before the lookup (so `EACCES` comes before `ENOENT`), returns `ENOTDIR` and `ELOOP` (40 links) as Linux does, and uses the task's real capabilities, not a uid-0 shortcut. A link that leaves the volume, or `..` above its root, is handed back: the VFS looks the mount up there and continues with the rest of the path. Inside a mount namespace file systems never follow a link themselves: they answer `VFS_ELINKRACE` and the kernel resolves the link with the namespace's own mount table, which closes the window in which a swapped link could escape a chroot or bind mount.

### Routing a path

`/dev/pts`, `/dev/shm`, `/dev/mqueue`, the cgroup2 tree and the built-in tmpfs roots are answered by the VFS itself; every other path goes to the mount table, where the longest mount prefix wins. Two names under `/etc` are always synthesised: `/etc/mtab` (the mount table) and `/etc/resolv.conf` (the DHCP lease's servers).

## Mounts and their flags

`mount(2)`, `umount2(2)`, `pivot_root(2)` and the mount API (`fsopen`, `fsconfig`, `fsmount`, `fspick`, `move_mount`, `open_tree`, `mount_setattr`) share one path ([fscore](fscore.md#mount-api)). `/proc/mounts`, `/etc/mtab` and `/proc/<pid>/mountinfo` list the mounts inside the reader's root; `poll` on them reports `POLLERR|POLLPRI` after a change. A mount tree has room for 4096 mounts.

- **Flags belong to one mount.** `ro`, `nosuid`, `nodev`, `noexec`, `noatime`/`nodiratime`/`strictatime` and `nosymfollow` are shown and in force per mount, for bind mounts and further mounts of a volume too. `MS_REMOUNT|MS_BIND` changes one mount and leaves the volume alone. Flags follow the file that is really reached: through a symlink into another mount, through `/proc/<pid>/fd/N`, and for a descriptor after a lazy unmount.
- **Read-only.** Making a mount or a volume read-only is `EBUSY` while a file is open for writing on it or mapped shared from such a descriptor.
- **Busy mount points.** A name with a mount on it cannot be removed or renamed (`EBUSY`). `umount`, `remount` and `fspick` mean the mount on top of a name.
- **Unmount.** `umount` is `EBUSY` while a file is open, mapped, or a task's cwd is inside. `umount -l` (`MNT_DETACH`) takes the mount out of the tree at once; open files keep the file system until the last one closes. `umount -f` aborts the connection of a FUSE or network mount and then applies the usual busy rule; a local file system in use stays mounted. Unmount writes back first, and `sync(2)` waits for unmounts under way.
- **Bind mounts and pseudo file systems of the first namespace** are prefix aliases ([`alias.rs`](../../servers/vfs/src/alias.rs)): `mount --bind SRC DIR` and `mount -t proc|sysfs|devtmpfs|devpts X DIR` map `DIR` onto the source, and paths reported back are mapped back. With `vfs.bindid=1` (off) a bind mount without `MS_REC` names the volume instead of the path.
- **Mount namespaces** other than the first use a real mount tree ([`mnt.rs`](../../servers/vfs/src/mnt.rs)) with propagation. With `vfs.mnttree=1` (off by default) init and everything it starts get such a tree too. See [namespaces](../kernel/namespaces.md#mount-namespaces).
- **Set-id programs** run with their owner's rights unless the mount they were opened on is `nosuid`. The built-in tmpfs roots, a tmpfs on `/run/user/<uid>`, and alias mounts of the first namespace are always `nosuid`.

A descriptor of a file on a mount is `MountedFile { port, file_id }`; reads, writes, `fstat`, `fsync`, xattr calls and ioctls go to the mount's `Serve`, mostly by a direct call. The open does not hold the mount lock while a slow file system answers.

## tmpfs

**Every tmpfs mount is a [memfs](fscore.md) instance** ([`servers/memfs`](../../servers/memfs)): its own superblock on the shared page cache, with `size=` and `nr_inodes=` limits, xattrs, POSIX ACLs with inheritance, `RENAME_NOREPLACE`/`RENAME_EXCHANGE`, `O_TMPFILE` with `linkat`, sparse files, `fallocate` with hole punching, and shared mappings that fault without a copy. Executing from tmpfs maps the image lazily.

**The built-in roots** `/tmp`, `/dev/shm`, `/run/user` and `/run` exist from boot and are served by the VFS's own pool ([`tmppool.rs`](../../servers/vfs/src/tmppool.rs)) unless `tmpfs.builtin=` moves them to memfs:

| Knob | Default | Meaning |
|---|---|---|
| `tmpfs.memfs=0` | on | tmpfs mounts use the VFS's pool instead of memfs |
| `tmpfs.builtin=all` or a list of `tmp`, `shm`, `run` | none | these built-in trees are memfs instances too |
| `memfd.memfs=1` | off | `memfd_create` makes its file on memfs instead of the pool. `/proc/kobjcount` shows `memfd_memfs` and `memfd_fallbacks` |
| `mm.shmmax_mb=N` | 0 (none) | limit for shared anonymous memory, System V segments, memfds and the built-in tmpfs together |

- `/tmp` and `/dev/shm` are `1777`; `/run` and `/run/user` are `0755 root`. `/run/user/<uid>` is a `0700` directory per account, seeded by init. Everything under `/run` is recreated at boot by the service that owns it.
- **The pool**: up to 32768 entries; file pages are charged against half of RAM (`ENOSPC`); 16 GiB per file (`EFBIG`). Sparse files, `SEEK_DATA`/`SEEK_HOLE`, `fallocate` (modes 0, `KEEP_SIZE`, `PUNCH_HOLE`), xattrs in 2 KiB per inode, and inode numbers that survive rename and are never reused for another file.
- **Mappings** are lazy and shared with the file's pages: `MAP_SHARED` maps the frames themselves (a compositor that maps a client's buffer read-only aliases it), `MAP_PRIVATE` is copy-on-write, and a shared map follows the size of the file. `PROT_EXEC` on a `noexec` tmpfs is `EPERM`. See [memory](../kernel/memory.md#shared-tmpfs-and-memfd-mappings-vmos).

### memfd

`memfd_create` makes a nameless tmpfs file that dies with its last descriptor; `readlink` shows `/memfd:<name> (deleted)`. Seals are honoured (`F_SEAL_SHRINK`, `GROW`, `WRITE`, `SEAL`, `EXEC`; `MFD_NOEXEC_SEAL`): `F_SEAL_WRITE` waits for writable mappings to go, and `F_SEAL_EXEC` makes a change of the execute bits `EPERM`. Wayland's `wl_shm` pools are shared memfd mappings passed over `SCM_RIGHTS` (`scmtest` `test_shared_memfd_pixels`). PRIME-exported dmabufs are nameless pool files as well.

## Pipes and other descriptor objects

- **Pipes**: a 16 KiB ring, atomic writes up to `PIPE_BUF` = 4096, one spin lock per ring. Descriptors name a ring by number and generation, so a call that outlives its pipe finds nothing. User memory is copied under the lock only where its pages are present. Each end is counted: EOF, `POLLHUP` (without `POLLIN`) and `EPIPE` come when the last descriptor of the other end closes; a write end without a reader has `POLLERR`. `F_SETPIPE_SZ` cannot grow a pipe (`EINVAL`).
- **eventfd** (up to 262144), **timerfd** (up to 65536; `TFD_TIMER_ABSTIME`, `TFD_TIMER_CANCEL_ON_SET`), **signalfd**, **pidfd** (readable once the process has exited; see [processes](../kernel/processes.md#pidfds)).
- **POSIX message queues**: `mq_*` and `/dev/mqueue` (1777), per IPC namespace, with `RLIMIT_MSGQUEUE` ([`mqueue.rs`](../../servers/vfs/src/mqueue.rs)).
- **Readiness** (`VFS_POLL`) is computed from real state; see [event loop](../kernel/event-loop.md).
- **`sendfile`** writes to a file, a pipe or a stream socket; the source must be a file or block device; an `O_APPEND` output that is no pipe is `EINVAL`.
- **`splice`, `tee`, `vmsplice`**: a splice returns as soon as it has moved anything and blocks only when it could move nothing (`EAGAIN` when non-blocking). Ring space is reserved before the source is read, so no byte is lost to a racing writer. Offsets give `pread`/`pwrite` semantics on the file end and `ESPIPE` on a pipe end. `vmsplice` is `readv`/`writev` on the pipe.

### Special files

FIFOs, UNIX socket nodes and device nodes are served by the VFS; a file system only stores the inode and answers the open with "this is a special" (`fscore::proto`: `DEVNODE_BASE`, `FIFO_BASE`).

- **Identity** is (mount, inode, generation), never a bare inode number: a FIFO deleted while open and a new one with the same number share nothing.
- **FIFO opens** follow Linux: `O_RDONLY` blocks until a writer exists and `O_WRONLY` until a reader does; with `O_NONBLOCK` the first returns at once and the second is `ENXIO`; `O_RDWR` never blocks; `O_PATH` registers no end. A blocking open registers its end first, and a signal ends it (`ERESTARTSYS`). `read` with no writer is EOF. inotify and fanotify report the open when it is complete.
- **`chmod` and `chown` through a descriptor** (also `/proc/self/fd/N`, `/dev/stdout`) change the FIFO's inode, or a pipe's own owner and mode (its creator, 0600).
- **UNIX sockets**: `bind` creates an `S_IFSOCK` inode through the owning file system, and a VFS table maps (mount, inode) to the live socket, so a renamed or hard-linked socket still connects. A socket file without a listener is `ECONNREFUSED`.
- **Device nodes** on any file system open through the driver that owns the number. A `nodev` mount refuses the open (`EACCES`), not the creation. A whiteout (`mknod c 0 0`) may be made by any user; other device nodes need `CAP_MKNOD`. Opening a whiteout is `ENXIO`.

## inotify

[`inotify.rs`](../../servers/vfs/src/inotify.rs) implements inotify and fanotify. `vfs.inotify=0` on the kernel command line turns events off (watches are accepted and nothing fires). Events are emitted by the VFS after an operation succeeded, so file systems know nothing of them.

- **Coverage**: every file system the VFS routes. Directory events (`IN_CREATE`, `IN_DELETE`, `IN_MOVED_FROM`/`TO` with one cookie per rename), self events (`IN_DELETE_SELF`, `IN_MOVE_SELF`, `IN_UNMOUNT`, each followed by `IN_IGNORED` where Linux does), and inode events (`IN_MODIFY`, `IN_ATTRIB`, `IN_OPEN`, `IN_ACCESS`, `IN_CLOSE_WRITE`/`NOWRITE`). `IN_ONESHOT`, `IN_MASK_ADD`, `IN_MASK_CREATE`, `IN_ONLYDIR`, `IN_DONT_FOLLOW`, `IN_EXCL_UNLINK` and `IN_Q_OVERFLOW` are honoured. `/proc`, `/sys` and devpts accept watches and never fire.
- **Identity**: a watch records device and inode. A second watch through another hard link returns the same descriptor, and self events of a file with several names reach the watch through any of them. `IN_DELETE_SELF` comes when the link count reaches 0 and the last description closes.
- **Difference from Linux**: watches follow the path, so a file opened before a rename of its mount point keeps its old path until reopened.
- **Limits** per user and user namespace, in `/proc/sys/fs/inotify/`: `max_user_instances` 128, `max_user_watches` 65536, `max_queued_events` 16384; 8192 instances system-wide. Read-only counters beside them: `events_queued`, `events_coalesced`, `events_overflow`, `instances`, `watches`.

### fanotify

`fanotify_init` needs `CAP_SYS_ADMIN`. Supported:

| Feature | Details |
|---|---|
| marks | `FAN_MARK_ADD`/`REMOVE`/`FLUSH` on inodes, `FAN_MARK_MOUNT`, `FAN_MARK_FILESYSTEM`, `FAN_MARK_IGNORED_MASK` (with `IGNORED_SURV_MODIFY`) |
| events | `FAN_OPEN`, `FAN_OPEN_EXEC`, `FAN_ACCESS`, `FAN_MODIFY`, `FAN_CLOSE_WRITE`, `FAN_CLOSE_NOWRITE`, `FAN_ONDIR`, `FAN_EVENT_ON_CHILD` |
| permission events (`FAN_CLASS_CONTENT`, `PRE_CONTENT`) | `FAN_OPEN_PERM`, `FAN_ACCESS_PERM`, `FAN_OPEN_EXEC_PERM`; answers `FAN_ALLOW`, `FAN_DENY`, `FAN_DENY_ERRNO`; `FAN_AUDIT` accepted |
| FID reporting (notification class) | `FAN_REPORT_FID`, `DIR_FID`, `NAME`, `TARGET_FID`; with them `FAN_ATTRIB`, `FAN_CREATE`, `FAN_DELETE`, `FAN_MOVED_FROM`/`TO`, `FAN_RENAME`, `FAN_DELETE_SELF`, `FAN_MOVE_SELF` |

- `read` returns `struct fanotify_event_metadata` (version 3) records; the event descriptor is opened in the reader.
- A thread that raised a permission event waits until the listener writes a `struct fanotify_response`. Closing the group, or 30 s of silence, allows. The listener's own process never waits on its group.
- File handles are type `0x4c`, 12 bytes (inode number and generation), the same that `name_to_handle_at` returns, so they reopen with `open_by_handle_at` ([file handles](filesystems.md#file-handles)).
- **Differences from Linux.** A queued event holds the name of its file, not the file: when the file is deleted, replaced or its mount goes before the event is read, the event comes with `FAN_NOFD` and a permission event is refused. A mount mark covers the subtree of the marked path and does not exclude nested mounts. A waiting open does not hold its mount; an unmount meanwhile makes it end with `ENOENT`.

Tests: `userland/inotifytest` (suite `inotify`).

## Advisory locks

`fcntl` (POSIX and OFD) and `flock` locks ([`plock.rs`](../../servers/vfs/src/plock.rs), host tests in `servers/vfs-tests`) are keyed by the **file** (mount and inode, or the object itself), never by the open-file slot: two opens of one file see each other's locks.

- The owner of a POSIX lock is the descriptor table (shared under `CLONE_FILES`); the owner of an OFD or `flock` lock is the open file description. The two families do not see each other, as on Linux.
- The first close of any descriptor of a file drops the table's POSIX locks on it. Files that the kernel opens for the length of a call (`stat`, `truncate`, `execve`) do not.
- `F_SETLKW` detects deadlock (`EDEADLK`, up to ten steps). A signal ends a wait. Waiters are woken exactly, by key.
- `flock` works on directories, pipes, sockets and devices too. A conversion gives up the old lock before it waits for the new one.
- On NFS the server is asked as well ([nfs.md](nfs.md)).

## Other in-VFS filesystems

- **cgroup2** ([`cgroupfs.rs`](../../servers/vfs/src/cgroupfs.rs)): `/sys/fs/cgroup` and any `mount -t cgroup2`; see [namespaces](../kernel/namespaces.md#cgroup-v2).
- **devpts** ([`devpts.rs`](../../servers/vfs/src/devpts.rs)): `/dev/pts`; see [tty-and-vt.md](tty-and-vt.md).
- **overlay adapter** ([`ovl/`](../../servers/vfs/src/ovl)): lets [overlayfs](../design/overlay.md) use layers on any mount under the mounter's credentials.
- FUSE and overlayfs are servers of their own: [filesystems.md](filesystems.md#fuse).

## Devices and the console

`/dev` is a **devtmpfs**: one memfs instance whose nodes the kernel creates and removes as devices register. A user's `chmod`, `chown`, `mknod`, `mkdir` and `unlink` there behave as on Linux and decide the open. `/dev/stdin`, `stdout`, `stderr`, `fd` and `core` are symlinks; `pts`, `shm` and `mqueue` stay VFS-served. A device is found **by number** in one table ([`cdev.rs`](../../servers/vfs/src/cdev.rs)), so a `mknod` copy on any file system opens the same driver, with the device cgroup checked by number. A declared device whose module is not loaded yet loads it at the first open. The design is in [devtmpfs](../design/devtmpfs.md).

| Node | Number | Notes |
|---|---|---|
| `/dev/null`, `zero`, `full`, `random`, `urandom` | 1:3, 1:5, 1:7, 1:8, 1:9 | |
| `/dev/mem` | 1:1 | Linux `STRICT_DEVMEM`: needs `CAP_SYS_RAWIO`, refuses all RAM, maps device ranges uncached. No `/dev/kmem`. Test `devmemtest` |
| `/dev/tty` | 5:0 | the caller's controlling terminal; `ENXIO` without one. With a pty as controlling terminal, `stat` shows the pty's number |
| `/dev/console` | 5:1 | root 0600 |
| `/dev/ptmx`, `/dev/pts/N` | 5:2, 136+N/256:N%256 | [tty-and-vt.md](tty-and-vt.md) |
| `/dev/tty0..6` | 4:N | root:tty 0620 |
| `/dev/fb0` | 29:0 | |
| `/dev/fuse` | 10:229 | |
| `/dev/dri/*`, `/dev/input/*`, PipeWire, media | | proxies to their servers, with a cookie per open |
| block nodes | | [block-devices.md](block-devices.md) |

A dup of a console descriptor, `/dev/console`, and `/dev/tty` in the console's session are one fixed console object with one inode. `/dev/stdin|stdout|stderr` reopen whatever fd 0, 1 or 2 holds. `fstat` of a device descriptor reports the node that was opened (mode, owner, times), also for a `mknod` copy.

## /proc

`/proc` is generated when it is opened; nothing is stored. The [`procfs`](../../servers/procfs) mount on fscore's [synthetic tree](fscore.md#synthetic-trees-fscoresynth) answers the paths that `vfs_server::proc_claim` names: the root listing, `self` and `thread-self`, the per-process files, all of `/proc/sys`, `/proc/net`, `/proc/sysvipc`, and system files such as `meminfo`, `stat`, `cpuinfo`, `mounts`, `partitions` and `diskstats`. The VFS generates the rest. Nodes have stable inode numbers, and files that need it are gated at open.

| Knob | Default | Moves to the synthetic tree |
|---|---|---|
| `procfs.fd=1`, `procfs.fdinfo=1`, `procfs.ns=1` | off | the listings `/proc/<pid>/fd`, `fdinfo`, `ns` |
| `procfs.exe=1`, `procfs.cwd=1`, `procfs.root=1` | off | `lstat` and `readlink` of these links |
| `procfs.cmdline=1` | off | `/proc/<pid>/cmdline` |

What is there:

- **System**: `uptime`, `loadavg`, `meminfo`, `stat`, `cpuinfo`, `version`, `filesystems`, `mounts`, `partitions`, `diskstats`, `interrupts`, `kmsg`, `sys/*`, `net/*` (per network namespace, see [networking](networking.md#procnet)), `bus/input/devices`. LeandrOS's own counters (`lockstat`, `kobjcount`, `f2fsstat`, `pcache`, `leandros_*`) are described in [debugging](../development/debugging.md#procfs-counters).
- **Per process**: `/proc` lists thread-group ids; `/proc/<pid>/` has `stat`, `status`, `statm`, `cmdline`, `environ`, `comm`, `maps`, `smaps`, `smaps_rollup`, `exe`, `cwd`, `root`, `fd/`, `fdinfo/`, `ns/`, `mountinfo`, `mounts`, `wchan`, `syscall` and `task/<tid>/` with the same files per thread. A process directory belongs to one pid namespace; a listing never shows a task whose pid cannot be translated.
- **Permissions**: `environ`, `maps` and `smaps` need the ptrace-read right, as on Linux, and a handle opened before an `execve` of the target reads empty. `/proc/sys` writes check privilege at open.
- **`/proc/self` and `/proc/thread-self`** are symlinks.
- **`cmdline` and `environ`** are read from the target's stack, so a program that retitles itself shows the new title; `prctl(PR_SET_MM_ARG_*/ENV_*)` moves what they read.
- **`stat`** follows Linux field by field: `tty_nr` and `tpgid` from the controlling terminal, `ppid` the parent process, `starttime` the task's creation time, `utime`/`stime` split, fault counts, and children's times.
- **`comm`** reads and writes the thread name (15 bytes), the same name as `prctl(PR_SET_NAME)`.
- **Magic links.** `open("/proc/<pid>/fd/N")` reopens the target's file by inode, not by name, with the flags of the descriptor's mount; pipes and FIFOs are asked for the access mode. `stat`, `chmod`, `truncate`, `linkat`, `execve` and the xattr calls through such a link act on the descriptor's file. `/proc/<pid>/root/...` and `cwd/...` resolve through that process's root and cwd. `exe` resolves for any pid, also for a program in a memfd.
- **`/proc/cmdline` is redacted**: the value of a key whose last component is, or ends in, `psk`, `password`, `token`, `key` and the like reads as `<redacted len=N>` ([`cmdline_redact.rs`](../../servers/vfs/src/cmdline_redact.rs)). The console echo of the command line is redacted the same way.
- A zombie reads state `Z`; readers hold another process's address space only weakly, so a reader never keeps a dead process's memory alive.

## Synthetic /sys

`/sys` is one mount of [`servers/sysfs`](../../servers/sysfs) on the synthetic tree. [`tree.rs`](../../servers/sysfs/src/tree.rs) declares the Linux-shaped static tree (`/sys/devices`, `/sys/bus`, `/sys/class`, `/sys/dev`, `/sys/block`, with real symlinks) and providers fill in what is live. A registry that changes posts an event ([`sysfs_ev.rs`](../../servers/vfs/src/sysfs_ev.rs)) and its part of the tree is rebuilt before the next request; nothing is stored, so a reader cannot see a stale value. Every directory has a real path: `readlink` of a descriptor, `openat` and bind mounts onto it work.

| Tree | Source |
|---|---|
| `/sys/class/block`, `/sys/dev/block` | the block registry ([block-devices.md](block-devices.md)) |
| `/sys/class/power_supply`, `backlight`, `leds`, `rtc`, `/sys/power` | a table the kernel registers ([`sysclass.rs`](../../servers/vfs/src/sysclass.rs)). `brightness` files are writable by root and group `video` |
| `/sys/class/drm/card0-<TYPE>-<n>` | the DRM connector state ([`sysdrm.rs`](../../servers/vfs/src/sysdrm.rs)): `status`, `enabled`, `modes`, `dpms`, `edid` |
| `/sys/class/input`, `/sys/dev/char/13:<minor>` | the evdev registry ([`sysinput.rs`](../../servers/vfs/src/sysinput.rs)); appears and vanishes with the device |
| `/sys/class/net` | [networking](networking.md#sysclassnet) |
| `/sys/class/thermal`, `hwmon`, `powercap`, `/sys/devices/system/cpu`, DMI, ACPI tables | providers in the kernel and VFS |
| `/sys/module/<name>/parameters` | settings that can be changed at run time |
| `/sys/fs/f2fs`, `/sys/fs/cgroup`, `/sys/kernel`, `/sys/bus/usb/devices` | their subsystems |

## Limits

- `/proc/self/fd/N` of a console descriptor reads `/dev/stdout`, not the tty path.
- A relative symlink inside a built-in tmpfs root does not reach a mount below that root.
- A mapping of a built-in `/tmp` file whose descriptor is closed is not seen by the read-only check of a remount.
- procfs does not add the times of children reaped by an auto-reaping parent, as on Linux.

## Code and tests

- [`servers/vfs/src/lib.rs`](../../servers/vfs/src/lib.rs) (tables, routing, `/proc` generators, devices) and the files named above; [`kernel/src/syscall.rs`](../../kernel/src/syscall.rs) (resolver, syscall translation).
- Guest tests: `vfstest` (paths, dirfds, chroot, tmpfs, timestamps, `fallocate`, FIFOs; suite `vfs`), `mnttest` and `mountopt` (suites `mnt`, `mnttree`, `mountopt`), `inotifytest`, `cdevtest` (suite `cdev`), `exectest`, `scmtest`, `permtest`, `memtest`, `pstest` (suite `procps`), `proctest` (suite `proc`), `fdmaxtest`, `memfd`, `memfdmemfs`, `shares`, `systree`.
- Host tests: `servers/vfs-tests`.

## See also

- [README.md](README.md): the server layer and resource lifecycle.
- [filesystems.md](filesystems.md), [fscore.md](fscore.md), [block-devices.md](block-devices.md).
- [security.md](security.md#filesystem-permission-enforcement): permission checks.
- [../kernel/syscalls.md](../kernel/syscalls.md), [../kernel/namespaces.md](../kernel/namespaces.md), [../kernel/memory.md](../kernel/memory.md).
