# overlayfs on fscore (lane ovl1: read side)

Design reference: orch/designs/design-overlay.md (semantics), fscommon.md rows 20/21. This lane delivers
read-only overlays; copy-up and the namespace mutations are lane ovl2.

## Pieces

* `servers/overlay` (`overlay-server`): `OvlFs`, an ordinary `fscore::Fs` over stacked layers; `opts::parse`
  (option table of design sec. 3.1, unknown key / `metacopy=on` / `redirect_dir=on` / `index=on` / `datadir+` /
  `::` / `volatile`-less combinations EINVAL, `lowerdir+=`, `\:` and `\,` escapes, 1..500 layers, `upperdir`
  xor `workdir` is EINVAL). Host tests: `cargo test -p overlay-server --target x86_64-unknown-linux-gnu`
  (RamFs layers: merge, whiteouts, opaque dirs, type mismatch, d_ino == st_ino, cookie resume, private xattrs).
* `fscore::stack`: the generic stacking layer. A `Layer` = `Arc<dyn Fs>` + the directory ino the layer is rooted
  at + a page-cache-aware `ReadFn` + the port of the mount it lives on. `pin_port/unpin_port/pinned` count
  stacking mounts over a mount; `umount(2)` of a pinned mount is EBUSY (MNT_FORCE/DETACH skip it). A later
  module lane builds on `Layer` unchanged.
* Kernel glue (`kernel/src/syscall.rs`, `mount_overlay` / `umount_overlay`, type registered in
  `fstype.rs`, no longer hidden): layer directories are resolved in the mounter's view (relative to cwd,
  symlinks followed inside the layer's mount, 40 hops), through `ns_follow_links`/`KPath::from_ns` to the backing
  path, `vfs::route_port_of` to the mount's port and `fscore::serve::get(port)` to the `Serve`; the walk then uses
  the layer fs's `lookup`. The overlay itself is mounted with the generic `serve_mount` (`NODEV`, always `ro`).

## Semantics delivered

* Lookup (design sec. 4): layers top to bottom; chr 0:0 whiteout stops (ENOENT if first), a non-directory ends the
  merge, a lower non-directory under a directory is hidden, `trusted.overlay.opaque="y"` (`user.` with
  `userxattr`) cuts the stack. Symlinks, devices, FIFOs are served from the top copy.
* `st_dev` is the overlay's anonymous device; `st_ino` = the top copy's real ino, tagged `ino | (layer+1) << 56`
  when the layers are not on one fs (`Arc::ptr_eq` of the layer fs objects) so (dev, ino) stays unique; the
  readdir `d_ino` is computed the same way, so `d_ino == st_ino`.
* Readdir (sec. 5): merged snapshot built at cookie 0 (`.` `..` once, then the top layer's names in real order,
  then each lower's new names), whiteouts recorded as seen but not listed, `d_type` of the top copy, cookie = index
  + 1 (stable for telldir/seekdir/lseek); layers that return a bounded batch per call (f2fs 1024) are resumed by
  their own cookie.
* Data: the overlay mount sets `FsFeatures::PCREAD`; reads (and mmap/exec faults) go through the generic page-cache
  path over `read_run`, which calls the layer's `ReadFn` (the layer `Serve::read_at`): one cached copy, keyed by the
  overlay mount. `Opened::Backing` (the VFS handing the descriptor straight to the layer inode) is NOT used: nothing
  in the VFS consumes it yet; `fstat`/`fd_path`/proc maps already show overlay values because the descriptor is an
  ordinary file of the overlay mount. Revisit when a lane wires `Backing` through `fscore::serve::open`.
* xattrs: `listxattr` hides `trusted.overlay.*` / `user.overlay.*`; get/set/remove of `user.overlay.*` is
  EOPNOTSUPP; `trusted.overlay.*` get is ENODATA (the generic layer maps EOPNOTSUPP of non-user names to ENODATA).
* statfs: the upper layer's numbers (lowest lower when read-only), `f_type = 0x794c7630`.
* Permissions: fscore checks the caller against the overlay's (top copy's) attributes; layer operations run with
  the mounter's `Cx` captured at mount (`cred_override`/pseudo-pid are not needed on this path).
* `upperdir=`/`workdir=` are accepted and validated (both directories, same mount, neither inside the other)
  but the overlay is mounted read-only: every mutation (`create`, `unlink`, `rename`, `setattr`, write open) is
  EROFS until ovl2.
* Overlay on overlay is EINVAL (a layer whose Serve is an overlay).

## Known limits

* Layers must be on `Serve`-backed mounts: memfs tmpfs instances (any `mount -t tmpfs`), xfs, FUSE, and f2fs when
  served by fscore (`fscore.fs=f2fs` on the command line or the `fscore=1` mount option; default off). The legacy
  built-in tmpfs roots (`/tmp`, `/dev/shm`, ...) and the default f2fs `/home` are not `Serve` mounts and answer
  EINVAL. (`real.rs` stays for the pseudo-pid selftest until ovl2 replaces it.)
* The overlay mount point must be a path that is its own backing path (a directory of the root volume, not inside
  a tmpfs instance): the mount table is keyed by backing path.
* Mount namespaces other than 0: not wired (`sys_mount_ns` has no overlay path yet).
* Access ACL decoding uses the generic Linux-xattr codec; a layer with another codec (f2fs compact) is not
  translated.
* xattr-form whiteouts (`overlay.whiteout`), `xino=on`, `metacopy`, `redirect_dir`, `index`, `volatile` semantics.
* Directory `st_nlink` is the top copy's.
* The lookup cache of design sec. 4 is not built; every lookup asks the layers (the overlay's own dentry cache in
  `Serve` caches the result; entries have no TTL, so changing a layer under a mounted overlay is undefined, as in
  Linux).

Tests: ovltest groups `<base>_M_*` (mount), `_L_*` (lookup/attrs/xattrs/mmap/EROFS), `_R_*` (readdir, 3000 entries
through a 128-byte `getdents64` buffer, telldir/seekdir) on a fresh tmpfs instance and, when the f2fs volume is
Serve-backed (`--cmdline "fscore.fs=f2fs"`), on `/home`; suite key `ovl`.
