# Filesystems

This page lists the file systems LeandrOS can mount and describes the ones that have no page of their own: FAT, ext4, xfs, FUSE, and the extended-attribute and ACL rules they all share. Every type runs on the shared [fscore](fscore.md) layer; the mount table and everything descriptor-shaped is the [VFS](vfs.md).

## Overview

| Type | Mounted at | State | Kconfig (default) | More |
|---|---|---|---|---|
| `f2fs` | `/`, `/home` | read-write, Linux's format | `F2FS_FS` (`y`) | [f2fs.md](f2fs.md) |
| `vfat`, `exfat` | anywhere | read-only; read-write with `fat.rw=1` | `FAT_FS` (`y`) | [FAT](#fat) |
| `ext4`, `ext3`, `ext2` | anywhere | read-only; `ext4` read-write with `ext4.rw=1` (built-in only) | `EXT4_FS` (`y`) | [ext4](#ext4-ext3-ext2) |
| `xfs` | anywhere | read-only; read-write behind `xfs.rw=1` and further switches | `XFS_FS` (`y`) | [xfs](#xfs) |
| `overlay` | anywhere | read-write, also for unprivileged users in a user namespace | `OVERLAY_FS` (`y`) | [overlayfs](#overlayfs) |
| `fuse`, `fuseblk` | anywhere | protocol 7.40 | `FUSE_FS` (`y`) | [FUSE](#fuse) |
| `nfs`, `nfs4` | anywhere | NFS 4.2 client, experimental | `NFS_FS` (`n`) | [nfs.md](nfs.md) |
| `tmpfs` | `/tmp`, `/dev/shm`, `/run`, `/run/user` | in memory | always | [vfs.md](vfs.md#tmpfs) |
| `devtmpfs` | `/dev` | nodes made by the kernel | always | [vfs.md](vfs.md#devices-and-the-console) |
| `proc`, `sysfs`, `cgroup2`, `devpts`, `mqueue` | `/proc`, `/sys`, ... | synthesised | always | [vfs.md](vfs.md#proc) |

All types with a Kconfig option, except NFS, are `tristate`: `=m` builds a module that `mount -t <type>` loads ([fscore](fscore.md#filesystem-modules)). Disks, partitions, loop devices and `/dev/root` are on [block-devices.md](block-devices.md).

## Mounting at boot

`init` mounts `/dev/root` on `/` with `pivot_root`, then the entries of `/etc/fstab` in their order and with their options (`userland/fstab`, `userland/mount`; `mount -a` does the same). The image's fstab mounts `LABEL=leandros-home` on `/home` with `rw,nofail`: on a machine without a home volume the mount fails, init warns, and `/home` is the root's own directory. After the mounts init creates `/home/<user>` (0700) for every account whose home is missing.

`mount` without `-t` finds the type through blkid. A type that can only be read answers `EROFS` to a read-write request; `mount` then prints `mount: <dev> is write-protected, mounting read-only` and retries read-only, as mount(8) does. A program that calls mount(2) itself must retry the same way. While a volume is mounted its block device is fenced against raw writes, and `umount` with an open file or a mapping is `EBUSY`. Per-mount flags (`ro`, `nosuid`, `nodev`, `noexec`, `noatime`, `nosymfollow`) are described in [vfs.md](vfs.md#mounts-and-their-flags).

## F2FS

The root file system. See [f2fs.md](f2fs.md), which also holds the section on checkpoints that Linux can read after a power cut.

## FAT

[`servers/fat`](../../servers/fat) on [`lib/fat-core`](../../lib/fat-core) mounts FAT12, FAT16 and FAT32 (`-t vfat`) and exFAT (`-t exfat`). One module, `fat.ko`, holds both types. Mounts are **read-only by default**: nothing is written to the device, not even the dirty flag.

- **Options** (Linux names): `uid`, `gid`, `umask`, `fmask`, `dmask`, `utf8`, `iocharset=utf8`, `codepage=437`, `shortname=lower|win95|winnt|mixed`, `showexec`, `rodir`, `usefree`, `quiet`, `errors=continue|remount-ro|panic`, `time_offset=<minutes>`, `tz=UTC`. exFAT takes `uid`, `gid`, `umask`, `fmask`, `dmask`, `iocharset`, `errors`, `time_offset`, `discard`, `keep_last_dots`, `sys_tz`, `allow_utime`. Anything else, another code page or a malformed number is `EINVAL`. `nfs=` and `fat=` are accepted and ignored.
- **Names.** Long names and 8.3 aliases both resolve. Lookup ignores case and listings keep the spelling on disk. Names are UTF-8.
- **Attributes.** The mode is `0777` minus the masks (default `umask=022`); the read-only attribute clears the write bits; `showexec` keeps execute bits only for `.exe`, `.com`, `.bat`. The owner is `uid`/`gid` (default root). Times are local time shifted by `time_offset`. The inode number is the position of the directory entry, stable while mounted.
- **`statfs`**: magic `0x4d44` (vfat) or `0x2011bab0` (exfat), block size = cluster size.
- **Reading.** Adjacent clusters become one device read, so a contiguous file costs one request per read-ahead window (up to 1 MiB). A file fragmented on every cluster costs one request per cluster.
- **Damaged volumes** give errors (`EIO`, `ENOENT`, `ELOOP`), never a hang or a panic: every length and chain is bounded.

### Writing to FAT

`fat.rw=1` on the kernel command line allows read-write mounts, built in and with `fat.ko`.

- **Order of writes.** There is no journal. Changes collect in memory and are written every 5 s, on `fsync`, `sync` and unmount. One commit writes, with a cache flush between the steps: dirty flag and new clusters, links to them, directory entries, removed names and shortened chains, freed clusters and FSInfo. File data goes out before the entry that shows it, and freed clusters are not reused before the commit is through.
- **Pulling the stick** therefore leaves lost clusters, a chain longer than its file, or both names of a moved file; never one file with another's data. `fsck.fat -a` or `fsck.exfat -y` repairs it.
- **Dirty flag.** Set before the first change; cleared by unmount, remount read-only and after 5 s without a change. A volume that was dirty at mount stays marked until fsck clears it. A failed write stops all writing (`EROFS`, `fsync` gets `EIO`).
- **Data.** A write allocates its clusters at once, so `ENOSPC` comes from `write`. The largest FAT file is 4 GiB - 1 (`EFBIG`). On FAT the zeros of a never-written part are written before the size is, which can take long after a large `truncate`; a fatal signal ends `fsync`, `sync` and `umount` meanwhile without loss.
- **Names.** Long names get a generated 8.3 alias. A name that differs only in case is the same file. `" * / : < > ? \ |` and control characters are `EINVAL`.
- **Not possible.** `chmod` can only set or clear all write bits; `chown` to another owner is `EPERM` (ignored with `quiet`). No hard links, symlinks, special files, `RENAME_EXCHANGE` or `FALLOC_FL_KEEP_SIZE`.
- **Refused read-write** (`EROFS`): a write-protected device, exFAT with two FATs (TexFAT) or a fragmented allocation bitmap. A read-only mount cannot be remounted read-write. `flush` and `discard` have no effect.
- **Memory.** The cluster maps of all files keep to about 48 MiB. A file in more than 4 million pieces is `ENOMEM`.

Tests: `cargo test -p fat-core` (random operations against a model, power cuts at every write, `fsck.fat` and `fsck.exfat` as judges); suites `fatro`, `fatrw`, `fatmod`.

## ext4, ext3, ext2

[`servers/ext4`](../../servers/ext4) on [`lib/ext4-core`](../../lib/ext4-core) mounts Linux volumes, **read-only by default**. One module, `ext4.ko`, holds the three types. `-t ext4` mounts all three formats; `ext3` and `ext2` refuse features those formats do not have.

- **Format.** Extent trees and block maps; linear, hashed and inline directories; inline files; 64-bit layout, `meta_bg`, `flex_bg`, `bigalloc`, `large_dir`; block sizes 1 to 64 KiB; times with nanoseconds. Unwritten extents read as zeros.
- **Refused.** Compression, `dirdata`, `casefold`, external journals, unknown incompatible features, a file system larger than its device. Encrypted files show attributes and answer `ENOKEY` for content and names. fs-verity files are read without checking their hash tree.
- **Checksums** (`metadata_csum`, `uninit_bg`) are verified; a mismatch is `EUCLEAN` for that object, logged once per mount.
- **Dirty log.** A jbd2 log that needs recovery is followed at mount and laid over the volume in memory (16 bytes per logged block); the disk is not written and the log stays for the next Linux mount. Fast commits are laid over as well, up to 8 MiB. `noload` or `norecovery` shows the disk as it lies.
- **Attributes.** `user.`, `trusted.`, `security.` and POSIX ACLs, also from value inodes (`ea_inode`). The immutable and append-only flags are honoured.
- **Options.** `noload`, `norecovery`, `noacl`, `nouser_xattr`, `minixdf`; other Linux options are checked and have no effect read-only; unknown ones are `EINVAL`.

### Writing to ext4

`ext4.rw=1` on the kernel command line allows read-write mounts with `-t ext4`, in the built-in server only (`ext4.ko` is read-only). It is off by default: udisks2 would otherwise mount a stranger's stick for writing. The suites `ext4rw` and `udisks` must pass on one build with the switch before it becomes the default.

- **Which volumes.** An allow list: an internal journal of at least 1024 blocks, extents, `filetype`, `large_file`, blocks of 1 to 4 KiB; also `64bit`, `flex_bg`, `meta_bg`, `metadata_csum`, `metadata_csum_seed`, `uninit_bg`, `dir_index`, `dir_nlink`, `extra_isize`, `huge_file`, `resize_inode`, `sparse_super2`, `orphan_file`. What `mkfs.ext4` makes by default is accepted. Any other feature, a volume marked damaged, or `noload` answers `EROFS` before anything is written.
- **Journal.** Every metadata change goes through a jbd2 transaction in Linux's format, committed every few seconds, on `fsync`, `sync`, unmount, and when it fills a quarter of the journal. A log that needs recovery is replayed home first, then the orphan list is worked off. Linux and `e2fsck` can recover a crashed volume as well.
- **Data** does not go through the journal. A write gets blocks marked unwritten (`ENOSPC` comes from `write`); write-back fills them and only then marks them as data and moves the size, so a crash never shows old disk contents. There is no delayed allocation.
- **Damage** or a failed write stops all writing (`EROFS`) and notes the error in the journal, so the next mount asks for `e2fsck`.
- **Not there.** New blocks in files with a block map (`EOPNOTSUPP`), volumes without a journal, `bigalloc`, `inline_data`, `ea_inode`, `large_dir`, quota, `encrypt`, `verity`, `casefold`, `mmp`, `fast_commit`, `O_TMPFILE`, `RENAME_WHITEOUT`, hole punching, `discard`, `chattr`.

Tests: `cargo test -p ext4-core --target x86_64-unknown-linux-gnu` (own images, random damage, a matrix of mke2fs feature sets, logs against e2fsck's recovery); `--test write` (random operations against a model, power cuts at every point, `e2fsck -fn` as judge); suites `ext4ro`, `ext4rw`, `ext4mod`.

## xfs

[`servers/xfs`](../../servers/xfs) mounts xfs volumes (V5, CRC metadata), **read-only by default**. Every field of the volume and its log is treated as untrusted; damage is `EUCLEAN`. Writing uses [`lib/xfs-log`](../../lib/xfs-log), a transaction layer in Linux's log format whose crash behaviour is checked against Linux's own recovery.

**Read-only mounts.** A dirty log is replayed into memory; the device is not written. `xfs.dirty=norecovery` mounts without replay, `xfs.dirty=refuse` fails the mount. The module build (`XFS_FS=m`) is read-only.

**Read-write mounts** need all of the following, else the mount answers `EROFS`, logs the rule (`[XFS] read-write mount refused, rule ...`) and writes nothing:

- `xfs.rw=1`, and the volume's UUID in `xfs.rw_uuid=<uuid>[,<uuid>...]`;
- a read-write request (no `-o ro`, no `xfs.mountro=1`) on a writable device;
- a volume that passes the gate (`xfs_log::rwgate`): V5, 4 KiB blocks, 512-byte sectors, internal log, no stripe unit, one-block directory blocks, ftype, finobt, rmapbt, lazy counters, no realtime, quota, case-insensitive names or unknown features, inodes up to 1 KiB, every AG header verifies, no inode on an unlinked list, a clean log;
- memory for the transaction reserve (below).

The mount takes the block layer's write fence before the gate reads anything, so only its log writer can write the device.

| Switch (kernel command line) | Default | Adds |
|---|---|---|
| `xfs.rw=1` + `xfs.rw_uuid=` | off | names (mkdir, rmdir, mknod, symlink, link, unlink, rename with `RENAME_NOREPLACE`), setattr, xattrs, POSIX ACLs, `fsync`, `syncfs`, `sync` |
| `xfs.rw_data=1` | off | file data: write, append, truncate, stores through mappings, `fallocate` (reserve, punch, zero, `KEEP_SIZE`), `O_TMPFILE`, `O_DIRECT`. Without it, opening a file for writing is `EROFS` |
| `xfs.rw_reflink=1` | off | shared blocks (needs `rw_data`): `FICLONE`, `FICLONERANGE`, `copy_file_range` within a volume, `FIDEDUPERANGE`. A volume that holds shared blocks needs it for every later read-write mount |
| `xfs.rw_recover=1` | off | a dirty log is recovered on the disk before the mount; without it a dirty volume is refused |
| `xfs.rw_parent=1` | off | volumes with parent pointers: every change of a name writes the pointer |
| `xfs.mountro=1` | off | force read-only |
| `xfs.dirty=recover\|norecovery\|refuse` | `recover` | what a read-only mount does with a dirty log |
| `xfs.cache_mb=N` | 8 (1..256) | metadata block cache |
| `xfs.direct=0` | on | open, stat and close through messages instead of direct calls |

How a read-write mount behaves:

- **Transactions.** One at a time (a sleeping mutex). Readers use immutable inode snapshots and do not take it on a cache hit. A change nobody synced reaches the log after about 30 s; a crash before that loses it whole, never half.
- **Data.** New blocks are unwritten until their data is on the device; then a transaction marks them written and raises the size, so a crash never shows old block contents. Space for that transaction is set aside when a page becomes dirty: a full disk is reported by `write`, not at write-back.
- **Shared blocks.** A clone is logged in pieces; a power loss leaves the first part of a clone, never a wrong block. A write to a shared block goes to a new block, which the transaction that ends the write puts in place. `FIDEDUPERANGE` compares two ranges and gives the second the blocks of the first, each piece in one transaction.
- **Recovery** (`xfs.rw_recover=1`). The log is replayed in memory and the result must pass the gate before anything is written; then the changes go home, unfinished operations are finished and files without a name are freed. A cut at any point recovers to the same state.
- **Errors.** An I/O error on the log shuts the mount down: writes get `EIO`, reads go on, and unmount leaves the log for a replay.
- **End of a mount.** A clean `umount` writes the unmount record. Reboot, poweroff, kexec and `remount,ro` force the log but write no unmount record: the log stays dirty, and Linux or our read-only mount replays it. `remount,ro` is `EBUSY` while an unlinked file is open; `remount,rw` is `EROFS`.
- **Memory.** Allocations made under the transaction mutex cannot fail, because memory reclaim may need that mutex. A read-write mount therefore sets aside a pool of 32 KiB blocks, and inside a transaction small requests are served from it or wait (`mm::slab::nofail`, see [memory](../kernel/memory.md)). Without memory for the pool the mount fails with `ENOMEM`.
- **Not there.** `RENAME_EXCHANGE`, `RENAME_WHITEOUT` (`EINVAL`), collapse and insert range.

Tests: suites `xfsro`, `xfsrecov`, `xfsrwmnt`, `xfsrwdata`, `xfsnofail`, `fsmod`; on the host `tests/xfs/xfsnames-test.sh`, `xfsdatasrv-test.sh`, `xfsparent-test.sh`, `xfsrecover-test.sh`, `xfsnofail-test.sh`.

## overlayfs

`mount -t overlay -o lowerdir=...,upperdir=...,workdir=...` stacks directories of any mounted file systems ([`servers/overlay`](../../servers/overlay)). It follows Linux: whiteouts, opaque directories, copy-up, `redirect_dir`, `metacopy`, `volatile`, `userxattr`, and mounts by unprivileged users in a user namespace. `index=on` and `nfs_export=on` are `EINVAL`. Options, limits and the differences from Linux are in [the overlay design page](../design/overlay.md). Podman keeps its `vfs` storage driver by default ([containers](../userland/containers.md)).

## FUSE

[`servers/fuse`](../../servers/fuse) serves `/dev/fuse` (character device 10:229) and the types `fuse`, `fuse.<subtype>` and `fuseblk`, protocol 7.40.

- **Mounting.** `mount -t fuse -o fd=N,rootmode=<octal>,user_id=<uid>,group_id=<gid>[,allow_other][,default_permissions]`, normally through `fusermount3`. `user_id` and `group_id` are ids of the mounting user namespace. `fuseblk` takes a block device, which stays claimed until the daemon has answered `DESTROY`.
- **Access.** Without `allow_other` only the mounting user reaches the mount. Without `default_permissions` the kernel checks nothing at open, as on Linux; `nodev` and `nosuid`, which `fusermount3` sets for users and which every mount from another user namespace has, are the protection. `/proc/mounts` shows `user_id`, `group_id` and the options Linux shows, so `fusermount3 -u` lets a user unmount only their own mount.
- **Caching.** Names and attributes are cached for as long as the daemon allows. Lookups are counted per node and `FORGET` returns exactly that count. Files use the page cache with write-back caching, shared mappings and demand-paged executables; `O_DIRECT` and daemon-requested direct I/O go past it.
- **A daemon that does not answer** cannot hang the kernel: a caller waits killably, a request left behind by a killed caller is charged to its user (so one user cannot fill the connection for others), and `umount -f` aborts the connection. The last close of the device, or the end of the mount, ends the connection (`ENOTCONN`).
- **Unmount** writes back what is dirty, waits for the daemon and forgets every node. `remount,ro` and back work.

Tests: `fusetest` with the daemon `userland/fusemini`; suites `fuse`, `fusemod`, `fuseoom`.

## Extended attributes and POSIX ACLs

[`servers/xattr`](../../servers/xattr) is the one implementation that the syscall layer and every file system use:

- limits: names up to 255 bytes, values up to 64 KiB (less where the file system has less room: 4076 bytes per f2fs xattr node);
- the namespaces `user.`, `trusted.`, `security.`, `system.posix_acl_access` and `system.posix_acl_default`, and who may read and write each;
- the POSIX 1003.1e ACL evaluator and the validation of ACLs;
- `acl_create`, Linux's `posix_acl_create`: a child of a directory with a default ACL inherits it, a child directory also the default ACL itself, and the umask is not applied then.

Two invariants keep `stat`, `ls -l` and `getxattr` in agreement: **an ACL that says no more than the mode is not stored**, and **when an ACL exists, the group mode bits equal its mask** (`chmod` rewrites the mask). An access ACL that is set takes the set-gid bit away where Linux does, in the same step.

**Every permission check calls this evaluator**: `open`, the path walk, creation, removal, `faccessat`, AF_UNIX `connect`. None tests mode bits on its own. A write, truncate or chown drops `security.capability` and the set-id bits on every file system (`Serve::kill_priv`). See [security.md](security.md#filesystem-permission-enforcement).

`/bin/xattr` ([`userland/xattr-util`](../../userland/xattr-util)) lists, gets, sets and deletes attributes.

## File handles

`name_to_handle_at` and `open_by_handle_at` work per file system, as on Linux. f2fs, tmpfs, xfs, FAT, FUSE and sysfs decode a handle by inode number and generation: a renamed file reopens, a deleted one gives `ESTALE`, and a handle survives a remount. procfs, devpts, mqueue and overlayfs answer `EOPNOTSUPP` (`AT_HANDLE_FID` gives identity-only handles). cgroup2 handles carry an id that is never reused.

## Kernel command-line knobs

| Knob | Default | Meaning |
|---|---|---|
| `fat.rw=1` | off | read-write `vfat` and `exfat` mounts |
| `ext4.rw=1` | off | read-write `ext4` mounts |
| `xfs.*` | | see [xfs](#xfs) |
| `ovl.vfsfs=0`, `ovl.layer_read=1` | on, off | see [overlay](../design/overlay.md) |
| `f2fs.*`, `fsync.console=1` | | see [f2fs.md](f2fs.md#kernel-command-line-knobs) |
| `fscore.*`, `tmpfs.*`, `memfd.memfs=`, `vfs.*`, `procfs.*` | | see [fscore.md](fscore.md#kernel-command-line-knobs) |
| `pcache=0`, `pcache.max_mb=N` | on, half of RAM | the page cache ([memory](../kernel/memory.md#the-unified-page-cache)) |
| block layer and USB storage | | see [block-devices.md](block-devices.md#kernel-command-line-knobs) |

## See also

- [vfs.md](vfs.md): descriptors, path resolution, mounts and their flags, tmpfs, `/proc`, `/sys`, `/dev`.
- [fscore.md](fscore.md): what all file systems share, and file systems as modules.
- [Range operations](../design/fs-range-ops.md): `fallocate`, `copy_file_range`, clones, `FIEMAP`.
- [../development/testing.md](../development/testing.md): `fsbench`, `pcachetest`, `pagecache-crashtest.py`.
