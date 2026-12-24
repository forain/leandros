# fscore::serve (lane fswalk, 2026-12-09)

> **Record.** Built, used by every mounted filesystem. Current description: [fscore](../servers/fscore.md).

`servers/fscore/src/serve.rs` is the generic request handler of a mount. A filesystem implements the
`fscore` traits (`SuperOps`, `InodeOps`, `FileOps`, `AddressSpaceOps`) and is wrapped in a `Serve`;
the port handler of the mount calls `Serve::handle(&vfs_server::FSCORE_HOST, msg, caller)`.
XFS (`servers/xfs/src/fsimpl.rs`) was the first user; FUSE, f2fs, memfs (tmpfs), overlay, sysfs and the migrated
/proc families answer through the same `Serve` now, all by default (the handbook page `servers/fscore.md` has the
current picture; `Fs::legacy` is the per-message fallthrough).

* Walk: per component ENOTDIR, MAY_EXEC (ACL aware), ENAMETOOLONG, lookup, symlink; relative symlinks are
  followed in the volume (40 hops), an absolute target or a `..` above the volume root parks
  (walked, continuation) with `sched::link_redirect_set` and answers `LINK_REDIRECT_ERR`; the VFS
  re-dispatches (it allows 8 such redirects per call). Under `mntiso-strict` the first symlink is
  answered `VFS_ELINKRACE` like f2fs. Search permission of every directory is checked before the
  existence of the next component (EACCES before ENOENT).
* dcache: 1024 buckets x 8 ways, positive and negative entries, `Entry` TTLs (`TTL_FOREVER` for local
  filesystems, 1 s negative TTL for `FsFeatures::REMOTE`), epoch = per-mount `ns_gen`. Cached data are
  volume facts, so mount-table / mount-namespace changes do not touch the cache. A legacy mutating
  message bumps `ns_gen` before and after the call (so a lookup racing the mutation cannot keep a stale
  entry). `inval_entry` / `inval_inode` are the remote-invalidation hooks; an insert (dentry or inode)
  racing an invalidation is dropped (`inval_seq`). **Adopters must invalidate targeted**
  (`inval_entry(parent, name)` / `inval_inode(ino)` for what the mutation touched), never a
  per-write global `bump_ns_gen`; the global bump exists only for unmigrated legacy messages.
* Jail: `Host::jail_root()` is the caller's chroot (host path). A jail inside the volume floors `..` at
  the jail depth and re-anchors absolute symlink targets at the jail root with no redirect; a jail
  above the volume prefixes redirected absolute targets with the jail root. Redirects happen only
  when not jailed in the volume.
* ACL: an ACL that exists but cannot be read or decoded fails the lookup with EIO (never falls back to
  mode bits). SGI entry limit is per superblock: 25 on v4, 5461 on v5/CRC.
* icache: attributes, generation, access ACL (Linux wire form, converted by the fs codec, XFS =
  `fscore::acl` SGI codec) and a (parent, name) hint used to rebuild a path for a handle.
* Handles: `name_to_handle_at` = (ino, di_gen); `open_by_handle_at` = `Serve::ino_path` (iget with
  generation check, hint chain verified by a walk, else a bounded tree scan); ESTALE otherwise.
* Knobs: kernel command line `fscore.fs=<list>` (xfs on unless the list has `none` or `-xfs`; other names such as `f2fs` never turn xfs off), mount option `fscore=0|1` per mount.
* Tests: `userland/walktest` (error-order matrix, symlinks, ACL gates, handles, stat/open timing),
  fixture image `tests/xfs/walkimg.sh` (xw), driven by `.claude/skills/run-leandros/xfsrotest.py` on xfs
  and on the f2fs root.

## FUSE on fscore::serve (lane fuse1, 2026-12-09)

`servers/fuse` serves mounts through `Serve` over `FuseFs` (`servers/fuse/src/fs.rs`), a FUSE connection
implementing the fscore traits. It is the only path: the old path walker was deleted in December 2026, `fscore.fs=` and the mount
option `fscore=0|1` are ignored for FUSE.

* **FuseTransport** (`transport.rs`): `push(op, nodeid, cr, parts, held, how) -> unique`, `wait(unique, how)`, `post` (no
  reply), `init()`, `dead()`. The nodes a request names (`FuseFs::call`, `call2` for two) are not FORGOTten before the
  answer is there, whatever `drop_caches`, `evict` or the table limit want meanwhile. OPEN's node stays held until its handle
  is in the table, RELEASE's from before its handle leaves it. That also holds when the caller
  is killed. A signal does not end the wait, as on Linux: the daemon gets an INTERRUPT once it has read the request
  (not for READs of the page cache and what a page fault asks), and its answer counts. Only a signal that ends the process
  (`kenv::fatal`: SIGKILL, or a default action like that of Ctrl-C) ends the wait: a request that was not read is taken
  back, for one that was the transport keeps the nodes and returns
  them with `FuseFs::answered` at the late answer or the end of the connection. What the daemon handed out with a late
  answer goes back to it (`FuseFs::undo`): RELEASE for an open handle, FORGET for a lookup. A reader that waits for a page
  somebody else's READ will bring stops waiting too when its process ends. After 2048 such requests of one user the
  user's new requests wait before they are sent, except written pages, FLUSH and RELEASE. Other users do not notice. Request ids are even; the
  INTERRUPT of a request has its id plus one, and the daemon may answer it (ENOSYS: send no more; EAGAIN: send it again).
  From before `push` until all this is settled the thread has a `kenv::MustFinish`: when another thread ends the process or
  runs execve it is not reaped where it waits, it leaves by itself (`fatal`). A request the daemon cannot take over because its
  read(2) buffer faults ends with EIO; a failed INIT ends the connection and everything held for its requests.
* **Writes to `/dev/fuse`** are one whole message each, else EINVAL (header length = byte count, a reply at most 1 MiB of
  data, a notification 4 MiB); nothing is kept between writes. An answer nobody waits for is ENOENT; without
  memory for an answer its caller gets ENOMEM. `writev` is gathered into one message. `/dev/fuse` is `DevTransport`; a virtqueue transport (virtiofs) is the next
  implementation. Every request carries the caller's uid/gid/pid (`Cx`; getattr/readdir/readlink/xattr, which have
  no `Cx` in the trait, use the calling task).
* **INIT 7.40**: offered flags `ASYNC_READ ATOMIC_O_TRUNC EXPORT_SUPPORT BIG_WRITES AUTO_INVAL_DATA
  DO_READDIRPLUS READDIRPLUS_AUTO PARALLEL_DIROPS ABORT_ERROR MAX_PAGES SETXATTR_EXT`; only the intersection with
  the reply is used (`InitInfo`). A server error outside -1..-511 is refused (EINVAL).
* **Node table** (`FuseFs::st.nodes`): node id = `Ino`; per node `nlookup`, file type, generation. Every entry
  reply (LOOKUP, CREATE, MKDIR, MKNOD, SYMLINK, LINK, READDIRPLUS entries except `.`/`..`) is counted, also an
  entry whose attributes are invalid (given back at once with FORGET) and entries the caller's buffer could not take.
  FORGET is sent with the exact count (BATCH_FORGET for >1 node on minor >= 16) by `drop_caches` (also what
  umount does before DESTROY), `evict`, and when the table passes 262144 nodes. Nodes with an open handle are
  kept. While an overlay is mounted over the file system (`Serve::stacked`) `drop_caches` forgets none, the table may have
  twice as many, and the roots of the layers stay. The daemon gets no FORGET for what goes past that, so it gives no node id to
  another file; the overlay looks such a file up again by its path (Linux keeps the ones the overlay has dentries of). Every trait call on a node id the server never returned is ESTALE.
* **TTLs**: `entry_valid`/`attr_valid` (sec+nsec, saturated) become `Entry::{entry,attr}_ttl_ns`; `getattr_ttl`
  carries the GETATTR TTL into the icache; a LOOKUP reply with node id 0 is a negative entry with the reply's TTL
  (`InodeOps::lookup2` -> `Lookup::Neg`), an ENOENT error is not cached (TTL 0, like Linux).
* **READDIRPLUS**: used when negotiated; each entry seeds dcache+icache (`Serve::seed`), so `ls -l` needs no LOOKUPs.
* **Hostile server**: type change of a known node (reply or GETATTR) = EIO and a namespace epoch bump; generation
  change = caches dropped, new identity; symlink target empty/over PATH_MAX/with NUL = EIO; dirent name empty,
  with `/` or NUL, over 1024, or a truncated record = EIO; READ/xattr replies longer than asked = EIO; WRITE
  reply larger than the request = EIO; attribute with no valid file type = EIO. Notifications (unique 0) are
  validated: `NOTIFY_INVAL_INODE`/`INVAL_ENTRY`/`DELETE` only for node ids the table knows, names checked, wire
  lengths bounded; they call `Serve::inval_inode`/`inval_entry` (targeted, `inval_seq` guards racing inserts).
  STORE/RETRIEVE/POLL stay for lane fuse2.
* **Access**: without `allow_other` only the mounting uid AND gid may use the mount (root is no exception): the real,
  effective and saved ids must all be the owner's (`serve::owner_ok`, Linux `fuse_permissible_uidgid`). Read, write, seek,
  getdents, fsync, fallocate, poll and close work for whoever holds the descriptor (`proto::open_file_io`);
  without `default_permissions` the daemon decides access (`FsFeatures::NOPERM`: fscore skips mode-bit checks,
  `Serve::mayf`), with it fscore checks mode bits/sticky/ownership before the trait call.
* **Generic additions in fscore** (opt-in, xfs unchanged): `SuperOps::trait_mutations` makes `Serve` route
  WRITE/FSYNC/FTRUNCATE/FALLOCATE/MKDIR/SYMLINK/LINK/UNLINK/RMDIR/RENAME/CHMOD/CHOWN/UTIMENS/SETXATTR/REMOVEXATTR and
  `open(O_CREAT)` to the traits (`serve/mutate.rs`, permission checks, targeted dcache/icache invalidation, open
  descriptors follow renames and read "(deleted)"); `FileOps::read_file/write_file/fallocate_fh` (handle +
  `Cx`), `InodeOps::getattr_ttl/lookup2`, `SuperOps::atomic_trunc`, `Host::get`, `Serve::{file_info,seed,drop_inode}`.
  The create-mode argument is the packed `xattr::pack_create_mode` value (mode | umask << 16).
* **Review fixes (lane fuse1fix, 2026-12-09)** in the generic write path (`serve/mutate.rs`, reused by f2fs/tmpfs):
  X_OK on a non-directory without an x bit is always EACCES, and without `default_permissions` `VFS_ACCESS` asks the
  filesystem (`InodeOps::remote_access` = FUSE_ACCESS, ENOSYS remembered); sticky and `protected_hardlinks` run under
  NOPERM too; chmod clears S_ISGID through `chmod_filter_mode_c`; one `Serve::kill_priv` (`kill_priv_at` for the
  direct data path) drops set-id bits before write, ftruncate, O_TRUNC open, fallocate, and chown drops them
  and `security.capability` itself; `InodeOps::create_open` sends the caller's open flags in one CREATE and returns the handle (no per-ino
  parking; EEXIST without O_EXCL drops the negative dentry and re-opens; the handle is released on EMFILE and on a
  refused entry); rename checks flags, ancestor loops (EINVAL / ENOTEMPTY), dir/non-dir types, same-inode no-op,
  sticky on both sides, MAY_WRITE on a directory moved to another parent, and only ENOENT means "no target";
  `parent_walk` returns the inode chain and the trailing-slash flag; O_CREAT through a dangling symlink creates
  its target; O_TRUNC opens first, then truncates (handle released on error); chown/chmod/utimens use
  CAP_CHOWN/CAP_FOWNER over the inode; ACL xattrs are validated and mapped to kernel ids; `seed` does not cache
  "no ACL" on ACL filesystems; `DevTransport` carries the connection generation (`open_id`); over 262144 nodes the
  least recently answered half is FORGOTten (no full `drop_caches` per lookup; below an overlay, over 524288). Trailing slashes never reach the
  filesystem today (the VFS strips them in `servers/vfs`), so the fscore handling is untested end to end.
* **Open limits**: stat reports the node id as `st_ino`; `ftruncate`/`fstat` do not pass the file handle to the
  daemon. The data path is described in "FUSE data path" below.
* **`fuseblk`** (built-in FUSE only): the source is a block device and the mount claims it, EBUSY both ways against every
  other mount of the device (`fuse_server::dev_mounted`). The daemon does the I/O through its own descriptor.
* **Tests**: `/bin/fusetest` (runtests suite key `fuse`): hello daemon (8 original cases, allow_other off) and a
  counting/hostile daemon (`fuse2_*`: TTL 0 vs long, notify invalidation, negative TTL, READDIRPLUS, credentials per
  request, FORGET sum == lookups at umount via BATCH_FORGET, evil symlink/type/read/dirent/errno/attr/notify).
* **Measured** (`fusetest bench`, x86_64 KVM, noisy shared host, long-TTL file, daemon in a forked process): `stat`
  16.9 us -> 2.4 us per call (legacy path walker -> fscore::serve with cached dentry/attr); open+read+close 58.5 us ->
  53.7 us (bound by the daemon round trips OPEN/READ/FLUSH/RELEASE). libfuse `passthrough_hp` / sshfs were not run:
  no fuse3 APK is installed in the image (not in leandros-apk); the raw-protocol daemons above are the coverage.

## FUSE data path (lane fuse2, 2026-12-09)

`servers/fuse/src/fs/cache.rs` puts FUSE file data on `fscore::filemap` (`KStore` over `mm::pagecache`, key
`fast::key_of(sb, node id)`; a node id >= 2^40 has no key and its file is simply never cached).

* **Reads**: a handle without `FOPEN_DIRECT_IO` reads through `filemap::read` (readahead window up to 256 pages, fills are
  READs of up to `max_write` through the reading handle). The size comes from the TTL-cached attributes (or the
  writeback overlay), so a hostile server cannot make the cache hand out bytes beyond the size it itself reported;
  pages inside the size the daemon returns nothing for read as zeros. `DIRECT_IO` handles go straight to the daemon, and
  a direct write drops the cached range.
* **Open flags**: an open without `FOPEN_KEEP_CACHE` flushes dirty pages and drops the file's cache (Linux
  `fuse_finish_open`); with it the pages survive reopen. An atomic `O_TRUNC` open truncates the cache.
  `INIT` offers `AUTO_INVAL_DATA`: an attribute refresh that shows a changed size/mtime (not our own write-through)
  drops the clean pages; with dirty pages the overlay below wins.
* **Writes**: `WRITE` through the cache. Without `WRITEBACK_CACHE` it is write-through (`filemap` `Through`: the WRITE goes
  out at once, cached pages are patched). With `WRITEBACK_CACHE` negotiated it is `Back`: pages are dirtied, size and
  mtime/ctime become the kernel's (an overlay applied to GETATTR/SETATTR/entry replies), and the pages leave as
  `WRITE` with `FUSE_WRITE_CACHE` using the credentials and handle of a writable open of the inode (`writer_of`).
  Write back happens on FLUSH/release (before the handle goes), `fsync`, `sync_fs`, SETATTR, `SEEK_DATA/HOLE`, direct
  write, fallocate, unmount, and the dirty throttle; then the kernel's mtime/ctime is pushed with SETATTR and the
  overlay dropped. A writeback `WRITE` waits for its answer without a limit; only an error answer or the end of the
  connection fails it. The page is clean then and the error is recorded in the inode's errseq (seen once per handle by
  fsync/flush). Who waits: fsync, close, plain umount. The end of the process ends that wait after at most a second
  without an answer: the WRITE stays in `Pc::late` until it is answered, pages that were not sent stay dirty, and the
  closed handle stays in `Pc::closing` until the daemon has them all. Who does not wait: the kernel thread `fuse-flush`
  (writes what stayed dirty for a 5 s round, at most `MAX_BACKGROUND` batches per connection at a time), sync(2) (so
  also suspend and shutdown; it waits for room to send, at most a second without progress), msync(MS_ASYNC),
  `drop_caches`, RELEASE. Memory reclaim never writes FUSE pages. `umount -f` aborts the connection and loses what was not
  written, but a mount in use stays (EBUSY) as with a plain umount;
  `umount -l` takes the mount out of the tree, open files and mappings go on working, and when the last one is gone a thread
  writes the rest, waits for the daemon or its end, and ends the connection. READs and WRITEs of a range wait
  for a `late` WRITE of it. A mount may have 1 % of the dirty limit, at least 4 MiB, in dirty pages
  (`filemap::remote_dirty_max`): write(2) and the first store to a page of a mapping send pages and wait above that.
  Kill-priv (set-id bits) is done by `Serve::kill_priv` at write time, before the data is cached, so no
  `HANDLE_KILLPRIV` negotiation is needed.
* **Notify**: `INVAL_INODE` with `off < 0` = attributes only, `len 0` = to EOF; pages are dropped only when none are
  dirty (a notify runs inside the daemon's own `write(2)` and must never wait on the daemon). `STORE` creates whole cached
  pages (`begin_fill`/`end_fill`, at most 256 per message, only when the cache has room) and patches partial pages that
  are already cached; `RETRIEVE` answers `NOTIFY_REPLY` (op 41, the server's `notify_unique`) with the cached bytes up to the
  first uncached page, clipped to the file size.
* **O_APPEND**: `FileOps::write_append` (generic default `EOPNOTSUPP` = read size, then `write_file`); FUSE serialises
  "read EOF, write" per inode with a gate that sleeps (`block_on_poll`, no spin lock across daemon calls, interruptible,
  gives up on a dead connection). `Serve::append_write` is used by `VFS_WRITE` and by `fast_pwrite`. This fixes the
  generic race noted by the fuse1 review (two appenders used to take the same EOF).
* **SEEK_DATA / SEEK_HOLE**: `VFS_LSEEK` whence 3/4 -> `FileOps::seek_data_hole(ino, fh, off, whence, size, cx)`;
  FUSE sends `FUSE_LSEEK` (ENOSYS remembered, then the generic whole-file-is-data answer), the reply is checked to lie
  inside `[off, size]`.
* **fallocate**: `FUSE_FALLOCATE` with the handle, for modes made of KEEP_SIZE, PUNCH_HOLE and ZERO_RANGE; the others are
  EOPNOTSUPP without asking the daemon (Linux). After a punch or zero range the whole pages inside go from the cache, dirty
  or not (Linux `truncate_pagecache_range`), so a store through a mapping during the call cannot write the old page back
  into the hole; edge pages stay and only their part of the hole is zeroed.
* **mmap / exec**: file mappings are demand-paged page-cache frames with a per-mapping open handle (lane fusemmap, see
  fscore-filemap.md "FUSE shared mappings"): stores through `MAP_SHARED` are seen by other mappers and read(2) and reach the
  daemon on msync / close / the 5 s flusher / umount. `MAP_SHARED` + `PROT_WRITE` needs an O_RDWR descriptor (EACCES
  otherwise); DIRECT_IO files are ENODEV shared. An executable image is demand-paged through the handle exec opened; exec needs an x
  bit and respects `MS_NOEXEC` (the mount records it: `vfs::set_mount_flags`).
* **POLL, IOCTL, COPY_FILE_RANGE**: `FUSE_POLL` carries the events the caller waits for plus POLLERR and POLLHUP, and asks
  for `NOTIFY_POLL`. An ioctl is restricted (sizes from the command number); `FUSE_IOCTL_RETRY` in its answer is EIO, as on
  Linux, where only CUSE devices have unrestricted ones. ENOSYS to these, FALLOCATE and RENAME2 is remembered.
* **Tests** (`/bin/fusetest` phase 4, key `fuse`): counting daemon, mount A (write-through) and mount B (WRITEBACK_CACHE,
  noexec): `fuse4_mmap_read`, `_exec`, `_exec_without_x_bit`, `_noexec_mount`, `_mmap_shared_write_on_rdonly_fd_eacces`,
  `_readahead_few_reads`, `_cached_reread_no_reads`, keep_cache / no_keep_cache / direct_io, `_write_through_immediate`,
  `_notify_store`, `_notify_retrieve`, `_inval_inode_data_range`, `_lseek_*`, `_fallocate_*`, `_append_race*` (two
  O_APPEND writers, 100 records each, no lost or overwritten record, both mounts) and the writeback-cache cases (size
  and mtime at once, daemon sees nothing until fsync, `FUSE_WRITE_CACHE` + opener credentials, mtime pushed, flush on close).

## f2fs on fscore::serve (lane f2fs1, 2026-12-09)

`servers/f2fs/src/fsimpl.rs` (`F2fsFs`) implements the fscore traits over inode numbers and is wrapped in a `Serve`.
The old path walker (`resolve_path_ex`, `handle_*`, old xattr/utimens functions, `dispatch_locked`/`dispatch_msg`) was
deleted by lane f2fsold1 (2026-12-17): `Serve` is the only path.

* **Gate**: none. `f2fs_dispatch` is `fsimpl::route(..)` or EIO. The kernel command line `fscore.fs=none|-f2fs` and the
  mount option `fscore=0|1` are accepted and ignored with one log line each (`f2fs_server::set_cmdline`,
  `mount_with_opts`); the token is shared with xfs, where it still selects its legacy path.
* **Traits**: `SuperOps` (statfs, iget by (ino, i_generation), `sync_fs`, `trait_mutations() = true`), `InodeOps`
  (lookup, getattr, setattr = chown/chmod/truncate/utimens through the existing inode-level cores, readdir with the
  dentry-slot position as cookie, readlink, create/mkdir/mknod/symlink in one `mk_node`, link, unlink/rmdir, rename
  with NOREPLACE only (other flags EINVAL), xattr get/set/list/remove over the one-node-block arena, POSIX ACLs in the
  Linux wire form so `AclCodec::LinuxXattr`). `Serve` does the permission checks (including sticky, protected_hardlinks,
  chmod/chown rules); what stays in the filesystem is f2fs-specific: chattr +i/+a gates, EOVERFLOW for an unmapped
  fsuid, open-but-unlinked inodes (link count 0 + `orphans`, reclaimed by the last `release`), sgid_create, kill_setid.
* **FileOps bridge**: the `Fh` of an open file is the mount-local open-file slot of `MountState`, so the page-cache read,
  `write_at`/`dio_*` (O_DIRECT latch, `VFS_SETDIRECT` updates the slot), `fsync_port`, `handle_close` (orphan reclaim),
  `handle_fallocate`, NEW_ADDR handling and the lock model (`with_mount`/`run_mutating`, write-back policy after each
  mutation) are the existing code, keyed by slot. `write_append` returns the offset written at. FIFOs and device nodes are
  answered by `Serve` (FIFO_BASE / DEVNODE_BASE replies; the VFS checks nodev); jail floor and absolute symlinks are `Serve`/`Host` (jail_root).
* **Legacy shim** (`SuperOps::legacy`): VFS_IOCTL (FS_IOC_GETFLAGS/SETFLAGS/FIEMAP, descriptor id translated to the
  slot) and anything `Serve` does not route go to `dispatch_locked`. `sync(2)`/`syncfs(2)` (FSYNC kind 0/3,
  no descriptor) are never offered to `Serve`: the volume-wide commit stays as it was.
* **Descriptor ids** seen by the kernel are `Serve`'s: `pread_fd`, `pwrite_fd`, `pread_by_port`, `inode_by_port` and
  `close_by_port` translate them to slots (`fsimpl::xl`), so the fscore::fast path, exec and firmware loading work unchanged.
* **Data path through the filemap (lane f2fs2, 2026-12-09, knob on only)**: `pc_read` (every read entry: `read(2)`/`pread`,
  mmap fault `fault_page`, private-mapping reads, exec/firmware `pread_by_port`) first offers the request to
  `fsimpl::fm_read`; with a `Serve` registered for the port it is `fscore::filemap::read_ex` on `KSTORE` (the same
  `mm::pagecache`) with `F2fsAs` as `AddressSpaceOps`: `read_run` = `read_unlocked` (blocks, holes and NEW_ADDR read as
  zeros, no lock held during device I/O), `writepages` = one locked `write_file_data` per dirty page (size-clipped by the
  filemap, a freed inode is skipped, `Serve`'s cached attributes are dropped after), `write_through` likewise. Policy is
  `Through` for read/write(2); the write-back calls (`fsync`, `msync`) use a `Back` view of the same store because the
  only dirty pages f2fs has are mmap-dirtied ones. `write(2)`/`pwrite` keep `write_at` (chunked, RLIMIT_FSIZE, kill_setid,
  chattr gates, mount lock + write-back policy): it already is the Through sequence (fs write, then the cached pages are
  patched by `pc_write_through`), so it is not duplicated in `filemap::write`. O_DIRECT stays `dio_read`/`dio_write`
  (`dio_sync_cache` flushes and invalidates the same store around direct I/O).
* **errseq**: `FileOps::open` samples the inode's `Mapping.err`; `fsync` = `filemap::fsync` (writepages of the file's dirty
  pages, mapped ones too, then `Commit` = `fsync_port`, then the errseq check of this open file: a writeback error is
  returned once); `flush` (close) reports an unseen error once; `msync(MS_SYNC)` (`pcache_msync`) goes through
  `filemap::msync` and returns only errors recorded during the call. A failed page is marked clean with the error recorded
  (Linux). The background flusher (`pc_flush_dirty`) is unchanged: a failed page stays dirty and is retried.
* **Kernel entry points**: the kernel already reaches f2fs through `fscore::fast::FastFs` (`F2fsFast`: pread/pwrite/
  fault_page/exec_read/close/pin) and `f2fs_server::pcache_msync`; those need no special case, the knob is decided inside
  f2fs. Direct kernel calls that remain by design: mount/unmount/remount, `shutdown_all`, the iostat/hungtask window
  getters, `set_cmdline`, `dev_mounted`.
* **Routed through traits**: `VFS_IOCTL` is a `Serve` message now (`SuperOps::has_ioctl`, `FileOps::ioctl(ino, fh, cmd,
  &mut IoctlArg{ user, pid })`: FS_IOC_GETFLAGS/SETFLAGS/FIEMAP read and write the caller's user pointer as before);
  the VFS uses `Serve::ino_path` for every fscore mount (the old message `VFS_INO_PATH` is gone);
  `VFS_SETDIRECT` is `Serve`'s latch plus the slot's; fallocate is `fallocate_fh`. `F2fsFs::legacy()` is gone (f2fs removed it
  with the old path); an unrouted tag gets EINVAL from `Serve::legacy`.
  There is no FICLONE/copy_file_range on f2fs (never was; ENOTTY/handled by the kernel as read+write).
* **Lane-18 leftovers fixed**: `Serve::set_ro` (remount ro->rw clears the cached RDONLY, ns_gen bumped; `remount_by_port`
  calls `fsimpl::remounted`); mmap writeback (`writepages`) drops `Serve`'s attribute cache for the inode.
* **Not done / open**: `open_paths`/`FD_PATH` text now comes from `Serve`; `RENAME_WHITEOUT`
  is EINVAL (`RENAME_EXCHANGE` is there since December 2026); the old handlers (`resolve_path_ex`, `handle_*`, `pc_*`) are
  deleted only when the knob is the default; the background flusher and `sync(2)` still use `pc_flush_dirty` (no errseq);
  `Mapping` entries are dropped at the last release only when they never saw an error.
  `fsx`-style coverage: `f2fstest fsx DIR [OPS [SEED]]` (random write/read/truncate/mmap read/mmap write+msync/fsync/reopen
  against a shadow buffer, 10 000 ops).

## Changes of attributes and the caller's rights

chmod, chown, utimens, setxattr, removexattr and the set-id kill of a write look at the owner, group and mode of the inode, check
the caller's rights with them, and then send the change together with what they looked at (`SetAttr::if_same`,
`InodeOps::xattr_change`). The filesystem compares it (`SetAttr::same`) in the hold that makes the change and answers EAGAIN when it
differs; `Serve` then looks and checks again, up to 1000 times and not after a fatal signal. A change by path that the kernel itself
sends for a caller it checked (an overlay whose upper layer is a VFS path) carries the comparison in the message (`serve::put_seen`);
the receiver compares and answers EAGAIN, the sender looks again.

An access ACL set by somebody outside the file's group takes the set-gid bit. Since the comparison holds, `Serve` decides that before
the call and the filesystem drops the bit in the hold that sets the ACL (`sa::ACL_SGID`, `SetAttr::acl_drops`). A filesystem that does
not know the flag (an overlay whose upper layer is a VFS path, an older module) still gets a second, compared `setattr`.

Where the comparison is not in the same hold as the change:

* FUSE: the server gets the plain change. An overlay whose upper layer is a FUSE mount is the same.
* A module built before the `xattr_change` slot: the kernel compares just before the call; loading it is logged.
* The entries of the access ACL are not compared, only owner, group and mode: who loses write access through an ACL entry alone may
  still finish a `user.*` attribute change that was already under way.
