# fscore::serve (lane fswalk, 2026-12-09)

`servers/fscore/src/serve.rs` is the generic request handler of a mount. A filesystem implements the
`fscore` traits (`SuperOps`, `InodeOps`, `FileOps`, `AddressSpaceOps`) and is wrapped in a `Serve`;
the port handler of the mount calls `Serve::handle(&vfs_server::FSCORE_HOST, msg, caller)`.
XFS (`servers/xfs/src/fsimpl.rs`) is the first user; f2fs and FUSE stay on their own servers until
lanes 18/11 and answer through the same `Serve` later (`Fs::legacy` is the per-message fallthrough).

* Walk: per component ENOTDIR, MAY_EXEC (ACL aware), ENAMETOOLONG, lookup, symlink; relative symlinks are
  followed in the volume (40 hops), an absolute target or a `..` above the volume root parks
  (walked, continuation) with `sched::link_redirect_set` and answers `LINK_REDIRECT_ERR`; the VFS
  re-dispatches (it allows 8 such redirects per call). Under `mntiso-strict` the first symlink is
  answered `VFS_ELINKRACE` like f2fs. Search permission of every directory is checked before the
  existence of the next component (EACCES before ENOENT).
* dcache: 1024 buckets x 8 ways, positive and negative entries, `Entry` TTLs (`TTL_FOREVER` for local
  filesystems, 1 s negative TTL for `FsFeatures::REMOTE`), epoch = per-mount `ns_gen`. Cached data are
  volume facts, so mount-table / mount-namespace changes do not touch the cache. A legacy mutating
  message bumps `ns_gen` before and after the call (so a lookup racing the mutation cannot keep a stale
  entry). `inval_entry` / `inval_inode` are the remote-invalidation hooks; an insert (dentry or inode)
  racing an invalidation is dropped (`inval_seq`). **Adopters must invalidate targeted**
  (`inval_entry(parent, name)` / `inval_inode(ino)` for what the mutation touched), never a
  per-write global `bump_ns_gen`; the global bump exists only for unmigrated legacy messages.
* Jail: `Host::jail_root()` is the caller's chroot (host path). A jail inside the volume floors `..` at
  the jail depth and re-anchors absolute symlink targets at the jail root with no redirect; a jail
  above the volume prefixes redirected absolute targets with the jail root. Redirects happen only
  when not jailed in the volume.
* ACL: an ACL that exists but cannot be read or decoded fails the lookup with EIO (never falls back to
  mode bits). SGI entry limit is per superblock: 25 on v4, 5461 on v5/CRC.
* icache: attributes, generation, access ACL (Linux wire form, converted by the fs codec, XFS =
  `fscore::acl` SGI codec) and a (parent, name) hint used to rebuild a path for a handle.
* Handles: `name_to_handle_at` = (ino, di_gen); `open_by_handle_at` = `Serve::ino_path` (iget with
  generation check, hint chain verified by a walk, else a bounded tree scan); ESTALE otherwise.
* Knobs: kernel command line `fscore.fs=<list>` (xfs on unless a list without `xfs`/`all` is given;
  `fscore.fs=none`), mount option `fscore=0|1` per mount.
* Tests: `userland/walktest` (error-order matrix, symlinks, ACL gates, handles, stat/open timing),
  fixture image `tests/xfs/walkimg.sh` (xw), driven by `.claude/skills/run-leandros/xfsrotest.py` on xfs
  and on the f2fs root.
