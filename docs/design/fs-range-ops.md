# Range operations

`fallocate`, `copy_file_range`, the clone and dedupe ioctls, `FIEMAP`, `SEEK_DATA`/`SEEK_HOLE` and `chattr +i/+a`: what each call does, per file system. The rules that are the same everywhere are implemented once in [`servers/fscore/src/range.rs`](../../servers/fscore/src/range.rs), in the order Linux checks them, so that every file system returns the same errors; the file systems only do the work.

## Support

| | f2fs | xfs (read-write) | tmpfs |
|---|---|---|---|
| `fallocate` mode 0, `KEEP_SIZE` | yes (reserves) | with `xfs.rw_data=1` | yes |
| `PUNCH_HOLE\|KEEP_SIZE` | yes | yes | yes |
| `ZERO_RANGE` | yes | yes | no |
| `COLLAPSE_RANGE`, `INSERT_RANGE` | no | no | no |
| `FICLONE`, `FICLONERANGE`, `FIDEDUPERANGE` | no | with `xfs.rw_reflink=1` | no |
| `FIEMAP` | yes | | no (`EOPNOTSUPP`, as Linux) |
| `SEEK_DATA`/`SEEK_HOLE` | by the node tree | yes | by page |
| `chattr +i/+a` | yes | | no |

An empty cell was not checked for this page. Writable ext4 has no hole punching and no `chattr`; writable FAT has `fallocate` mode 0 only ([filesystems](../servers/filesystems.md)).

## fallocate

`fscore::range::falloc_validate` mirrors Linux `vfs_fallocate`, in this order: `EBADF` (not open for writing), `EPERM` (immutable; append-only with a mode other than 0 or `KEEP_SIZE`), `ETXTBSY` (swap file), `EOPNOTSUPP` (unknown bit, `PUNCH` with `ZERO`, `PUNCH` without `KEEP_SIZE`), `EINVAL` (`COLLAPSE`/`INSERT`/`UNSHARE` mixed with other bits, negative offset, length not above 0), `EISDIR`/`ENODEV`, `EFBIG`, and `EOPNOTSUPP` for a mode the file system lacks. A volume is given 8 MiB at a time, so it never holds its lock for long.

On **f2fs**:

- **Reserve** (mode 0, `KEEP_SIZE`): every hole of the range becomes a reserved slot (`NEW_ADDR`): no block on the device, nothing written, but counted in the inode's blocks and against free space. So every reserved block can be written later, and `ENOSPC` comes from `fallocate`, not from the write. A write into such a slot takes a real, zeroed block; punch and truncate give the reservation back. The checkpoint's `valid_block_count` includes reservations, as on Linux, and the commit block says how many there are, so a mount need not count them file by file ([`resv.rs`](../../servers/f2fs/src/resv.rs)).
- **Punch and zero** free whole blocks and zero the partial blocks at the edges; `ZERO_RANGE` without `KEEP_SIZE` also moves the end of the file. They wait for direct I/O under way on the file.
- **Crash safety**: the freed blocks, the cleared slots, the zeroed edges and the new size reach the disk in one checkpoint or not at all, because the walk is the truncate walk limited to a range.
- **Page cache**: whole pages of the range are dropped, edge pages are zeroed in place.
- `fallocate`, `ftruncate` and hole punching do not race with a write that grows the file or with a mapping of it.

## copy_file_range

Checks (`cfr_validate`): flags must be 0; `EBADF` without read access or for an `O_APPEND` or read-only destination; `EINVAL` for files that are not regular, negative offsets and an overlapping range within one file; `EOVERFLOW`/`EFBIG` on offset arithmetic; `EPERM` on an immutable destination.

Then the copy goes, in this order of preference: to a FUSE daemon that implements it; to a volume that can share blocks (xfs with `xfs.rw_reflink=1`), which shares the whole blocks; otherwise it is a read and write through the page cache, 64 KiB at a time. Copies between mounts are allowed (Linux 5.19 and later). Null offset pointers use and advance the descriptors' positions. Holes are copied as zeros.

## Clone and dedupe

- `FICLONE` and `FICLONERANGE` are `EXDEV` across superblocks, `EBADF` for a bad or read-only descriptor, `EINVAL` for files that are not regular, and `EOPNOTSUPP` where the file system cannot share blocks. On xfs they share all of the range or fail; past `RLIMIT_FSIZE` it is `EFBIG`, never a shorter clone.
- `FIDEDUPERANGE` follows Linux's rules: one page of argument, at most 1 GiB, a status per destination (1 = the bytes differ), and `EPERM` for a destination the caller may not write. The server compares and shares with both files locked, each piece in one transaction.

## FIEMAP and SEEK_DATA / SEEK_HOLE

On f2fs `FIEMAP` joins blocks with consecutive addresses, reports at most `fm_extent_count` extents (0 only counts), answers `EBADR` for unknown flags and `EINVAL` for length 0; `FIEMAP_FLAG_SYNC` flushes first. A reserved run is `UNWRITTEN`; an inline file is one `DATA_INLINE` extent.

`SEEK_DATA`/`SEEK_HOLE` on f2fs walk the node tree and skip the whole range of an absent node block, so a seek in a 1 TiB sparse file is a handful of lookups. A reserved block counts as data (a decision; not compared with Linux's f2fs). A file system without a hole map reports the whole file as data.

## chattr +i / +a on f2fs

`FS_IOC_SETFLAGS`/`GETFLAGS` (root only) store the flags in the inode's Linux `i_flags` field. The volume enforces them, for root too:

- **`+i`**: no open for writing or with `O_TRUNC`, no truncate, `chmod`, `chown`, time or xattr change, no link, unlink or rename of the inode; in such a directory nothing can be created or removed.
- **`+a`**: opens for writing need `O_APPEND`; a directory allows creating and refuses removing.
- A descriptor opened before `chattr +i` can still write: the check is at open, not per write.
- Any other flag is `EOPNOTSUPP`; a read-only mount answers `EROFS`.

## Not done

Clones on f2fs and through overlay, flags on tmpfs, a per-write immutable check, collapse and insert range.

## Tests

- Host: `cargo test -p fscore --lib range`.
- `vfstest`: `fallocate_*`, `falloc_*`, `falloc_reserve_f2fs`, `cfr_*`, `seek_data_hole`, `seek_sparse_1t`, `fiemap_count_cap`, `chattr_immutable`, `chattr_append`.
- Crash: suite `f2fscrash` punches, zeroes and reserves at random crash points; `f2fsorphan` checks a reservation that was fsynced before a power cut.
- xfs: suite `xfsrwdata` and `tests/xfs/xfsdatasrv-test.sh` (clones across remounts and crashes).
