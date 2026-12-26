# overlayfs on fscore (lanes ovl1: read side, ovl2: write side)

> **Record.** Built, read and write side. Current description: [Filesystems](../servers/filesystems.md).

This lane delivers
read-only overlays; lane ovl2 added the write side (copy-up, whiteouts, opaque dirs, namespace operations) and the
generic layer adapter (section "Write side" at the end).

## Pieces

* `servers/overlay` (`overlay-server`): `OvlFs`, an ordinary `fscore::Fs` over stacked layers; `opts::parse`
  (option table of design sec. 3.1, unknown key / `index=on` / `nfs_export=on` / `datadir+` / `::` /
  `metacopy=on` with `userxattr` or a `redirect_dir` other than `on` EINVAL, `lowerdir+=`, `\:` and `\,` escapes, 1..500 layers, `upperdir`
  xor `workdir` is EINVAL). Host tests: `cargo test -p overlay-server --target x86_64-unknown-linux-gnu`
  (RamFs layers: merge, whiteouts, opaque dirs, type mismatch, d_ino == st_ino, cookie resume, private xattrs).
* `fscore::stack`: the generic stacking layer. A `Layer` = `Arc<dyn Fs>` + the directory ino the layer is rooted
  at + a page-cache-aware `ReadFn` + the port of the mount it lives on. `pin_port/unpin_port/pinned` count
  stacking mounts over a mount; `umount(2)` of a pinned mount is EBUSY (MNT_DETACH skips it). A later
  module lane builds on `Layer` unchanged.
* Kernel glue (`kernel/src/syscall.rs`, `mount_overlay` / `umount_overlay`, type registered in
  `fstype.rs`, no longer hidden): layer directories are resolved in the mounter's view (relative to cwd,
  symlinks followed inside the layer's mount, 40 hops), through `ns_follow_links`/`KPath::from_ns` to the backing
  path, `vfs::route_port_of` to the mount's port and `fscore::serve::get(port)` to the `Serve`; the walk then uses
  the layer fs's `lookup`. The overlay itself is mounted with the generic `serve_mount` (`NODEV`, always `ro`).

## Semantics delivered

* The names of a layer's directory are read by `Listing`: at most 1,000,000 names and 64 MiB of them, else ENOMEM, because a FUSE
  server can go on for ever. Host tests: `servers/overlay/tests/damaged.rs`.
* Lookup (design sec. 4): layers top to bottom; chr 0:0 whiteout stops (ENOENT if first), a non-directory ends the
  merge, a lower non-directory under a directory is hidden, `trusted.overlay.opaque="y"` (`user.` with
  `userxattr`) cuts the stack. Symlinks, devices, FIFOs are served from the top copy.
* A layer that answers ESTALE for a file has forgotten it (the full table of a FUSE or NFS mount): the overlay looks the file and the
  directories above it up again by name, takes the new numbers if it is the same object (layers and generation), and asks once more
  (`OvlFs::again`). Host tests: `servers/overlay/tests/forgotten.rs`.
* The overlay itself keeps at most 65,536 nodes (`MAX_NODES`): above that a lookup makes it forget the ones not used for longest
  (`OvlFs::trim`), and the generic layer asks for every name again. What is open, mapped by its overlay number or above such a node
  stays. A node that a new lookup would give another number (a copied-up file, a hard link of a lower file) and one that is neither a
  file nor a directory go only when there are 131,072: `st_ino` of a copied-up file can change then, as it does at the next mount.
* `st_dev` is the overlay's anonymous device; `st_ino` = the top copy's real ino, tagged `ino | (layer+1) << 56`
  when the layers are not on one fs (`Arc::ptr_eq` of the layer fs objects) so (dev, ino) stays unique; the
  readdir `d_ino` is computed the same way, so `d_ino == st_ino`.
* Readdir (sec. 5): merged snapshot built at cookie 0 (`.` `..` once, then the top layer's names in real order,
  then each lower's new names), whiteouts recorded as seen but not listed, `d_type` of the top copy, cookie = index
  + 1 (stable for telldir/seekdir/lseek); layers that return a bounded batch per call (f2fs 1024) are resumed by
  their own cookie.
  A directory has at most 1,000,000 names or 64 MiB of them (ENOMEM). A mount keeps the listings that readers are in the middle
  of, at most 256 of them and 64 MiB (`snap.rs`); one that was dropped is made again. The kernel cannot charge this memory to a
  user.
* Data: the overlay mount sets `FsFeatures::PCREAD`; reads (and mmap/exec faults) go through the generic page-cache
  path over `read_run`, which calls the layer's `ReadFn` (the layer `Serve::read_at`): one cached copy, keyed by the
  overlay mount. `Opened::Backing` (the VFS handing the descriptor straight to the layer inode) is NOT used: nothing
  in the VFS consumes it yet; `fstat`/`fd_path`/proc maps already show overlay values because the descriptor is an
  ordinary file of the overlay mount. Revisit when a lane wires `Backing` through `fscore::serve::open`.
* xattrs: `listxattr` hides `trusted.overlay.*` / `user.overlay.*`; get/set/remove of `user.overlay.*` is
  EOPNOTSUPP; `trusted.overlay.*` get is ENODATA (the generic layer maps EOPNOTSUPP of non-user names to ENODATA).
* statfs: the upper layer's numbers (lowest lower when read-only), `f_type = 0x794c7630`.
* Permissions: fscore checks the caller against the overlay's (top copy's) attributes; layer operations run with
  the mounter's `Cx` captured at mount (`cred_override`/pseudo-pid are not needed on this path).
* `upperdir=`/`workdir=` are validated (both directories, same mount, neither inside the other); with them the
  overlay is writable (see "Write side"). Without an upper layer, or with `MS_RDONLY`, every mutation is EROFS.
* Overlay on overlay as on Linux: `upperdir` and `workdir` on an overlay are EINVAL; a lower layer may be on one, two levels deep in all
  (`OvlMnt::depth`, `vfs::ovl::MAX_DEPTH`), the third is EINVAL. Such a layer always goes through `VfsFs`. A FUSE mount counts as no
  level, since its daemon reads in its own threads. Every level runs on the caller's kernel stack, so the calls of `VfsFs` are counted per
  thread too (`sched::fsctx::Nested`): a path that leads through more than two of them (an overlay mounted inside its own lower
  directory in the initial namespace) is ELOOP; on Linux it ends, as the layer does not contain the mount. Podman in a container whose
  storage is on an overlay sees the type in `statfs` and takes another driver, as on Linux.

## Known limits

* Layers on non-Serve mounts (`VfsFs`: the default f2fs `/home`, the built-in tmpfs roots) work and are on by default
  (`ovl.vfsfs=0` on the kernel command line refuses them with EINVAL as in ovl1). The first-data-write hang was a kernel
  fault, not a lock: `VfsFs::read_fd`/`write_fd` copied with plain stores to/from the caller's user buffer, which faults
  under SMAP/PAN inside the port handler and spun the CPU in the panic path with interrupts off (WDOG "no timer tick");
  both now use the fault-safe `sched::uaccess::copy_raw` (works for kernel and user pointers).
* Layers may be on ANY mounted file system: a directory on an fscore `Serve` mount is used directly (page-cache
  aware `ReadFn`), any other (the default f2fs `/home`, the built-in tmpfs roots `/tmp` ...) goes through
  `vfs_server::ovl::vfsfs::VfsFs`, a generic `fscore::Fs` over the VFS path operations run as a per-mount pseudo-pid
  with the mounter's credentials (no file-system-specific hook). `ovl/real.rs` stays: it is the path-op transport of
  `VfsFs` (and the `/proc/sys/fs/ovl_selftest` self-test).
* The mount table is keyed by backing path. An overlay mounted on a directory of the built-in tmpfs (`/tmp`), whose files are found by
  their path, therefore gets a root of its own (`/.leandros-sb/overlay/<id>`) and is shown at the mount point by an alias mount, like a
  tmpfs there and like the overlays of a mount namespace: descriptors opened below the directory before still have its files
  (`mount_overlay_shown`, mountopt `mo_covered_*`). Such mounts count against the limit of alias mounts. On top of another alias mount
  the overlay is a mount on that one's path, as is every other file system mounted over a directory of `/tmp`; there an older
  descriptor sees the new mount.
* Access ACL decoding uses the generic Linux-xattr codec; a layer with another codec (f2fs compact) is not
  translated.
* xattr-form whiteouts (`overlay.whiteout` on a zero-size regular file inside a directory whose `overlay.opaque` is `x`,
  as Linux; that directory is merged with those below it, only `y` is opaque) are honoured on the read side (lookup, readdir, "does a lower have it", write-side whiteout detection);
  they are never created (whiteouts are chr 0:0). `index=on` and `nfs_export=on` are EINVAL.
  `ovl.layer_read=1` on the kernel command line (off by default) leaves `PCREAD` out for overlays whose layers are all served by
  fscore and not read by path: `read(2)` then goes through `read_user` to the page cache of the layer's file, which mappings
  use too, and nothing is cached twice. Off until measured: `scripts/perfab/perfab.sh --no-a --groups fsw`, and `OVLBENCH=1 ovltest`.
* mmap of an overlay file maps the REAL layer file (lane ovlmmap, Linux `ovl_mmap`): `sys_mmap_inner` asks
  `fscore::fast::real_target` (overlay `FileOps::map_target` -> `Layer.real`) for the real `(port, ino)` of the open file
  and registers THAT inode in the mmap registry, so faults, `page_mkwrite`, write-back and msync run on the real fs's
  key: mapped stores are one cache with read(2)/write(2) through the upper path. `shared` = MAP_SHARED on an O_RDWR fd
  (not `prot & PROT_WRITE`: an `mprotect` upgrade must land on the real key too). The Serve layer's closure returns
  `Ino{port, ino}` (FUSE layers: none); a VfsFs layer resolves its held VFS fd to `MountedFile` -> `ino_of` inside the
  closure while the OFile is held. The overlay `Serve` keeps a `nocache` set: an inode with a redirected shared map is
  read through `read_user` (the real key) instead of the overlay's own `pc_read` copy, and its overlay-key pages are
  dropped. A file of a layer in the built-in /tmp is no inode of a `Serve`: `layer_tmp_file` finds its object through
  `backing_fd` (also through stacked overlays) and the mapping is one of that object, as if the file had been opened in /tmp; it
  holds the overlay's mount by `VmaRegion::via` (`port_word` for a mount without an id), and the counters below do not count it.
  A shared map with neither is ENODEV on `=y` and `=m` alike, never a silent copy (an old module without the `backing_fd` slot);
  other errors never fall through to the eager private copy. Counters `ovl_map_redirect` /
  `ovl_map_fallback` in `/proc/pcache`. Known limit (Linux documents the same): a read-only mapping made before a
  copy-up keeps the LOWER frames and does not see later upper writes. A program and its ELF interpreter are mapped the
  same way (`image_inode`): all containers over one image run the same pages. Without a target that can be mapped they use the
  overlay key. The `=m` module redirects like `=y` (ABI v5, see fs-module-abi.md); sys_mmap also checks that the target port is still bound to the target's superblock and is a pinned layer port of that overlay mount (ENODEV otherwise).
* Access ACLs decide on overlay objects as on any file system (`FsFeatures::ACL`); they are read from the topmost copy. A `VfsFs`
  layer reads and writes them with the mounter's credential; that one is marked `xattr::Cred::acl_raw`, so getxattr and setxattr
  leave the stored kernel ids alone. An ACL is copied up as it is, also with ids that the mounter's user namespace does not have
  (Linux too). Tests: `ovltest` (`acl_*`, `ns_user_acl*`), `servers/fscore/tests/acl_ids.rs`.
* `VfsFs` layers: chr/blk copy-up goes through `VFS_MKNOD` with the real rdev; the inode numbers of a `VfsFs` layer are
  made from the real device and inode number and bound to the backing path when it is looked up (moved on rename). A second
  name of a hard-linked file gets another number; both show the first (`stat_ino`). A listing computes the numbers and binds
  nothing, so memory grows with what is used and not with what is listed. A number that comes back has a new generation.
* Hard links of a lower file on a writable overlay, as Linux without the index: a copy-up breaks the link, the name in use gets
  the copy and the other names keep the lower file. So every name of a file with `st_nlink` > 1 is a node of its own, with a
  number the overlay gives out (`OWN`, from `fscore::INO_ALIAS` on). `stat` and readdir show the lower file's inode number for
  all of them until one is copied up; that one then shows the copy's (`Node::shown`, asked by `Serve` through
  `SuperOps::stat_ino`). File locks, inotify, file handles and pinned bind roots go by the node's number (`Serve::node_of_file`,
  `node_of_path`), which does not change. The page cache under the overlay key is per name.
* Directory `st_nlink` is the top copy's.
* The lookup cache of design sec. 4 is not built; every lookup asks the layers (the overlay's own dentry cache in
  `Serve` caches the result; entries have no TTL, so changing a layer under a mounted overlay is undefined, as in
  Linux).

Tests: ovltest groups `<base>_M_*` (mount), `_L_*` (lookup/attrs/xattrs/mmap/EROFS), `_R_*` (readdir, 3000 entries
through a 128-byte `getdents64` buffer, telldir/seekdir) on a fresh tmpfs instance and, when the f2fs volume is
Serve-backed (`--cmdline "fscore.fs=f2fs"`), on `/home`; suite key `ovl`.

## Write side (lane ovl2)

* An upper layer on FUSE is tried at mount (`check_remote_upper`): its server must support 0:0 character devices, `trusted.overlay.*`
  (`user.` with `userxattr`) and file types in listings, else EINVAL. Linux asks for the same and for RENAME_WHITEOUT, which this
  overlay does not use. Tests: ovltest `*_fuse_upper_refused`, host test `a_remote_upper_layer_needs_attributes_and_whiteouts`.
* A layer call may sleep, on a FUSE layer for as long as the daemon likes, so no spin lock is held across one (`OvlFs::st` and the
  spin locks in a `Node` are for the tables only). The locks of the write side are flags a thread waits for asleep
  (`lock.rs`), one per object as in Linux: `Node::dirl` of a directory while its names change, `Node::cpl` of an object while
  it is copied up or loses its name, `OvlFs::ren` for a rename between two directories. Order: `ren`, `dirl` (ancestor first),
  `cpl` last (of a file, then of a directory above it). One thread copies an object up, the others that need the
  copy wait; other files of the overlay, in the same directory too, go on. A kill, or a signal whose default action ends the
  process, ends the wait. The thread that holds a lock is not reaped by a group kill before it
  has let go of it (`must_finish_begin`): the kill makes its FUSE request fail (a long copy looks for it before each chunk), it
  removes its scrap, and the next thread that needs the copy starts anew. Kernel side: `overlay_server::Waits`.
* A change of attributes or xattrs, a truncate, a link and an open for writing hold the `cpl` of the file from its copy-up until they are
  done (`OvlFs::with_upper`): an unlink cannot take the copy away in between, and a change that found the file by its name reaches it, as
  on Linux. A descriptor of the lower file, opened before the copy-up, holds no copy; when such a file loses its name, the unlink or rename
  opens the copy (`Node::kept`) until the last such descriptor is closed. A file without a name cannot be linked (ENOENT).
* Lookups take none of these locks. `Node::changes` is odd while a directory's names change in the layers and moves on after it;
  what a lookup found meanwhile does not count, and after a few attempts it asks with the directory's lock held. An object
  whose name is gone (`Node::gone`) is still copied up when a descriptor changes it, but the copy gets no name: it stays in the
  workdir (`Node::scrap`, not counted in `st_nlink`) and is removed when the last open file of it is closed, or at the next mount when only
  an O_PATH descriptor led to it. No other name shows the change.
* An upper layer that finds its files by path (`VfsFs`: a mounter who is not root, the built-in tmpfs; FUSE) loses a file with its last
  name. When a file that is open is removed or replaced, `OvlFs::keep` gives it a hard link in the workdir until it is closed, so that
  fstat, fchmod and reads through the descriptor go on (`T::links` lets the adapter find it there). Without hard links in the upper file
  system (some FUSE servers), and for an O_PATH descriptor or a mapping alone, they fail with ESTALE as before.
* A rename holds `Node::cpl` of what it moves and of what it replaces, the smaller inode number first.
* A change holds `Node::cpl` of its file while a layer works on it. A FUSE daemon that changes the same file through the overlay before it
  answers waits for itself, until one of the two threads is killed; other files go on (ovltest `_W_`).
* Opens of one file for writing take turns for the same reason; those of different files and opens for reading do not. What that costs:
  `OVLBENCH=open ovltest` (1, 2 and 4 threads, one file or one each, and the same in the upper directory without the overlay).
* A directory takes the place of a whiteout or an empty directory with RENAME_EXCHANGE, in one step as on Linux. Where the upper
  file system refuses it (path-based layers, `VfsFs`; memfs and f2fs have it) what is replaced waits in the workdir until the change is done, and is put back when it
  fails; a crash between the two steps shows the lower directory again.
* Wherever a layer's file system asks who is calling, it gets the mounter's
  credential as it was at mount time (Linux `ovl_override_creds`). It is registered under a pseudo-pid
  (`vfs::ovl::register`) that is the pid of the mounter's
  `Cx`; a file system that asks `cred_of(cx.pid)` (f2fs) gets it whatever became of the mounter's process. Calls without a
  `Cx` run inside `Layer::run_as` where the file system may look at the calling task: xattr changes and reflinks on every
  layer, all of them on FUSE (whose daemon sees the mounter's ids and the caller's pid). Reads, readdir and fsync of the other
  file systems ask nobody and run without the switch. A pseudo-pid whose mount is gone counts as nobody, never as root.
* The credential a thread borrows (`vfs::ovl::enter`, also the kernel's exec open) is kept in the thread's own scheduler slot
  (`sched::fsctx::borrow_cred`) and goes with the task when the slot is emptied. It must not be keyed by the tid: the next task
  with that number would inherit the rights. A group kill lets a thread give the credential back before it is reaped.
* A copy-up that cannot give the copy its owner fails with EPERM instead of leaving the file to the mounter.
* Order of a copy-up: data, owner, xattrs, mode, times. A chown takes file capabilities and set-id bits away, so it comes before them.
  A metadata-only copy that gets its data later has its capabilities and set-id bits set again after it (tests: ovltest `fcap_*`,
  `meta_fcap*`; host `*_keeps_owner_mode_and_capabilities`).
* Tests: ovltest groups `_K_` (mounter exited, its pid reused by an unprivileged process; a mounter without CAP_CHOWN) and
  `_F_` (FUSE lower layer: ids and pid the daemon sees; a thread killed in a read, its tid reused) and `_W_` (a daemon that does
  not answer: other files, waiters, a killed copier) and `_H_` (hard links of a lower file, across a remount; a
  directory made over a whiteout against lookups). Host tests of the locks: `servers/overlay/tests/locks.rs`. Overlay inode numbers are stable across copy-up (`Node.stack`
  is rewritten, `dents` maps (dir, name) to the node already handed out); the caller's fsuid/fsgid own new objects:
  they are created with these ids and the mounter's other rights, so the mounter needs no CAP_CHOWN for it (`VfsFs`: as a
  pseudo-pid of its own with that credential, `vfs::ovl::Creator`; never a chown by name afterwards). In a setgid directory of
  the merged view they take its group, directories the bit too; `work` itself is stripped of setid bits and ACLs at mount.
* Copy-up (`write.rs`): parent chain first, object built in `<workdir>/work/#<seq>` (regular: data via the reflink
  `RemapOps::remap_range` when the layers share the upper fs, else 128 KiB read/write chunks with all-zero chunks
  skipped so holes stay holes; dir 0700; symlink; fifo/sock/chr/blk), then the owner (a chown takes setid bits
  and file capabilities), xattrs copied minus `*.overlay.*`, chmod, utimes, and one `rename` into the upper dir. A crash leaves only `#<seq>` scrap in the workdir; it is
  removed at the next mount (a tree deeper than a copy-up makes stays). The lower file is open during the copy, and its generation must be that of the lookup: a lower layer
  changed directly (unsupported, as on Linux) gives ESTALE, never the data of another file. This goes for both files of a metadata-only copy (`metacopy=on`, below). FAT has no generations and cannot tell, nor can a
  path-based layer (`VfsFs`), which knows its files by name; its copy reads the file it opened, whatever has the name by then. Triggers: write open (not O_TRUNC data), truncate, chmod/chown/utimes,
  set/removexattr, link source, rename source, parents of every create/unlink.
* Whiteouts are chr 0:0 nodes built in the workdir and renamed over the upper entry (atomic). `mkdir` over a whiteout
  or over a name present in a lower layer, and a directory renamed over a lower name, get `overlay.opaque=y`
  (`trusted.` or, with `userxattr`, `user.`; mounts by a non-root mounter imply `userxattr`). `rmdir` renames the upper
  dir to the workdir, whites the name out if a lower has it, then removes the scrap. Directory rename of a merged or
  lower dir is `EXDEV` (redirect_dir off); `RENAME_NOREPLACE` is honoured, `EXCHANGE`/`WHITEOUT` are `EINVAL`.
* ovltest groups: `_C*_` (copy-up: append/trunc/chmod/chown/times/xattrs/sparse big file/read-only mmap coherence/dir,
  fifo, symlink/workdir clean/stale scrap removed at remount/read-only mount) and `_N*_` (create/mkdir/mknod/symlink/
  link/unlink/rmdir/mkdir-opaque/rename incl. EXDEV and NOREPLACE, unprivileged caller creds and ownership,
  persistence across remount), each for the trusted. and the userxattr (`ux`) forms, on a tmpfs instance, the legacy
  `/tmp` root and the default f2fs `/home` (the `tmproot_` and `f2fsleg_` tags are the `VfsFs` layers).

### Mount namespaces, credentials, volatile, metacopy

* A mount in a non-initial mount namespace gets a hidden superblock root (`mnt::sb_create`) and is attached to the namespace's
  mount table; the last reference destroys it. Layers are resolved in the caller's namespace and hold a reference on the mounts
  they stand on. As on Linux (`clone_private_mount`, `ovl_mount_dir_check`, `ovl_get_workdir`) these are EINVAL, in the initial
  namespace too where they apply: `upperdir` or `workdir` on a read-only mount or file system, the two on different mounts, a layer
  on an unbindable mount, and a layer directory with locked mounts below it (`mnt::private_clone`). `nosuid`, `nodev` and `noexec`
  of a layer's mount do not pass to the overlay, which has the flags of its own mount. The option string may be 4095 bytes long, as on Linux.
* Every layer operation runs as the mounter's credential **registered at mount time**, never as the mounter's pid (which may be
  gone or reused). When the mounter is not root of the initial user namespace every layer goes through `VfsFs`, whose path
  operations check that credential: a mount in a user namespace gives no access the mounter did not have. Such a mount is
  `nodev` and implies `userxattr`; device nodes of a lower layer are not copied up (EPERM), and a copy-up that cannot keep the
  owner fails instead of giving the file to the mounter.
* A user's overlay without an upper layer does not imply `userxattr`. Its marks are `trusted.overlay.*`, which only `CAP_SYS_ADMIN` in the
  initial user namespace can read, so redirects, metacopy, opaque marks and whiteouts stored as files do not count there
  (ovltest `_Z_ns_user_marks_ignored*`).
* `volatile`: `fsync`, `O_SYNC` and `syncfs` on the overlay do nothing. `work/incompat/volatile/dirty` is created and any later
  mount with that workdir is EINVAL until the directory is removed. The mark is the last step of building the
  mount, and is taken away again when the finished mount cannot be attached (Linux leaves it).
* `metacopy=on` (implies `redirect_dir=on`): chmod, chown, utimes and xattr changes copy only the metadata up. The upper file has
  the full size, no data and an empty `trusted.overlay.metacopy`; `Stack::data` (one lock with the layer list) names the layer that has the data and reads, maps
  and execs go there. A write open, a truncate to a non-zero size, a rename or a link copies the data first, syncs it, and
  removes the xattr last. Such a file is EPERM on a mount without `metacopy=on` and EIO when its data is gone; an
  error in reading the xattr fails the lookup. Difference from
  Linux: a rename completes the data instead of writing a redirect on the file; file redirects written by Linux are followed.
* ovltest group `_Z_`, host tests `metacopy_*` and `volatile_marks_the_workdir`; podman on it: suite `podovl`.

### Modes and ACLs

* A new object's mode and ACLs are computed from its real parent (`OvlFs::created`, `xattr::acl_create`): the caller's umask,
  or the parent's default ACL in its place. They are set on the object in the workdir, before the rename. `work` itself
  has no ACLs; they are removed at mount. Test: `ovlmode` (runtests.py) compares with plain f2fs.
* Copy-up copies all ACLs and `security.*` attributes or fails, and the lower object stays (Linux `ovl_must_copy_xattr`). One
  exception: a mounter in a user namespace may not write `security.capability`, and the copy goes without file
  capabilities (Linux writes them bound to the namespace; this kernel has no such form). Of the other attributes, those that
  the upper file system does not have or the mounter may not set are left out.
* `VfsFs` sets the mode again after a create when it is not the one asked for: the VFS takes the umask of the calling thread
  off for devices, FIFOs and sockets.

### redirect_dir (lane ovlwrite)

* `redirect_dir=on` lets a merged or lower directory be renamed instead of `EXDEV`: the directory is copied up (no data),
  `overlay.redirect` is set on the upper copy to the absolute path (`/a/b`, root-relative, no trailing slash) where the lower
  layers hold it (its own redirect when it already has one, else the parent's lower path plus its name), and the old name
  gets a whiteout when a lower layer has it. No `opaque` is set on a redirected directory: its lower layers come from the
  redirect, never from the lower entry at its new name.
* A lookup goes down the layers once (`OvlFs::lookup_layers`, `look_in`; Linux `ovl_lookup`). A redirect on a directory of any
  layer but the lowest says where the layers BELOW that one hold it: an absolute path counts from their roots, one name takes the
  place of the last one. So a layer in which directories were renamed, also one that Linux made, can be a lower layer of the next
  overlay. On the way of an absolute path the directories passed count too: an opaque one or a whiteout ends the search below that
  layer, a redirect of theirs changes the path for the layers below. The path has at most 4096 bytes: a longer one is ENAMETOOLONG
  in a lookup and EXDEV in the rename that would make it. `redirect_dir=follow` (and the
  default) reads redirects but never creates one; with `off`/`nofollow` the lookup of a directory that has one is EPERM (Linux). An opaque
  directory's redirect does not matter. The marks of a directory are read when it is looked up: one xattr read more for a directory
  of a lower layer that is not the lowest. Under `=m` the options travel in the appended `KOvlStage.redir` field (size-handshake safe: an old side never sees it; bit 3 = valid)
  (layout in lib/kmod-fs/src/abi.rs; without it the module follows redirects and never creates them).
* A redirect is a path from the lower roots or one name. With an empty component, or empty in a lower layer, the lookup of the directory fails with EINVAL,
  and with EACCES when the path comes to `.` or `..` (Linux too): on some file systems `..` is an entry like any other. With
  `userxattr` no redirect is followed or made (EPERM as with `nofollow`), and `redirect_dir=on|follow` is EINVAL there: every
  owner of an upper directory could write one.
* `xino=on` is accepted (already effective: inode numbers carry the layer index when the layers are on different filesystems).
* ovltest group `_D*_` (redirect off/on/follow/nofollow, bad redirects, `userxattr`, nested lower dir, move to another parent, re-rename keeps the original
  path, rename back onto the whiteout, persistence across remount) plus the host tests `redirect_dir_rename_of_lower_dir` and `tests/redirects.rs` (redirects in lower
  layers; in ovltest `_D*_lower_*`).

