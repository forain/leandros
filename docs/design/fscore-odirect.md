# O_DIRECT (lane odirect, 2026-12-09; fscommon.md lane 10)

> **Record.** Built; the f2fs function names below are from before f2fs moved to `Serve`. Current description: [fscore](../servers/fscore.md).

* **`fscore::dio`**: the alignment rule and the iomap-style plan. `check_align(pos, len, addr)` = EINVAL unless all
  three are multiples of 512 (`DIO_OFFSET_ALIGN`/`DIO_MEM_ALIGN`; Linux checks the bdev logical block size and DMA
  alignment). `plan(aops, ino, size, pos, len, op)` walks `AddressSpaceOps::iomap_begin` (extent kinds `Mapped`,
  `Hole`, `Unwritten`, `Inline`, `Shared`) into merged `Seg`s, clipping reads at `size`; `needs_buffered` flags
  inline/shared extents. Host tests in the module (`cargo test --release --no-default-features --target
  x86_64-unknown-linux-gnu --lib dio` in `servers/fscore`).
* **statx STATX_DIOALIGN** (0x2000): `stx_dio_mem_align`/`stx_dio_offset_align` = 512/512 for regular files on f2fs
  and xfs (`vfs::dio_align_of_dev`, kernel `sys_statx`).
* **f2fs** (`servers/f2fs`, section "O_DIRECT"): the open flag is latched in `SlotFast.dio`; `pread_fd`, `pwrite_fd`,
  `VFS_READ`, `VFS_WRITE` branch to `dio_read`/`dio_write`. fcntl(F_SETFL, O_DIRECT) after open is not honoured.
  * Order: alignment (EINVAL) -> write back the file's dirty page-cache pages (`pc_flush_dirty_keys`, shared
    mappings) -> I/O.
  * Read: `read_unlocked_ex(.., zc = true)`: the f2fs block cache (holds not yet checkpointed data, so a direct read
    sees buffered writes) answers what it has, holes read zeros, every other full-block run is read from the device
    unlocked. A run >= 32 KiB at a page-aligned address is DMA'd into the caller's pinned pages
    (`sched::pin_user_pages(write)` + `blkdev::rw_pages`, chunks of 512 KiB, same rules as vfs/block.rs `zc_xfer`:
    pins held for the whole DMA, a timed-out request keeps its pins for good, private anonymous/tmpfs mappings only);
    anything else (virtio-blk has no `rw_pages`, file-backed or read-only destinations, short runs) bounces through the
    normal block read. `read(2)` into a PROT_READ buffer is EFAULT (syscall layer `user_buf_writable`). Short read at EOF.
  * Write: the ordinary write path (blocks allocated in holes, data written before the node commit by the checkpoint,
    O_APPEND via `WritePos::Append`), whose `pc_write_through` patches cached pages and the cache size, so a buffered
    read, an mmap, or a direct read right after a direct write sees the new bytes. A write is not DMA'd from user pages:
    it goes through the f2fs block cache like a buffered write (durable at checkpoint/fsync). A crash between
    allocation and checkpoint never exposes old block contents: the mapping is only committed by the checkpoint, after
    the data (`f2fscrash`).
  * `f2fs_iomap` / `iomap_by_port`: the mapping function (contiguous data blocks as `Mapped { dev, sector }`, hole,
    inline). It is the f2fs side of `AddressSpaceOps::iomap_begin` for the fscore migration; the read path still plans
    runs itself because it must consult the block cache first.
  * Counters: `/proc/f2fsstat` `dio_reads dio_writes dio_zc_bytes dio_bounce_bytes`.
* **xfs** (read-only): `OFile.direct` from the open flags; `pc_read_ex(direct)` = alignment EINVAL + the uncached
  reader (`filemap::read_uncached_pub`), no cache fill. Nothing to flush or invalidate (read-only).
* **FUSE**: unchanged (DIRECT_IO handle mode).
* Tests: `f2fstest odirect DIR` (runtests keys `odirect`, `vfs`, `regress`): round trip 4 KiB/1 MiB, misaligned
  offset/length/buffer EINVAL, 512-aligned accepted, short read at EOF, hole zeros, write into a hole, buffered<->direct
  coherency with a warm cache, direct write then mmap read and mmap write then direct read, PROT_READ buffer EFAULT,
  O_APPEND|O_DIRECT, 8 rounds of fork() racing a 1 MiB direct read, statx DIOALIGN. xfs: `odirect_read_hash`,
  `odirect_misaligned_einval`, `odirect_short_read_eof` in `userland/xfsrotest` (key `xfsro`).
* Open edges: the zero-copy read DMA is only exercised on NVMe (`blkzc`); QEMU virtio-blk runs the bounce path.
  No unwritten-extent state exists in f2fs yet (fallocate preallocation, lane fsrange2, must read as zeros through
  `IoMapKind::Unwritten` when it lands). O_DIRECT|O_APPEND checks the live EOF (sampled just before the write; a concurrent extender can still move it). STATX_DIOALIGN reports fixed 512/512, not max(512, device logical block size). fsx -Z is not in the image.

## Review fixes (lane odirect2)

* **Hung DMA**: `dio_read_run` returns `DioRes::{Ok, Err, Hung}`. On `Hung` the pins are parked with
  `vfs_server::block::park_hung_pins` (released after the controller-stop epoch, as the raw-disk path) and
  `read_unlocked_ex` returns -EIO at once: no retry, no cached fallback, so a stuck request can never DMA old data
  into a buffer the caller thinks it re-read.
* **fcntl(F_SETFL)** changes O_DIRECT on the open file description: the VFS forwards `VFS_SETDIRECT(file_id, on)` to
  f2fs (`SlotFast.dio`) and xfs (`OFile.direct` / serve `flags`), set and clear; F_GETFL reads the VFS flags. GNU dd
  `oflag=direct` clears O_DIRECT before its last short block.
* **O_SYNC / O_DSYNC**: a successful write on such a mounted fd runs the fsync / fdatasync path (`FSYNC_KIND_FILE`
  / `FSYNC_KIND_DATA`). O_DIRECT alone gives no durability (no device cache flush), as on Linux.
* **Stale direct read**: `DIO_TAB` counts the direct-read device commands in flight per inode (like `inode_dio_wait`);
  truncate, `PUNCH_HOLE` and `ZERO_RANGE` wait for them before they free blocks, with the mount lock dropped and new
  ones of the file kept out (`DioGate`), and one in flight keeps an unlinked inode like an open descriptor.
  * Only the command is counted (`DioHold`): the buffer is pinned before it and a bounce buffer copied out after it, so
    a fault on the user's memory (a FUSE file that does not answer) cannot hold up a truncate. A read of 32 KiB or more
    takes the count per piece (at most 512 KiB) and plans again when the file changed. Linux keeps `i_dio_count` over
    the whole request, page faults included.
  * A command that timed out keeps its count, like its page pins, until the controller was stopped (`dma_epoch`).
    Truncate and punch then give up after 10 s with EIO and free nothing.
    Every NVMe timeout ends in a reset, so this lasts only as long as the reset does. A controller whose reset fails is
    given up and loses PCI bus mastering, which counts as a stop too: pages and blocks are free again, and only a function
    that keeps its bus-master bit holds them for good. An nvme module reports its count through `KBlkOps::dma_epoch`.
* Kernel-buffer callers (sendfile / copy_file_range / splice, kernel-half addresses) skip the user alignment rule and
  use the buffered path.
* Tests: `f2fstest odirect` adds F_SETFL set/clear + F_GETFL on direct and buffered fds, O_DSYNC/O_SYNC writes, and a
  200-round truncate/reuse race against direct reads (no pattern-2 bytes; `NO VERDICT` when no freed block was used
  again, the usual case on a large volume).
* `f2fsdiotest.py` (suite `f2fsdio`, `--dev virtio|nvme`): `f2fstest odreuse` on a nearly full 64 MiB volume with slow
  reads frees a file's blocks (punch, zero range, truncate) under a direct read, writes another file into them (checked
  with FIEMAP) and watches the reader's buffer.
