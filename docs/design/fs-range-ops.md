# Range operations (lane fsrange)

> **Record.** Built. Current description: [Filesystems](../servers/filesystems.md).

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
* mode 0 / KEEP_SIZE reserve: every hole of the range becomes a `NEW_ADDR` slot (no device block, nothing
  written), counted in `MountState::reserved_blocks` and in the inode's i_blocks. statfs free =
  user_blocks - valid - reserved; reserving and ordinary writes (once any reservation exists) return ENOSPC
  when valid + reserved reaches the cap. A write into a `NEW_ADDR` slot allocates the real (zeroed) block and
  consumes the reservation (i_blocks unchanged); punch/truncate refund it (`free_block(NEW_ADDR)`).
  The checkpoint's `valid_block_count` is valid + reserved (as Linux). The commit block also says that they
  are in it, and how many (`servers/f2fs/src/resv.rs`): a mount then takes the surplus over the SIT sum as the
  count, and roll-forward and the orphan reap adjust it. Linux and `fsck.f2fs` keep the count too, so their
  checkpoint is trusted unless a kernel from before the mark wrote the volume last before them
  (`resv::linux_keeps_it`). Without the mark, when it does not fit, or after a SIT repair, the mount counts with a NAT walk
  (`count_reserved_blocks`). A release of more than is counted is logged and the next checkpoint walks first.
  `scripts/fsck-f2fs.py` counts `NEW_ADDR` in i_blocks and valid_block_count, as owner of no block.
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
destination: the kernel passes iflags 0 because the volume enforces chattr itself, see below), then `cfr_plan` chooses remap / fs copy / generic. Before that
`vfs::copy_range_fs` sends the copy to a FUSE daemon, or to a volume with `Fs::remap` (XFS with `xfs.rw_reflink=1`), which
shares the whole blocks when both offsets are on one. Every other copy is the generic positional read/write copy
(`pread_at`/`pwrite_at` through the page cache, 64 KiB at a time). Cross-mount copies are allowed (Linux >= 5.19). NULL offset
pointers use and advance the description's offsets; non-NULL ones are read and advanced and the
positions stay. Holes are copied as zeros (like Linux's splice fallback).

## FICLONE / FICLONERANGE / FIDEDUPERANGE
`fs_range_ioctl` (servers/vfs): `clone_dispatch` gives EXDEV across superblocks, EOPNOTSUPP on the
same one, EBADF for a bad/read-only fd, EINVAL for non-regular files. FICLONE and FICLONERANGE between two files of a volume
with `Fs::remap` go to `clone_range`: `VFS_COPY_RANGE` with word 6 set, which shares all of the range or fails (`remap_check`
runs before the set-ID bits go; past RLIMIT_FSIZE it is EFBIG, never a shorter clone).
FIDEDUPERANGE from a file of such a volume is `dedupe_range`, with Linux's rules: a page of argument, at most 1 GiB, a status for
each destination (1 = other bytes), and a destination that the caller may not write is EPERM. Word 6 of `VFS_COPY_RANGE` is 2 for it
(3 with CAP_SYS_ADMIN). The server compares and shares with both files locked, each piece in one transaction. EOPNOTSUPP elsewhere.

## FIEMAP and SEEK_DATA/SEEK_HOLE
f2fs: `fiemap` coalesces blocks with consecutive addresses (LAST flag on the extent reaching EOF),
never writes or reports more than `fm_extent_count` extents (count 0 only counts), EBADR for unknown
`fm_flags`, EINVAL for length 0, `FIEMAP_FLAG_SYNC` flushes first. A preallocated (`NEW_ADDR`) run is
`UNWRITTEN` with physical 0 and reads as zeros (`data_addr` masks it for every data path); an
inline-data inode is one `DATA_INLINE|LAST` extent and is data over `[0, i_size)` for SEEK_DATA.
`seek_data_hole` walks the node tree with `slot_span`: an absent node block skips its whole range
(1018 / 1018^2 / 1018^3 blocks), so SEEK_DATA on a 1 TiB sparse file is a handful of lookups.
SEEK_DATA counts `NEW_ADDR` as data (decision, not verified against Linux f2fs_seek_block).
tmpfs: SEEK_DATA/HOLE existed (page granularity); FIEMAP is EOPNOTSUPP like Linux. Filesystems with
no hole map use `seek_data_hole_generic` (the whole file is data).

## chattr +i / +a on f2fs
Enforced by the volume, root included (Linux): `handle_open` refuses writable or `O_TRUNC` opens of
+i (EPERM) and writable opens without `O_APPEND` (or any `O_TRUNC`) of +a; truncate/ftruncate,
chmod/chown/utimens, xattr set/remove, link/unlink/rmdir/rename of the inode, and create/remove in
the directory are EPERM (+i directory: no create, no remove; +a directory: create allowed, removal
EPERM). A descriptor opened before `chattr +i` can still write (the check is at open, not per write).
GETFLAGS returns the real bits; SETFLAGS of any bit but +i/+a is EOPNOTSUPP, EROFS on a read-only
mount. The VFS passes `iflags: 0` to `falloc_validate` / `cfr_validate`: the volume answers for
itself (its fallocate handler checks the bits), tmpfs has none.

Tests: vfstest (`fallocate_*`, `falloc_*`, `cfr_*`, `seek_data_hole`, `chattr_immutable`,
`chattr_append`, `fiemap_count_cap`, `seek_sparse_1t`). Crash: `f2fscrash` (Z ops).
Tests also: vfstest `falloc_reserve_f2fs`; f2fsorphantest phase 5 (`f2fstest fallocdur_write/verify`, power cut after fsync).
`f2fscrash` also reserves half of the punched ranges again (`NEW_ADDR` slots at any crash point) and keeps one of its
rewritten files behind a hole below an indirect node; with `--linux` the crashed images go through `fsck.f2fs`.
Not done: unaligned punches in `f2fscrash`, tests for inline-data inodes (only Linux-formatted images contain them),
clones on f2fs and through overlay, tmpfs chattr flags, a per-write (not per-open) immutable check.
