# memfs: tmpfs on fscore (lane memfs, 2026-12-09)

> **Record.** Built and since then on by default (`tmpfs.memfs=0` goes back). Current description: [fscore](../servers/fscore.md).

`servers/memfs` reimplements tmpfs as an `fscore` filesystem (`MemFs`: `SuperOps + InodeOps + FileOps +
AddressSpaceOps`) served by the generic `fscore::serve::Serve` (walk, permissions, sticky, ACL and xattr
namespace rules, rename rules and open-file table all come from `serve.rs` / `serve/mutate.rs`). The old tmpfs
(path pool in `servers/vfs`, `tmppool.rs`) stays for the built-in roots, memfd, shm and /proc snapshots (see lane memfs2).

* **Knob**: kernel command line `tmpfs.memfs=1` (off by default). When on, `mount("tmpfs", ...)` in the host mount
  namespace at a non-root target creates a `MemFs` volume registered like a FUSE/xfs mount
  (`vfs_server::register_mount(slot, prefix, port, "tmpfs", "tmpfs")`, fast path attached). Not covered yet (they keep
  using the old tmpfs, knob or not): mounts inside a mount namespace (`sys_mount_ns`), `fsopen/fsmount` tmpfs,
  the built-in tmpfs roots (`/tmp`, `/run`, ...), `MS_REMOUNT` of a memfs mount, bind mounts of one.
* **Inodes**: `BTreeMap<u64, Node>`; serials start at 1 (root), come from a 64-bit counter and are never reused
  or wrapped. The page cache keys files by `(sb, ino < 2^40)` (`fscore::fast::key_of`), so a regular file whose
  serial would reach 2^40 gets ENOSPC (about 10^12 creations); other kinds have no limit. `Gen` is derived from
  the serial. Directories: name map plus an insertion-order map (the readdir cookie is the sequence number, stable
  across renames and unlinks; a rename gives the entry a new sequence).
* **Data**: `WritePolicy::Memory` on `fscore::filemap` over `mm::pagecache` (`KSTORE`): write fills pages with
  zeros, marks them dirty and nothing ever writes them back or reclaims them; a cache miss (a hole) reads zeros
  (`read_run` returns 0 bytes). Sparse files cost only the pages written (a 20 GiB file with one written page is
  one page; `SEEK_DATA/HOLE` scan the charged-page set). `FastFs` attached: pread/pwrite without an IPC hop,
  `can_map` (demand-paged mmap and `MAP_SHARED` read/write mappings share the page-cache frames, so write(2),
  read(2) and mappings are coherent), exec.
* **Accounting**: each inode keeps a `BTreeSet` of charged page numbers; `size=` (pages, default half of RAM,
  `size=0` unlimited) and `nr_inodes=` (default half of RAM pages, `0` unlimited) are enforced: a write that does
  not fit is cut at the limit and the next one is ENOSPC; `fallocate` is all or nothing; truncate, punch and the
  last close of an unlinked file give pages back. `statfs` reports blocks/bfree/files/ffree from the same counters
  (Linux reports zeros when unlimited). mmap stores into a never-written page are not charged (no
  `page_mkwrite` hook in the kernel mapping path yet): open edge.
* **Lifetime**: `open` counts handles, `FastFs::pin/unpin` counts mappings; a node with `nlink == 0` is freed
  (pages dropped from the cache) when the last handle and mapping go.
* **Options** (`fscore::mountapi::TMPFS` table, so unknown keys and bad values are EINVAL like Linux): `size=`
  (bytes with k/m/g, or N%), `nr_blocks=`, `nr_inodes=`, `mode=`, `uid=`, `gid=`; `huge=`, `mpol=`, `inode32`,
  `inode64`, `noswap` are accepted and ignored. `SuperOps::reconfigure` can change size/nr_inodes (EINVAL below
  usage). The old tmpfs ignored unknown options; memfs does not.
* **xattrs**: stored per inode by (namespace, name); `user.*` is limited to 128 KiB per inode (ENOSPC); who may set
  `trusted.*`/`security.*`/`user.*` on which file kinds is `serve/mutate.rs` (`xattr::may_write_xattr`). POSIX
  ACLs are the `system.posix_acl_access/default` xattrs; `create` inherits the parent's default ACL through
  `xattr::acl_create` (mode, access ACL, default ACL for directories) and chmod rewrites the stored access ACL.
  setgid directories pass their group (and the bit, for directories) to children.
* **rename2**: `NOREPLACE`, `EXCHANGE` (also dir/non-dir mixes with the link counts fixed), `WHITEOUT` (char 0:0
  left at the old name; needs CAP_MKNOD, checked in `serve`). Moving a directory below itself is EINVAL.
* **Specials**: `serve` gained `VFS_MKNOD` (FIFO, socket node, device node, whiteout, regular) and opens of FIFOs
  and device nodes answer the same `-(FIFO_BASE|DEVNODE_BASE + ...)` encodings as f2fs, so the VFS keeps the
  FIFO / device object (ObjKey = port, ino, gen) and a unix socket can bind and connect to a memfs path.
  The generic open of other kinds is still ENXIO.
* **fallocate / punch**: modes 0, `KEEP_SIZE` and `PUNCH_HOLE|KEEP_SIZE` (validated by the generic
  `range::falloc_validate` before the call); punch drops whole pages (`KSTORE.invalidate_range`) and zeroes the
  partial edges that hold data. ZERO_RANGE/COLLAPSE/INSERT are EOPNOTSUPP (as Linux tmpfs).
* **O_TMPFILE**: `NewNode::Tmpfile` creates the unnamed inode (nlink 0) in `create`, but the VFS still answers
  EOPNOTSUPP to `O_TMPFILE` for every filesystem (`handle_open`, documented there: callers fall back), and linking
  a descriptor of an unlinked mounted file (`linkat` via /proc/self/fd or AT_EMPTY_PATH) is not routed to mounts.
  Open edge, kept out of this lane; the test reports it as SKIP.
* **Not done / open**: quota (`usrquota` etc.), per-inode `huge` pages, swap, `noswap` semantics, memfd and
  `wl_shm` on an internal instance, devtmpfs/shm on memfs, namespace mounts, `fsmount`, the built-in roots.
  Dirty memfs pages count in the global dirty total, so a very large tmpfs makes `balance_dirty` of other
  filesystems try (and fail to make progress with) writeback sooner.

## Tests

`/bin/memfstest` (runtests suite key `memfs`; boot with `--cmdline tmpfs.memfs=1` for the full set, without it
only the generic cases run and the memfs ones print SKIP): basic file/symlink/hardlink, 255/256-byte names,
FIFO / chr node / unix socket on the volume, rename NOREPLACE/EXCHANGE/WHITEOUT, mmap coherence, 33000 files in
one directory (create, getdents, lookup, unlink), 20 GiB sparse file with SEEK_DATA/HOLE, xattr namespaces and the
user budget, ACL inheritance, `size=1m` exact ENOSPC and statfs, unlinked-but-open, truncate frees, `nr_inodes=16`,
option parsing and defaults, punch/fallocate charging, chown against a chmod of the old owner (memfs, `/home`, sysfs;
`memfstest race FILE` runs it on any file, `xfsrwmnt` uses that). `shmtest`/`scmtest` are unchanged.

## Measured

`memfstest bench` (fresh tmpfs, x86_64 KVM, noisy shared host, ns per call, two runs each): create+close 3.7-3.9 us
(old tmpfs) vs 6.0 us (memfs), unlink 2.1-2.3 vs 3.6, stat 2.6 vs 2.2-2.3, 4 KiB pwrite+pread 2.7-2.9 vs 2.0. memfs
pays for the generic `Serve` walk and the trait call on every namespace operation but wins on cached stat and on
the data path (page cache + fast pread/pwrite instead of the VFS message).

## Review fixes (lane memfs2)

* **Space accounting.** Charged pages are disjoint extents per inode (`Ext`), so fallocate of any range is one
  extent operation (no per-page loop under the state lock, `size=0` unlimited cannot hang). A shared mapping's first
  store into a page goes `mm::vmm` -> `FileMkwriteFn` hook -> `FastFs::page_mkwrite` -> `MemFs::page_mkwrite`,
  which charges the page (`size=` exhausted or page past EOF: SIGBUS); `st_blocks` and SEEK_DATA/HOLE count every
  charged page. Inode space (`ispace`: xattrs, symlink targets, directory entries) is a separate budget of
  `nr_inodes * 1024` bytes, like Linux `BOGO_INODE_SIZE`; the 128 KiB per-inode `user.*` cap stays.
* **Per-inode io lock.** `write_at`, size changes, punch and fallocate of one inode serialise on `Node::io`; a
  write that finishes after its inode was reaped drops the cache pages it left under that key.
* **Rename flags.** The syscall gate (`memfs_server::covers` on the path text) is only an early-out: f2fs
  `handle_rename`, the old tmpfs `tmpfs_rename` and `devfs_rename` return EINVAL for the flags they do not have (the old tmpfs
  and f2fs know EXCHANGE since December 2026, neither WHITEOUT), so a symlink out of memfs reaches them with no others. RENAME_WHITEOUT needs no CAP_MKNOD.
* **set-group-ID.** `Cx::strip_sgid` is Linux `mode_strip_sgid` (memfs create path). f2fs has no set-group-ID
  directory handling at all (not changed here).
* **Mounts.** `umount` is EBUSY with open files, mappings (pins) or a task cwd inside; `MNT_DETACH` removes the path
  at once and keeps the instance (`DETACHED`) until the last handle and mapping goes; `MNT_FORCE` changes nothing.
  Remount: ro with writers open is EBUSY, `size=`/`nr_inodes=` go through `reconfigure_opts` (below current use or
  limiting an unlimited mount is EINVAL, like `shmem_reconfigure`), `nodev` (EACCES on device-node opens in
  `Serve`) and `noexec` are refreshed. `size=N%` is not capped at 100 (as Linux). Each instance owns a
  `mnt::sb_create("tmpfs")` entry whose anonymous device is the mount's `st_dev`.
* **Punch** also zaps existing mappings (`sys_fallocate` calls `zap_backing_all` for the punched pages).
* FIFO inodes with serial >= 2^32 answer ENXIO on open (the FIFO id encoding has 32 bits).

## Known interactions with the old model

* mnttest `tfs_copy_keeps_instance` and `tfs_no_reuse_after_umount` still fail with the knob on: a memfs mount is a
  path-registry mount, so a namespace copy follows the parent's later umount instead of keeping its own instance.
  `tfs_sb_registered` passes (superblock registered). Every vfstest/nstest/ovltest/idmaptest/shmtest/scmtest case
  passes both ways.
* Writes copy from user memory under the inode's `io` spin lock with faults off (`copy_raw_nofault`): an absent source page ends
  the copy, and `write_at` takes the next bytes through a stack buffer filled with no lock held. `/proc/sys/vm/failnth`
  site `uaccess` (`mm.failinj=1`) injects it. Nor does the write wait for a page another task fills: it stops with EAGAIN
  after a few rounds and `write_at` (and `punch`) waits with no lock held (site `pgbusy`).
* The built-in tmpfs pool (`servers/vfs`) follows the same rule for its global `TMP_FILES`/`TMP_VMOS` locks, for reads too:
  `vmo_copy_in`/`vmo_copy_out` never fault, `tmp_write_bounce`/`tmp_read_bounce` take the next bytes through a stack buffer.
* A read-only (`ro`, remount ro, fspick reconfigure) memfs refuses every mutation with EROFS from the trait layer.

## Lane memfs2 (2026-12-09): hidden instances, O_TMPFILE, default ON

* **Knob** `tmpfs.memfs` is now ON by default; `tmpfs.memfs=0` (or `off`) restores the pool tmpfs for mounts.
* **Hidden superblock instances.** Every tmpfs mount (mount(2) in any mount namespace, `fsopen/fsmount` tmpfs, which share
  `tmpfs_new_instance`) creates `mnt::sb_create("tmpfs", memfs_server::sb_destroy)` and mounts a `MemFs` at the hidden
  root `/.leandros-sb/tmpfs/<n>` (`memfs_server::mount_hidden`, nosuid/noexec per instance), then exposes it with
  `alias::add` / `mnt::add_mount` exactly like the pool tmpfs. Namespace copies hold superblock references, so they keep
  their own instance (mnttest `tfs_copy_keeps_instance`, `tfs_no_reuse_after_umount` pass with the knob on). The last
  reference runs `sb_destroy` = detach-unmount (open handles/mappings keep it alive). Registry mounts under the hidden root
  are left out of `/proc/mounts`, `mountinfo` and the ns-0 snapshot, and `resolve_user_path` answers ENOENT for any path
  under `/.leandros-sb`.
* **O_TMPFILE** is generic in `fscore::serve` (`open_tmpfile`): `create(NewNode::Tmpfile)` then open, the descriptor reads as
  `<dir>/#tmpfile:<ino> (deleted)`; `VFS_LINK` of that path names the inode (and renames the open descriptor's path).
  `sys_linkat` honours `AT_EMPTY_PATH` and `/proc/self/fd/N` with `AT_SYMLINK_FOLLOW`. The VFS forwards O_TMPFILE only to
  fscore-served mounts; every other filesystem (f2fs, the pool tmpfs, devfs) still answers EOPNOTSUPP. A filesystem whose
  `create` refuses `Tmpfile` (FUSE) answers EOPNOTSUPP from the same path.
* **Not done (still on the TMP_FILES pool, so `tmppool.rs` stays):** the built-in /tmp, /run, /dev/shm roots, memfd_create,
  POSIX shm on /dev/shm, wl_shm pools, dma-buf heap exports and the `/tmp/.proc_N` snapshot files. Each is addressed by a pool
  slot index (VMO identity, fd refcounts, in-flight tables sized `MAX_TMP_FILES`) throughout `servers/vfs/src/lib.rs`
  (~20k lines); moving them needs a VMO-style anonymous-file API in memfs first.

## Lane memfs2b (2026-12-09): farm fixes

* The first farm run (x86) failed podsmoke, flatpak and (flaky, not reproduced on three later runs) nstest procsysnet. Two
  `fscore::serve` bugs caused podsmoke and flatpak, both visible only now that every tmpfs mount is a memfs on a hidden root:
  `parent_walk` walked the parent of the volume's own root (outside the prefix, so ENOENT) for `mkdir`/`mknod`/`rmdir`/rename of
  a mount point; bubblewrap re-mkdirs its tmpfs mount points. It is now EEXIST when creating and EBUSY otherwise (Linux).
  `open(O_PATH)` of a device node, FIFO, socket or symlink was ENXIO/ELOOP; crun opens the nodes it just made that way. O_PATH now
  opens any inode kind without a permission check. mnttest: `tfs_mkdir_root_eexist`, `tfs_rmdir_root_ebusy`, `tfs_opath_devnode`.
* Farm result after the fixes (suites memfs mnt flatpak podsmoke ns vfs ovl idmap memfd): x86_64 10 suites 0 bad; aarch64 10 suites, 1 bad: vfstest `fsctx_kstage_gone` (reproduced locally; passes with `tmpfs.memfs=0`; the test stacks 150 fsmount tmpfs at one path and on aarch64 its umount is syscall 166 = umask, so all instances stay live). Unresolved.
* Anonymous-file API / memfd / shm / built-in /tmp,/run: not started (tracked on the project board). The design constraint found: seals
  (F_ADD_SEALS enforcement in write_at, setattr size and the mmap path), fcntl routing from the VFS to a served file, memfd exe
  pins, dma-buf/drm users of pool slots and the `/memfd:<name> (deleted)` naming all hang off pool slot indices; the first step is
  a `Node::seals` + `memfs_server::{seals_get,seals_add}` and an unmounted instance behind `O_TMPFILE`, with the VFS fcntl and
  `memfd_exe_take` taking the served-file branch.

## Lane memfs2c (2026-12-10): anonymous files, seals, exe pin

* **Anonymous-file instance** (`memfs_server::anon_prefix`): one internal memfs at `/.leandros-sb/memfd`, never listed or
  resolvable by a user path; its files are `O_TMPFILE` inodes addressed by the descriptor alone. `sys_memfd_create` opens
  one when `memfd.memfs=1` (default OFF, see measurements) and falls back to the `TmpFile` pool on any failure (counted as
  `memfd_fallbacks` in `/proc/kobjcount`, the first one is logged).
  It does so without a path walk (`vfs::memfd_open`, `FastFs::memfd_open`: name and seals are set as the inode is made);
  only while inotify watches exist does the open go by the path. The instance is never unmounted, so `mnt_by_port` finds
  it without a lock or a count. mmap(2) asks for inode and seals once (`FastFs::anon_map`), after `vfs::seal_seq`; the
  check in the address-space hold stays. A mapped memfd has no entry in `FILE_NAMES`: its name is read from the inode
  (`memfd_name_ino`) when /proc/PID/maps asks.
* **Seals** live in `Node::seals` (only on the anonymous instance): `write_at` (WRITE/FUTURE_WRITE EPERM, GROW past EOF
  EPERM), `setattr` size (SHRINK/GROW/WRITE), `page_mkwrite` (SIGBUS under WRITE) and `mmap` (shared PROT_WRITE of a
  WRITE-sealed file EPERM via `FastFs::deny_map`). `fcntl(F_ADD_SEALS/F_GET_SEALS)` routes from the VFS to
  `FastFs::add_seals/seals` for served files. F_SEAL_WRITE with a live writable
  mapping is EBUSY; fallocate and punching holes obey the seals too (memfdtest).
* **Exe pin** (`memfd_exe_take`): for a served file the pin is a second open-file slot (`Serve::dup_file`); fexecve,
  `execve(/proc/self/fd/N)` and `/proc/self/exe` reopen through it. `Serve` also reopens an `O_TMPFILE` inode by its
  `<dir>/#tmpfile:<ino>` path (used by `/proc/self/fd/N`).
* **Fault-around**: a write fault of a shared mapping of a memory-backed file maps the window's neighbours writable
  at once (`FastFs::wfault_around`, each neighbour through `page_mkwrite`).
* **Measurement** (x86_64 KVM, same boot type, best of 5 x 300, 1 MiB): memfd on VMO pool vs memfs:
  create+ftruncate+close 5.0 vs 5.6 us; +mmap/munmap 5.4 vs 8.7; read-fault 256 pages 118 vs 160;
  create+ftruncate+mmap+fault 117 vs 228; wl_shm pattern 169 vs 315 us. memfs is ~1.9x slower (per-page page-cache
  insertion, charge and dirty bookkeeping against raw frames installed at map time), so memfd stays on the pool by
  default: no regression allowed. memfdtest (incl. new per-seal cases) passes with `memfd.memfs=1`.
  Next step to switch the default: populate the whole mapping window (or batch charge/insert) on first fault.
* **vfstest**: raw `umount2` was syscall 166 (umask on aarch64); now `SYS_UMOUNT2` per arch. New `fsctx_many_live`
  keeps 200 fsmount'd tmpfs instances live (files isolated, `sb_count` grows by 200, drops back after umount).
* **Still on `TMP_FILES`**: the built-in `/tmp`, `/run`, `/dev/shm` (POSIX shm, wl_shm named files) pools and
  memfds while `memfd.memfs` is off, TmpFile directories, mmap of pool files via `TMP_VMOS`, dma-buf export nodes.
  POSIX shm (/dev/shm) onto memfs was not started.

## Lane memfs2d (2026-12-10): mount-table limits

* The x86 mnttest failures after the f2fs merge (writes failing EIO on tmpfs, order dependent) and vfstest `fsctx_many_live`
  were one bug: `fscore::fast`'s table held 2048 slots that are never reused (so a page-cache key can outlive its mount), one
  per mount binding. With every tmpfs mount now a memfs, the budget ran out; `sb_bound` then returned None and `MemFs::write`
  answered EIO. The table is now chunked (512 slots per chunk, 4096 chunks, allocated on demand) and `latest(port)` walks a
  per-port hash chain (`head[port % 1024]`, `Slot::prev`), so lookups stay O(1) however many dead slots there are.
  Since 2026-12 (`fast/slots.rs`) the place of a mount that is gone is used again once 1024 younger ones are gone too: chains and
  `port_ino_of_key` no longer get longer with every mount since boot, and the limit is 262144 mounts at a time.
* vfs `MOUNTS` (legacy mount entries) is a growable `Vec` (it was a fixed 128 and silently dropped registrations when full); a mount reserves its slot
  with `mount_slot` before it makes anything and gives it to `register_mount`.
* With `tmpfs.memfs=0`, `rmdir` of a pool-tmpfs instance root answers EBUSY like a mount point.

## Lane memfsperf (2026-12-10): data-path performance

Regression found by perfab (fs group, quiet x86_64 KVM, 5 reps, L only, `tmpfs.memfs=0` vs `=1` on the same build): the shared
page-cache paths pinned every page they touched. A pin is a `PAGE_REFS` BTreeMap insert plus remove (allocation, tree walk,
bitmap) per page per call, and a 4 KiB `pread` took 4.8 us against 1.5 us on the old pool (Linux 1.0 us).

Changes (all in the shared cache, so f2fs on fscore benefits too):
* `pagecache::read_copy` + `filemap::read_ex`: cached bytes are copied into an 8 KiB kernel bounce buffer under ONE cache-lock hold, then
  moved to the user with no lock held (a user copy may fault, so it cannot run under the lock). No pins on the cached read path.
* `pagecache::write_copy`: a write to a cached page bounces the user bytes, then copies into the frame and marks it dirty under one lock
  hold; a freshly filled page is dirtied by `dirty_run` instead of pin + `mark_dirty` + unpin. A new page no longer zeroes the span the
  copy overwrites.
* `pagecache::lookup_run`: the read-only fault-around neighbours of a cached mmap fault are looked up in one cache-lock and one
  `PAGE_REFS` hold.
* memfs: `readdir` without building an `Entry` for non-plus reads, one shared `Arc<[u8]>` name per dirent, no ACL key allocation on
  xattr-less parents.

perfab, tmpfs rows, L only (old pool `tmpfs.memfs=0` | memfs before | memfs after):

| row | old pool | before | after |
|---|---|---|---|
| randread_4k_cached | 1483 ns | 4846 ns | ~900 ns (Linux 980) |
| seqread_cached | 13.0 GB/s | 6.9 GB/s | ~10 GB/s |
| mmap_fault_cached | 106 ns | 394 ns | ~350 ns |
| getdents_10k hot | 35 ns/entry | (244) | ~100 ns/entry |
| create_unlink_t1 / t4 | 5.3 / 18.6 us | 12.6 / 44 us | 11.2 / 42 us |
| copy_rw | 5.3 GB/s | 2.3 GB/s | ~2.9 GB/s |
| open_close_t1, stat_hot_t1 | 2.9, 2.7 us | 4.5, 3.4 us | 4.5, 3.3 us |

Still behind the old pool: create/unlink, open/close and stat (+0.6 to +6 us per path operation, spent above `MemFs` in the vfs to
`Serve` dispatch: memfs's own `lookup`/`open`/`create` are a mutex and a few BTree operations), mmap fault (per-page `PAGE_REFS` insert for
each mapped cache frame; the old VMO hook mapped frames with a cheaper reference), copy/write of new pages (`make_room`, `begin_fill`,
`alloc_run`, `end_fill` are four cache-lock holds per new page). mmap is still faster than Linux (993 ns). Next steps: a pagecache page
reference that does not live in a BTree, a batched fill for sequential writes, and a profile of the `Serve` path with `tmpfs.memfs=1`.

`memfstest` had 5 failures on main (766ad527), fixed by lane memfsfix (below).

## Lane memfsfix (2026-12-10): coverage hole + 5 real failures

* Coverage: `memfstest` ran its memfs-only cases only with an explicit `tmpfs.memfs=1` on the command line, so the farm (default
  boot, memfs ON since memfs2) silently skipped them. It now treats memfs as ON unless `tmpfs.memfs=0` is on `/proc/cmdline` (same
  parse as `memfs_server::set_cmdline`); `--cmdline tmpfs.memfs=0` still runs the pool path with the generic cases only.
* `seek_data_sees_mmap_store` / `st_blocks_counts_mmap_pages`: a write fault on a sparse shared mapping mapped its fault-around
  neighbours writable through `page_mkwrite`, which CHARGES the page, so the whole window became data. Neighbours now go through a
  non-charging hook (`FastFs::page_wnear` -> `MemFs::page_charged`, mm `file_wnear_ok`): writable at once only when the page is
  already charged; only the faulting page is charged (Linux tmpfs: only touched pages are allocated).
* `umount_ebusy_with_mapping` / `umount_ebusy_with_cwd` / `umount_after_unmap` were NOT a cascade: since memfs2 every tmpfs mount is an
  alias/mount-namespace mount of a hidden instance, so `sys_umount2` never reached `memfs_server::unmount` (its busy check) and
  `vfs::alias::remove` / `vfs::mnt::umount` just dropped the mount. Now the last mount of an instance (`sb_refs` equals the mounts
  of it in this namespace) is EBUSY without MNT_DETACH while a file is open, a mapping pins an inode, or a task's cwd is
  inside (`memfs_server::sb_busy`, `vfs::alias::tmpfs_sb_at`, `vfs::mnt::sole_sb_at`). A cwd or root inside is checked for every
  mount of the instance since the migration step below; open files only for its last mount.

## Migration step (2026-12-23): cheaper shared faults, built-in trees, umount

Not measured yet, so both knobs below stay off by default.

* **Shared faults.** A fault of a shared mapping that missed the page cache read its window twice through buffers (64 KiB zeroed,
  filled through an 8 KiB bounce, then thrown away: a shared mapping maps the cached frames). It now only fills the cache
  (`mm::vmm::file_fill` -> `FastFs::fault_fill` -> `filemap::populate`); without memory, or when somebody else fills the page, the
  old read follows. The fill counts as a fault, so it may exceed the cache cap, as a mapping must.
* **Write faults.** The neighbours of a write fault are looked up, allowed (`FastFs::pages_wnear`, a bit per page) and dirtied as one
  run: three lock holds a window, not four a page.
* **Memfds** (`memfd.memfs=1`): the whole window of a write fault is charged at once. Its pages are in the cache already, so one
  fault serves 32 pages (`FastFs::fault_window`), as many as one of the pool did. `st_blocks` and SEEK_DATA of a memfd then show the window as data, as large folios do on Linux. Files
  with a name are charged by the page, as before.
* **Mapping the filled pages** (2026-12-25, not measured yet): the second half of the fault looks the neighbours up, asks for them
  and dirties them as one run too, and with `mm.farun=1` writes their page-table entries as one run, writable ones included. New
  zeros of a file in memory are no longer cleaned out of the data cache (aarch64); an executable mapping cleans its pages itself.
  The first mapping of a file asks for its name with a small buffer first.
* **The first half as well** (2026-12-27, not measured yet): a shared mapping of a memfd notes when it is made how many pages a
  fault wants (`FaState::wide`; the mount is not looked up again for each fault). A fault of it takes the faulting page and its neighbours as one run,
  for reads and writes, whether they were cached or have just been filled: one cache lookup, one `pages_wnear`, one dirty mark. If
  the faulting page itself is refused (seal, read-only mount, truncated, no space), nothing is mapped and the single-page path gives the reason.
  Read faults of cached pages map 32 pages too, not `mm.fawin`; MADV_RANDOM still maps one. The mapping's `/memfd:` name is taken from the instance directly.
* **Cheaper maps and first faults** (2026-12-28): with `memfd.memfs=1` a Pi 5 needed about 30 % more than the pool for the first
  touch of a memfd and 24 to 33 % more for a map, touch and unmap of two pages. What changed:
  * The page-table entries of such a mapping are always written as one run, whatever `mm.farun` says (26 -> 4 us for 32 pages).
  * On aarch64 the zeros of a memory file are taken and zeroed page by page, not as one long run (88 -> 70 us for 32 pages). On
    x86_64 the run is faster and stays (`PageStore::zero_singly`).
  * The kernel's registration of a mapped memfd outlives its last mapping while the memfd is open (`FastFs::keep_pin`, at most
    1024 without a mapping), so the next `mmap` finds it. The last close drops it (`fscore::fast::pinned_closed`).
  * The mapping keeps the page-cache key (`FaState::key`), and a store to pages that are all dirty already does not ask memfs
    again (`pagecache::lookup_run_store`). This rests on "a dirty page of a memfd is charged", so a punched hole gives its charge
    back before its pages leave the cache.
  * The bitmap of written pages of a VMA has its first word in place (`mm::words::Words`), without a heap allocation.
* **Built-in trees** (`tmpfs.builtin=all`, or a list of `tmp`, `shm`, `run`): at boot, before any program, each named tree gets a
  memfs instance as an alias mount over the pool's root; `/run/user` is a directory of `/run` then. The mount tables show the
  instance only. `mount -t tmpfs` onto such a tree still only sets its flags. The kernel's own pool files are not affected: dma-bufs
  and `/proc` snapshots never have a name, `/tmp/memfd:NAME` names the pool directly.
* **umount** of a tmpfs is EBUSY while a task of the same mount namespace has its cwd or root inside, whatever other mounts the
  instance has; a cwd of another namespace with the same text no longer counts. A cwd or root set before
  the mount was made lies below it and does not count either (`sched::cwd_or_root_in`). Open files and mappings, those of the
  pool too (`VmaRegion::via`), hold the mount they were opened through.
* **Still on the pool:** memfds and the built-in trees by default, and dma-buf exports and `/proc` snapshots always. Those two use the
  pool as a table of open files only: slots without a name, found by descriptor. With both knobs on nothing
  a program names is in the pool, so what users keep in /tmp does not limit it. A table of their own would be the same
  code again, so what goes away with the defaults is the name index of `tmppool.rs`, not the slots.
* **To flip the defaults:** `runtests.py <arch> <tag> --suite memfsall`, then `/bin/memfdbench` with `memfd.memfs=0` and `=1` on
  the same build (create+mmap+fault and the wl_shm pattern must not be slower), on both architectures. Each cell also with
  `mm.farun=1`: if only that one is level, both defaults change together.

## Less work per read, overwrite and fsync (2026-12-23)

Written from reading the hot paths, not measured yet. What a call no longer does:

* **Cached reads over 8 KiB, with `fscore.readpin=2`** (off by default until it is measured). They take the page-cache lock once per
  8 KiB and copy every byte twice (`read_copy` into a buffer, then to the program). With the option, files in memory pin up to 64
  pages in one lock hold and copy once; pages that lie one after the other are a single copy (`filemap::read_ex`). `1` does the
  same for all file systems. It needs the reference array (`mm.prefarr`, on by default).
  No page is brought in while the pins are held: a thread that sleeps in that fault can be removed there with its process, and
  the pages would stay pinned for good. An absent page of the reader ends the copy, the pins go, and the next 8 KiB take the
  buffer, which brings the page in; then the read pins again (since 2026-12-30; before, the whole rest took the buffer). Each time
  the pins bring no more than 8 KiB the part that takes the buffer doubles, so a buffer that is absent as a whole costs a few pins. The size of a file in memory is read again after the pins, so a read beside a truncate ends at the new end.
* **An overwrite inside one cached page** asks for the size and copies in one lock hold, not two (`filemap::write_pages`).
  That is every policy, f2fs too.
* **A read of cached bytes** (at most 8 KiB, or any length without `fscore.readpin`) no longer asks the page cache for the file's size
  first: one lock hold less per call, two become one for a 4 KiB read (`filemap::read_ex`). Every policy.
* **`drop_caches` leaves the names and attributes of a tmpfs in the cache**, as Linux does (it holds every dentry of a tmpfs), so
  `stat_cold` finds them there. A shortage of memory still frees them.
* **Overwrites of cached pages, with `fscore.onecopy=1` or `=2`** (off by default until it is measured). Built-in file systems
  copy each part to a 4 KiB buffer and from there to the page, under the page-cache lock (`write_copy`). `1` pins the page and copies
  once with no lock held, for two lock holds (pin, dirty); modules always do this. Files in memory stay with the buffer.
  `2` copies once under that lock (`pagecache::write_with`), files in memory too: least work, but the lock of the whole cache is held
  while the program's memory is read. No fault is resolved in either copy: when a page of the source is absent, the part goes
  through the buffer.
* **fsync of an open file** is answered before the credentials are fetched and the mutation dispatch runs (`Serve::handle`).

Measure, both architectures, main against the branch, and `fscore.readpin=2` against the default on the same build:
`FSROWS="seqread_cached seqread_cold randread_cached write_fsync copy" scripts/perfab/perfab.sh --groups fs` (rows `fs_tmpfs/*`;
`fs_f2fs/*` must stay within 2 %). For `fscore.onecopy=`, 0 against 1 against 2 through `PERFAB_L_CMDLINE`:
`FSROWS="overwrite256 overwrite4k overwrite4k4 overwrite64k copy" scripts/perfab/perfab.sh --groups fs`; `overwrite_4k_t4` shows what
the longer lock hold of `2` costs.
