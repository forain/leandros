# fscore design: `Serve`, the request handler of a mount

`fscore::serve::Serve` ([`servers/fscore/src/serve.rs`](../../servers/fscore/src/serve.rs)) answers every request of one mount: it walks the path, checks permissions, keeps the name and attribute caches and then calls the file system through four traits (`SuperOps`, `InodeOps`, `FileOps`, `AddressSpaceOps`). It is built and every mounted file system uses it. This page records why it is shaped as it is and what FUSE and f2fs needed from it; the current picture of the whole layer is [fscore](../servers/fscore.md).

Related records: [page cache, mappings and O_DIRECT](fscore-filemap.md), [mount API and type registry](fscore-mount.md), [memfs](fscore-memfs.md), [synthetic trees and sysfs](fscore-synth.md), [/proc](fscore-procfs.md).

## Why one handler

Before `Serve`, each file system had a path walker, permission checks and caches of its own, and each had its own error order and its own faults. With `Serve` a file system works on inode numbers only. What it gains without code of its own: the walk, ACL-aware permission checks, sticky and protected-link rules, a name cache with negative entries, cached attributes, file handles, `O_TMPFILE`, FIFOs and device nodes, and the rename rules. A cached `stat` on FUSE went from 16.9 to 2.4 microseconds when its own walker was replaced.

## Rules of the walk

- **Error order.** Per component: `ENOTDIR`, search permission, `ENAMETOOLONG`, lookup, symlink. Search permission of a directory is checked before the existence of the next name is revealed, so `EACCES` comes before `ENOENT`.
- **Symlinks.** A relative link is followed inside the volume (40 hops). A volume cannot resolve other mounts, so an absolute target or a `..` above the volume root parks the walk (`sched::link_redirect_set`) and answers `LINK_REDIRECT_ERR`; the VFS dispatches again, at most 8 times per call. Under strict link checking (a task in a mount namespace) the first symlink is answered `VFS_ELINKRACE` and the namespace walker resolves it.
- **Jail.** `Host::jail_root()` is the caller's chroot. A jail inside the volume floors `..` at the jail depth and re-anchors absolute link targets at the jail root without a redirect; a jail above the volume prefixes redirected absolute targets with the jail root.
- **ACLs.** An ACL that exists but cannot be read or decoded fails the lookup with `EIO`. It never falls back to the mode bits, which would grant what the ACL denies.
- **No permission checks** (`FsFeatures::NOPERM`: FUSE without `default_permissions`, NFS): the server decides, and `Serve` skips the mode-bit checks (`Serve::mayf`) but still applies the sticky rule and `protected_hardlinks`.

## Caches

- **dcache.** 1024 buckets of 8 ways, positive and negative entries, a time-to-live per entry (`TTL_FOREVER` for local file systems, one second for negative entries of `FsFeatures::REMOTE`). The icache keeps attributes, the generation, the access ACL in the Linux wire form and a (parent, name) hint used to rebuild a path for a handle.
- **Cached data are facts about the volume.** The epoch of the cache is the mount's own `ns_gen`, so changes of the mount table or of a mount namespace do not touch it.
- **Invalidate targeted.** A file system calls `inval_entry(parent, name)` and `inval_inode(ino)` for what a change touched. A global `bump_ns_gen` per write would empty the cache of a busy volume and is not allowed in an adopter. An insert that races an invalidation is dropped (`inval_seq`), so a lookup that a change overtakes leaves nothing stale behind.
- **Handles.** `name_to_handle_at` gives (inode number, generation). `open_by_handle_at` is `Serve::ino_path`: `iget` with a generation check, the hint chain verified by a walk, else a bounded scan of the tree; `ESTALE` otherwise.

## Changes go through the traits

A file system that sets `SuperOps::trait_mutations` gets write, fsync, truncate, fallocate, mkdir, mknod, symlink, link, unlink, rmdir, rename, chmod, chown, utimens, the xattr calls and `open(O_CREAT)` routed to its traits by `serve/mutate.rs`. The checks live there once, for every file system:

- `X_OK` on a file without an execute bit is `EACCES` for every caller. chown, chmod and utimens ask for `CAP_CHOWN` and `CAP_FOWNER` over the inode. chmod clears the set-group-ID bit as Linux does (`chmod_filter_mode_c`).
- One `Serve::kill_priv` drops the set-ID bits and `security.capability` before write, truncate, `O_TRUNC` and fallocate (`kill_priv_at` for the direct data path).
- rename checks its flags, ancestor loops (`EINVAL`, `ENOTEMPTY`), the types on both sides, the same-inode case, the sticky bit on both sides and write permission on a directory that moves to another parent. Only `ENOENT` means "no target".
- `InodeOps::create_open` sends the caller's open flags with the create and returns the handle, so a create and its open are one call. `O_CREAT` through a dangling symlink creates the link's target. `O_TRUNC` opens first and truncates then.
- The create mode is the packed value of `xattr::pack_create_mode` (mode and umask). ACL xattrs are validated and mapped to kernel ids. Open descriptors follow renames and read "(deleted)" after an unlink.
- mkdir, mknod, rmdir or rename of the volume's own root is `EEXIST` when it creates and `EBUSY` otherwise. `open(O_PATH)` opens an inode of any kind without a permission check. bubblewrap and crun rely on both.

### A change is made to the inode that was checked

chmod, chown, utimens, setxattr, removexattr and the set-ID kill of a write look at owner, group and mode of the inode, check the caller's rights with them, and send the change together with what they looked at (`SetAttr::if_same`, `InodeOps::xattr_change`). The file system compares (`SetAttr::same`) in the hold that makes the change and answers `EAGAIN` when it differs; `Serve` looks and checks again, up to 1000 times and not after a fatal signal. Without this, a chown between the check and the change would let the old owner finish a chmod.

A change by path that the kernel itself sends for a caller it checked (an overlay whose upper layer is a VFS path) carries the comparison in the message (`serve::put_seen`).

An access ACL set by somebody outside the file's group takes the set-group-ID bit. `Serve` decides that before the call and the file system drops the bit in the hold that sets the ACL (`sa::ACL_SGID`, `SetAttr::acl_drops`). A file system that does not know the flag still gets a second, compared `setattr`.

Where the comparison is not in the same hold as the change:

- FUSE: the daemon gets the plain change. An overlay whose upper layer is a FUSE mount is the same.
- A module built before the `xattr_change` slot: the kernel compares just before the call; loading it is logged.
- Only owner, group and mode are compared, not the entries of the access ACL: who loses write access through an ACL entry alone may still finish a `user.*` attribute change that was under way.

## FUSE on `Serve`

`servers/fuse` serves a mount through `Serve` over `FuseFs` (`servers/fuse/src/fs.rs`), a FUSE connection that implements the traits. It is the only path.

### Requests

- **Transport** (`transport.rs`): `push`, `wait`, `post` (no reply), `init`, `dead`. `/dev/fuse` is `DevTransport`; the trait exists so that a virtqueue transport (virtiofs) can be a second implementation.
- **A node is not forgotten while a request names it.** The nodes of a request (`FuseFs::call`, `call2`) get no FORGET before the answer is there, whatever `drop_caches`, `evict` or the table limit want meanwhile. OPEN's node stays held until its handle is in the table, RELEASE's from before the handle leaves it.
- **Signals.** A signal does not end the wait, as on Linux: the daemon gets an INTERRUPT once it has read the request (not for page-cache READs and page faults), and its answer counts. Only a signal that ends the process ends the wait. A request that was not read is taken back; for one that was, the transport keeps the nodes and returns them at the late answer or at the end of the connection, and what a late answer handed out goes back to the daemon (`FuseFs::undo`: RELEASE for a handle, FORGET for a lookup). The thread holds a `MustFinish` meanwhile, so the end of the process or an `execve` in another thread does not reap it where it waits.
- **Limits.** After 2048 abandoned requests of one user, that user's new requests wait before they are sent, except written pages, FLUSH and RELEASE. Request ids are even; the INTERRUPT of a request has its id plus one, and the daemon may answer it (`ENOSYS`: send no more; `EAGAIN`: send again).
- **Writes to `/dev/fuse`** are one whole message each, else `EINVAL` (a reply at most 1 MiB of data, a notification 4 MiB). An answer nobody waits for is `ENOENT`. `writev` is gathered into one message.
- **INIT** offers protocol 7.40 with `ASYNC_READ`, `ATOMIC_O_TRUNC`, `EXPORT_SUPPORT`, `BIG_WRITES`, `DONT_MASK`, `AUTO_INVAL_DATA`, `DO_READDIRPLUS`, `READDIRPLUS_AUTO`, `PARALLEL_DIROPS`, `ABORT_ERROR`, `MAX_PAGES`, `SETXATTR_EXT`, `WRITEBACK_CACHE`, `INIT_EXT` and, in the second flag word, `DIRECT_IO_ALLOW_MMAP`. Only the intersection with the reply is used. A failed INIT ends the connection.

### Names and nodes

- **Node table.** The node id is the inode number. Every entry reply is counted (`nlookup`), also one whose attributes are invalid and entries the caller's buffer could not take. FORGET is sent with the exact count (BATCH_FORGET for several nodes) by `drop_caches`, by unmount, by `evict`, and for the least recently answered half when the table passes 262144 nodes. Nodes with an open handle are kept. While an overlay stands on the mount (`Serve::stacked`) `drop_caches` forgets none and the limit is twice as high.
- **Time-to-live.** `entry_valid` and `attr_valid` of a reply become the entry's times in the dcache and icache. A LOOKUP reply with node id 0 is a negative entry with the reply's time; an `ENOENT` error is not cached, as on Linux. READDIRPLUS seeds both caches (`Serve::seed`), so `ls -l` needs no LOOKUPs.
- **A hostile daemon.** A type change of a known node is `EIO` and bumps the epoch; a generation change drops the caches for that node. `EIO` also for: a symlink target that is empty, over `PATH_MAX` or holds a NUL; a directory entry name that is empty, holds `/` or NUL or is over 1024 bytes; a truncated record; a READ or xattr reply longer than asked; a WRITE reply larger than the request; attributes without a valid file type; an error outside -1 to -511. Notifications are accepted only for node ids the table knows. The cached size comes from the attributes the daemon itself reported, so it cannot make the cache hand out bytes beyond them.
- **Access.** Without `allow_other` only a caller whose real, effective and saved uid and gid are all the mounter's may use the mount, root included (`serve::owner_ok`). Read, write, seek, getdents, fsync, fallocate, poll and close work for whoever holds the descriptor. A mount set up in another user namespace is always `nodev` and `nosuid`.
- **`fuseblk`.** The source is a block device and the mount claims it, `EBUSY` both ways against every other mount of the device. The daemon does the I/O through its own descriptor.

### Data

File data is on the [shared page cache](fscore-filemap.md) (`servers/fuse/src/fs/cache.rs`); a node id of 2^40 or more has no cache key and its file is not cached.

- **Reads.** A handle without `FOPEN_DIRECT_IO` reads through the cache with readahead; fills are READs of up to `max_write`. A `DIRECT_IO` handle goes straight to the daemon, and a direct write drops the cached range.
- **Open flags.** An open without `FOPEN_KEEP_CACHE` writes the dirty pages and drops the file's cache. With `AUTO_INVAL_DATA`, an attribute refresh that shows a changed size or mtime drops the clean pages.
- **Writes.** Without `WRITEBACK_CACHE` a write goes out at once and the cached pages are patched. With it, pages are dirtied, size and times become the kernel's, and the pages leave as WRITE with `FUSE_WRITE_CACHE`, with the credentials and handle of a writable open of the inode (`writer_of`).
- **Who waits for write-back.** A write-back WRITE waits for its answer without a limit; only an error answer or the end of the connection fails it, and the error is recorded for `fsync` and `close` to report once per open file. fsync, close and a plain umount wait. The end of the process ends that wait after at most a second without an answer; the WRITE then stays in the list of late writes (`Pc::late`) until it is answered, and reads and writes of its range wait for it. The kernel thread `fuse-flush`, `sync(2)`, `msync(MS_ASYNC)`, `drop_caches` and RELEASE do not wait. Memory reclaim never writes FUSE pages, since it could wait for a daemon that waits for memory.
- **Dirty limit.** A mount may have 1 % of the dirty limit, at least 4 MiB, in dirty pages (`filemap::remote_dirty_max`); above that `write(2)` and the first store to a mapped page send pages and wait.
- **Unmount.** `umount -f` ends the connection and loses what was not written, but a mount in use stays (`EBUSY`). `umount -l` takes the mount out of the tree; when the last open file and mapping are gone a thread writes the rest, waits for the daemon or its end, and ends the connection.
- **Notifications.** `INVAL_INODE` drops pages only when none are dirty: a notification runs inside the daemon's own `write(2)` and must never wait for the daemon. `STORE` creates whole cached pages (at most 256 per message) and patches cached partial pages. `RETRIEVE` answers with the cached bytes up to the first page that is not cached.
- **`O_APPEND`.** "Read the end, write there" is serialised per inode by a gate that sleeps (`FileOps::write_append`, `Serve::append_write`); two appenders used to take the same end of file.
- **Other calls.** `FUSE_LSEEK` for `SEEK_DATA` and `SEEK_HOLE` (the reply must lie between the offset and the size); `FUSE_FALLOCATE` for modes made of `KEEP_SIZE`, `PUNCH_HOLE` and `ZERO_RANGE`, others `EOPNOTSUPP`; `FUSE_POLL` with `NOTIFY_POLL`; restricted ioctls only (`FUSE_IOCTL_RETRY` is `EIO`); `FUSE_ACCESS` when the daemon decides access. `ENOSYS` to any of these and to RENAME2 is remembered.
- **Mappings and exec**: see [FUSE mappings](fscore-filemap.md#fuse-mappings). Exec needs an execute bit and obeys `noexec`.

Tests: `/bin/fusetest` (suite `fuse`; `fusemod` for the module), host tests in `servers/fuse/src/tests.rs`, and programs that use libfuse in the suites `libfuse` (fuse-overlayfs) and `sshfs`.

## f2fs on `Serve`

`servers/f2fs/src/fsimpl.rs` (`F2fsFs`) implements the traits over inode numbers. The old path walker of f2fs is deleted; `fscore.fs=` tokens and the mount option `fscore=0|1` are ignored with a log line.

- **What `Serve` does:** permission checks including sticky, protected links, chmod and chown rules; FIFOs and device nodes; the jail floor and absolute symlinks.
- **What stays in f2fs:** the `chattr +i/+a` gates, `EOVERFLOW` for an fsuid without a mapping, open-but-unlinked inodes (link count 0 and the orphan list, reclaimed by the last release), rename with `NOREPLACE` or `EXCHANGE` only.
- **Open files.** The handle (`Fh`) of an open file is the mount-local open-file slot of f2fs, so the read, write, `O_DIRECT`, fsync and close code is the code f2fs had, keyed by slot. The descriptor ids the kernel sees are `Serve`'s; the entry points by port translate them (`fsimpl::xl`).
- **Data.** Every read (`read(2)`, a mapping fault, exec, firmware loading) is `filemap::read_ex` on the shared cache with `F2fsAs` as `AddressSpaceOps`. `write(2)` keeps f2fs's own `write_at`, which already is the write-through sequence (write to the file system, then patch the cached pages). Write-back uses a `Back` view of the same cache, because the only dirty pages f2fs has are those dirtied through a mapping.
- **Write errors.** `open` samples the inode's error sequence; `fsync` writes the file's dirty pages, commits, and reports an error once per open file; `close` reports an unseen one; `msync(MS_SYNC)` returns only errors recorded during the call.
- **Ioctls** go through `FileOps::ioctl` (`FS_IOC_GETFLAGS`, `SETFLAGS`, `FIEMAP`).
- **Direct kernel calls that remain by design:** mount, unmount, remount, shutdown, the statistics getters.

## Code and tests

- `servers/fscore/src/serve.rs`, `serve/mutate.rs`, `serve/sync.rs`; traits in `traits.rs`.
- Host tests: `servers/fscore/tests/` (`serve_walk`, `name_race`, `attr_race`, `open_rights`, `perm_all`, `pin`, `getdents`, `conformance` and others); run `cargo test --target x86_64-unknown-linux-gnu` in `servers/fscore`.
- In the system: `userland/walktest` (error order, symlinks, ACL gates, handles) on the fixture image of `tests/xfs/walkimg.sh` and on the f2fs root, driven by `xfsrotest.py` (suite `xfsro`); `f2fstest fsx DIR [OPS [SEED]]` (random write, read, truncate, mapping, fsync and reopen against a shadow copy).
