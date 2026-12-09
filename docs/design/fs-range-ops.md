# Range operations (lane fsrange)

fallocate, copy_file_range, the reflink ioctls, FIEMAP and SEEK_DATA/SEEK_HOLE
(fscommon.md sec. 3/4, lane row 9). The pure Linux rules live in `servers/fscore/src/range.rs`
(host-tested: `cargo test --lib range`); the VFS and the f2fs server act on the verdicts.

## fallocate
`fscore::range::falloc_validate` mirrors Linux `vfs_fallocate`, in this order: EBADF (not open for
writing), EPERM (immutable inode; append-only inode with any mode but 0/KEEP_SIZE), ETXTBSY (swap
file), EOPNOTSUPP (unknown bit, PUNCH+ZERO, PUNCH without KEEP_SIZE), EINVAL (COLLAPSE/INSERT/UNSHARE
mixed with other bits, offset < 0, len <= 0), EISDIR/ENODEV, EFBIG (offset+len overflow), EOPNOTSUPP
(mode the filesystem lacks). tmpfs supports 0, KEEP_SIZE, PUNCH_HOLE|KEEP_SIZE. A mounted volume is
fed 8 MiB chunks (`handle_fallocate` in servers/vfs) so it never holds its lock for long.

f2fs (`servers/f2fs`, `handle_fallocate`):
* mode 0 / KEEP_SIZE reserve real, zero-filled blocks (ENOSPC if none left; the placed blocks stay).
  This volume has no unwritten-block state, so a reservation costs the blocks at once.
* PUNCH_HOLE|KEEP_SIZE frees whole blocks and zeroes the partial edge blocks; ZERO_RANGE does the
  same (a hole reads as zeros) and, without KEEP_SIZE, moves EOF to the range end. COLLAPSE/INSERT: EOPNOTSUPP.
* Crash safety: the free walk is the truncate walk generalised to `[lo, hi)` (`free_block_range`;
  `truncate_dnode/indirect/dindirect` take `hi`), run inside the same `collect_all` cache transaction
  as `truncate_to`, so freed blocks, cleared slots, edge zeroes and new size reach disk in one
  checkpoint or not at all. `f2fstest crash` mixes in `Z` (punch/zero of whole blocks) ops and
  `f2fscrashtest.py` accepts a zero block only if a punch/zero of it was issued and is not older than
  the last fsynced gen (`SO k b 1<<40`).
* Page cache: whole pages go through `mm::pagecache::invalidate_range` (ranged, dirty or not);
  edge pages are zeroed in place through `pc_write_through`; EOF growth calls `extend`/`note_size`.
* chattr `+i`/`+a` (`FS_IOC_SETFLAGS`/`GETFLAGS`, root only) are stored in the inode's `i_flags` (offset 80, the
  on-disk Linux field) and enforced for fallocate only (other operations do not look at them yet).

## copy_file_range
`sys_copy_file_range` (kernel/src/syscall.rs): `cfr_validate` (flags != 0 EINVAL; EBADF for no read
access or an O_APPEND/read-only destination; EINVAL for non-regular files, negative offsets and an
overlapping range inside one file; EOVERFLOW/EFBIG on offset arithmetic; EPERM on an immutable
destination, which the kernel cannot supply yet: it passes iflags 0), then `cfr_plan` chooses remap / fs copy / generic. No filesystem implements
`RemapOps` yet, so every copy is the generic positional read/write copy (`pread_at`/`pwrite_at`
through the page cache, 64 KiB at a time). Cross-mount copies are allowed (Linux >= 5.19). NULL offset
pointers use and advance the description's offsets; non-NULL ones are read and advanced and the
positions stay. Holes are copied as zeros (like Linux's splice fallback).

## FICLONE / FICLONERANGE / FIDEDUPERANGE
`fs_range_ioctl` (servers/vfs): `clone_dispatch` gives EXDEV across superblocks, EOPNOTSUPP on the
same one (no `remap_range` implementor), EBADF for a bad/read-only fd, EINVAL for non-regular files.

## FIEMAP and SEEK_DATA/SEEK_HOLE
f2fs: `fiemap` coalesces blocks with consecutive addresses (LAST flag on the extent reaching EOF);
`seek_data_hole` scans for blocks with no address (EOF is the implicit hole, ENXIO at/after EOF).
tmpfs: SEEK_DATA/HOLE existed (page granularity); FIEMAP is EOPNOTSUPP like Linux. Filesystems with
no hole map use `seek_data_hole_generic` (the whole file is data).

## Tests
vfstest: `falloc_keep_size`, `falloc_punch`, `falloc_zero`, `falloc_bad_mode`, `falloc_ro`,
`falloc_append_only`, `cfr_sparse`, `cfr_cross_mount`, `cfr_overlap_einval`, `ficlone_eopnotsupp`,
`seek_data_hole`. Crash: `f2fscrash` (Z ops). Not done: Linux `fsck.f2fs` interop of punched files
(no tests/f2fs interop.sh in this tree), FIEMAP test, remap_range implementors, tmpfs chattr flags,
immutable/append enforcement outside fallocate/copy_file_range.
