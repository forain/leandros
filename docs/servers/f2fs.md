# F2FS

[`servers/f2fs`](../../servers/f2fs) is the read-write F2FS server behind `/` and `/home`. It writes the on-disk format of Linux f2fs, so Linux can mount, check and write the same volumes, and it runs on the shared [fscore](fscore.md) layer (walk, caches, page cache). It is built in by default (`CONFIG_F2FS_FS=y`); `=m` builds `f2fs.ko`, which `mount -t f2fs` loads.

## Using it

- **Mounting.** `mount -t f2fs <device> <dir>`, also by `LABEL=` and `PARTUUID=` ([block devices](block-devices.md#devroot-and-booting-from-usb)). A volume can be mounted several times; each mount has its own flags. A volume in a file works through a [loop device](block-devices.md#loop-devices).
- **Making volumes.** There is no mkfs in the guest. [`scripts/mkfs-f2fs-populated.py`](../../scripts/mkfs-f2fs-populated.py) builds the root image and [`scripts/mkfs-f2fs-home.py`](../../scripts/mkfs-f2fs-home.py) the home image; `build-all.sh`, `write-usb.sh` and `run-qemu.sh` use them. A volume of Linux's `mkfs.f2fs` mounts as well.
- **Checking.** `python3 scripts/fsck-f2fs.py IMG` checks a volume offline (SIT type per segment, owner entries, summaries, NAT, checkpoint counters; it replays the checkpoint journal). Linux's `fsck.f2fs` accepts our volumes too. `scripts/f2fs-lx-ssa-rebuild.py IMG [--check]` rebuilds owner entries, summaries and counters from the node graph.

Mount options, besides the generic flags:

| Option | Default | Meaning |
|---|---|---|
| `lxcp`, `nolxcp` | off | checkpoints that Linux can read after a power cut ([below](#checkpoints-that-linux-can-read-after-a-power-cut)) |
| `discard`, `nodiscard` | off | tell the disk about freed blocks after each checkpoint ([block devices](block-devices.md#discard)); also with `remount` |
| `ssafix`, `nossafix` | off | repair wrong owner entries in the background ([below](#wrong-owner-entries-ssafix)) |
| `inline_xattr_size=N` | from the volume | slots of the inline xattr area of new inodes (6 to 903) |
| `remount,ro,f2fs_ro=force` | | go read-only although files are open for writing (init's last step of a shutdown) |
| `remount,rw,f2fs_owner=check\|repair` | | [NAT owner repair](#nat-owner-repair) |

`/proc/mounts` shows `lxcp` (or `nolxcp` when it was asked for and is not on) and `discard` while it works.

## What is implemented

- **Format.** The Linux node format: NAT with owner inodes, a mirrored SIT with one segment type per log, SSA summaries and footers, `cp_payload`, the full node tree (largest file about 3.94 TiB), inline data and inline directories (changed by converting them), hashed multi-level directories, hard links, symlinks, special files, inode checksums (verified on read, a mismatch is `EIO` for that inode), xattrs and POSIX ACLs, nanosecond times, `i_generation`. On a volume with `extra_attr` a new inode has the whole extra area, as Linux makes it.
- **Not supported.** Compressed files cannot be opened or truncated (`EOPNOTSUPP`), only deleted, and a volume with the compression feature mounts read-only. A volume of `mkfs.f2fs -O ro` and one with `large_nat_bitmap` mount read-only. A superblock that is neither ours (`LeandrOS lxnode`) nor Linux's is refused; that includes the private layout of volumes made before October 2026. Project quota ids are not looked at.
- **Namespace.** `rename` replaces its target atomically; `renameat2` takes `RENAME_NOREPLACE` and `RENAME_EXCHANGE` (`RENAME_WHITEOUT` is `EINVAL`); sticky directories and `protected_hardlinks` are honoured; `O_TMPFILE` works; set-gid directories pass their group on.
- **Space.** Each log takes the next free block of its segment, then a free segment, then the dirty segment with the most free blocks (Linux's SSR). There is no cleaner that moves blocks: SSR reaches every free block. A block freed since the last checkpoint is not reused before a checkpoint records the free; a request that finds only such blocks triggers a checkpoint and runs again, and `ENOSPC` comes after two checkpoints made no room. Recycled blocks are zeroed before reuse. Node ids are reused once their free is durable.
- **`statfs`** is O(1) and reports what a writer can really use: without overprovision, the reserve kept for Linux and the allocator's own segments.
- **Range operations.** `fallocate` (reserve, `KEEP_SIZE`, `PUNCH_HOLE`, `ZERO_RANGE`), `FIEMAP`, `SEEK_DATA`/`SEEK_HOLE`, `chattr +i/+a`: see [range operations](../design/fs-range-ops.md). `FITRIM` works ([discard](block-devices.md#discard)).
- **`O_DIRECT`.** Alignment is the device's logical block size (`STATX_DIOALIGN`). With `f2fs.diozc=1` large aligned overwrites go to the disk from the program's own pages.
- **Remount read-only** is `EBUSY` while a file is open for writing through any mount of the volume, mapped shared from such a descriptor, or deleted and still in use. With `f2fs_ro=force` it goes through: dirty pages are written first, later writes fail and a store through a mapping is `SIGBUS`. A dirty page that cannot be written (`ENOSPC`, `EIO`) fails a plain remount and is lost by a forced one; the kernel log says how many pages, and `fsync`/`syncfs` report it once per descriptor.

## Linux compatibility

Linux (tested with 7.2) mounts our volumes read-write and `fsck.f2fs` accepts them. Three mechanisms keep a volume usable by both after a crash of either.

- **Linux-made volumes.** A volume from `mkfs.f2fs` or one that Linux wrote last is imported at mount: its checkpoint pack is read as Linux reads it (compacted or per-log summaries, journals), and its `fsync` chain is replayed. A pack whose sizes or journal entries do not fit is never used in part: the mount is read-only with the checkpoint before it, or refused when there is none. Unknown checkpoint flags and a cut resize also give a read-only mount. Such a read-only mount cannot be remounted read-write (`EROFS`); unmount and mount again.
- **fsync chain** (`f2fs.lxchain`, default on). Besides its own roll-forward record, every `fsync` writes Linux-format node chains, so Linux recovers fsynced files after our crash. `f2fs.lxchain=0` turns it off (an fsync on NVMe costs about 5 % more with it).
- **Room for Linux.** Every checkpoint keeps the reserve that `mkfs.f2fs` would, because Linux writes out of place and stops a volume without it. This server fills a volume further than Linux allows: Linux then shows no free space but reads everything.

### Checkpoints that Linux can read after a power cut

The normal checkpoint puts changed metadata into a private journal inside the checkpoint pack, commits, and then writes the blocks to their places. Linux does not know that journal: after a power cut between the commit and the last of those writes it finds a mix of old and new.

With the mount option `lxcp` (or `f2fs.lxcp=1` on the kernel command line for all volumes; `nolxcp` excepts one) nothing that the last checkpoint reaches is written over. Changed nodes and directory blocks move to free blocks, NAT and SIT blocks go to the other copy of their pair, and the version bitmaps in the commit block switch over. The volume is then whole for Linux and for this server at every moment, without a journal. The mount log says `checkpoints in Linux's form (lxcp)`.

- The option holds for one mount. A volume whose tables have one copy, or whose bitmaps do not fit, ignores it with a message.
- A checkpoint needs free blocks for what it moves, so data and nodes each keep 512 blocks free and checkpoints come earlier. When there is no room all the same, the mount goes on in the old form until the next mount (`(lxcp off)`).
- After a cut inside an `fsync` that has not returned, Linux may show a file with its new length whose added part holds old block contents (as Linux's own `fsync_mode=posix`). `f2fs.rfdcrc=0` writes the data first and closes that, for one more flush per appending fsync.
- It is off by default because it costs writes; `f2fslxmeasure.py` measures the cost.

### Wrong owner entries (`ssafix`)

Kernels before 2026-12-24 could leave wrong owner entries (SSA) for blocks that Linux had written. This server does not use them, but Linux's cleaner asks for `fsck.f2fs` when it meets one. The preferred repair is `fsck.f2fs -f` in Linux on the unmounted volume. Otherwise mount with `ssafix` (or boot with `f2fs.ssafix=1`): after a read-write mount a background walk corrects every entry whose present owner no longer has the block there, and logs `[F2FS] ssafix: N owner(s) corrected, ...`. Contradictions and unreadable blocks are left alone. A clean walk marks the volume so that later mounts do not walk again. A walk that an unmount or a crash cuts goes on where it was: each checkpoint keeps the number of NAT blocks that are done (`CP_SSA_AT`, written only with the option), and the first block with something left alone or unreadable holds that place back. A mount without the option drops it.

### NAT owner repair

Before 2026-12-16, roll-forward recovery recorded new dnodes, indirect nodes and xattr nodes as their own owner in the NAT. LeandrOS reads such files correctly, but Linux's `fsck.f2fs` calls the nodes unreachable and **may delete the file data**. Never let it repair such a volume. Instead:

1. Check, unmounted: `python3 scripts/fsck-f2fs.py --owner-check <partition>`. Or mounted: `mount -o remount,rw,f2fs_owner=check <dir>` and `dmesg | grep ownerfix`.
2. Unmount cleanly and back up the metadata area, whose size the check prints: `dd if=<partition> of=<file on another disk> bs=4096 count=N+1`.
3. Repair: `mount -o remount,rw,f2fs_owner=repair <dir>`. The log says `ownerfix: repaired` or `nothing to repair`. `EUCLEAN` means other damage; nothing was written.
4. Unmount, check again (0 entries), then run `fsck.f2fs --dry-run`.

`f2fs.ownerfix=1|2` on the kernel command line checks or repairs every volume mounted in that boot, `/` included; use `2` for one boot only.

## Durability

A **checkpoint** is the full commit of a volume. Changed tables and existing metadata blocks are written as images into the checkpoint pack (a redo journal), then a flush, the commit block with its checksum, a flush, and only then the blocks go to their places. The mount takes the newest pack whose commit block verifies and writes the journal home. Namespace changes (create, unlink, rename, ...) checkpoint synchronously. Unmount and `remount,ro` write a clean checkpoint.

**`fsync`** of a regular file usually needs no checkpoint:

1. *Roll-forward.* The file's dirty data is written in place, then one checksummed record (the images of its dirty node blocks) is appended to the checkpoint pack, with one flush. The mount replays these records. A directory, or a file linked, unlinked or renamed since the last checkpoint, takes a checkpoint instead; a file created since then does not.
2. *Nothing to do.* An fsync whose file has nothing uncommitted returns at once. Dirty page-cache pages are written before that decision.
3. *Group commit.* An fsync that needs a checkpoint waits up to `min(f2fs.fsync_delay_ms, 2 x the recent checkpoint time)` so that others share it. A lone fsync does not wait.
4. *Lazy fsync* (`f2fs.fsync=lazy`, off). `fsync` returns at once and a checkpoint starts within `f2fs.lazy_s` seconds; a power cut in that window loses everything since the last checkpoint. `sync`, `syncfs`, unmount and poweroff stay synchronous. For very slow sticks only.

Dirty data is written back every 30 s. With `f2fs.jguard` (default on) an fsync that would write a block of which the last checkpoint journal holds an older version takes a checkpoint instead, so replaying the journal cannot undo it. `rf_jguard` in `/proc/f2fsstat` counts them.

## Errors and damage

- **A failed metadata read stops all writes** to that disk until the volume is mounted again: what could not be read is zeros in memory. `sync` and `fsync` answer `EIO`; the volume stays at its last checkpoint. A failed read of file data only fails that read.
- **A request that cannot read a block changes nothing**: everything it did is taken back and the caller gets `EIO`.
- **A mount that cannot read a block it needs is read-only** (a pack, its journal, fsync records, tables) and shows what can be read; `remount,rw` is `EROFS`. Only a volume without a readable superblock or checkpoint pack is not mounted. A pack with a wrong checksum is a torn commit: the other pack is used, read-write. A journal with a wrong checksum is disk damage: the other pack is shown, read-only.
- **What the medium says is checked before use** ([`sane.rs`](../../servers/f2fs/src/sane.rs)): superblock geometry (else the second superblock, else `EUCLEAN`), node footers (number, owner, position), and data addresses, which must lie in the main area. A request that meets a wrong node or address changes nothing and gets `EUCLEAN`; the volume goes on. A volume larger than its device mounts read-only.
- **A checkpoint whose commit may or may not have reached the disk** is taken back before the next one; no fsync record is appended to a pack that might be half valid.

## How it works

Requests reach the volume through the fscore `Serve` of its mount: names, attributes and file pages are cached there, and a cache hit never enters the f2fs code. File data lives in the [page cache](../kernel/memory.md#the-unified-page-cache); f2fs keeps a **block cache** for metadata (1/32 of RAM within 4 to 64 MiB, `f2fs.cache_kib=`), an open-file table (grows to 16384 per mount; directories take a slot) and the checkpoint, NAT and SIT state.

Each volume has its own sleeping, fair lock; work on one volume never takes another's. The order is: the volume's checkpoint lock, its volume lock, the disk.

### Performance on slow media

The design rule is **no device I/O with the volume lock held**. It comes from a USB 2.0 stick whose small writes take up to a second: every hang on it was a lock held across such a write.

- **Requests retry instead of waiting** (`with_mount`). A request runs with the lock held and the block cache in no-I/O mode. A block that is not cached becomes the request's *miss*: its changes so far are undone, the lock is dropped, the block (and up to 16 recorded misses, plus a read-ahead window of `f2fs.mra` blocks) is read, and the request runs again. Only the miss-free run takes effect, so requests stay atomic. New request kinds must be undoable to fit this model.
- **File data is read with the lock dropped** and validated by per-inode generations.
- **Write-back runs in a background task**, in runs of up to 240 blocks; dirty pressure wakes it instead of forcing a checkpoint in the caller.
- **One checkpoint or fsync at a time writes to a volume**, and each volume has its own write-back state, so an fsync never waits for the disk of another volume.

Still done under the lock: mount, unmount, `remount,ro`, shutdown, callers that may not sleep, and requests that need more than 1024 reads.

### Diagnostics

- `/proc/f2fsstat` (built-in f2fs only): counters such as `cp_total` and `dio_zc_bytes`, and the time of the first checkpoint phase in parts (`cp1_<scan|list|alloc|copy|rest|total>_<wall|cpu>_<last|max>_us`) with the number of blocks it copied (`cp1_blocks_<last|max>`). `scripts/f2fs-cp1-measure.sh`, run as root on the machine, makes checkpoints of rising size and prints a line for each.
- Kernel log, every 5 s when there was activity: `[fsync]` (top callers with latency) and `[ckpt]` (checkpoints by reason, blocks and time per region). `fsync.console=1` also prints them on the console. A long hold of the volume lock is followed by a line that names the request.
- `/sys/fs/f2fs` and `/sys/module/f2fs/parameters/` (`mra`, `fsync_delay_ms` can be changed at run time).

## Kernel command-line knobs

All are read from the kernel command line; a key given twice takes the last value.

| Knob | Default | Meaning |
|---|---|---|
| `f2fs.lxcp=1` | off | `lxcp` for every volume |
| `f2fs.lxchain=0` | on | no Linux-format fsync chain |
| `f2fs.rfdcrc=0` | on | fsync writes data before its record (one more flush) |
| `f2fs.ssafix=1` | off | `ssafix` for every volume |
| `f2fs.ownerfix=1\|2` | off | check / repair NAT owners of every volume |
| `f2fs.jguard=0` | on | no journal guard for fsync (always on with `f2fs.diozc=1`) |
| `f2fs.diozc=1` | off | page-aligned `O_DIRECT` overwrites of 32 KiB or more go to the disk without a copy and without the volume lock; cached pages of the range are dropped before and after |
| `f2fs.fsync=lazy` | strict | lazy fsync |
| `f2fs.lazy_s=N` | 5 (1..600) | deadline of the lazy-fsync checkpoint |
| `f2fs.fsync_delay_ms=N` | 1000 (max 10000, 0 off) | cap of the group-commit window |
| `f2fs.fsyncbatch=0` | on | no per-file fsync, group commit or batched miss reads (for comparison) |
| `f2fs.rf=0` | on | every fsync of a changed file takes a checkpoint |
| `f2fs.mra=N` | 8 (1 off) | blocks read per metadata miss |
| `f2fs.nostall=0` | on | misses are read with the lock held |
| `f2fs.cache_kib=N` | RAM/32, 4..64 MiB | block cache size |
| `f2fs.ssr=0` | on | never reuse a dirty segment |
| `fsync.console=1` | off | `[fsync]` and `[ckpt]` lines on the console |

Test only (they drop writes or damage volumes mounted under `/mnt`): `f2fs.crashpt=N`, `f2fs.crashpt_mount=K`, `f2fs.cpfail=1|2|3`, `f2fs.cpunk`, `f2fs.ownerbug=1|2`, `f2fs.nid_max=N`, `f2fs.rfdrop`, `f2fs.lxtorn`, `f2fs.rfverify=0`, `f2fs.nidscan=0`.

## Limits

- One checkpoint per volume writes all its dirty state; an fsync that must checkpoint pays for it.
- The roll-forward area is what the checkpoint journal leaves of its pack; when it is full, fsync checkpoints.
- The block cache's last-resort eviction and the out-of-memory checkpoint write in place and are not crash-atomic.
- Free blocks between nodes in older node segments count as free in `statfs`, but only new nodes can take them.
- An inode that an older LeandrOS made on an `extra_attr` volume lacks the extra area. Linux reads it wrong once its first block address is large; `fsck-f2fs.py` names each. Repair by copying the files in LeandrOS (`cp -a`, rename), not with `fsck.f2fs`.
- A symlink that leaves the volume is handed back to the VFS, which continues the walk ([VFS](vfs.md#path-resolution)).
- As a module, `/proc/f2fsstat` and `/sys/fs/f2fs` are missing.

## Code and tests

- [`servers/f2fs/src/lib.rs`](../../servers/f2fs/src/lib.rs) (the server), `fsimpl.rs` (fscore traits), `durable.rs` and `durable/` (checkpoint, roll-forward, `lxcp`), `vol.rs` (per-volume locks), `sane.rs`, `errdevs.rs`, `trim.rs`, `ssafix.rs`, `ownerfix.rs`, `resv.rs`, `diozc.rs`, `jhomes.rs`; the module is [`modules/f2fs`](../../modules/f2fs).
- Host: `cargo test -p f2fs-server` (includes the `lxcp` cut tests; `F2FS_SEEDS`, `F2FS_CUTS`, `F2FS_SAVE=<dir>`), [`servers/f2fs-tests`](../../servers/f2fs-tests).
- Guest programs: `f2fstest`, `vfstest`, `fsbench`.
- Suites: `f2fscrash` (power cut at every Nth block, `f2fscrashtest.py`; `--crashpt N --wseed N` replays one case), `f2fscrashlx` (Linux recovers and checks; needs KVM), `f2fscrashlxcp`, `f2fslxcp`, `f2fscp`, `f2fscommit`, `f2fsfull`, `f2fsorphan`, `f2fsgc`, `f2fsdamage`, `f2fsreaderr`, `f2fsowner`, `f2fsnest`, `f2fsdio`, `f2fsdiozc`, `f2fsmod`, `f2fsstress`.
- Interoperation: `scripts/f2fslx/interop.sh <lxdef|lxnoi|lxext|home|all>` mounts Linux-made images in a guest and lets Linux check and write ours; known gaps are in `scripts/f2fslx/interop-known-failures.txt`.
- The home volume persists across boots: judge tests that leave files there on a fresh image.
