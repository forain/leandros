# fscore design: page cache I/O, file mappings and O_DIRECT

`fscore::filemap` ([`servers/fscore/src/filemap.rs`](../../servers/fscore/src/filemap.rs)) is the one implementation of cached file I/O: read with readahead, the three write policies, truncate, write-back with error reporting and the dirty throttle. File mappings map the frames of the same cache, and `O_DIRECT` goes around it by one alignment rule. All of it is built and in use by every file system. This page records the rules and the reasons; the overview is [fscore](../servers/fscore.md).

Related records: [`Serve`](fscore-serve.md), [mount API](fscore-mount.md), [memfs](fscore-memfs.md), [synthetic trees](fscore-synth.md), [/proc](fscore-procfs.md), [range operations](fs-range-ops.md).

## Parts

- **`PageStore`** is the cache as a trait (`pin_run`, `begin_fill`/`end_fill`/`abort_fill`, `truncate`, `mark_dirty`, `take_dirty`/`writeback_done` and so on). `kstore::KStore` maps it onto the kernel's `mm::pagecache`. `memstore::MemStore` is a heap implementation with the same rules; the host tests run on it, so it is also the executable specification of the trait.
- **`AddressSpaceOps`** is what a file system supplies: `read_run`, `writepages`, `write_through`, `write_begin`, `cur_size`, `iomap_begin`.
- **The key** of a page is `fast::key_of(sb, ino)`: 24 bits of superblock id over 40 bits of inode number. An inode number of 2^40 or more has no key and its file is not cached.

## Read

A hit copies from the cached frames with no file-system lock. A miss fills a run through `read_run`: the window starts at 16 pages and doubles on sequential misses up to `RA_MAX` (256 pages, 1 MiB); a random miss reads just the request. Pages inside the size for which the file system returns nothing read as zeros (holes). Without cache room or without a key the read goes straight to the file system. `fault` is a read of one page that may exceed the cache cap, because a mapping must have its page cached.

A cached read takes the cache lock once and copies through an 8 KiB kernel buffer, then to the program with no lock held: a copy to user memory may fault and must not run under the lock. It does not pin pages, because a pin per page per call was the largest cost of a small read. On x86_64 a read over 8 KiB pins up to 64 pages in one lock hold and copies once; it takes 19 to 37 % less time there. On aarch64 the same took up to 22 % more, so it always uses the buffer. Where the program's page is absent, the next 8 KiB go through the buffer and the read pins again; that part doubles while pins bring no more than 8 KiB. No page of the program is brought in while pins are held: a thread that sleeps in that fault can be removed with its process, and the pages would stay pinned for good.

## Write

`FsInfo.wpolicy` selects one of three policies:

| Policy | What a write does | Used by |
|---|---|---|
| `Through` | writes to the file system (`write_through`), then patches the cached pages | f2fs, overlay, read-only xfs, FUSE without `WRITEBACK_CACHE` |
| `Back` | reserves (`write_begin`), copies into cache pages and marks them dirty; write-back calls `writepages` later | xfs read-write, ext4 and FAT read-write, FUSE with `WRITEBACK_CACHE` |
| `Memory` | the same without any read from the file system; pages are never written back | memfs |

A partial page inside the old file is read before it is modified; full overwrites and pages past the old end are zero-filled. A page that left the cache between pin and mark is done again. The caller holds the inode's `io_lock` and stores the new size and time. A faulting source rolls the cache size back to what landed.

Overwriting a cached page copies through a 4 KiB buffer under the cache lock. `fscore.onecopy=1` pins the page and copies once with no lock held (modules always do this); `=2` copies once under the lock. Neither resolves a fault in the copy: when a source page is absent, that part goes through the buffer. The default is `0`.

## Size and truncate

`truncate` drops every page past the end, dirty or not (a mapping keeps its detached frame), zeroes the new tail and dooms fills in flight. `invalidate_range` (hole punch, remote invalidation) writes dirty pages and then drops the clean pages of the range; a page that a writer keeps dirty through 8 rounds stays. Whoever drops pages after a write-back drops only clean ones (`invalidate_clean_range`), because a pass does not wait for a file to become clean.

**A reader never gives the cache a size of its own.** The size a reader brings may be from before a truncate, and a page cached past the end would be mapped without `SIGBUS`. So `settle_size` reads the file's shrink counter (`PageStore::shrink_seq`, moved by every truncate and drop), asks the file system (`AddressSpaceOps::cur_size`) and stores the answer with `set_size_if`, which refuses when the counter moved. A write-through tells the end of its write the same way (`note_grown_if`).

## Write-back and errors

- **A pass** (`writeback_pass`) takes a batch of dirty pages, write-protects them in every mapping and calls `writepages` once per inode with the pages sorted. It writes every page that was dirty when it began, once, and ends whatever others dirty meanwhile: it moves forward in (file, page) order only, leaves out files that became dirty after its start (`wb_epoch`) and stops in a growing file at the size the file had when the pass came to it. `writeback_all` (sync, fsync, unmount) repeats it only for pages the file system deferred.
- **Errors follow Linux errseq.** A failed page is marked clean and the error is recorded in the inode's `Mapping.err`; each open file samples the sequence at open and sees each later error once, on `fsync`, `msync` or `close`. Marking the page clean loses the data, as on Linux, but memory pressure can never wedge on it. `EAGAIN` keeps the pages dirty and records nothing.
- **A bad page costs only itself.** A piece that fails is tried again page by page. A device that keeps failing (3 errors in a row or 1 second, not `ENOSPC` and the like) ends the pass and the untried pages stay dirty. fsync and the flusher leave them so; unmount, the dirty throttle and reclaim go on page by page as long as anything can be written. A device that writes nothing in 3 passes is dead: each piece gets one attempt and its pages are given up, so those callers end.
- **Dirty throttle** (`balance_dirty`): a writer whose mount is above the dirty limit (a quarter of the cache cap) runs bounded write-back itself, 8 rounds at most, and stops at the first round without progress. It never waits for another thread, so it can neither deadlock under memory pressure nor spin.
- **Going read-only** is `EBUSY` while a file of the mount is mapped shared and writable by any process, and (f2fs) unless no page becomes dirty for 10 ms. `mount -o remount,ro,f2fs_ro=force` (used by the installer and by shutdown) switches anyway: dirty pages are written and write-protected, and a store from then on is `SIGBUS` until the mount is read-write again.

## File mappings

| Mapping | Behaviour |
|---|---|
| `MAP_SHARED` of a descriptor opened `O_RDWR` | every page is the cache frame, read-only until the first store; the write fault asks the file system (`FastFs::page_mkwrite`, refusal is `SIGBUS`), marks the page dirty and maps it writable |
| `MAP_SHARED` of a descriptor opened `O_RDONLY` | the same frames read-only, so the mapping stays coherent with `write(2)` and with other mappers; `mprotect(PROT_WRITE)` is `EACCES` (`MAP_NOMAYWRITE`, Linux clears `VM_MAYWRITE`) |
| `MAP_PRIVATE` | the cache frame read-only, copied at the first store; later writes to the file show through on pages the mapping never stored to, as on Linux |

- **No silent private copy.** A writable shared mapping whose inode cannot be registered (table full, no key) fails with `ENOMEM`. Before, it became a private copy and stores were lost without an error.
- **Write-back of a mapped page**: `msync(MS_SYNC)`, `fsync`, `sync`, unmap plus the background task. The page is write-protected in every address space before it is written (`sched::wrprotect_cache_all`; there is no reverse map), so a later store faults again and marks it dirty again.
- **Past the end.** Truncate and hole punch drop the cached pages and unmap them from every mapping (`sched::zap_cached_key_all`): a mapping must not keep a frame the cache dropped, or two mappers diverge. A fault on a page wholly past the end is `SIGBUS`; the tail of the last page reads zeros. A private mapping keeps the pages it already copied.
- **Holes.** A page cached only because a hole was read through a mapping owns no block: `st_blocks` and `SEEK_DATA` see stored pages only.

### FUSE mappings

A FUSE file maps like any page-cache file; the fault reads through the daemon with readahead and sleeps outside the address-space lock.

- **The mapping keeps the open file.** A mapping outlives its descriptor and the daemon needs a handle for READ and WRITE. `mmap(2)` takes a second open-file slot with the daemon's handle of the descriptor (`FastFs::hold_open`, `Serve::dup_file`). There is no second OPEN, so `mmap` does not wait for the daemon, and the last of the two slots to close sends the one RELEASE. Linux does the same: the mapping holds the file.
- **The close is deferred.** unmap and exit run where they cannot sleep for the daemon, so the close of that slot is queued (`MAP_HOLD_DROP`) and done by the kernel task `fuse-flush` and by unmount before its busy check. A mount with live mappings is busy, as on Linux.
- **Write-back.** `msync(MS_SYNC)` is an fsync through the held slot. `fuse-flush` syncs every remote mount every 5 seconds for pages that were already dirty at the previous round. The task is generic (`fscore::serve::all()` and `SuperOps::sync_fs`), so FUSE as a module needs no slot in the module ABI for it.
- **`FOPEN_DIRECT_IO`.** A shared mapping of such a file is `ENODEV` unless the daemon accepted `FUSE_DIRECT_IO_ALLOW_MMAP` (`OpenFlags::DIO_MMAP`). A private mapping drops the file's cached pages and reads each page when it is touched; it is not read inside `mmap(2)`, which would wait for the daemon.
- **Executables** are demand-paged: the image keeps the handle that exec opened (`mmap_file_adopt`). A daemon that dies under a running program gives that program `SIGBUS` at its next fault.

## O_DIRECT

- **One alignment rule** (`fscore::dio::check_align`): `EINVAL` unless offset, length and buffer address are multiples of 512. `statx` reports it (`STATX_DIOALIGN`, 512 and 512) for regular files on f2fs and xfs. Linux uses the logical block size of the device; here the value is fixed. Kernel-buffer callers (sendfile, `copy_file_range`, splice) skip the rule and use the buffered path.
- **The plan** (`dio::plan`) walks `AddressSpaceOps::iomap_begin` (extent kinds `Mapped`, `Hole`, `Unwritten`, `Inline`, `Shared`) into merged segments and clips reads at the size; inline and shared extents fall back to buffered I/O.
- **`fcntl(F_SETFL)`** sets and clears `O_DIRECT` on the open file description (`VFS_SETDIRECT`); GNU `dd oflag=direct` clears it before its last short block.
- **Durability.** `O_DIRECT` alone gives none, as on Linux. A write on a descriptor with `O_SYNC` or `O_DSYNC` runs the fsync or fdatasync path.

### f2fs

- **Order of a direct call:** alignment, then write-back of the file's dirty cache pages (shared mappings), then the I/O.
- **Read.** The f2fs block cache answers what it has, since it holds data that is not yet checkpointed and a direct read must see buffered writes. Holes read zeros. Every other full-block run is read from the device with no lock. A run of 32 KiB or more at a page-aligned address is transferred straight into the caller's pinned pages, in pieces of at most 512 KiB; anything else (virtio-blk, file-backed or read-only destinations, short runs) goes through a bounce buffer. A read into a `PROT_READ` buffer is `EFAULT`.
- **Write** takes the ordinary write path through the block cache and then patches the page cache, so a buffered read, a mapping or a direct read right after it sees the new bytes. A crash between allocation and checkpoint never exposes old block contents, because the mapping is committed by the checkpoint, after the data. With `f2fs.diozc=1` (off by default) a direct overwrite of settled blocks is written from the caller's pinned pages without a copy (`servers/f2fs/src/diozc.rs`).
- **No stale direct read.** `DIO_TAB` counts the direct-read device commands in flight per inode. Truncate, `PUNCH_HOLE` and `ZERO_RANGE` wait for them before they free blocks, with new ones kept out (`DioGate`); otherwise a freed block could be given to another file and read into the first reader's buffer. Only the command is counted (`DioHold`): the buffer is pinned before it and a bounce buffer copied out after it, so a fault on the user's memory cannot hold up a truncate. Linux keeps its count over the whole request.
- **A hung transfer** returns `EIO` at once, with no retry and no cached fallback, so a stuck request can never write old data into a buffer the caller believes it read again. Its page pins and its count stay until the controller was stopped (`dma_epoch`); truncate and punch give up after 10 seconds with `EIO` and free nothing. Every NVMe timeout ends in a reset, so this lasts as long as the reset.
- Counters: `/proc/f2fsstat` fields `dio_reads`, `dio_writes`, `dio_zc_bytes`, `dio_bounce_bytes`.

### Other file systems

xfs: the open flag selects the reader that does not fill the cache (`filemap::read_uncached_pub`), after the alignment check. FUSE: direct reads and writes of a cached file go past the page cache to the daemon.

## Limits

- Pages of a `Memory` file rely on the store never evicting dirty pages.
- `STATX_DIOALIGN` reports 512 for every device.
- The zero-copy direct read runs on NVMe only; QEMU's virtio-blk takes the bounce path.
- `O_DIRECT|O_APPEND` samples the end of file just before the write; a concurrent extender can still move it.

## Tests

- Host: `servers/fscore/tests/filemap.rs`, `settle.rs`, `late_error.rs`, `low_memory.rs` (`cargo test --target x86_64-unknown-linux-gnu --test filemap` in `servers/fscore`); `dio` unit tests in the module (`--lib dio`).
- Mappings: `pcachetest` (`mmap_coherent`, `mmap_fork`, `truncate_sigbus`, `shared_two_procs`, `mprotect_eacces`, `sync_hot_pages` and others), the mapping cases of `memfstest` and `xfsrotest`, `fusetest` phase 5 (`fuse5_*`); after a power cut: `pagecache-crashtest.py`.
- `O_DIRECT`: `f2fstest odirect DIR` (suite `odirect`, also in `vfs` and `regress`); `f2fsdiotest.py` (suite `f2fsdio`, `--dev virtio|nvme`) frees a file's blocks under a direct read on a nearly full volume, writes another file into them and watches the reader's buffer; xfs cases `odirect_*` in `xfsrotest` (suite `xfsro`).
