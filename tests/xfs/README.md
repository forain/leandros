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
