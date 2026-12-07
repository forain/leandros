# XFS test images and Linux oracles (design: orch/designs/xfs.md, stage G0)

Images are made with Linux `mkfs.xfs` and populated/dirtied with Linux loop mounts (sudo,
own images only; never a device, never the real /data). Linux and xfsprogs are oracles only.

- `mkimg.sh xs|xm|xl [OUT]` sparse image with /data's exact feature set; rejected unless
  `xfs_db -c version` equals the /data string (`tests/golden/xfs/data-version.txt`).
  xs 1 GiB/4 AGs, xm 32 GiB/32 AGs, xl 1.4 TiB sparse with /data geometry.
- `populate.sh IMG [seed]` deterministic tree (all dir sizes, extent forms, xattrs, symlinks,
  reflinks, specials, bigtime extremes), clean unmount.
- `dirty.sh IMG [seed] [ops]` concurrent random workload then `shutdown -f`: dirty log.
- `oracle.sh version|repair|logstate|dump|log|tree|replay|all IMG [OUTDIR]`
- `factory.sh [NDIRTY]` end to end (XFS_XL=1 adds xl).

Images go to `$XFS_IMG_DIR` (default `~/xfsimg`), never into the repo. Not done here:
aged images, Linux KVM guest and XFS_DEBUG kernel, `xmeta` (needs the user's OK for the freeze).

`fmt-test.sh` runs the `lib/xfs-core` host tests (on-disk format crate, lane xfsfmt): every
structure of `xs`/`xm`/xdirty parsed and CRC-verified, fields cross-checked against `xfs_db`
print output, the whole directory tree/attrs/symlinks/parent pointers/rmap against the Linux
mount manifest, plus corrupt-CRC / misplaced-block / unknown-feature refusals.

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
- Review fixes (lane xfsalloc2, review `orch/designs/xfsalloc-review.md`): MF1 busy extents: `free_now` marks the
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
  OPEN: `Files::punch_bui` (BUI unmap + EFI free) is refused by Linux's recovery in a few crash states (mount fails
  "Structure needs cleaning", `log mount finish failed`; ~5 of 64 cases, always a crash right after the checkpoint with the
  intents, e.g. `XFSBMAP_BUI=punch`). Cause not found (candidates: the unmap splitting an extent when the fork is at its
  capacity, so Linux must convert to a btree inside the recovery transaction; the EFI/BUI pairing). truncate/punch do not
  use it: they edit the fork in the transaction and queue EFI + RUI like Linux's own unmap path (matrix-proven).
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
dirty log is untrusted input. Review: `orch/designs/xfsint-review2.md` (M1-M5, T1-T7) and `xfsint-review.md` (MF1).

What the recovery now guarantees (`lib/xfs-log`: log.rs, items.rs, replay.rs):
- Record headers: `h_len` and `h_size` <= 256 KiB, sizes in u64 math, fallible allocation, the log must lie inside the
  data device; the head-repair loop of `locate` is capped (1024 rounds).
- Items: `blf_len` 1..=128 BB, data map <= 17 words, `ilf_len` 1..=128 BB and holding the inode at `ilf_boffset`, every
  buffer inside the data device, ICREATE validated in u64 against the superblock (count 1..=64, `count*isize ==
  length*blocksize`, AG and AG block in range, inode numbers fit u32), inode fork offsets (`forkoff*8+176 <= isize`)
  checked before any fork copy (M1: was an out-of-range slice, a kernel panic).
- Bounded work and memory (`Limits`, default: 256 MiB of open transactions, 1 GiB of overlay + cancel table + pending
  intents, 2^27 work units): a log beyond them is refused with `LimitExceeded`/`NoMemory` (mount EUCLEAN), never
  an OOM. The kernel server uses the defaults; size them from free memory when that is known.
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
