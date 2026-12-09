# VFS

## Specials (FIFO, UNIX socket, character and block device nodes)

Specials are served by the VFS for every filesystem; a filesystem only stores the inode. A mount server answers
the open of a special inode with a negative reply (`fscore::proto`: `DEVNODE_BASE`, `FIFO_BASE`), decoded as
`Opened::Special`; tmpfs entries take the same path inside the VFS.

Identity. Every special object is keyed by `ObjKey { sb, ino, gen }` (`sb` = mount port, `TMPFS_SB` for tmpfs;
`gen` = inode generation, tmpfs inode numbers are never recycled). Never by a bare inode number: when a FIFO is
deleted while open and its number is reused by another user's FIFO, the two are different objects and share no
ring or data (vfstest `fifo_*_reuse`).

FIFO (`servers/vfs`: `fifo_open`, one pipe ring per live object, shared by all opens). As Linux:

- `O_RDONLY` blocks until a writer exists; `O_RDONLY|O_NONBLOCK` returns at once.
- `O_WRONLY` blocks until a reader exists; `O_WRONLY|O_NONBLOCK` with no reader is `ENXIO`.
- `O_RDWR` never blocks and holds both ends (the fd is the read end; the ring holds a writer reference for it).
- A blocking open registers its end first (so the opposite non-blocking open succeeds), then
  `vfs_open_resolved` (kernel) waits on `fifo_wait_take`/`fifo_wait_ready` (per-end open counters, Linux
  `r_counter`/`w_counter`) before the fd is returned; a signal aborts it with `EINTR` and closes the fd.
- No `POLLHUP`/EOF before the first writer was seen; `POLLHUP` after the last writer leaves; `EPIPE`/SIGPIPE
  after the last reader leaves. Opening honours the inode's permission bits (the filesystem or tmpfs gate).
- Deviation: `read()` on a non-blocking read end before any writer returns `EAGAIN` (Linux: 0); poll agrees
  with Linux (no `POLLHUP`).

UNIX sockets: `bind()` on any filesystem is `create(Sock)` through the owning server plus an in-memory
listener table (`MOUNTED_SOCKS` for mounted filesystems, the tmpfs entry for tmpfs). `unlink` of a node drops
its binding; connect re-checks the inode so a replaced node is `ECONNREFUSED`. A read-only filesystem (xfs)
answers `EROFS` to every create, specials included.

Device nodes: opened through the driver that owns the `dev_t`; `nodev` mounts (any filesystem, including
tmpfs) refuse the open with `EACCES`, creation is unaffected. The whiteout (`mknod c 0 0`) is creatable by any
user (Linux `may_mknod`); other device nodes need CAP_MKNOD (`EPERM`). Opening a whiteout is `ENXIO`.
