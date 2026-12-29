# File-system module ABI (lane kfsabi)

> **Record.** Built and in use by xfs, FUSE, FAT and overlay. This is the current description of the ABI; building and loading modules is in [Loadable kernel modules](../kernel/modules.md).

A file system can be built as a loadable module (`=m`) the way a driver can. This file says what exists and how to write one. The first user is the
test module `modules/hellofs`; xfs, FUSE, FAT and overlay followed.

## What crosses the boundary

`fscore` (types, trait set, `Serve`, dcache/icache, page cache, fast table, mount registry) stays built in.
The module implements only the fscore traits (`FsType`, `SuperOps`, `InodeOps`, `FileOps`,
`AddressSpaceOps`) for one superblock; it never sees a port, an IPC message, the fast table or the page
cache. A page-cache or dcache hit never enters module code, only a miss does (`lookup`, `getattr`,
`read_run`, ...).

Rust trait objects do not cross. The ABI is `lib/kmod-fs/src/abi.rs`: `repr(C)` tables of `extern "C"`
functions, size-prefixed and add-only (the `KBlkOps` pattern; build-id pairing is the real
compatibility guarantee).

- `KFsTypeOps` (name, flags, parameter table, `get_tree`): registered with `kapi_fs_register`. The kernel
  copies the name and parameter names into kernel memory (interned once per name), so no kernel structure
  ever points into module memory.
- `KFsOps` (one `Option<extern "C" fn>` per trait method, `sb` handle first): returned by `get_tree` for a
  new superblock. An empty slot is the trait default (or `EROFS` for a mutation). v1 covers what a
  read-only file system needs: `info root statfs sync_fs reconfigure iget evict drop_caches
  drop_block_caches lookup getattr readdir readlink xattr_get xattr_list acl_codec open flush release
  fsync read_run`. ABI v2 (lane fusemod) appended the mutation and handle-I/O slots, see "ABI v2" below.
- Marshalling: `R<T>` is `0`/`-errno` plus an out pointer; `Cx`, `Attr`, `Entry`, `StatFs` are fscore's own
  `repr(C)` structs (layout asserted in fscore); readlink/xattr output and directory entries go through
  kernel-owned sinks (`KSink`, `KDirSink`).
- One macro (`kfs_ops!` in `abi.rs`) generates the table struct, the empty table and the slot names. The
  module thunks (`shim.rs`) and the kernel adapter (`adapter.rs`, `ModFs`) are written against that one
  struct; the host test `lib/kmod-fs/tests/roundtrip.rs` fails when a slot is added and not wired on
  both sides.

## Module side

```rust
kmod_rt::module! { name: "myfs", init: init, exit: exit }
static REG: spin::Mutex<Option<kmod_fs::shim::Registration>> = ...;
fn init() -> i32 { REG.lock() = Some(kmod_fs::shim::register(kmod_rt::owner(), &TYPE)?) ... }
fn exit() { kmod_fs::shim::unregister(REG.lock().take().unwrap()) }
```

`TYPE` is a `&'static dyn fscore::FsType`. `get_tree(&FsContext) -> Arc<dyn Fs>` builds the superblock;
`ctx.dev` is the block-device registry index the kernel resolved from the mount source (None = no
device), `ctx.params` the mount options (the kernel does not interpret a module's options: reject unknown
ones yourself). The shim turns the `Arc<dyn Fs>` into a handle and the static `kmod_fs::shim::OPS` table.

Build rules (`modules/hellofs/Cargo.toml` is the template): staticlib, dependencies `kmod-rt`, `kmod-fs`,
`fscore` with `default-features = false` (no `kernel` feature: no `ipc`, no fast table, no `Serve`; a
module that touches them does not compile), `spin`. `kmodpost.py` allows `fscore xattr kmod-fs` and
forbids the `ipc` crate. Add a line to `modules/SLOTS`. `FsTypeFlags::RDONLY_ONLY` (`KFST_RDONLY_ONLY`)
makes the kernel refuse read-write mounts and raise the block-layer write fence for the mount's lifetime.
A module never installs a `FastFs`; the kernel attaches the generic `ServeFast` (xfs-style: reads go
through the page cache and `read_run`).

kapi for file-system modules (`kernel/src/kmod/exports/fs.rs`):

| symbol | meaning |
|---|---|
| `kapi_fs_register(owner, *KFsTypeOps, tctx) -> handle` | register a type; `-17` name taken, `-22` bad table/name |
| `kapi_fs_unregister(handle) -> 0` | `-16` (EBUSY) while a superblock, mount or lookup of the type is live |
| `kapi_blk_raw_read(dev, off, buf, len)` | read a block device by registry index (sector aligned) |
| `kapi_blk_info(dev, *KBlkInfo)` | sector size, bytes, read-only, removable |
| `kapi_blk_path(dev, buf, cap)` | the `/dev/...` name of the device; its length |
| `kapi_free_bytes()` | free physical memory |
| `kapi_user_pages_pin(ptr, write, *pa, n)`, `kapi_user_pages_unpin(*pa, n)` | user pages for device DMA (direct I/O) |
| `kapi_shrinker_register(owner, name, nlen, *KShrinkOps, ctx) -> handle`, `kapi_shrinker_unregister(handle)` | a cache that `drop_caches` and a memory shortage reach; `-ENOSPC` when the table (12 places) is full |
| `kapi_iolock_new/free/lock/unlock/stat` | the sleeping lock held across device I/O (`sched::iolock`), with its reports and counters |
| `kapi_blk_fence_own(dev) -> id`, `kapi_blk_fence_release(id)` | the write fence of a type that writes; the calls below need its id |
| `kapi_blk_write(dev, off, buf, len, id)`, `kapi_blk_flush(dev)` | write sectors, commit the device's cache |
| `kapi_blk_write_flags(.., flags, id)` | the same with `KBW_FUA`, `KBW_PREFLUSH` |
| `kapi_blk_write_batch(dev, *KBlkReq, n, id, *failed)` | writes of whole 4096-byte blocks that overlap in time, all ended on return |
| `kapi_blk_caps(dev)` | `KBC_QUEUES`: a batch is worth it; `KBC_DISCARD` |
| `kapi_blk_discard_info(dev, *KBlkDiscard)`, `kapi_blk_discard(dev, off, len, id, ask, ctx)` | discard; `ask` is called before every command |

`RegKind::FSTYPE = 24` records the registration; `RegKind::BDEV = 25` is reserved for a block-device
claim group (not used yet).

## Lifetime and unload

Invariant: module code is reachable from the kernel only (a) through a gated entry (`get_tree`, under the
Upper gate of the module generation) or (b) through the ops of a superblock that is counted in the
type's `live` count. `rmmod` refuses (EAGAIN, "filesystem in use") while `live > 0` or the registry holds a
pin on the type.

- `ModType::get_tree` raises `live` before the gated call and the count is released by the `Pin` that the
  `ModFs` owns, i.e. only after `kill_sb` returned. Mounted volume, lazily detached mount, open fd,
  mapping and writeback worker each hold the `Arc<ModFs>` through `Serve`, so each keeps the module.
- Superblock operations skip `Gate::call` (two SeqCst RMWs on one counter per call would hurt the hot
  paths); the pin gives the same safety, like Linux' module reference per superblock.
- A closed gate (unload in progress) makes a mount attempt fail with `ENODEV`.
- rmmod order is the driver one: busy check, drain, busy check again, `exit()` (calls
  `kapi_fs_unregister`), release of what is left (`release_one(FSTYPE)`), free.

## Mounting

`kapi_fs_register` adds an `fstype::FsTypeDef` whose `mount` is `syscall::mount_module`: it resolves the
device (when the type has `REQUIRES_DEV`; for any other type the source is only a name, as in Linux) like the built-in block file
systems, splits the option string into `FsContext.params`, calls `get_tree` and hands the result to
`fstype::serve_mount`. Umount is `fstype::umount_serve`.

## Autoload (lane fsautoload)

A module declares its aliases in its `module!` line: `alias: ["fs hellofs", "char 10 230"]` (needs `exit:`).
The macro emits them as NUL-separated strings in the `.kmod.alias` section; `kmodpost.py` validates each
(`fs [a-z0-9_-]{1,31}` or `char <major> <minor>`), appends the module name and writes them to `modules.alias`
(`fs hellofs hellofs`, `char 10 230 hellofs`). The kernel parses the same file as the driver aliases
(`kmod_abi::alias`, rows `BUS_FS` / `BUS_CHAR`).
A third form `devnode <name> <major> <minor> <octal mode>` (Linux `modules.devname`) declares a static node
`/dev/<name>`: at boot (`kmod::autoload::make_devnodes`) the vfs registers a placeholder dynamic device
(`dev_id` `DEVNODE_PENDING`, port 0) so the node stats (`dyn_dev_meta`, 0666 for 10:229), lists and opens before the
module exists. `handle_open` of a placeholder runs the `char` alias autoload and retries once (ENXIO when nothing
loads); the module's own `register_device*` replaces the placeholder, and `unregister_device` puts it back, so a
later open reloads the module. `modules/fuse` declares `devnode fuse 10 229 0666`.

- `fstype::get_or_load(name)` is `get` plus one retry: on a miss it asks `autoload::fs_hook`, which loads the module
  of the matching `fs` row and the lookup is repeated once. It is called by `mount(2)` (in every mount namespace) and
  `fsopen(2)` only AFTER their `may_mount` capability check, so unprivileged input never reaches the loader. Names without an
  `fs` row load nothing (the alias file is the allow-list; names outside `[a-z0-9_-]{1,31}`, paths and `;` never match),
  `modules.blacklist=` and `kmod=0` are honoured by `load_by_name`; the result is plain ENODEV. `fuse.<sub>` resolves to
  the `fuse` row. `modules.blacklist=` also takes the name of a type (`vfat` without `exfat`). Inside a non-host mount
  namespace a type without `FS_USERNS_MOUNT` is EPERM for a caller in a user namespace, and a known type that only the host
  namespace can mount (every Serve type) is EINVAL.
- Character devices: `devnode_open` (open of a mknod node, major:minor) that nothing claims calls
  `autoload::char_hook`, which loads the module of the `char <major> <minor>` row, then retries the lookup once.
  The future fusemod declares `char 10 229`; fuse stays `=y` for now. fsabitest proves the path with hellofs on 10:230.
- `/proc/filesystems` is generated from the registry, so an autoloaded type is listed (`nodev hellofs`) while loaded and
  disappears at rmmod; the next mount loads it again.

## Test

`host:fsabitest.py` (suite key `fsabi`): private `CONFIG_MODULES=y` variant with `KMOD_EXTRA=hellofs`;
load, `/proc/filesystems`, mount, read/list/readlink, EROFS on a read-write mount, EAGAIN while mounted,
device sector read through `kapi_blk_raw_read`, unload, reload x3. Host: `cargo test -p kmod-fs --target
x86_64-unknown-linux-gnu` (adapter over shim over `RamFs`).

## xfs as a module (lane xfsmod)

`CONFIG_XFS_FS` is a tristate (default `y` in every defconfig). `=m` needs `CONFIG_MODULES=y`; `to-cargo.py` leaves the
kernel feature `drv-xfs-fs` out (so no xfs code is linked), sets `mod-xfs-fs` and puts `xfs` on the module list
(`modules/xfs`, slots 448-455, alias `fs xfs xfs`). `mount -t xfs` then autoloads `xfs.ko`; `rmmod xfs` is EAGAIN while a volume is mounted.

- One source, two builds. `servers/xfs` (the server crate) has features `kernel` (default: `kenv.rs` calls `drivers::blkdev`,
  `mm`) and `module` (`kenv.rs` calls `kapi_blk_raw_read`, `kapi_free_bytes` and the module log). `kenv.rs` is still the
  only file of the crate that names a kernel crate. `modules/xfs/src/lib.rs` is the `FsType`: `RDONLY_ONLY | REQUIRES_DEV`,
  `get_tree` probes the superblock magic, accepts the mount options `ro rw norecovery` (+ the generic flag words) and
  hands the device to `xfs_server::get_tree`.
- ABI: v1 is enough. xfs is read-only by construction (the server answers EROFS to every mutation and the kernel raises the block
  write fence for `RDONLY_ONLY` types), so no mutation slot and no block-device claim (`kapi_bdev_claim`, `RegKind::BDEV`)
  was needed and none was added; the first read-write module (f2fs) adds them as appended slots.
- Differences from `=y`: the legacy `fscore.fs=` path does not exist (the `xfs.mountro=`, `xfs.dirty=` and `xfs.cache_mb=` knobs are read from the kernel command line at `get_tree`, as for `=y`).
- Unmount semantics are the kernel's, not the module's (`fstype::umount_serve`): a plain host-namespace `umount(2)` of a busy Serve mount (open file, mapping, a task's cwd inside) is EBUSY; MNT_DETACH removes the mount from the path tree and `/proc/mounts` at once and keeps the server, block fence and the type (module) pin until the last open file closes, then tears it down (`reap_detached`); so rmmod is EAGAIN until then.
  Known gap (differs from Linux): a task whose only reference is its cwd does not keep a lazily detached mount alive; the mount is torn down once the last open file or mapping is gone, and that cwd then sees errors. Plain umount still returns EBUSY for a cwd inside (host namespace tasks only; other mount namespaces are not compared).
- Test: suite `fsmod` (`host:fsmodtest.py`): private `XFS_FS=m` variant; autoload, rw refused, rmmod EAGAIN while mounted and
  with an fd / mapping held, unmount under the holders and touch before and after rmmod, reload x3 with tree hash, 200x
  mount/umount memory check, 50x load/rmmod memory check, 200x mount/umount against a concurrent rmmod loop (twice), blacklist,
  then `xfsrotest.py` and `xfsrecov.py` on the same variant tree.

## ABI v2: mutation slots (lane fusemod)

Appended after `read_run` in the `kfs_ops!` list, so a v1 module (hellofs, xfs) has a smaller `size` and the kernel
sees every v2 slot empty: mutations stay `EROFS` exactly as before. A module fills what it implements:

`shutdown`, `setattr`, `create` (mkdir / symlink / mknod / tmpfile through `KNewNode { kind: KNN_*, rdev, target, tlen }`), `link`,
`unlink` (`rmdir` flag), `rename` (renameat2 flags), `xattr_set`, `xattr_remove`, `fallocate`, `remote_access`, `read_file`,
`write_file`, `write_append` (returns the offset written at). `KFSI_TRAIT_MUT` in `KFsInfo::flags` tells `fscore::serve`
to route mutating requests to the traits. Pointers handed to `read_file`/`write_file`/`write_append` may be user memory, as in the
in-kernel traits: a module needs a uaccess kapi (not yet exported; the first user is FUSE) before it can dereference them.
Everything else FUSE needs is ABI v3 and the kernel services below.

The host round trip (`lib/kmod-fs/tests/roundtrip.rs`) exercises every v2 slot through shim and adapter over `RamFs` and checks that a
v1-sized table leaves them empty; `slots_cover_the_shim_table` fails when a slot is added to the macro and not wired in the shim.

## ABI v3 and kernel services (lane fusekapi, step 1 + 2 of "FUSE as a module")

Generic, not FUSE-specific: overlay, f2fs and any later module use the same set. Versioning is by table `size`: a v1/v2 module
(hellofs, xfs) has a smaller `KFsOps`, so every v3 slot is empty and the trait default runs.

**v3 slots** (appended after `write_append`): `create_open` (`KCreateOpen`), `poll`, `ioctl` (`KIoctlArg`: the kernel gives
`cap = max(len, 4096)` bytes, the module may rewrite `data` and set `len <= cap`), `seek_data_hole`, `read_direct`, `write_direct`,
`writepages` (`KDirtyPage`), `getattr_ttl`, `lookup2` (0 positive, 1 negative with an optional TTL in `KNegTtl`), `serve_bound`
(see Serve callbacks). Not done: `iomap_begin/end`, `read_pages` (nothing in the FUSE plan needs them). `lib/kmod-fs/tests/v3slots.rs`
marshals every slot through a hand-built table and checks that a v2-sized table keeps the defaults.

**kapi set** (all exported in `kernel/src/kmod/exports/fsk.rs`, types in `kmod_fs::abi`, `sys_fsk`):

| kapi | what |
|---|---|
| `kapi_kstore_ops()` | `KStoreOps`, a size-prefixed table over `fscore::kstore::KSTORE` (the page cache: pin/fill/dirty/writeback/invalidate/truncate). `kmod_fs::kstore::ModKStore` is a `fscore::filemap::PageStore` over it, so `filemap::Fm` runs unchanged in a module. A cached read holds pins only over `copy_raw_nofault`; where that ends short, the rest goes through a buffer with no pin held. `drop_unused_range` (the slot after `housekeep`) is for a direct write of f2fs: an older kernel lacks it, and the write goes through the cache. A write to a cached page does the same the other way round. `fscore::filemap` now builds without the `kernel` feature (it never needed `ipc`) |
| `kapi_copy_raw` | `sched::uaccess::copy_raw` (bytes NOT copied; user or kernel pointers) |
| `kapi_fs_wait_killable(cond, ctx)`, `kapi_fs_wait_wake`, `kapi_fs_dying` | sleep until `cond` holds or a signal is pending that the thread will die of, for sleeping locks inside a module (the caller is in `KStoreOps::critical`); the overlay's `Waits` |
| `kapi_poll_wake`, `kapi_poll_prepare_until(deadline)`, `kapi_poll_commit`, `kapi_poll_cancel`, `kapi_has_signal` | `wake_poll` and the `block_on_poll_*` triple; time comes from `kapi_monotonic_ns`. `kapi_has_signal`: 1 a signal is there, 3 the process is ending, 7 the thread is inside `exit()` and may wait for its closes (`sched.killunwind=1`), 15 the same after a fatal signal |
| `kapi_cred_of(pid, out, size)` | `vfs_server::cred_of` as is (`xattr::Cred`; -22 when `size` differs from the caller's build) |
| `kapi_serve_{bump_ns_gen,inval_entry,inval_inode,drop_inode,seed,iview,append_write,kill_priv_at}(sb, ..)` | the `fscore::serve::Serve` of the mount whose superblock handle is `sb`; -19 when there is none (not mounted yet / unmounted) |
| `kapi_chrdev_register(owner, major, minor, name, ops, ctx)` / `kapi_chrdev_unregister` | `/dev/<name>` served by `KChrOps` (`open read write poll close` on kernel `open_id`s); `RegKind::CHRDEV`; rmmod EAGAIN ("device in use") while any open file description is live; unregister -16 |
| `kapi_fd_chrdev(fd, handle, out)` | descriptor `fd` of the calling task -> `KChrFd { open_id, ctx }` if it is an open file description of that device (-9 not a device fd, -22 foreign device): what `mount(fd=N)` needs. In a mount made through `fsconfig(FSCONFIG_SET_FD)` it is the open file taken there, also when the number is closed or used again |

**Serve binding.** `fstype::serve_mount_pinned` calls `Fs::bind_serve(Weak<dyn Any>)` after `Serve::new`; `ModFs` records
`sb -> Weak<Serve>` (`kmod_fs::adapter::bound_serve`) and calls the module's `serve_bound(sb)` slot, which the shim turns into
`SuperOps::bind_kernel_serve(sb)` on the module's own `Fs` object. The module keeps `sb` and passes it to `kapi_serve_*`.

**chrdev gate rule.** Only `open` runs under the Upper gate; the `open_id` is listed before the module sees it and unlisted after
`close` returned, so the busy check cannot miss an open in flight and the module cannot unload under a running op.

**Test.** `hellofs` registers `/dev/hellochr` (10:232) and exercises the whole set: writing `selftest` runs kstore fill/pin/update/
dirty/writeback/invalidate/drop, `copy_raw`, `cred_of`, a poll-wait with deadline, and (when mounted) every Serve callback; the result is read back
from the device. `mount -o ro,fd=3` goes through `kapi_fd_chrdev`; `rmmod` while `/dev/hellochr` is open and nothing is mounted is EAGAIN. Suite `fsabi`.
`mount(8)` now passes other `-o` words to mount(2) as the data string.

## FUSE as a module (lane fusemod6b)

`CONFIG_FUSE_FS` is a `tristate` (default `y`). `=m` builds `modules/fuse` (slots 456-459, aliases `fs fuse` and `char 10 229`) from the same
`servers/fuse` crate as the built-in server: features `kernel` (default: `kenv.rs` calls `sched`/`vfs-server`/`fscore::kstore` directly, zero
overhead, legacy path walker and `fscore.fs=` knob kept) and `module` (`kenv.rs` calls the `kapi_*` file-system group; `ops.rs` is not built, so
no `fscore=0`). `kenv.rs` is the only file that names a kernel crate or a kapi; `ServeBind` is the per-mount handle on the kernel's `Serve`
(an `Arc<Serve>` in the kernel, the `sb` handle + `kapi_serve_*` in the module).

* **/dev/fuse**: `kapi_chrdev_register(10, 229)`; the module's `KChrOps` call `dev_open/read/write/poll/close` of `servers/fuse/src/lib.rs`, the same
  functions the kernel build's ipc handler calls. Opening an `mknod`ed 10:229 node autoloads the module (the node must exist before the first
  load; the built-in server creates it itself). rmmod is EAGAIN while any open file description of the device lives.
* **mount**: `mount_module` (no block device); `fd=N` -> `kapi_fd_chrdev` -> the connection; `FuseFs` is the `Fs` the shim wraps. The type pin
  keeps the module while mounted. `umount` is EBUSY with open files (like the built-in), the kernel calls `Fs::shutdown` which FORGETs every node
  before the connection is released (as on Linux only a `fuseblk` daemon gets DESTROY, others read ENODEV). It first writes back what is dirty and waits for the daemon; `umount -f` calls the optional slot `umount_begin` before that, which aborts the connection. Mount flags `nosuid`/`noexec` now apply to every module mount.
* **Without `allow_other`** only the mounting uid/gid reaches the mount: `kapi_serve_set_owner(sb, uid, gid)` (called from `bind_kernel_serve`) arms
  `Serve::set_owner_only`, checked at `handle` entry for every request except close (an open descriptor keeps working, as in Linux).
* **Page cache**: `FuseFs` runs `fscore::filemap::Fm` over `ModKStore`; its key space comes from `kapi_serve_sbid` (`Serve::sb_id`). The kernel's
  `Serve::inval_inode` calls `Fs::invalidate`, which a module's table has no slot for, so the module drops the cache range itself in
  `notify_inval_inode`; `kapi_serve_iview_peek` is the notify-safe attribute read that never asks the daemon.
  `kapi_serve_layer_root` lists the directories that the layers of overlays over the file system are rooted at: their nodes are never
  forgotten, and the others not by drop_caches.
* **Kernel side for REMOTE types**: a mount whose `FsFeatures::REMOTE` is set gets the non-mappable `ServeFast` (`can_map() == false`: a fault cannot
  wait for a daemon) whose `pread`/`pwrite` go to `read_file`/`write_file` with the caller's credentials (set-id kill, O_APPEND through
  `append_write`), exactly what the built-in `FuseFast` did; other writable module types fall back to the message path.
* **Mount namespaces**: `mount_fuse_ns` puts the module's mount on a hidden superblock root, as the built-in server's. When its last mount node goes it
  is detached (`detach_remote_port`): open files keep it and the module, and the daemon is waited for in a thread of its own.
* **FUSE_FALLOCATE** needs a handle but the `fallocate` slot has none: the module uses a writable open handle of the inode.
* **Suite** `fusemod` (`fusemodtest.py`, private `FUSE_FS=m` kernel, `configs/fusemod.config`): `/bin/fusemini` (a 150-line real daemon,
  `userland/fusemini`), whole `/bin/fusetest` (88 checks), autoload by char node and by `mount -t fuse`, EAGAIN (open fd, mounted, open file at
  umount), reload x3, 100x mount/umount against a background rmmod loop (memory <= control + 4 MiB, no fd leak), `modules.blacklist=fuse`.
  Farm: `fleet run --kcfg fusemod` with the suites `fusemod` and `fuse`.
* `fusetest` and `fusemini` `mknod` the 10:229 node when it is missing (`EEXIST` under `=y`).
* Not done: `/dev/fuse` is not created before the first load (a static `mknod` in the image or a udev-like rule would be needed for tools that
  open it without `mknod`); FuseFast-vs-ServeFast perf A/B (perfab has no FUSE row).
* `fuseblk` is a second type of the same module (alias `fs fuseblk`), with `REQUIRES_DEV`: the kernel claims the block device for the mount, the
  daemon does the I/O itself. umount waits for the daemon's answer to DESTROY, in a thread of its own (`unmount_apart`): the device stays
  claimed until then, also after a lazy umount or when the umount is killed. sync(2) does not wait longer for it than for any daemon.

## Overlay as a module (lane ovlmod, step 8 of fskmod-plan)

`OVERLAY_FS` is a tristate (default y). `=y` registers the `overlay` type in `fstype::init` (`drv-overlay-fs`); `=m` (`mod-overlay-fs`) builds
`modules/overlay` (slots 460-463, alias `fs overlay`, `configs/ovlmod.config`) and leaves the type unregistered until `mount -t overlay` /
`fsopen("overlay")` autoloads it. The module is the unchanged `servers/overlay` crate.

Overlay stacks other mounts, so the kernel keeps what needs the VFS: `syscall::mount_overlay` parses the options (`overlay_server::parse_opts`,
the one overlay-server symbol the kernel always links), resolves every layer path, registers the mounter credential and `vfs::ovl::VfsFs`
adapter, and pins the layer ports. For `=m` it then **stages** the resolved layers (`OVL_STAGE`, token = the `ovl.stage=N` parameter of the
`FsContext`) and calls the module type's `get_tree` through `ModType`. Three kapis carry the stage:

* `kapi_ovl_stage_info(token, &KOvlStage)`: layer count, has_upper/has_work/userxattr/want_ro, the mounter `Cx`, and appended `redir` and `flags`
  (`OVL_F_VOLATILE`, `OVL_F_METACOPY`).
* `kapi_ovl_stage_layer(token, idx, &KLayer)`: takes layer `idx` once (`idx >= nlayers` = the workdir layer). A `KLayer` is the **reverse** of
  a module superblock: the kernel's `Arc<dyn Fs>` of the layer is boxed behind the same `kmod_fs::shim::OPS` table a module would export, so the
  module wraps it in the existing `ModFs` adapter and gets an `Arc<dyn Fs>` back. `fs_id` identifies the underlying object (`sb` = 0 repeats an
  earlier layer's file system), which keeps `Arc::ptr_eq` (samefs, work-on-upper check) true. The layer's page-cache `read` and dentry `notify`
  closures cross as `extern "C"` callbacks plus a `release(ctx)`.
  `by_path` (the former padding, 0 before) says that an open file of the layer is read by its handle (`Layer::read_open`).
  `run_as(ctx, f, arg)` and `run_always` are appended to `KLayer`: the kernel runs `f(arg)` with the mounter's credential
  (`fscore::stack::RunAs`). An older module does not see them and leaves only its calls without a `Cx` with the caller's credential.
* `kapi_serve_pc_inval(sb, ino, off, len)`: the overlay's own page-cache invalidation (`OvlFs::set_inval_sb`, armed in `bind_kernel_serve`).

`umount_overlay` and the `OVL_MOUNTS` port pins stay in the kernel; `rmmod overlay` is EAGAIN while any overlay is mounted (the module's
superblock count, like xfs/fuse). Suite `ovlmod` (`ovlmodtest.py`, private `OVERLAY_FS=m` kernel): no overlay at boot, autoload on mount,
copy-up/create/whiteout through the module, EAGAIN while mounted, whole `/bin/ovltest`, reload x3, 100x mount/umount against an rmmod loop,
`modules.blacklist=overlay`. Farm: `fleet run --kcfg ovlmod` with the suites `ovlmod` and `ovl`.

**mmap redirects to the real layer; rmmod with live redirected mappings works (lane ovlmmap3, ABI v5).** `KFsOps` gained the slot
`map_target(sb, ino, fh, shared, *KRealTarget) -> 0 (out set) | 1 (none) | -errno` (add-only; a v4 module has no slot and the adapter answers
`Ok(None)`, so a shared map stays ENODEV). `KRealTarget {size, kind = KRT_INO, port, sb, ino}` names the real inode; `fscore::stack::RealTarget::Ino`
carries the superblock id too. `KLayer` gained `real(ctx, ino, fh, *KRealTarget) -> 0 | 1`, the kernel `Layer.real` closure behind a callback (None for
FUSE layers). Size handshake: the module sets `KLayer.size` / `KOvlStage.size` to its own struct size before `kapi_ovl_stage_layer` / `_info`; the
kernel writes only `min(that, its size)` bytes (0 = the v4 length, up to `real`), and the module reads `real` only when the returned `size` covers it.
The module's `OvlFs::map_target` picks the top layer file, its `real` closure asks the kernel, and `Serve::map_target` returns the target; the
overlay's own cached pages are dropped at Serve level (the module adapter has no `invalidate` slot). The mapping is registered under the REAL
`(port, sb, ino)` and pinned on the real fs, so it holds no reference to the overlay module: `umount` of the overlay and `rmmod overlay` succeed
while a redirected mapping lives (ovlmodtest `maphold`). Residual, as `=y`: after the overlay umount the layer ports are unpinned, so a later umount
of the layer mount SIGBUSes the mapping. Fallback mappings (legacy-tmpfs layers) keep the overlay key and hold the overlay `Serve`, so rmmod stays EAGAIN for them.

**Mapping fault read (lane fusemmap2, same ABI v5).** `read_fault(sb, ino, fh, off, dst, len, cx)` is appended after `map_target` and is `FileOps::read_fault`: the read a mapping's page fault issues. A file system whose plain `read_file` bypasses the page cache (FUSE DIRECT_IO) must fill the cache here, or a shared mapping never gets its frame. An empty slot (older module) falls back to `read_file` in the adapter.

**msync(MS_ASYNC) write-back (lane fusemsync, appended after the v6 slots).** `flush_pages(sb, ino)` is appended after `writeback` (slot 62) and is `FileOps::flush_pages`: start write-back of the inode's dirty mapped pages, with no error result and without consuming any open handle's writeback-error sample (the error stays for a later fsync / MS_SYNC / close). An empty slot does nothing.

**Finish and mkwrite (lane xfsw3, appended after `flush_pages`).** `finish(sb) -> 0 | -errno` is `SuperOps::finish`: at reboot, poweroff, kexec and remount read-only, after every dirty page was written back, commit and leave the medium clean; it may sleep; an empty slot has nothing to finish. `page_mkwrite(sb, ino, pgoff) -> 0 | -errno` is `AddressSpaceOps::page_mkwrite`: called, sleeping and with no kernel lock held, before a clean page of a shared mapping becomes writable; an error (ENOSPC) is the store's SIGBUS. It is called only when the module's `info` set `KFSI_MKWRITE` (64) and the slot is present. The minor version counts the two new slots. `reconfigure` with `ro_req` 0 and no options is the way back after `finish`: the module writes again, or answers -EINVAL (the default) and the mount stays read-only (EROFS).

**Forced umount (appended after `page_mkwrite`).** `umount_begin(sb)` is `SuperOps::umount_begin`: umount(2) with MNT_FORCE calls it before it looks whether the mount is busy; the module ends the calls that wait for its server and must not wait itself. An empty slot has nobody to wait for.

**Shown inode number (appended after `umount_begin`).** `stat_ino(sb, ino) -> st_ino` is `SuperOps::stat_ino`: a filesystem whose nodes share an inode number (the names of a lower hard link in an overlay) gives them numbers from `INO_ALIAS` (0xff << 56) on, and `Serve` asks for the number to show, for those only. It answers from memory; an empty slot shows the number itself.

**Compared attribute changes (appended after `unpin_inode`).** `xattr_change(sb, ino, ns, name, nlen, value, vlen, flags, seen) -> 0 | -errno` is `InodeOps::xattr_change`: an `xattr_set`, or with `KXA_REMOVE` in the flags an `xattr_remove`, that is made only while the inode has the owner, group and mode in `seen` (else -EAGAIN). A table with this slot also has to honour `sa::IF_SAME` in `setattr` and `setattr_fh`; for a table without it the kernel compares just before the call and clears the flag. With `sa::ACL_SGID` in `seen` an access ACL also takes the set-gid bit; a module that does not know the flag may ignore it, the kernel looks afterwards. A table with fewer slots than the kernel knows is logged at registration.

**Private mappings of direct-I/O files (appended after `xattr_change`).** `map_direct(sb, ino)` is `FileOps::map_direct`: such a file is about to be mapped privately, so its cached pages go (dirty ones are written first) and the faults read it anew. An empty slot has nothing cached.

**Write-back errors by open file (appended after `map_direct`).** `late_sample(sb, ino) -> sample` and `late_error(sb, ino, sample in/out) -> 0 | -errno` are `FileOps::late_sample` and `late_error`: `Serve` keeps the sample with each open file of a REMOTE mount and asks after `fsync`, because a server may give several open files the same handle. Empty slots: `fsync` reports every error itself.

**Descriptor behind an open file (appended after `late_error`).** `backing_fd(sb, fh, pid out, fd out) -> 1 | 0` is `FileOps::backing_fd`: the layer's descriptor that an open file of a stacking file system stands for, for mapping files of the built-in /tmp and for ETXTBSY. Memory only. An empty slot has none: a shared mapping of such a file is ENODEV.

**O_DIRECT (appended after `backing_fd`).** `read_file_odirect` and `write_file_odirect`, with the arguments of `read_file` and `write_file`, are the `FileOps` methods of the same names: I/O of an open file with O_DIRECT, past the page cache of the file system. Empty slots: `read_file` and `write_file`, through that cache.

## ABI v6 (lane fsabi6)

Build-id pairing stays the load-time guarantee; there is no cross-build compatibility promise.

**Version.** `KFsTypeOps.abi` (`major << 16 | minor`, `KFS_ABI`); minor = the number of `KFsOps` slots. A table whose `size` stops before the
field reads as 1.0. `kapi_fs_abi()` returns the kernel's word. `kapi_fs_register` answers `-71` (EPROTO) and logs `[kmod] fs abi major X != Y`
for another major. A table copies only `min(size, ours)` bytes, so a newer minor is accepted and unknown slots are ignored. Bump the major when
an fscore `repr(C)` struct that crosses the ABI changes layout (Attr, SetAttr, Entry, StatFs, Cx) or a slot signature changes (prefer a new slot).

**Frozen order.** `lib/kmod-fs/tests/abi_golden.rs` compares every slot (index, name, signature) and every field of every `K*` struct with
`lib/kmod-fs/abi.golden`. Appending means appending lines (`ABI_GOLDEN_BLESS=1 cargo test -p kmod-fs --target x86_64-unknown-linux-gnu --test abi_golden`).

**Slots (appended after `read_fault`).** Each has an adapter fallback that is the old behaviour.

| slot | empty means |
|---|---|
| `create_x`, `create_open_x`, `link_x`, `unlink_x`, `rename_x` (+ `KPostAttrs`) | the v2/v3 slot and `PostAttrs::NONE` (the parent attributes are dropped and re-fetched) |
| `fallocate_fh` | `fallocate` |
| `invalidate` | nothing (the module has no cache of its own to drop) |
| `getattr_acl` (0 attr only, 2 attr + ACL pushed, 1 unsupported) | `None`: `getattr_ttl` + `xattr_get` |
| `gate` (sb, ino, kind `KACC_*`, open flags, cx) | `Ok(())`, and `ATTR_GATED`/`ATTR_GATE_WR` are cleared from every `Attr` and `Entry` (also READDIRPLUS entries and `KPostAttrs`) the module returns: a module cannot publish a gated node without a gate |
| `drop_block_caches_counted` | `drop_block_caches` and (0, 0) |
| `writeback` (sb, nr_pages, reason) | `sync_fs(false)`; read by the generic flusher (lane fsmodreg) |

`KPostAttrs { size, valid, victim_ino, dir, dir2, victim }` is a size handshake: the kernel sets `size` to its own layout and zeroes `valid`; the
module writes `min(size, its own)` bytes and sets a `valid` bit (`KPA_DIR/DIR2/VICTIM`) only for a part that fits. The adapter ignores bits whose
part lies beyond the declared size. `KFsInfo.flags` gains `KFSI_DIRECT = 8` and `KFSI_FLUSH_BACK = 16` . The shim sets `KFSI_DIRECT`
from `SuperOps::direct_open` (xfs). `KFSI_FLUSH_BACK` has no reader: the flusher takes every writable mount whose
`wpolicy` is `Back`. `kmodpost.py lib` refuses a module that carries mutable fscore state (guard `fscore-state`): a
module links its own copy of fscore, so such a static would not be the kernel's.

**Unload safety with calls in flight.** (The invariant above is unchanged and the new slots inherit it.)
- U1: `kill_sb` runs only when the last `Arc<ModFs>` drops, so no slot call is concurrent with it. `shutdown` may be concurrent with in-flight calls: after
  `shutdown` every slot stays callable and may answer EIO; free state only in `kill_sb`.
- U3: `invalidate` may be entered from inside any `kapi_serve_*` call (`Serve::inval_inode` calls it on the same thread). It must not take a lock the
  module holds across a kapi call.
- U4: the `kapi_serve_*` binding is removed in `ModFs::drop` before `kill_sb`, so a stale `sb` never resolves to a later mount (`bound_entry_removed_when_the_superblock_goes`).
- U7: a module-initiated `kapi_serve_*` call holds the mount's `Serve`. If the mount goes away meanwhile and that reference is the last one, its drop would run the
  module's `kill_sb` under the module's own call. The reference is parked (`adapter::release_bound`) and dropped by `reap_deferred`, which only kernel-side
  callers run (every mount, and the rmmod busy check, so a parked reference keeps the type busy until reaped). Residual: when the call is not the last holder at
  release time but the other holder drops in that instant, the drop still happens on the module's stack; closing it needs a per-sb in-flight count.
