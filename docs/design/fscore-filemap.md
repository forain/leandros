# fscore::filemap (lane filemap, 2026-12-09)

> **Record.** Built. Current description: [fscore](../servers/fscore.md).

`servers/fscore/src/filemap.rs` is the generic page-cache I/O of every filesystem (fscommon.md lane 7).
It sits on a `PageStore` (the cache) and the filesystem's `AddressSpaceOps`; the page-cache key stays
`fast::key_of(sb, ino)` (24-bit sb over 40-bit ino) and the immutable-slot rules of `fast.rs` are untouched.

* **PageStore** = the cache primitives (`pin_run`, `begin_fill/end_fill/abort_fill`, `truncate`, `mark_dirty`,
  `take_dirty/writeback_done`, ...). `kstore::KStore` (feature `kstore`, on in xfs) maps it 1:1 onto
  `mm::pagecache`; `memstore::MemStore` is a heap implementation with the same FILLING / stale / pin / dirty-seq
  semantics for host tests (and the executable spec for the trait).
* **Read** (`read`, `read_ex`, `fault`): hit path copies pinned frames with no fs lock; a miss fills a run
  (store readahead window 16, doubling on sequential misses up to `RA_MAX` = 256 pages) through
  `AddressSpaceOps::read_run(ino, off, buf)` (default: `read_pages` page by page; xfs overrides with its extent
  reader). Pages inside `size` that the fs returns nothing for read as zeros (holes, data still dirty). No cache
  room / no key / cache disabled: uncached read straight from the fs. `fault` = read of one page with
  `over_cap_ok` (a mapping must cache).
* **Write** (`write`) by `FsInfo.wpolicy`:
  `Through` = bounce, `write_through`, then `update_cached` patches cached pages and the size is noted (`note_grown_if`);
  `Back` = `write_begin` reservation, pages filled (read-modify-write only for partial pages inside the old
  file; full overwrites and pages past the old EOF are zero-filled), copied, `mark_dirty` (a page that left the
  cache between pin and mark is redone); `Memory` = same without any fs read, never written back.
  The caller (holding the inode `io_lock`) stores the new size/time; `write` keeps the cache's size ahead of
  fills. A faulting user source rolls the cache size back to what landed.
* **Truncate** (`truncate`): every page past EOF is dropped, dirty or not (a mapping keeps its detached frame),
  the new tail is zeroed, fills in flight are doomed; `invalidate_range` flushes dirty pages first then drops the
  file's cache (fallocate PUNCH/COLLAPSE, remote invalidate). Writeback clips each page to the cache size and
  skips pages gone since `take_dirty`; the fs `writepages` must also clip to its own i_size under its lock.
* **Size and truncate** (card pagecache-truncate-race-tests): the size a reader brings along may be from before a truncate, and
  a page cached past EOF would be mapped without SIGBUS. So a reader never gives the cache a size of its own:
  `settle_size` reads the file's shrink counter (`PageStore::shrink_seq`, moved by every `truncate` and `drop_file`, also for
  untracked files), asks the file system (`AddressSpaceOps::cur_size`) and stores the answer with `set_size_if`, which
  refuses when the counter moved. `write_through` tells the end of its write the same way (`note_grown_if`). File systems
  without `cur_size` keep the caller's size. A FUSE truncate takes the inode's gate like an append; f2fs and tmpfs
  hold their own lock around the size change and the cache truncate.
* **Writeback / errors**: `writeback_pass(lo, hi, max, mapped)` batches `take_dirty_from`, `mkclean` (write-protects
  mapped PTEs), calls `writepages` once per inode with contiguous-sorted `DirtyPage`s. On error the pages are
  marked clean and the errno is recorded in the inode's `Mapping.err` (`ErrSeq`, Linux errseq semantics: each
  open file samples at open and sees each later error once on `fsync`/`msync`); EAGAIN keeps pages dirty and
  records nothing. `fsync` = writeback of the file (mapped pages too) + `FileOps::fsync` + errseq check.
  A pass writes every page that was dirty when it began, once, and ends whatever others dirty meanwhile (Linux tags
  the pages first): it only moves forward in (file, page) order, leaves out files that became dirty after its start
  (`wb_epoch`, per file) and stops in a growing file at the size it had when the pass came to it. `writeback_all`
  (sync, fsync, umount) repeats it only for pages the filesystem deferred. A caller that is about to refuse writes
  (f2fs remount read-only) must look for pages dirtied since; that remount is EBUSY unless no page becomes dirty
  for 10 ms.
  A piece that fails is tried page by page, so a bad page costs only itself. A device that keeps failing (3 errors in a
  row, or 1 s; not ENOSPC and the like) ends the pass and the untried pages stay dirty: fsync and the flusher leave them so,
  while umount, the dirty throttle and reclaim go on, page by page as long as anything can be written; a device that writes
  nothing in 3 passes is dead and gets one attempt per piece, whose pages are given up, so they end.
  Going read-only is EBUSY while a file of the mount is mapped shared and writable by any process
  (`sched::shared_writable_in`, a walk over the address spaces). `mount -o remount,ro,f2fs_ro=force` (f2fs; the installer and
  init's shutdown use it) switches anyway: the dirty pages are written and write-protected, and a store from then on is
  a SIGBUS until the mount is read-write again.
  Because a pass does not wait for a clean file, whoever drops pages after a write-back drops only the clean ones
  (`invalidate_clean_range`; `invalidate_range` repeats both up to 8 times and leaves what a writer keeps dirty).
  `worker_step`/`worker_loop` are the per-mount writeback worker body (the kernel thread that runs it lands
  with the first writable user, f2fs2/xfs writer).
* **Dirty throttle** (`balance_dirty`, at the start of each Back write and on cache-full): above
  `dirty_limit` (kernel: cap/4) the writer runs bounded writeback itself (8 rounds, stops at the first round
  without progress), never waits for another thread, so it cannot deadlock under memory pressure.
* **xfs** (read-only): `pc_read` is now `filemap::read` with an `AddressSpaceOps` adapter over the extent
  reader (`XfsAs`); pread, `fault_page`, `exec_read` and `Serve::read_at` all share `filemap::read` (xfs faults are plain reads of one page; `filemap::fault` is the cache-must-hold variant for writable filesystems).
* **Open edges**: Memory pages rely on the store not evicting dirty pages (`mm::pagecache` does not reclaim
  dirty pages); the dirty count/limit are global, not per superblock; `invalidate_range` drops the whole
  file's cache, not just the range; exec-mapped pages are not `sync_icache`d after a Back write (the store's
  `update_cached` does for Through).
* Tests: `servers/fscore/tests/filemap.rs` (13: readahead window, uncached, each policy, truncate/regrow
  no-stale, errseq per fd, throttle incl. no-progress, fault/mkwrite, invalidate, worker loop, 5-thread
  read/write/truncate/worker with frame-leak check; since then more, stale readers beside truncates among them). Run:
  `cargo test --target x86_64-unknown-linux-gnu --test filemap` in `servers/fscore`.

O_DIRECT (alignment, iomap plan, f2fs/xfs direct paths): see fscore-odirect.md.

## Shared file mappings (lane sharedmap, 2026-12-11)

State of `mmap(MAP_SHARED)` on a mounted file system, by case:

| open mode / prot | file system | mapping |
|---|---|---|
| `O_RDWR`, any prot | f2fs, tmpfs/memfs (everything that `FastFs::can_map`) | `map_shared_file`: every page is the page-cache frame (`mm::pagecache`), read-only until the first store; the write fault runs `FastFs::page_mkwrite` (SIGBUS = refused), marks the page DIRTY and maps it writable. |
| `O_RDONLY`, `PROT_READ` | f2fs, xfs (read-only), memfs | demand-paged `map_private_file`: the same cache frame mapped read-only, so it stays coherent with write(2) (write-through) and with stores of other shared mappers; it can never be written: `mprotect(PROT_WRITE)` is EACCES (`MAP_NOMAYWRITE`). |
| `MAP_PRIVATE` | all of the above | cache frame read-only, COW on the first store; later write(2)s show through on pages the mapping never stored to, as on Linux. |
| any | FUSE | the same cache frames, plus a per-mapping open handle (see "FUSE shared mappings"); DIRECT_IO files: shared ENODEV, private eager copy. |
| any, `pcache=0` | all | eager private copy (the A/B knob). |

Write-back of a dirty shared page: `msync(MS_SYNC)`, `fsync`/`fdatasync`/`syncfs`/`sync`, munmap + the background task. The file
system takes the dirty batch (`pagecache::take_dirty_from`), write-protects the page in every address space
(`sched::wrprotect_cache_all`, no reverse map), writes it through its `AddressSpaceOps::writepages` and `writeback_done`s it, so a later
store faults again and re-dirties. Truncate / punch hole drop the cached pages (`pagecache::truncate` / `invalidate_range`) and the
fault path returns SIGBUS for a page wholly past EOF (`MAP_EOF_SIGBUS`), zeros for the tail of the EOF page. A page cached only because
a hole was read through the mapping owns no block: st_blocks and SEEK_DATA see only stored pages.

A writable `MAP_SHARED` of a mapping-capable file system whose inode cannot be registered (table full / key unrepresentable) fails with
ENOMEM; it no longer degrades silently to a private copy.

### FUSE shared mappings (lane fusemmap, 2026-12-11)

A FUSE file maps like any page-cache file: `FastFs::can_map` is true for REMOTE file systems, `ino_of` names the inode, the
fault reads through `FileOps::read_file` (`filemap::read` over the FUSE `AddressSpaceOps`, FUSE_READ with readahead; the
fault sleeps for the daemon, the fault plan runs it outside the address-space lock), a store faults `page_mkwrite` (default
true), marks the cache page dirty and maps it writable. Because a mapping outlives its descriptor and a daemon needs a handle
(`fh`) for READ/WRITE, the mmap registry entry of a REMOTE mount keeps **an open handle of its own**: sys_mmap asks the mount
for a second open-file slot (`FastFs::hold_open` = `Serve::dup_file`) with the daemon's handle of the descriptor: as on Linux
there is no other FUSE_OPEN, mmap(2) does not wait for the daemon, and the last of the slots to close sends the RELEASE (a
shared writable mapping replaces a read-only hold). That slot is the "`ff` held by the VMA" of Linux: faults read
through it, `FuseFs::writer_of` finds it for write-back after every descriptor is closed, and it is closed (dirty pages
written, RELEASE) only once the last VMA of the inode is gone. munmap/exit run in contexts that cannot sleep for the daemon, so
the close is queued (`MAP_HOLD_DROP`) and done by the `fuse-flush` kernel task (100 ms) and by umount before its EBUSY check
(a mount with live mappings is busy, as on Linux).

Write-back of mapped FUSE pages: `msync(MS_SYNC)` = `FileOps::fsync` through the hold (`filemap::writeback` with mapped=true,
write-protect, FUSE_WRITE with `writer_of`, then FUSE_FSYNC); `fsync`/`close` flush as before; the `fuse-flush` task calls
`sync_fs` of every REMOTE mount every 5 s for pages that were already dirty at the previous round (Linux's dirty_expire
spirit); unmount writes everything. The f2fs page-cache task only takes f2fs keys now (it used to take every dirty page and
fail it for other mounts). The task is generic (`fscore::serve::all()` + `SuperOps::sync_fs`), so FUSE=m needs no new ABI slot:
the module only supplies `dup_file`'s `open`, `read_file`, `fsync`, `sync_fs` that the v3 ABI already has.

Coherence: `KStore::invalidate_range` / `invalidate_clean_range` (open without KEEP_CACHE, AUTO_INVAL_DATA, NOTIFY_INVAL_INODE,
hole punch) now also unmap the invalidated pages from every mapping of the file (`sched::zap_cached_key_all`, only when the
file has registry users and the context can sleep): a mapping must not keep a frame the cache dropped, or two mappers would
diverge. A private mapping keeps the pages it already copied. ftruncate zaps through the registry (SIGBUS past EOF) as for f2fs.

Open flags: a `FOPEN_DIRECT_IO` file is `ENODEV` for `MAP_SHARED` (Linux: only with `FUSE_DIRECT_IO_ALLOW_MMAP`; INIT offers INIT_EXT + flags2, and when the daemon accepts it
`OpenFlags::DIO_MMAP` is set on such files and they map through the page cache like any other) and a `MAP_PRIVATE` map of a
DIRECT_IO file without it stays the eager copy (its reads bypass the cache). msync(MS_ASYNC) writes the dirty mapped pages back
(`fast::flush_file`, no FUSE_FSYNC). `keep_cache`: an open without it drops the cached pages first (dirty ones written), which now also unmaps them, so the
second opener sees the first mapper's stores. Executables are demand-paged like a private mapping: the image keeps the handle that exec
opened (`mmap_file_adopt`), the dynamic loader one of its own. Only a DIRECT_IO file without `FUSE_DIRECT_IO_ALLOW_MMAP` is
still read whole at exec. A daemon that dies under a running program gives that program SIGBUS at its next fault, as on Linux.

Read-only descriptors (every file system): a `MAP_SHARED` mapping of a descriptor opened `O_RDONLY` carries
`mm::vmm::MAP_NOMAYWRITE` (Linux clears VM_MAYWRITE) and `mprotect(PROT_WRITE)` on it is `EACCES`; `MAP_PRIVATE` can still be made
writable (copy on write).

Tests: `pcachetest` cases `mmap_coherent`, `mmap_clean`, `mmap_fork`, `truncate`, `shared_two_procs`, `munmap_fsync_private`,
`truncate_sigbus`, `seek_after_mmap` (f2fs root); `memfstest` mmap cases (tmpfs); `xfsrotest` (read-only mapping of the factory images); `pcachetest` `mprotect_eacces` (f2fs + tmpfs); `fusetest` phase 5 `fuse5_*` (FUSE, keys `fuse` / `fusemod`);
`sync_hot_pages` (sync under a writer that never stops); the crash half (store + msync / munmap + fsync, then power cut and verify) is `pagecache-crashtest.py`.
