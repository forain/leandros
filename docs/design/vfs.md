# VFS

> **Record.** Current for special files; the VFS as a whole is described in [VFS](../servers/vfs.md).

## Specials (FIFO, UNIX socket, character and block device nodes)

Specials are served by the VFS; a filesystem only stores the inode. Device nodes are emitted by f2fs and tmpfs, named
FIFOs by f2fs and tmpfs only (xfs is read-only and cannot create them; FUSE FIFOs are not served, tracked on the project board). A
mount server answers the open of a special inode with a negative reply (`fscore::proto`: `DEVNODE_BASE`, `FIFO_BASE`),
decoded as `Opened::Special`; tmpfs entries take the same path inside the VFS.

Identity. Every special object is keyed by `ObjKey { sb, ino, gen }` (`sb` = mount port, `TMPFS_SB` for tmpfs;
`gen` = inode generation, f2fs generations are 24 bits so the FIFO reply carries them whole; tmpfs keys a FIFO by a
64-bit per-object serial that never wraps, unlike `st_ino`). Never by a bare inode number: when a FIFO is
deleted while open and its number is reused by another user's FIFO, the two are different objects and share no
ring or data (vfstest `fifo_*_reuse`).

FIFO (`servers/vfs`: `fifo_open`, one pipe ring per live object, shared by all opens). As Linux:

- `O_RDONLY` blocks until a writer exists; `O_RDONLY|O_NONBLOCK` returns at once.
- `O_WRONLY` blocks until a reader exists; `O_WRONLY|O_NONBLOCK` with no reader is `ENXIO`.
- `O_RDWR` never blocks and holds both ends: the descriptor is the read end, carries a per-descriptor `rdwr` right (a
  plain `O_RDONLY` descriptor of the same ring cannot write: EBADF) and owns a writer reference released when it
  closes. It polls `POLLOUT`.
- An open through `/proc/<pid>/fd/N` asks the inode for the access that is wanted, whichever end the descriptor has: a FIFO
  by its mode and ACL of now, a pipe by its own owner and mode (its creator, 0600).
- `fchmod` and `fchown`, and `chmod` and `chown` of `/proc/self/fd/N` or `/dev/stdout`, change that inode: a FIFO's by its
  identity, not by the name it was opened with, and a pipe's own owner and mode.
- `O_PATH` is a path handle: it never registers an end and never blocks (f2fs does not answer `FIFO_BASE` for it).
- inotify and fanotify report the open when it is complete (`inotify_fifo_opened`), not while it waits; an open that a
  signal ends is no event (inotifytest `t_fifo_open_*`).
- `chdir`/`truncate` of a FIFO are `ENOTDIR`/`EINVAL` (stat first, never open).
- A blocking open registers its end first (so the opposite non-blocking open succeeds) and returns the wait token
  in the open reply (`data[8..32]`, `fifo_wait_decode`); `vfs_open_resolved` (kernel) parks on the ring's poll key
  until the per-end open counters move (Linux `r_counter`/`w_counter`) before returning. A signal aborts it with
  `ERESTARTSYS` (SA_RESTART restarts it) and closes the fd it installed.
- `read()` with no writer is EOF (0) even before the first writer, as Linux. `POLLHUP` is per open description
  (`wsnap`, Linux `f_version`): a non-blocking reader that found no writer sees none until one has come since *its*
  open. `EPIPE`/SIGPIPE after the last reader leaves. Opening honours the inode's permission bits.

UNIX sockets: `bind()` on any filesystem is `create(Sock)` through the owning server plus an in-memory
listener table (`MOUNTED_SOCKS` for mounted filesystems, keyed by (mount port, inode) and found by the inode the path resolves
to, so a rename or hard link still connects; the tmpfs entry for tmpfs). `unlink` (and a rename that replaces the
node) of the node's last name drops its binding. A read-only filesystem (xfs)
answers `EROFS` to every create, specials included.

Device nodes: opened through the driver that owns the `dev_t`; `nodev` mounts (any filesystem, including
tmpfs) refuse the open with `EACCES`, creation is unaffected. The whiteout (`mknod c 0 0`) is creatable by any
user (Linux `may_mknod`); other device nodes need CAP_MKNOD (`EPERM`). Opening a whiteout is `ENXIO`.
