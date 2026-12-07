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
