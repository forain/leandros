# XFS test images and Linux oracles (stage G0)

Images are made with Linux `mkfs.xfs` and populated/dirtied with Linux loop mounts (sudo,
own images only; never a device, never the real /data). Linux and xfsprogs are oracles only.

- `mkimg.sh xs|xm|xl [OUT]` sparse image with /data's exact feature set; rejected unless
  `xfs_db -c version` equals the /data string (`tests/golden/xfs/data-version.txt`).
  xs 1 GiB/4 AGs, xm 32 GiB/32 AGs, xl 1.4 TiB sparse with /data geometry.
- `populate.sh IMG [seed]` deterministic tree (all dir sizes, extent forms, xattrs, symlinks,
  reflinks, specials, bigtime extremes), clean unmount.
- `dirty.sh IMG [seed] [ops]` concurrent random workload then `shutdown -f`: dirty log.
- `oracle.sh version|repair|logstate|dump|log|tree|replay|all IMG [OUTDIR]`
- The crash suites unmount through `xfs_umount` (`lib.sh`: waits until the image's loop device is released) and check through
  `xfs_repair_n`; when repair finds something, `IMAGE.evidence.txt` holds the loop devices, the mounts, the kernel's messages of
  that mount, a second run and whether the image changed between the two.
- `factory.sh [NDIRTY]` end to end (XFS_XL=1 adds xl).

Images go to `$XFS_IMG_DIR` (default `$XFSIMG`, the variable of the run-leandros suites, else `~/xfsimg`), never into the repo. Not done here:
`xmeta` (needs the user's OK for the freeze).

### Debug guest and aged images

- `dbgguest.sh kernel SRC` builds a Linux kernel with `CONFIG_XFS_DEBUG` and `CONFIG_XFS_ONLINE_SCRUB` from a source tree outside
  the repo; `dbgguest.sh check IMG` (or `oracle.sh debug IMG`) boots it in KVM over a copy of the image: mount with replay,
  `xfs_scrub -n`, unmount, then `xfs_repair -n`. Any XFS assertion, WARN, corruption message or finding fails.
  `dbgguest.sh selftest` checks the judge of the guest's log without a guest.
- `ageimg.sh tools SRC` builds `fsstress` and `fsx` from an upstream xfstests checkout outside the repo; `ageimg.sh age xs OUT [SEED]`
  makes an aged clean image, `ageimg.sh dirty IMG OUT [SEED]` a dirty one by SIGKILLing the guest inside fsstress.
- Kernel, tools, initramfs and logs live in `$XFS_ORACLE_DIR` (default `$XFS_IMG_DIR/oracle`).

`fmt-test.sh` runs the `lib/xfs-core` host tests (on-disk format crate, lane xfsfmt): every
structure of `xs`/`xm`/xdirty parsed and CRC-verified, fields cross-checked against `xfs_db`
print output, the whole directory tree/attrs/symlinks/parent pointers/rmap against the Linux
mount manifest, plus corrupt-CRC / misplaced-block / unknown-feature refusals. `--test damaged` needs no image: volumes made in
memory with right checksums and wrong contents must be refused after few reads and with little memory (the write library has the
same in `lib/xfs-log/tests/damaged.rs`, on `xs.img`).

## Log parser and in-memory replay (lane xfslogrd, `lib/xfs-log`)

`lib/xfs-log` (no_std + alloc, forbid unsafe, device read through a `BlockDev` trait and never
written) parses the V5 log: record headers + cycle data + CRC (`h_crc` covers the 328-byte header,
the used extended headers and the on-disk body), head/tail search by cycle-number bisection with
torn-tail fallback, transactions across records, and every item type (buf, inode, icreate, EFI/EFD,
RUI/RUD, CUI/CUD, BUI/BUD, ATTRI/ATTRD, XMI/XMD). Unknown item types, realtime/quota items,
inode-fork owner changes and unknown `features_log_incompat` bits are refused, never skipped.
`recover()` runs pass 1 (cancel table) and pass 2 (buf, inode, icreate replay with the LSN rules)
into a sector overlay; unmatched intents are returned as `pending` for the intent-recovery lane.

- `xlog dump IMG` lists transactions/items; `logdump-cmp.py` checks it equals `xfs_logprint -t`.
- `logcmp.sh IMG` lets Linux mount-replay a COPY and compares every sector our replay touches;
  the image hash is checked unchanged.
- `dirty2.sh OUT SEED` fresh image + seeded dirty-log profile (log wrap via `wrapload.py`,
  logbsize 32k..256k incl. extended headers, intents, CoW, exchange, punch/collapse, syncfs, log
  pusher, flushed/unflushed shutdown); `xlog tear` damages the newest record (torn write).
- `logrd-test.sh [N] [JOBS] [SEED]` is the soak: PASS = all touched sectors equal Linux's;
  PASSX = equal except AG headers/btrees/inode sectors, which Linux rewrites after replay when the
  mount has more to do (unlinked inodes, intents, CoW staging cleanup: lane xfsintent's job).
- `cargo test -p xfs-log` (XFS_TEST_IMG=xs.img): hand-built logs for wrap, torn tail, continued
  ops, extended headers, cancels, uncommitted transactions, refusals.

## Read path (lane xfsread, `lib/xfs-core/src/read.rs`)

`Fs<D: BlockDev>` reads inodes (inobt-checked, sparse chunk holes refused), extent maps (extents/btree,
nrext64), file data, symlinks, the four dir2 forms (readdir + hash lookup), attrs (sf/leaf/node/bmbt
fork, remote values, hash get) and parent pointers. `read-test.sh` walks xs, xr, xsp, the three
Linux-replayed xdirty images and the raw xdirty images (through the xfs-log in-memory replay) and
compares with the Linux manifests (`oracle.sh tree`: tree/hashes/xattrs/symlinks/pptrs) and
`xfs_db bmap`. `readimg.sh xsp|xr` builds the extra images (sparse inode chunks; bmbt height 2,
attr fork in btree form, odd names, 300 hard links).

## Log writer (lane xfstrans, `lib/xfs-log/src/write.rs`)

`XLog<D: LogDev>` is the write side of the log: `trans_alloc` (reservation, pushes the CIL and
the AIL when short, `LogFull` otherwise), buffer items (`buf_get`/`log_buf`, 128-byte dirty chunks,
blf type tags) and inode items (`inode_mut`/`log_inode`, CORE region), the CIL (one copy per item,
relogged in place), the iclog writer (v2 records, h_size 32 KiB, cycle stamping incl. wrapped
blocks, CRC, split writes at the wrap), the AIL (home write with block LSN + CRC stamped and a
pre-write verifier, FLUSH, then the tail moves into the NEXT record header), `cover()` (two dummy
sb transactions with the AIL drained after each), `unmount()` (unmount record) and shutdown on any
error (no later write; the log on disk stays recoverable).

Device contract (`LogDev`): `write(daddr, data, preflush, fua)` + `flush()` over a volatile cache.
Per checkpoint: first record PREFLUSH, the record holding COMMIT PREFLUSH|FUA, every 8th record PREFLUSH, the rest plain. Calls are synchronous: `write` returns when the write completed, a flush covers only completed writes (an async port must wait for completion before each flush).

- `xfstrans-test.sh [N] [JOBS] [SEED]`: cargo tests + the crash matrix. Per seed the workload
  (inode times/mode/uid via inode items, sb label via a buffer item, forces, AIL pushes; some seeds
  with a 1 KiB iclog = multi-record checkpoints, a tiny space limit = constant tail pushing, a log
  formatted just before the wrap, the unmount inside the crash window) runs on a simulated device
  that journals writes and flushes. A crash is rebuilt at a random event with the volatile-cache
  model: writes not covered by a flush/preflush/FUA survive, vanish or tear per sector; the write in
  flight tears. Then Linux mounts a copy (replay), unmounts, `xfs_repair -n` must be clean, and
  four things must agree: our in-memory replay, Linux's result, the model after j commits with
  acked <= j <= total, and our touched sectors vs Linux's (`xlog cmp`; only sb LSN/CRC may differ,
  Linux re-logs the sb at unmount). Clean unmounts must mount as "clean mount" and repair clean.
  Only image files under `$XFS_IMG_DIR/xfstrans-work` are mounted (guarded, stale-loop check).
- Scenario matrix (env `XFSTRANS_SCEN`, one review finding each; the random seeds cannot reach them):
  `m1` three AGF buffer chunks relogged in different checkpoints while the AGF is pinned in the CIL
  across an AIL push (dirty-chunk map), `m2` an inode modified by an open transaction across an
  explicit AIL push and across `trans_alloc` pass 0, `m3` checkpoints of 25+ records (64-byte iclogs,
  mode 1: a random subset of the unflushed records survives; PREFLUSH every 8th record), `lap` big
  transactions (500..1500 inodes) on xs (its 64 MiB log is mkfs's minimum) for 1.3 laps so the head
  physically wraps and stale previous-lap records lie ahead. m1/m2 crash at every journal event, m3
  and lap at evenly spaced events (plus lap seed 1 k=6354, a former BadCrc refusal). AGF spare
  bytes (100..108 and 132..140) are the two independent chunks: the sb has no free field in chunk 1
  (padding must stay zero, stripe/log-sector fields fail Linux's verifier).
- `cargo test -p xfs-log --test write` also pins the findings without Linux: relog chunks (M1),
  held items across pushes (M2), flush every 8th record (M3), sb counters synced at unmount (S8),
  stale previous-lap records hiding a hole in 80+ hole/end variants (S1), torn head over the old tail
  (S2). Held items: `buf_get(tp, ..)`/`inode_mut(tp, ..)` take a hold released at commit/cancel.
- `examples/xfstrans.rs`: driver (`prep`, `events`, `crash`, `final`, `state`).
- Reader fixes this lane forced (both seen as Linux recovering what we refused): ops of a
  transaction whose START precedes the tail are skipped (tail inside a checkpoint); `locate()`
  walks the prev-block chain of the last records and falls back to before a hole when a middle
  record of a checkpoint was lost while a later one landed.

Block layer gaps for the in-kernel port (checked 2026-12-07): `BlockDevice` has `write_sectors` and
`flush` only: no FUA, no PREFLUSH flag. NVMe: the write command never sets FUA (CDW12 bit 30), flush
is sent only when VWC is set (correct); virtio-blk negotiates no feature bits (no F_FLUSH, no
F_CONFIG_WCE) yet sends T_FLUSH, and has no FUA at all (virtio-blk has none: FUA = write + flush);
usb-storage has SYNCHRONIZE CACHE; SD (`sdhci::flush`) is a no-op that returns true. The port needs
`write_fua`/`write_preflush` (NVMe: FUA bit when ONCS/FUSES allow it, else write + flush; virtio:
negotiate F_FLUSH and honour WCE; SD: a real cache flush or write-through), and a way to see
whether a device has a volatile cache at all.

## Allocator (lane xfsalloc, `lib/xfs-log/src/{space,defer}.rs`, `lib/xfs-core/src/allocfmt.rs`)
- `Alloc { xl, tp }` works inside a log transaction: bnobt and cntbt (insert / delete / split / merge /
  root growth and collapse, kept equal to each other), AGF counters (freeblks, longest, btreeblks =
  non-root blocks of all three trees, rmap_blocks = every rmapbt block), the AGFL (refilled from free
  space and trimmed, with hysteresis; every block moved to or from it keeps its OWN_AG rmap record),
  rmapbt map / unmap with merge and split (overlapped-interval keys: low and high key per node entry,
  node keys keep the attr-fork and bmbt-block bits and drop only the unwritten bit, as in Linux-made images), `alloc_vextent` (preferred AG, trylock pass then ordered lock pass, quick
  reject by AGF longest), exact / near / by-size choice.
- Deferred operations (`Dfops`, `Alloc::finish`): EFI + RUI intents are logged in the caller's transaction, the
  transaction rolls, the work (rmap first, then free space) and the EFD + RUD done items go into the
  next one. Intent ids increase, so intents reach the log in creation order. An intent holds the AIL
  tail until its done item is checkpointed. `buf_inval` logs cancel items for freed tree blocks;
  `log_inode_fork` logs the data fork extent list (ILOG_DEXT) until the inode is home.
- Review fixes (lane xfsalloc2): MF1 busy extents: `free_now` marks the
  freed range busy (per transaction, moved to the log at commit, cleared when `log_force` made a checkpoint
  durable); `pick` trims busy blocks off the candidate record, the AGFL refill skips them, and when that leaves
  nothing and committed frees are not durable yet the log is forced and the pick retried. MF2: after the intents'
  commit any error in the work shuts the log down (no unmount record, recovery replays the intents);
  `unmount`/`cover` refuse while an intent is in the AIL; the free path tolerates a short AGFL (`agfl_fix_soft`,
  refilled from the freed blocks afterwards); `XLog::fault_trans_alloc` is the test hook. MF3: RUI flag bits
  ATTR_FORK 1<<31, BMBT 1<<30, UNWRITTEN 1<<29 (host test against `/usr/include/xfs/xfs_log_format.h`). SF1 keys
  (checked with `xfs_db` on a Linux-made rmapbt: keys keep attrfork/bmbtblock, low and high). SF2 the work runs in
  transactions of `Dfops::batch` (6) extents, each logging the done items of the intents it replaces and new
  intents for the rest (relog), and a commit that logs more than its reservation shuts down. SF3 `Txn` has a `Drop`
  that poisons the log (shutdown at the next call). SF4 an exact request only tries its preferred AG. SF5
  `alloc_vextent` answers None without dirtying the transaction when nothing fits, and skips an AG whose free
  space cannot even refill the AGFL. S5 `verify_home` checks AGF/AGFL/btree blocks (magic, level, numrecs, blkno,
  CRC) before a home write.
- `lib/xfs-log/tests/alloc.rs` (needs `XFS_TEST_IMG`; works on xs and xa), `lib/xfs-core/tests/allocfmt.rs`.
- `allocimg.sh`: the `xa` image: 512 MiB, **1 KiB blocks** (bnobt leaf 121 records, rmapbt leaf 40: a few hundred
  extents split every tree), agcount 4, 240 empty files made through a loop mount of the image file.
- `xfsalloc-test.sh [N] [JOBS] [SEED]` (also run at the end of `xfstrans-test.sh`, `XFSALLOC=0` skips): the
  crash matrix over alloc/free workloads. The workload (`examples/xfsalloc.rs`) fills the files'
  extent lists to 85 %, frees down to 40 % (every free leaves a hole: >100 free extents per AG,
  trees reach level 2, the rmapbt level 3), mixes, then drains to 5 % (merges). Each operation is one
  transaction: AG selection, free-space trees, the file's fork, intents; the rolled transaction does
  the rmap and free-space work. Frees are whole, tail, or a hole in the middle. Per seed a crash after a
  random journal event (volatile-cache model, mode 0/1/2; a quarter of the operations force the log
  between intents and work, so crashes fall there), then
  - ours: our replay gives the files' extent lists; linux: mount replays the log and finishes the
    unfinished EFI/RUI, `xfs_repair -n` clean, extent lists equal the state after j commits, acked <= j <= total;
  - ours == linux on the extent lists; our view of the Linux-recovered image (`xfsalloc freesp`: structural
    checks, bnobt == cntbt, counters vs records, rmap vs AGFL/free space) equals `xfs_db agf` counters and
    `xfs_db freesp -a N -s` (xfs_db counts each AGFL block as a free extent of 1 block: ours + flcount).
  Scenarios of lane xfsalloc2 (each failed on cba970f8): `data`, `busy`, `datameta` write a pattern per (inode,
  file block, generation) into every new extent through the device with no flush and compare the file CONTENT of the
  recovered image with the model (`busy` strictly alternates free and reallocate-by-size; `datameta` allocates after
  the drain, when the AGFL returns merged tree blocks; crash points right after the data writes, mode 0/1);
  `enospc` fills AG 0 to zero free blocks and then frees a middle block and allocates one block 160 times (leaf
  splits with no free space: the free must work); `fault` makes `trans_alloc` fail right after the intents of a
  free are durable (the fs must shut down, the unmount must be refused, recovery finishes the free; a clean
  log leaves the extent neither free nor mapped: `xfs_repair -n` fails); `flags` on image `xf` (no parent pointers,
  so files have no attribute fork): unwritten extents of real files, attr-fork and bmbt-block rmap mappings owned
  by unused inodes (freed again by the end; repair is only required at the end state), the mappings of
  the Linux-recovered image must equal the model. Env `NEWSCEN`, `NEW_K`, `DATA_K` select them.
  Older scenarios: evenly spaced crash points of two seeds, `frag` (fill only: deepest trees at the crash), `tiny` (4096
  log blocks: the AIL is pushed constantly). Clean-unmount seeds: Linux mounts without replay,
  `xfs_repair -n` clean, freesp equal.
- Crash model change this lane needed (`tests/common/sim.rs` `crash_image_unit`): writes outside the log tear in
  units of one fs block, log writes per sector. A multi-sector btree block torn at a sector (new header
  LSN, stale body) is skipped by LSN-based replay in Linux too; XFS assumes block-sized atomic writes.
  `xfstrans-test.sh` keeps the per-sector model.
- Findings fixed on the way (all were seen as Linux refusing a crash image or `xfs_repair -n` output):
  `agf_btreeblks` counts the rmapbt's non-root blocks too; rmapbt node keys carry the file offset without
  its flag bits; a freed extent must not be taken for the AGFL while its file mapping still exists
  (unmap before free, in the work transaction and in the intents' log order); the AGFL window needs
  hysteresis (tree levels flip at the leaf boundary).


## Matrix baseline and rmap flags (lane xfscmp)
- Crash bases are in the state Linux leaves after one mount. A pristine mkfs image has the quota inode numbers 0; the first
  mount rewrites them to NULLFSINO and logs the sb again, so replay cases on a fresh image showed `FAIL-cmp` (sector 0, bytes
  160..175 and 232..235 besides the sb LSN/CRC). `xfstrans-test.sh` copies `xs.img` to `$W/xs.base.img` and runs
  `xfs_normalize_img` (lib.sh: guarded loop mount + umount of that copy). Check a suspicious baseline with
  `xfs_db -r -c 'sb 0' -c 'p uquotino' IMG` (0 = pristine, null = normalised).
- Scenario lists are de-duplicated (equal lines raced on the same image files) and the alloc matrix runs with its own
  `OUT` (it used to truncate the trans matrix results).
- bmbt-block rmap records (flags BMBT) are never carried by an RUI: Linux's recovery drops the bit (trace events
  `xfs_rmap_deferred`/`xfs_rmap_lookup_le_range_result` show `data ... flags 0`) and its unmap hits another record or none
  (`rm_startblock > bno || ...` corruption, mount refused). Their map/unmap runs directly in the allocating / EFI-logging
  transaction. Attr-fork and unwritten flags survive the RUI round trip (checked by `flags`).
- `xfsalloc rmaps IMG [replay [AG]]` lists the rmap records (our replay applied with `replay`).

## Read-only recovery of dirty logs (lane xfsrecov, gate G2, `servers/xfs`)

`servers/xfs` mounts a volume with a dirty log read-only by running `xfs_log::recover` (log
pre-scan, pass 1 cancel table, pass 2 buffer/inode/icreate replay with the LSN rules) and laying
the replayed 512-byte sectors over the device reads (`RoBlk` overlay; the superblock is gated again
through it). The overlay lives in memory only: the log is read through the read-only device
handle, the write fence goes up as before, nothing is ever flushed. Policy: `xfs.dirty=recover`
(default) / `refuse` (EUCLEAN) / `norecovery` (also the mount option: the stale on-disk state).
Unknown items, unknown `features_log_incompat` and damaged records refuse the mount (EUCLEAN).
Unfinished EFI/RUI/CUI intents change no file, directory or xattr and are left (logged); unfinished
BUI/ATTRI/XMI intents would show a half-done operation and refuse the mount until a writable mount
exists to finish them. Unlinked-inode lists are not processed (those inodes are unreachable by name).

- `recovimg.sh OUTDIR` makes the image set with Linux's recovered view of each as the oracle:
  the factory's `xdirty-1..3`, `xcr-1..6` (lib/xfs-log writer crash images, dropped/torn writes; xcr-2/5 have a root dir the random chmod of the writer workload made unreadable for the unprivileged user: a harness problem, `oracle.sh tree` now walks as root),
  `xd2-1..4` (dirty2.sh profiles). Images whose log is not dirty are dropped.
- suite `xfsrecov` (`.claude/skills/run-leandros/xfsrecov.py`): all images as virtio disks, per
  image `/bin/xfsrotest` (ro mount, full tree/hashes/xattrs/symlinks vs the oracle, write fence),
  the guest console must show the in-memory replay line per image, and the host hash of every image
  is unchanged afterwards. `XFSRO_NTH=k` selects the k-th XFS disk (the images share a uuid).

## Inode matrix (lane xfsinode)
- `xfsinode-test.sh [seeds] [cases] [jobs]`: inode create/remove (inobt + finobt, sparse chunks, icreate item, unlinked
  lists, bigtime/nrext64 flags) on `xa.img`, the sparse image `xp.img` (`sparseimg.sh`: no free extent of a chunk size, so
  only sparse granules fit) and a tiny-AG image. Linux must replay our crash images, `xfs_repair -n` clean, our agi/sb
  counters equal `xfs_db`; tmpfile-style inodes sit on the unlinked list, so the post-Linux state equals the base.
- `XFSINODE_BREAK_CHECK=1` runs breaks 1..5 (stale finobt, no icreate, unlinked pointer not logged, agi freecount,
  no bigtime/nrext64) and requires each to be caught.
- Observed with tracefs on Linux (oracle only): the cluster buffer is `spino_align` blocks with sparse inodes; replay order
  per transaction is ICREATE, plain bufs, inode items, inode bufs (unlinked pointers only); the AGI verifier refuses unlinked
  entries below the first chunk, so no chunk is placed in the first chunk span of an AG.
## File data path: bmap, writeback, truncate/punch/fallocate (lane xfsbmap)
- `lib/xfs-log/src/bmap.rs`: the data fork in core (`Fork`: sorted extents merged when file and disk continue with equal
  state), `load`/`store` (extents format while the list fits the inode's fork, else an inode-rooted bmbt: leaf blocks
  filled evenly, levels added until the root fits, siblings relinked, blocks reused in order, surplus blocks freed, only
  blocks whose bytes changed are logged, both directions of the conversion), `alloc_range` (holes -> new blocks,
  unwritten or written, exact-continuation first), `unmap_range` (EFI + RUI queued), `convert_range` (unwritten <->
  written: the fork and the rmap record's flag in one transaction, no intent). bmbt blocks: rmap owner = inode, offset 0,
  BMBT flag, direct in the transaction (an RUI cannot carry the flag); a freed one gets a cancel item.
- Inode logging: a btree-format fork is logged as ILOG_DBROOT, the root as an in-core block (72-byte long-format header
  with null siblings/blkno, then keys and pointers packed for the record count; observed in a Linux log with `xfs_logprint`
  and the raw log bytes); our replay turns it back into the inode's root layout (keys/pointers spaced for the fork
  capacity). `XLog::inode_view` reads an inode without holding it.
- Intents BUI/BUD (`defer.rs`: `Dfops::bui`, `BuiWork`): one BUI per extent (type MAP 1 / UNMAP 2, flag 1<<30 unwritten),
  logged before the RUI/EFI of the chain; the work transaction edits the fork, queues the RUI for the rmap change the
  mapping change implies (Linux's recovery does the same), logs the BUD and the new RUI; a fork whose tree shrinks logs
  an EFI for its freed blocks in that transaction. A BUI never frees blocks (Linux finishes it as a remap), so an unmap
  is paired with an EFI when blocks must go, and a MAP/UNMAP pair moves a block between files with no allocation.
  `Files::move_bui` (crash-matrix scenario `bui`, 28/28 and in the full run) works against Linux's recovery.
  `Files::punch_bui` (BUI unmap + EFI free) is REMOVED (lane xfswrfix, MF2): its EFI sat ahead of the RUI of the rmap
  removal in log order, which Linux's recovery cannot finish (it frees by EFI and the captured unmap then finds no record).
  Linux never pairs a REMAP-style BUI unmap with a sibling EFI. The BUI chain now logs its RUI before any EFI too.
  truncate/punch do not use it: they edit the fork in the transaction and queue EFI + RUI like Linux's own unmap path (matrix-proven).
- `lib/xfs-log/src/file.rs` (`Files`): host page-cache model (a page is a block; sizes are block multiples, no partial
  block to zero), `write`, `writeback`, `fsync`, `truncate`, `punch`, `fallocate`, snapshots after every committed chain.
  **Ordering choice: allocate unwritten, write the data, convert + set di_size.** Writeback of a range without blocks is
  (1) a chain that maps unwritten extents (alloc + bmap + rmap), (2) the data writes, (3) one transaction that converts the
  range to written and sets di_size. The conversion is in the log only once its checkpoint is, and that checkpoint starts
  with PREFLUSH, so the data is durable first; a crash before (3) leaves unwritten extents (zeros). Why not "write data,
  then update the size": it protects only appends, but a hole inside the file, a range rewritten after punch or blocks
  freed by another file are mapped as written over stale blocks the moment the mapping is logged; unwritten extents cover
  every case with one rule (Linux's direct I/O path does the same). An in-place overwrite logs nothing: fsync = data, log
  force (PREFLUSH), device flush. fsync checks its own intent (every user block mapped, written, inside di_size).
  Shrinking: size first (one transaction), then the blocks; fallocate sets di_flags PREALLOC like Linux (without it Linux
  trims blocks beyond EOF when it inactivates the inode, a mount of a crash image can do that: the checker leaves
  unwritten extents beyond EOF of inodes without the flag out of both sides). Not done: ENOSPC reservations at write time,
  partial-block writes/truncates (tail zeroing), reflink/CoW, data fork of attr-less non-regular files.
- `examples/xfsbmap.rs` + `xfsbmap-test.sh [N] [JOBS] [SEED]` / `xfsbmap-test.sh broken`: the crash matrix on the xa image
  (1 KiB blocks, 12 empty files, pattern per (inode, block, generation); data goes through the volatile-cache device model
  with no flush). Scenarios: `mix`, `btree` (3 files, sparse blocks: extents <-> btree both ways), `deep` (1400 isolated
  blocks: two-level tree, then punched), `unwr` (fallocate + writes into preallocation: unwritten -> written splits),
  `stale` (fill, fsync, free, refill: reused blocks hold other files' data), `bui`. Crash points: evenly spaced and right
  after the data writes of a new extent (before the conversion), modes 0/1/2. Per case: our replay and Linux's replay
  (mount) give the extents + size of snapshot j >= acked; **every written extent's blocks hold a version of exactly that
  (inode, block) written at that place (or, for a moved block, its pattern), never zeros, garbage or another file's
  bytes** (`CONTENT-VIOLATION ino fb fsb holds ...` names what was found); `xfs_repair -n` clean; free space equals
  `xfs_db`; what a Linux mount reads of each file equals our reader's view (cmp per file); clean-unmount cases mount without
  replay. Full run (`xfsbmap-test.sh 12 4 1`): 396/396 (12 random + 384 scenario cases), clean unmount 12/12; with `punch_bui`
  in `bui` it was 391/396 (the 5 refusals above).
- Deliberately broken variants (`XFSBMAP_BREAK`, `xfsbmap-test.sh broken`; each failed its scenario first): `written`
  (allocate written, data afterwards: stale/foreign content in written extents, 5/32 cases), `convfirst` (convert before the
  data, a force between: 12/32), `noconv` (never convert: the fsync intent check fails), `noroot` (btree root not logged:
  25/32), `normap` (no rmap for bmbt blocks: `xfs_repair -n` fails, 22/32), `nobud` (done item not logged: recovery repeats a
  finished remap, 21/32).
- Findings on the way: the logged root of a btree fork is the in-core block, not the inode layout; Linux trims unwritten
  and written blocks beyond EOF of inodes without PREALLOC (state comparison must allow it, and a remap must extend the
  destination's size); `read_cached` overlays cancelled buffers, so data must be read from the device (review SF8);
  the harness' acks must claim only what a mid-step checkpoint can hold (the commits before the step).

## Integration (lane xfsint)

xfsrecov (with xfsrosrv, xfscmp) + xfsinode + xfsbmap merged; replay.rs kept every intent (inode-buffer
replay order and pointer-only inode bufs, no ICREATE LSN guard, all-ones block LSN never wins, bmbt root layout).
- The `lap` workload reserved `trans_alloc(1024)` for 500..1500 inodes and (rightly) hit "exceeded its log
  reservation"; it now reserves `1024 + 272 * n`. Enforcement is unchanged; lap cases test the lap/torn-head path again.
- xcr-2/xcr-5: our writer is fine. The workload's mode change picked a random mode for the root inode
  (0o5506 after Linux replay), so the unprivileged `cd` of `oracle.sh tree` failed (and the rest of the walk then ran
  in the caller's cwd: empty manifest). The tree walk now runs as root in one shell; both images are in the G2 set.
- One-sector diffs vs Linux (`logcmp.sh -v`): xcr-1 = sector 0, the superblock: sb_lsn (offset 240; ours = LSN of the
  record that logged the sb buffer, Linux's = the LSN of its own sb transaction at umount of the oracle copy) and the CRC
  (224). Linux's post-replay write, non-semantic. xd2-4 (dirty2.sh is not deterministic): AG metadata Linux rewrites after
  replay (CoW staging cleanup: refcountbt numrecs 5 vs 3 plus bnobt/cntbt/rmapbt, AGF, sb copy), the PASSX class;
  nothing a file sees.

## Hostile input (lane xfsharden)

`servers/xfs` is linked into the kernel (panic = abort) and `xfs.dirty=recover` is the default, so every field of a
dirty log is untrusted input.

What the recovery now guarantees (`lib/xfs-log`: log.rs, items.rs, replay.rs):
- Record headers: `h_len` and `h_size` <= 256 KiB, sizes in u64 math, fallible allocation, the log must lie inside the
  data device; the head-repair loop of `locate` is capped (1024 rounds).
- Items: `blf_len` 1..=128 BB, data map <= 17 words, `ilf_len` 1..=128 BB and holding the inode at `ilf_boffset`, every
  buffer inside the data device, ICREATE validated in u64 against the superblock (count 1..=64, `count*isize ==
  length*blocksize`, AG and AG block in range, inode numbers fit u32), inode fork offsets (`forkoff*8+176 <= isize`)
  checked before any fork copy (M1: was an out-of-range slice, a kernel panic).
- Bounded work and memory (`Limits`, default: 256 MiB of open transactions, 1 GiB of overlay + cancel table + pending
  intents, 2^27 work units): a log beyond them is refused with `LimitExceeded`/`NoMemory` (mount EUCLEAN), never
  an OOM. The kernel server sizes them from the free pages at mount (`Limits::for_free_memory`: a quarter of the free
  memory for the replay, a sixteenth for open transactions, floors 32 MiB / 8 MiB, caps the defaults above).
- Cancel lookups are a bounded range query over an ordered map (a buffer is <= 128 BB long), intent matching is a
  map keyed (type, id): no list scans (M4). A 100k-cancel x 100k-inode-item x 100k-unmatched-done log replays in ~0.6 s.
- The log is streamed twice (pass 1 cancels, pass 2 replay) through `TransAsm`; only open transactions, the overlay
  and the pending intents are held, never the whole log (M5). A 692 MiB log of overwrites (xm geometry, 3181 records)
  recovers with a measured peak RSS growth of ~1 MiB (the old reader held the records, the transactions, the parsed
  items and the overlay: several times the log).
- MF1: the attribute-fork btree root (ILOG_ABROOT) is converted like the data fork's (`bmbt_root_to_disk`), the
  pointer offset taken from the logged region's own length (`(len-72)/16`), packed or with spare capacity.

Tests:
- `hostile-test.sh [ITERS] [SEED]` -> `cargo test -p xfs-log --test hostile` (needs xs, xm, xdirty-1..3):
  the reviewer's three crafted logs (forkoff=255 in DDATA/DBROOT/ABROOT, wrapping and huge ICREATE, `blf_len`
  65535 x 6, oversized map, `ilf_len` 2^31, buffer beyond the device, forged `h_len`/`h_size`) are each refused with an
  error and bounded peak RSS (asserted from `VmHWM`, reset through `clear_refs`); the attr-root conversion; the
  quadratic probe; the 692 MiB memory probe; and a CRC-recomputing mutation fuzzer over the factory dirty images
  (record header bytes, op headers and the first bytes of every op, interesting values, both byte orders; the record is
  re-encoded with cycle words and CRC so only the semantic checks can refuse it): no panic (`catch_unwind`), no hang
  (per-iteration 20 s bound + a watchdog that aborts after 90 s without progress), RSS growth asserted. Default 500
  iterations under plain `cargo test`; the script runs 10000.
- `xlog craft IMG forkoff|icreate|blf` writes the crafted logs into an own image; suite `xfsrecov` mounts them in the
  guest (`XFSRO_EXPECT_REFUSE`): EUCLEAN, refused again on a second try, guest alive, no panic in dmesg.

Harness tightening (review2 T1-T5):
- `xlog cmp` compares both directions: also every sector Linux changed (REF vs the original image) that we did not
  replay is an OMIT diff, except the log itself and the superblock copies; inodes are compared field-aware (core minus
  CRC, the fork bytes the format and counts make meaningful), so unused fork bytes no longer need PASSX. `-x` (AG headers,
  AG btrees, inode sectors not compared) is refused unless the image has unlinked inodes or pending intents.
- `logrd-test.sh`: REFUSED-BOTH is PASSR only when our error is a log-damage class (BadCrc, BadRecord, Corrupt,
  Unsupported, UnknownItem, UnknownLogIncompat); Linux refusing while we accept is FAIL.
- Broken variants must fail with their EXPECTED class and no other: `xfsbmap-test.sh broken` (written, convfirst:
  FAIL-ours; noconv: FAIL-intent, the library's own fsync check; noroot: FAIL-dump or FAIL-repair; normap: FAIL-repair; nobud:
  FAIL = Linux refuses the log) and `XFSINODE_BREAK_CHECK=1` (1, 4: FAIL-selfcheck; 2: FAIL; 3: FAIL or FAIL-linux; 5: FAIL-ours or
  FAIL-notclean-mount). A generator crash (ERR) is never "caught"; the nested run's results file is judged, not its exit status.
- `xfsrecov`: at least 11 images (`XFSRECOV_MIN`), one replay line per image, the `norecovery` negative control (every
  image mounted with `XFSRO_DATA=norecovery` must show a tree that differs from Linux's recovered view), parent
  pointers compared on the host (`xlog pptrs IMG oracle/pptrs.txt`: our replay's pointers == `xfs_io parent` of Linux's
  copy; they are not visible through the VFS).

Head search and torn newest laps (xfsharden, found by the xfswrfix xs matrix, `big-3-82545` mode 1): when the newest
writes of a lap are torn or lost, the blocks of the lost records still hold complete, valid records of the previous
lap. `locate` walked back from the cycle boundary and took the first record that verified, which could be such a stale
one (head in the old lap, tail beyond it, `BadRecord("magic")` at the tail record) where Linux replays up to the hole. The
head search now accepts only a record of the newest lap (or of the lap before whose tail wraps into it) whose own LSN
names the block it sits at. Regression: `torn_newest_lap_does_not_resurrect_stale_records` (hostile.rs; a sweep of
head positions and holes in the last 8 records, fails on the old code with a head in cycle 1000).

## Break classes (what each deliberate bug must produce)

A broken variant is only "caught" when it fails with its expected class. A generator crash (ERR), a failed build, sudo
or loop error is never a catch, and the nested run's results file is judged, not its exit status.

xfsinode (`XFSINODE_BREAK_CHECK=1 XFS_KIND=xa|xs xfsinode-test.sh`, `XFSINODE_BREAK` in `lib/xfs-log/src/ialloc.rs`):

| break | class | meaning |
|---|---|---|
| 1 stale finobt | FAIL-selfcheck | the allocator's own post-commit structure check refuses |
| 2 | FAIL or FAIL-notclean-mount | Linux's replay + `xfs_repair -n` or counters disagree |
| 3 | FAIL, FAIL-linux or FAIL-notclean-mount | Linux's view of the replayed image is not our manifest |
| 4 agi freecount | FAIL-selfcheck | same structure check |
| 5 | FAIL-ours or FAIL-notclean-mount | our replay differs, or the clean image no longer mounts clean |

xfsbmap (`xfsbmap-test.sh broken`, `XFSBMAP_BREAK`): written, convfirst -> FAIL-ours; noconv -> FAIL-intent (the library's
own fsync check); noroot -> FAIL-dump or FAIL-repair; normap -> FAIL-repair; nobud -> FAIL (Linux refuses the log).

xfswrfix (`xfswrfix-break.sh`, `XFSWR_BREAK` bit mask: 1 buffer evict off, 2 rebuild whole, 4 no AG pre-locking, 8 no
inode btree space checks): each break runs on its scenario and must give the expected error, and the scenario must pass
unbroken.

## Write-path fixes (lane xfswrfix, review MF2-MF6)
- MF2: `punch_bui` deleted (above). MF3: the buffer cache is keyed by start address; `buf_load`/`buf_init` now drop cancelled
  entries that overlap the requested range (a freed inode cluster whose first block became a btree block, or the reverse), a
  live overlapping one is `Corrupt`, `read_cached` skips cancelled entries and overlays every covering one, the AIL push
  tolerates a vanished buffer. MF4: `bmap::store` edits an existing tree locally (`Fork::shape` = the tree as read; extents
  stay in the leaf whose key range holds them, over/underfull blocks are split/merged level by level with the parents
  following, freed blocks feed new ones); only a change of the tree height, an overflowing root or the first conversion from
  extents format rebuilds. The log reservation of a fork transaction is the base + every block of the tree (`fork_res`), and
  of an unmap + 96 bytes per extent taken out (also the roll reservation: each work transaction relogs the remaining
  intents). MF5: `lock_fork_ags` takes the AGs of the inode, the bmbt blocks and the mapped pieces of the ranges in ascending
  order before anything is dirtied (step_alloc/convert/unmap/fallocate). MF6: a chunk allocation checks, before it dirties
  anything, that the AG has the chunk plus the blocks the inobt and finobt inserts can split (`insert_needs`: full blocks up
  the path, plus a root) plus the finobt reserve, else the AG answers "no space"; `ifree` of the last allocated inode of a
  full chunk checks the finobt insert first (ENOSPC before dirtying); file allocations leave the finobt reserve
  (levels + 1) free in every AG. File ops that run out of space (`alloc_range_p`) store and commit what was mapped and return
  `NoSpace` (`Files::drop_dirty` forgets the failed pages). Still open: ENOSPC for bmbt block allocation inside a store
  (needs a per-transaction block reservation), and the per-AG finobt reservation is a free-block floor, not accounted in sb fdblocks.
- Test hooks: `XFSWR_BREAK` (env, bit mask: 1 buffer evict off, 2 rebuild whole + fixed reservation, 4 no AG pre-locking,
  8 no inode btree space checks); `bmap::ALLOC_PREF` spreads a file's data over AGs (scenario `multiag` allocates in
  descending AGs, so a writeback converts runs in AG 3,2,1,0).
- New scenarios: xfsinode `big` (more chunk records than an inobt/finobt leaf holds in one AG: splits, root growth, collapse
  on drain, log force, regrow into the freed space = chunk free then reuse as btree block) and `full` (AG filled to one chunk
  by a file at the moment the trees are at the edge of a split); xfsbmap `multiag`, `full` (one file takes all free blocks but
  a few, writes get ENOSPC cleanly) and `deep` with `XFSBMAP_DEEP_N=6000` (6000 extents, 24 leaves of 4 KiB). Both matrices run
  on the 4 KiB-block image with /data's feature set: `XFS_KIND=xs tests/xfs/xfsinode-test.sh`, `XFS_KIND=xs XFSBMAP_DEEP_N=6000
  SCENS="btree deep unwr stale bui mix multiag full" tests/xfs/xfsbmap-test.sh`. `tests/xfs/xfswrfix-break.sh` runs each break
  on its scenario and requires the expected error (and a pass unbroken). Big inode scenarios keep a hash per commit instead of
  the live sets (`snaph` lines of the manifest).
- Results (2026-12-07): inode xa 192/192, inode xs 167/168, bmap xa 396/396, bmap xs 524/524. The one xs miss is `big-3-82545`
  (mode 1): `xfs_log::recover` returns `BadRecord("magic")` on that torn log image while Linux replays it (log reader, lane xfsharden).
  The per-AG metadata reserve Linux enforces at mount (about 3000 blocks on a 256 MiB 4 KiB AG; a `full` image with less free
  space fails mount with EIO) is not accounted by the writer: a gate for the writable mount.
- bmbt blocks in the rmapbt: adjacent records of one owner with the bmbt flag are merged (and split on partial unmap) without
  a file offset; `xfs_repair -n` reports "Incorrect reverse-mapping ... len 2" otherwise.

## Directories and namespace operations (lane xfsdir, `lib/xfs-log/src/{dir,dirnode,da,ns}.rs`)

`Dir` (dir2 in core: entries per data block with their offsets, leaf tables rebuilt from them) is loaded from the
buffer cache, mutated by `add`/`remove`/`replace`/`set_parent` (which pick the form: short form when the entries fit
the inode's data fork, block form when they fit one block with its leaf table, else the leaf form with one leaf1 block
and a best-free table, and the node form when that table outgrows its block) and written back by `dir_store` in the caller's transaction (blocks allocated/freed through
bmap, freed blocks cancelled, only changed byte ranges logged, short-form bytes logged as ILOG_DDATA). `ns.rs` has the
operations; every one plans first so a refusal changes nothing, takes all AG locks in ascending order up front, and
keeps Linux's link counts (dir = 2 + subdirectories). `inactivate` is two transactions like Linux's: blocks freed while
the inode is still on the AGI unlinked list, then off the list and freed.

The node form (`dirnode.rs`, over the da btree of `da.rs`) is the only one not loaded as a whole: a lookup, an add or a
removal reads the tree path, one data block and the free index, edits copies of them, and `node_store` logs the 128-byte
chunks that differ. Our removals leave no stale leaf entries; those of Linux go when their leaf block changes. A directory
goes back to the leaf form when its table fits with a quarter of the block to spare. Directories with a btree format data
fork are written too.

- `dirimg.sh OUT [xg]`: base image, 4 KiB blocks, no parent pointers (mkimg kind `xg`), Linux-made short/block/leaf
  directories, a symlink and a fifo. (mkfs.xfs refuses directory blocks below 4 KiB, so 1 KiB-block images have
  dirblklog 2, which the writer refuses.) `dirnodeimg.sh OUT [N]`: a node-form directory made by mkfs.xfs from a protofile.
- `xfsnames-test.sh [RUNS] [ROUNDS]` (no root): the kernel's XFS server with many threads on one read-write mount (`servers/xfs/tests/names.rs`,
  feature `host`: disks in memory, `src/kenv_host.rs`): changes, lookups, listings, opens and syncs at once, `rm -r` of a large
  directory, a change beside a sync, unlinked open files; each test ends with `xfs_repair -n` and a second mount of the result. The old order of
  noting a change, an open that ignores the generation, a lookup that does not start over and a listing that stops when the
  directory shrinks are each caught.
- `xfsdatasrv-test.sh [SEEDS] [CUTS]` (no root): file data of the kernel's XFS server (`xfs.rw_data=1`) over a page cache on the heap
  (`servers/xfs/tests/data.rs`): a byte model, many threads, a full disk, unnamed files, holes under a mapping, a file that grows during syncs, and a power loss at random requests of a run,
  recovered on the disk. After it a synced file is as it was synced, and no file shows a byte that is not its own (every file writes
  its own values; the free space is filled with others beforehand). Data made visible too early and a block whose rest is not zeroed
  are each caught. With `xfs.rw_reflink=1`: clones against the byte model, on a full disk, under a mapping and with a power loss; a write
  that does not give the file its own block first is caught. Once files share blocks, the volume is refused read-write without the option.
- `xfsrecover-test.sh [--linux] [SEEDS]`: recovery on the disk (`lib/xfs-log/src/recover.rs`, `xfs.rw_recover=1`), cut anywhere and
  repeated. `--linux` (root) also lets the running kernel recover volumes on which ours was cut.
- `xfsdir-test.sh [N] [JOBS] [SEED]`: cargo tests (`tests/dir.rs`: form transitions both ways up to the node form, 1000
  names of one hash, a node-form directory made by mkfs.xfs, error cases) + the crash matrix of the xfsinode lane applied to the workload of `examples/xfsdir.rs`
  (grow, mixed, drain; scenarios big = one directory driven through every form and back, tiny = constant log tail pushing,
  keep = the tree stays and only inactivations finish, node = one directory of more than 5000 entries). Checks per case: our replay = a tree state at or after the last durable
  operation (paths, inodes, types, link counts read by xfs-core), Linux replays, `find` on the live mount == our reader, repair -n
  clean, no leaked inode, counters == xfs_db; clean unmounts mount clean. `XFSDIR_BREAK_CHECK=1` runs broken variants.
- Not caught: the missing cancel item of a freed directory block (break 3 was removed): needs a workload that reuses a freed
  directory block as unlogged data or as a new inode cluster.

## Attribute writer (lane xfsattr1, `lib/xfs-log/src/attr.rs`)

`attr_set` (any/create/replace), `attr_remove`, `attr_load`/`attr_list`/`attr_get` on the plain path (no ATTRI/ATTRD). Parent
pointers belong to the name operations (`xfsparent-test.sh` below). Forms: short form in the inode's attribute fork, one leaf block (attribute
fork in extents format, leaf at file block 0, entries by hash, names packed from the block end, one free region) and remote
values (XARM blocks, 56 byte header, first-fit file blocks after the leaf), with short form <-> leaf conversion both ways and
the fork offset (`di_forkoff`) moved to fit: the attribute fork is as small as its content but at least 40 bytes (a two-record
btree root: Linux converts a fork that outgrows its extent list in place and relies on that room), the data fork keeps at least 64
bytes; a btree format data fork never moves its offset (root pointers are spaced for the capacity), device/uuid inodes have the
fixed offsets Linux demands (1 / 2). Removing the last attribute removes the fork (a fixed-offset inode keeps an empty one).
A leaf that outgrows one block goes over to the node form (`attrnode.rs`, the tree is `da.rs`; images with 4 KiB blocks), which keeps
values outside the leaves from 512 bytes on. It grows until the fork nears 65535 extents. When a deleted file has a fork of more than
512 blocks, its tree first becomes one leaf, then the blocks go from the end, 512 per transaction; the test cuts this at any write, and
Linux recovers the partly freed files. Attribute forks with incomplete entries (short form,
leaf) are refused before anything is changed. One transaction per call; new blocks are allocated first (a failure there is
undone before anything else changes), then frees + cancel items, the inode (core + short form bytes or extent list logged as
ILOG_ADATA / ILOG_AEXT; our replay already restored both), the leaf and value block images. Format facts that cost a Linux
refusal until found: a remote leaf entry takes round4(11 + namelen) bytes (not 9 + namelen); the logged image of a remote
value block must carry LSN -1 in its header (Linux's write verifier refuses 0 at recovery).

- `xfsparent-test.sh [--linux]` (`lib/xfs-log/tests/parents.rs`): volumes with parent pointers. Off unless `XLog::parent`
  (`xfs.rw_parent=1`). Every name operation writes, moves or removes the pointer (an attribute in the PARENT namespace: the name,
  and as value the directory's inode number and generation) in its own transaction; names and pointers are compared after each
  step and after crashes. `--linux` also makes volumes that Linux left with an unfinished pointer change (ATTRI) in the log, and
  lets Linux recover ours.
- `attrimg.sh OUT [xf|xg|xi]`: base image (1 KiB blocks / 4 KiB / 4 KiB with 2 KiB inodes, no parent pointers) with Linux-made
  attributes in all forms: short form in three namespaces, a leaf, remote values, a node-form tree (left alone with blocks below 4 KiB), files
  with extents and with a btree format data fork, directories, a symlink, a fifo, a fork Linux removed again.
- `xfsattr-test.sh [N] [JOBS] [SEED]` (`XFSATTR_KIND`): `cargo test --test attr` + the crash matrix on the workload of
  `examples/xfsattr.rs` (set/replace/remove of the three namespaces with values 0..64 KiB, data fork growth next to the attribute
  fork, runs of small sets, a drain that removes everything). Per case: our replay = a state at or after the last durable operation
  (attributes and data extent lists read by xfs-core), Linux replays, `getfattr -R -d -m - -e hex` on the live mount == our dump of
  the image before Linux touched it, state again valid on Linux's result (attributes only: Linux frees unwritten blocks past EOF at
  mount), `xfs_repair -n` clean; clean unmounts mount clean. `XFSATTR_BREAK_CHECK=1` runs the broken variants (1 fork never
  logged, 2 leaf unsorted, 4 wrong usedbytes, 8 di_nblocks not following the attribute blocks, 16 remote block offset 0).
  The fifo is left out of the getfattr comparison (getfattr does not list it). Scenarios swept over the journal: `tiny` (small
  log), `full` (base `xfsattr fill`: free space taken but a few blocks, repair -n clean before; sets run into NoSpace, which must
  leave the inode, the attributes and the free space as they were, also after a leaf or a first value was allocated), `repl`
  (replace-heavy: a crash shows the old or the new value). `cargo test --test attr` also has `no_space_undoes_everything`
  (free space counted on the AG headers around every NoSpace) and `hash_collisions_and_fork_minimum`.
- `xfsdata-test.sh` (lane xfsw5, file data operations, `lib/xfs-log/src/ops_data.rs`): `cargo test --test data` (`XFS_DATA_IMG`, an
  `xg` image; `XFS_DATA_SEEDS`) runs seeded scripts of write, truncate (up and down), punch, zero range, fallocate, trim and fsync/fdatasync on
  three files against a byte model (every read equals the model; after an fsync the device equals it), then cuts every run at EVERY journal
  event with three cache modes (cached writes kept, some torn, all lost) and recovers with our own replay: the size and every 512-byte
  sector of each file must be those of one version of the window (last fsynced .. last started), so a stale or foreign block (a victim
  file's tagged data lies in the freed space) or lost fsynced data fails it. Negative controls, each must be caught: convert before the data
  is written, no tail zeroing, fdatasync without the device flush (a pure overwrite). Also full-disk cases (partial writes, fallocate in
  halves keeping the mapped part, truncate/punch/convert on a full disk), refusals before anything is dirty, hostile sizes. Then for CUTS
  cuts of each seed `examples/xfsdata crash` makes a crash image; our replay and Linux's loop mount (replay) must both pass the same verdict
  and `xfs_repair -n` must be clean. Four kinds of run (`XFS_DATA_SHAPES`): `small`; `steps` (the log forced after every transaction, so
  that cuts fall between the steps of one operation); `btree` (files of 300 extents and more: several batches per truncate, punch,
  conversion); `full` (a nearly full disk of single free blocks). Afterwards the size of every file is raised past all that a truncate cut
  short left mapped, in turn by Linux and by our layer, and Linux must read zeros there (control: our raise without clearing). The order
  "zeroed tail before the size" of a truncate is checked on the block itself: Linux zeroes the tail when it raises a size, but a mapping
  of the last page shows it as it is on disk. `cargo test --test data_big`: thousands of extents in one operation, shattered free
  space, failed data writes and conversions, shutdown, hostile extent records, the largest file size,
  and writes on a disk whose reserve pool is drained: what is accepted must convert (control: nothing set aside).
- `xfsspace-test.sh` (lane xfsw4, block reservation): `cargo test --test space` (`XFS_SPACE_IMG`, an `xg` or `xq` image) is the
  full-disk matrix: 19 namespace, attribute and data operations (create, mkdir, link, unlink, rmdir, rename four ways, inactivate,
  attribute set/remove, map, convert, punch, truncate) at the free-block counts from 0 to the reservation + 2 (`resv.rs`), on a
  contiguous free run, on isolated free blocks and with the objects' AG full, both directories one entry before each of their growth
  steps (the new names are as long as those that filled them) and every inode chunk full. Each case: success, or NoSpace with the
  filesystem usable and every AG counter, directory and inode unchanged; never a shutdown; the blocks used are within the
  reservation; the superblock's lazy counter equals the AG sums. `WR_BREAK_NORESV` (reservation off) measures the free blocks below
  which each operation fails half way (create and mkdir 9, a rename to another directory 1, mapping 20 holes 20): the reservation
  must be above, and the failures must be there. `link` and a rename inside one directory take one block as their first change
  and cannot fail half way. Targeted cases: conversions that split every full bmbt leaf (`XFS_BMAP_IMG`, the 1 KiB `xa` image), an
  AGFL refill before a refused create, frees that must not ask for more the bigger the file is, the promise returned once.
  A random soak keeps the disk full (one seed in three starts below the AG floors); Linux mounts every result.
  `examples/xfsspace fill` fills a copy until the reservation refuses and keeps working on the full disk; Linux mounts it without
  "ENOSPC reserving per-AG metadata pool", `xfs_repair -n` is clean. `examples/xfsspace linuxfull` empties a disk that Linux filled.
  The per-AG floor equals Linux's own reserve (rmapbt, refcountbt, finobt, without the log's blocks), pinned on both sides by
  statfs of a fresh read-write mount (read-only mounts take no AG reserves). Linux also holds back its own reserved pool
  (5 % of the filesystem, at most 8192 blocks); ours is 1024 (`resv::pool_blocks`).
- "Did Linux mount without recovery" is read from the kernel's lines after the mount, for its loop device
  (`xfs_was_clean_mount`, lib.sh). Counting "Ending clean mount" in dmesg failed at random once the ring buffer was full.

## xfsns-test.sh (lane xfsw6: name operations)

`xfsns-test.sh [N] [JOBS] [BASE_SEED]` runs `cargo test --test opsns` (errno table, refusals before anything is dirty,
model workloads, a crash at every log write recovered by this crate, full-disk cases, negative controls) and then the same
script (`lib/xfs-log/tests/ns-script.txt`) on Linux (`nsexec.py` on a loop mount of an image file) and on our writer: same
errno per line (documented differences are written in the script as `=> LINUX/OURS`), same tree, Linux reads our image as
xfs-core does, `xfs_repair -n` clean. N seeded workloads with a crash at a random log write are replayed by this crate
(replay, then replay + reclaim of the unlinked lists) and by Linux; clean-unmount seeds must mount without replay.
`XFSNS_BREAK=1` (no unlinked list) must be caught.

`xfsext-test.sh`: files with a huge number of extents. The host tests `extedit` and `extstore` (skipped without an image) and the
reservation tests of `src/bmap.rs` on an image made with an `mkfs.xfs` prototype file (no mount, no root); then `xfs_repair -n`
of the image with the edited file, of the same file cut short, and of a volume after such a file was removed.
