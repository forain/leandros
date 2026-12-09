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
