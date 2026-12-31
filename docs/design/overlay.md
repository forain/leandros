# overlayfs

`mount -t overlay` stacks directories of other mounts into one tree: lookups go through the layers top to bottom, and changes go to the upper layer. The implementation is [`servers/overlay`](../../servers/overlay) on [fscore](../servers/fscore.md), with the kernel-side glue in `kernel/src/syscall.rs` (`mount_overlay`) and [`servers/vfs/src/ovl`](../../servers/vfs/src/ovl). It follows Linux's overlayfs closely enough for rootless podman and Linux-made layers; this page gives the options, the behaviour, the reasons behind the design and the differences from Linux.

## Using it

```
mount -t overlay overlay -o lowerdir=/l1:/l2,upperdir=/up,workdir=/work /merged
```

| Option | Meaning |
|---|---|
| `lowerdir=a:b:c`, `lowerdir+=` | 1 to 500 lower layers, topmost first; `\:` and `\,` escape |
| `upperdir=`, `workdir=` | make the overlay writable; both or neither, on the same mount, neither inside the other, not on a read-only mount |
| `userxattr` | marks are `user.overlay.*` instead of `trusted.overlay.*`; implied for a mounter who is not root of the initial user namespace |
| `redirect_dir=on\|follow\|off\|nofollow` | default `follow`: redirects are read, never made |
| `metacopy=on` | copy up metadata only; implies `redirect_dir=on` |
| `volatile` | `fsync`, `O_SYNC` and `syncfs` do nothing |
| `xino=on` | accepted |
| `index=on`, `nfs_export=on` | `EINVAL` |

The option string may be 4095 bytes. Without an upper layer, or with `ro`, every change is `EROFS`. `OVERLAY_FS` is `y`, `m` or `n`; as a module the kernel resolves the layers and hands them to the module ([fs-module-abi](fs-module-abi.md#overlay-the-kernel-stages-the-layers)).

Kernel command line: `ovl.vfsfs=0` refuses layers that are not on an fscore mount (`EINVAL`); `ovl.layer_read=1` (off) lets `read(2)` use the page cache of the layer's file instead of a copy under the overlay's key.

## Behaviour

- **Lookup.** Layers top to bottom. A whiteout ends the search; a non-directory ends the merge; an opaque directory (`overlay.opaque=y`) cuts off the layers below. Whiteouts are character devices 0:0; the xattr form (`overlay.whiteout` on an empty file in a directory marked `overlay.opaque=x`) is read but never made.
- **Listing.** A merged snapshot, built when the listing starts: the top layer's names, then each lower layer's new names. Cookies are stable for `telldir`/`seekdir`. A directory may have 1,000,000 names or 64 MiB of them (`ENOMEM`), because a FUSE layer could go on for ever.
- **Numbers.** `st_dev` is the overlay's own. `st_ino` is the top copy's, tagged with the layer when the layers are on different file systems, and equal to `d_ino`. A file keeps its number across a copy-up, except a name of a lower hard link, which then shows the copy's.
- **Data.** Reads, mappings and program images come from the layer's file. A mapping is registered on the *real* layer file (Linux `ovl_mmap`), so stores through it and `write(2)` share one cache, and all containers over one image run the same pages. A shared mapping that cannot be redirected fails with `ENODEV`; it is never a silent private copy.
- **xattrs.** `overlay.*` marks are hidden from `listxattr` and cannot be changed through the overlay.
- **`statfs`**: the upper layer's numbers, `f_type` `0x794c7630`.
- **ACLs** decide as on any file system and are read from the top copy.
- **Memory.** A mount keeps at most 65,536 nodes; above that the least recently used ones that are not open or mapped are forgotten and looked up again when needed.
- **File handles** are `EOPNOTSUPP`.

### Changes

- **Copy-up.** Parents first. The object is built in the workdir (data by reflink when the layers share the upper file system, else in 128 KiB chunks that keep holes), then owner, xattrs, mode and times are set, and one `rename` puts it in place. A crash leaves only scrap in the workdir, removed at the next mount. Triggers: an open for writing, truncate, a change of attributes or xattrs, a link or rename source, and the parents of every create and unlink.
- **A copy-up keeps what it copies or fails**: owner, ACLs, `security.*` attributes and file capabilities. One that cannot give the copy its owner is `EPERM`. Exception: a mounter in a user namespace may not write `security.capability`, so that copy loses file capabilities.
- **The lower file must still be the one that was looked up** (its generation is compared): a lower layer changed behind the overlay's back gives `ESTALE`, never another file's data.
- **Removal.** A whiteout is built in the workdir and renamed over the name, atomically. A directory made over a whiteout or a lower name becomes opaque; with `RENAME_EXCHANGE` in the upper file system that is one step.
- **Directory rename.** A merged or lower directory is `EXDEV` unless `redirect_dir=on`; then it is copied up without its contents and `overlay.redirect` records where the lower layers hold it.
- **New objects** get mode and ACLs from the parent directory (umask or default ACL) and belong to the caller.
- **Hard links of a lower file**, as Linux without the index: a copy-up breaks the link. The name in use gets the copy and the other names keep the lower file.
- **`metacopy=on`.** A change of attributes copies only metadata; the upper file is marked with an empty `overlay.metacopy` and reads go to the layer that has the data. A write open, a truncate to non-zero, a rename or a link copies the data first. Such a file is `EPERM` on a mount without `metacopy=on`.
- **`volatile`** creates `work/incompat/volatile/dirty`; a later mount with that workdir is `EINVAL` until the directory is removed.
- **An open file that loses its name** keeps a hard link in the workdir until it is closed, where the upper file system finds files by path.

### Redirects

A redirect on a directory says where the layers *below* hold it: an absolute path counts from their roots, a single name replaces the last component. Redirects written by Linux are followed. A path longer than 4096 bytes is `ENAMETOOLONG` in a lookup and `EXDEV` in the rename that would make it; an empty component is `EINVAL`, and `.` or `..` is `EACCES`. With `off` or `nofollow` the lookup of a redirected directory is `EPERM`. With `userxattr` no redirect is followed or made, because every owner of an upper directory could write one.

## Design

- **Layers can be on any mounted file system.** A directory on an fscore mount is used directly. Anything else (the built-in tmpfs roots, a layer for an unprivileged mounter) goes through `VfsFs`, an adapter that speaks to the VFS by path with the mounter's credentials. This costs speed on those layers but needs no hook in any file system, and it means a mount in a user namespace gives no access the mounter did not have.
- **Layer calls run with the mounter's credential, registered at mount time** (Linux `ovl_override_creds`), never by the mounter's pid, which may be gone or reused. A registration whose mount is gone counts as nobody, never as root. The credential a thread borrows is kept in the thread's scheduler slot, not keyed by its id, so the next task with that number cannot inherit it.
- **No spin lock is held across a layer call**, because a FUSE layer may sleep for as long as its daemon likes. The write side uses sleeping locks per object, as Linux: a directory's while its names change, an object's while it is copied up or loses its name, and one for renames between directories; in that order. One thread copies an object up, the others wait killably, and other files go on. Lookups take none of these locks; they retry when a directory changed under them.
- **The thread that holds such a lock finishes before a group kill reaps it**, so a kill never leaves a half-made copy in place: the copy is removed and the next thread starts anew.
- **Stacking depth is bounded.** A lower layer may itself be an overlay, two levels in all; a third is `EINVAL`, and `upperdir` or `workdir` on an overlay is `EINVAL`. Every level runs on the caller's kernel stack. A FUSE layer counts as no level, since its daemon runs in its own threads.
- **One node per name.** The overlay keeps its own node for each name it has looked up; file locks, inotify watches and bind-mount roots go by the node, which does not change at copy-up.

### Mount namespaces and users

- A mount inside a mount namespace gets a hidden superblock root and is attached to the namespace's mount table. Layers are resolved in the caller's namespace and hold their mounts.
- As on Linux these are `EINVAL`: a layer on an unbindable mount, and a layer directory with locked mounts below it.
- `nosuid`, `nodev` and `noexec` of a layer's mount do not pass to the overlay, which has the flags of its own mount.
- A mount by a non-root user is `nodev` and implies `userxattr`; device nodes of a lower layer are not copied up (`EPERM`).
- An overlay mounted on a directory of the built-in `/tmp` is shown there through an alias mount and counts against the limit of alias mounts.
- An upper layer on FUSE is tried at mount: its server must support 0:0 character devices, the overlay xattrs and file types in listings, else `EINVAL`.

## Differences from Linux

- `index=on` and `nfs_export=on` do not exist, so there are no file handles and hard links break at copy-up.
- A rename of a `metacopy` file completes the data instead of writing a redirect on the file.
- `RENAME_WHITEOUT` is not used; `rename` with `RENAME_EXCHANGE` or `RENAME_WHITEOUT` on the overlay is `EINVAL`.
- A read-only mapping made before a copy-up keeps the lower pages and does not see later writes (Linux documents the same).
- A path that leads through more than two path-based layers (an overlay mounted inside its own lower directory) is `ELOOP`; on Linux it ends.
- A failed mount takes its `volatile` mark away again; Linux leaves it.
- Changing a layer under a mounted overlay is undefined, as on Linux.

## Code and tests

- [`servers/overlay/src`](../../servers/overlay/src): `lib.rs` (`OvlFs`), `opts.rs`, `write.rs` (copy-up), `lock.rs`, `snap.rs` (listings); `fscore::stack` (layers, pins); [`servers/vfs/src/ovl`](../../servers/vfs/src/ovl) (`VfsFs`, credentials).
- Host: `cargo test -p overlay-server --target x86_64-unknown-linux-gnu`.
- Guest: `/bin/ovltest`, whose groups are named by letter: `M` mount, `L` lookup, `R` readdir, `C` copy-up, `N` names, `D` redirects, `Z` namespaces, volatile and metacopy, `K` mounter gone, `F` FUSE layers, `W` a daemon that does not answer, `H` hard links. `OVLBENCH=1 ovltest` measures.
- Suites: `ovl`, `ovlmod`, `ovlmode` (modes and ACLs against plain f2fs), `ovlloop`, `ovlmknod`, `ovlreuse`, `podovl` (podman on overlay).
