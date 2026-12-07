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
