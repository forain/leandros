# fscore::filemap (lane filemap, 2026-12-09)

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
  `Through` = bounce, `write_through`, then `update_cached` patches cached pages and the size is noted;
  `Back` = `write_begin` reservation, pages filled (read-modify-write only for partial pages inside the old
  file; full overwrites and pages past the old EOF are zero-filled), copied, `mark_dirty` (a page that left the
  cache between pin and mark is redone); `Memory` = same without any fs read, never written back.
  The caller (holding the inode `io_lock`) stores the new size/time; `write` keeps the cache's size ahead of
  fills. A faulting user source rolls the cache size back to what landed.
* **Truncate** (`truncate`): every page past EOF is dropped, dirty or not (a mapping keeps its detached frame),
  the new tail is zeroed, fills in flight are doomed; `invalidate_range` flushes dirty pages first then drops the
  file's cache (fallocate PUNCH/COLLAPSE, remote invalidate). Writeback clips each page to the cache size and
  skips pages gone since `take_dirty`; the fs `writepages` must also clip to its own i_size under its lock.
* **Writeback / errors**: `writeback(lo, hi, max, mapped)` batches `take_dirty`, `mkclean` (write-protects
  mapped PTEs), calls `writepages` once per inode with contiguous-sorted `DirtyPage`s. On error the pages are
  marked clean and the errno is recorded in the inode's `Mapping.err` (`ErrSeq`, Linux errseq semantics: each
  open file samples at open and sees each later error once on `fsync`/`msync`); EAGAIN keeps pages dirty and
  records nothing. `fsync` = writeback of the file (mapped pages too) + `FileOps::fsync` + errseq check.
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
  read/write/truncate/worker with frame-leak check). Run:
  `cargo test --release --no-default-features --target x86_64-unknown-linux-gnu --test filemap` in `servers/fscore`.

O_DIRECT (alignment, iomap plan, f2fs/xfs direct paths): see fscore-odirect.md.

## Shared file mappings (lane sharedmap, 2026-12-11)

State of `mmap(MAP_SHARED)` on a mounted file system, by case:

| open mode / prot | file system | mapping |
|---|---|---|
| `O_RDWR`, any prot | f2fs, tmpfs/memfs (everything that `FastFs::can_map`) | `map_shared_file`: every page is the page-cache frame (`mm::pagecache`), read-only until the first store; the write fault runs `FastFs::page_mkwrite` (SIGBUS = refused), marks the page DIRTY and maps it writable. |
| `O_RDONLY`, `PROT_READ` | f2fs, xfs (read-only), memfs | demand-paged `map_private_file`: the same cache frame mapped read-only, so it stays coherent with write(2) (write-through) and with stores of other shared mappers; it can never be written (an later `mprotect(PROT_WRITE)` gives a COW private page, not Linux's EACCES). |
| `MAP_PRIVATE` | all of the above | cache frame read-only, COW on the first store; later write(2)s show through on pages the mapping never stored to, as on Linux. |
| any | FUSE (`can_map == false`) | eager private copy (see below). |
| any, `pcache=0` | all | eager private copy (the A/B knob). |

Write-back of a dirty shared page: `msync(MS_SYNC)`, `fsync`/`fdatasync`/`syncfs`/`sync`, munmap + the background task. The file
system takes the dirty batch (`pagecache::take_dirty`), write-protects the page in every address space
(`sched::wrprotect_cache_all`, no reverse map), writes it through its `AddressSpaceOps::writepages` and `writeback_done`s it, so a later
store faults again and re-dirties. Truncate / punch hole drop the cached pages (`pagecache::truncate` / `invalidate_range`) and the
fault path returns SIGBUS for a page wholly past EOF (`MAP_EOF_SIGBUS`), zeros for the tail of the EOF page. A page cached only because
a hole was read through the mapping owns no block: st_blocks and SEEK_DATA see only stored pages.

A writable `MAP_SHARED` of a mapping-capable file system whose inode cannot be registered (table full / key unrepresentable) fails with
ENOMEM; it no longer degrades silently to a private copy.

### FUSE stays on the copy path

A FUSE page fault could sleep for the daemon (the fault plan runs the read outside the address-space lock, so sleeping itself is
allowed), but three things keep `can_map` false: (1) FUSE_READ/FUSE_WRITE need a file handle (`fh`) and the kernel's fault/writeback
entry points are per inode, so a mapping would have to keep an open handle alive after `close(2)` (Linux holds a `struct file` per
VMA) and `writer_of` finds none then; (2) the mapped dirty pages of a FUSE inode are not wired into the background flusher
(only f2fs's `writeback_tick` and `filemap::writeback_sb` for the generic path), so msync/fsync/munmap would have to be the only
write-back points and an unmount with live mappings would drop data; (3) a daemon that maps its own mount deadlocks (as on Linux, but
without the VMA-held handle that lets the daemon's own writeback proceed). Revisit together with the filemap-based FUSE flusher.

Tests: `pcachetest` cases `mmap_coherent`, `mmap_clean`, `mmap_fork`, `truncate`, `shared_two_procs`, `munmap_fsync_private`,
`truncate_sigbus`, `seek_after_mmap` (f2fs root); `memfstest` mmap cases (tmpfs); `xfsrotest` (read-only mapping of the factory images);
the crash half (store + msync / munmap + fsync, then power cut and verify) is `pagecache-crashtest.py`.
