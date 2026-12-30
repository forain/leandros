# File-system module ABI

A file system can be built as a loadable module (`=m`) from the same server crate as the built-in one. This page describes the boundary between such a module and the kernel ([`lib/kmod-fs`](../../lib/kmod-fs)) and how to write a module. It is in use by f2fs, xfs, FAT, ext4, FUSE and overlay; the test module is [`modules/hellofs`](../../modules/hellofs). Building, loading and the per-module notes are in [Loadable kernel modules](../kernel/modules.md). The ABI version is **1.76** (`KFS_ABI`: major 1, minor = number of slots).

## Decisions

- **fscore stays in the kernel.** The module implements only the fscore traits (`FsType`, `SuperOps`, `InodeOps`, `FileOps`, `AddressSpaceOps`) for one superblock. It never sees a port, a message, the mount table or the page cache. A name-cache or page-cache hit never enters module code; only a miss does. So a module costs nothing on the hot paths and cannot corrupt the shared caches.
- **C tables, not trait objects.** Rust trait objects do not cross a link boundary safely. The ABI is [`abi.rs`](../../lib/kmod-fs/src/abi.rs): `repr(C)` tables of `extern "C"` functions.
- **Add-only, size-prefixed.** Every table and struct starts with its `size`. A new slot or field is appended; the receiver copies `min(size, its own)` bytes, so an older module leaves new slots empty and an empty slot means the old behaviour (the trait default, or `EROFS` for a mutation). A slot signature never changes: add a new slot instead.
- **Build-id pairing is the real guarantee.** A module loads only into the kernel build it was made for. The version word and the size handshakes keep mixed builds from misreading each other during development; there is no promise across builds.
- **One macro defines the slots** (`kfs_ops!`): it generates the table, the empty table and the slot names. The module-side thunks ([`shim.rs`](../../lib/kmod-fs/src/shim.rs)) and the kernel adapter ([`adapter.rs`](../../lib/kmod-fs/src/adapter.rs), `ModFs`) are written against that one struct.
- **A module links its own copy of fscore**, so mutable fscore state in a module would not be the kernel's. `kmodpost.py` refuses a module that carries any (guard `fscore-state`), and forbids the `ipc` crate.

## Writing a module

```rust
kmod_rt::module! { name: "myfs", init: init, exit: exit, alias: ["fs myfs"] }
static REG: spin::Mutex<Option<kmod_fs::shim::Registration>> = ...;
fn init() -> i32 { REG.lock() = Some(kmod_fs::shim::register(kmod_rt::owner(), &TYPE)?) ... }
fn exit() { kmod_fs::shim::unregister(REG.lock().take().unwrap()) }
```

- `TYPE` is a `&'static dyn fscore::FsType`. Its `get_tree(&FsContext) -> Arc<dyn Fs>` builds the superblock: `ctx.dev` is the block device the kernel resolved from the mount source (for a type with `REQUIRES_DEV`), `ctx.params` the mount options. The kernel does not interpret a module's options: reject unknown ones yourself.
- **Build rules** ([`modules/hellofs/Cargo.toml`](../../modules/hellofs/Cargo.toml) is the template): a staticlib with `kmod-rt`, `kmod-fs`, `spin`, and `fscore` with `default-features = false`. Add a line to [`modules/SLOTS`](../../modules/SLOTS).
- **One source, two builds.** A server crate has the features `kernel` (default; its `kenv.rs` calls kernel crates directly) and `module` (`kenv.rs` calls the `kapi_*` functions). `kenv.rs` is the only file that names either.
- **Type flags**: `KFST_REQUIRES_DEV`, `KFST_USERNS_MOUNT`, `KFST_RDONLY_ONLY` (the kernel refuses read-write mounts and fences the device against writers), `KFST_RW` (with `RDONLY_ONLY`: read-write when the type's switch allows it, as `fat.rw=1`).
- **Info flags** (`KFsInfo::flags`): `KFSI_TRAIT_MUT` (mutations go to the traits), `KFSI_ATOMIC_TRUNC`, `KFSI_HAS_IOCTL`, `KFSI_DIRECT` (direct open and stat), `KFSI_GATE`, `KFSI_MKWRITE`.

### Slots

All take the superblock handle first. `R<T>` results are `0` or `-errno` plus an out pointer; `Cx`, `Attr`, `SetAttr`, `Entry` and `StatFs` are fscore's own `repr(C)` structs; strings and directory entries go through kernel-owned sinks (`KSink`, `KDirSink`).

| Group | Slots |
|---|---|
| superblock | `kill_sb`, `info`, `root`, `statfs`, `sync_fs`, `reconfigure`, `shutdown`, `finish`, `umount_begin`, `serve_bound`, `writeback`, `drop_caches`, `drop_block_caches`, `drop_block_caches_counted`, `invalidate`, `stat_ino` |
| inodes and names | `iget`, `evict`, `lookup`, `lookup2`, `getattr`, `getattr_ttl`, `getattr_fh`, `getattr_acl`, `setattr`, `setattr_fh`, `readdir`, `readlink`, `create`, `create_open`, `link`, `unlink`, `rename` and their `_x` forms (which return the parent's attributes in `KPostAttrs`), `pin_inode`, `unpin_inode`, `gate`, `remote_access` |
| xattrs | `xattr_get`, `xattr_list`, `xattr_set`, `xattr_remove`, `xattr_change`, `acl_codec` |
| files | `open`, `flush`, `release`, `fsync`, `poll`, `poll_seq`, `ioctl`, `seek_data_hole`, `fallocate`, `fallocate_fh`, `copy_file_range`, `backing_fd`, `late_sample`, `late_error` |
| data | `read_run`, `read_file`, `write_file`, `write_append`, `read_direct`, `write_direct`, `read_file_odirect`, `write_file_odirect`, `writepages`, `flush_pages`, `page_mkwrite`, `read_fault`, `map_target`, `map_direct` |

Rules that are not obvious from the names:

- Pointers given to `read_file`, `write_file` and `write_append` may be user memory: copy with `kapi_copy_raw`.
- `gate` empty: the adapter clears the gate bits from every attribute the module returns, so a module cannot publish a gated node without a gate.
- `xattr_change` is an xattr set or remove that is made only while the inode still has the owner, group and mode the caller's rights were checked with (else `-EAGAIN`). A table with this slot must also honour `sa::IF_SAME` in `setattr`.
- `finish` runs at reboot, poweroff, kexec and remount read-only, after the dirty pages were written; `reconfigure` with no options is the way back to read-write.
- `page_mkwrite` is called, sleeping and without kernel locks, before a clean page of a shared mapping becomes writable; an error is the store's `SIGBUS`. Only with `KFSI_MKWRITE`.
- `map_target` names the real inode behind a file of a stacking file system (overlay), so that a mapping is registered on the real file; `backing_fd` does the same for a layer file in the built-in `/tmp`. Without either a shared mapping is `ENODEV`, never a silent copy.
- `umount_begin` (forced unmount) must end the calls that wait for a server and must not wait itself.

### Kernel services

Exported in [`kernel/src/kmod/exports/fs.rs`](../../kernel/src/kmod/exports/fs.rs) and [`fsk.rs`](../../kernel/src/kmod/exports/fsk.rs):

| Service | Meaning |
|---|---|
| `kapi_fs_register(owner, *KFsTypeOps, tctx)`, `kapi_fs_unregister`, `kapi_fs_abi` | register a type (`-17` name taken, `-22` bad table, `-71` other ABI major); unregister is `-16` while a superblock, mount or lookup is live |
| `kapi_blk_raw_read`, `kapi_blk_info`, `kapi_blk_path`, `kapi_blk_caps` | read a block device by registry index; its geometry, name and abilities |
| `kapi_blk_fence_own`, `kapi_blk_fence_release` | the write fence of a type that writes; the write calls need its id |
| `kapi_blk_write`, `kapi_blk_write_flags` (`KBW_FUA`, `KBW_PREFLUSH`), `kapi_blk_write_batch`, `kapi_blk_flush` | write sectors, batches of 4 KiB blocks, commit the device's cache |
| `kapi_blk_discard_info`, `kapi_blk_discard` | discard |
| `kapi_kstore_ops()` | the page cache as a table (`KStoreOps`); `kmod_fs::kstore::ModKStore` wraps it so that `fscore::filemap` runs unchanged in a module |
| `kapi_copy_raw` | fault-safe copy to or from user or kernel memory |
| `kapi_user_pages_pin`, `kapi_user_pages_unpin` | user pages for direct I/O |
| `kapi_shrinker_register`, `kapi_shrinker_unregister` | a cache that `drop_caches` and memory shortage reach (`-ENOSPC` when the table is full) |
| `kapi_iolock_*` | the sleeping lock held across device I/O, with its statistics |
| `kapi_fs_wait_killable`, `kapi_fs_wait_wake`, `kapi_fs_dying`, `kapi_poll_*`, `kapi_has_signal` | sleeping and waking inside a module |
| `kapi_cred_of(pid, out, size)` | a task's credentials |
| `kapi_serve_*(sb, ..)` | the `Serve` of the module's mount: invalidate names and inodes, seed attributes, append writes, `kill_priv`, the page-cache key space (`sbid`), owner-only access (`set_owner`), page-cache invalidation (`pc_inval`). `-19` when not mounted |
| `kapi_chrdev_register`, `kapi_chrdev_unregister`, `kapi_fd_chrdev` | a character device served by `KChrOps` (`/dev/fuse`); turn a caller's descriptor into the module's open (`mount -o fd=N`) |
| `kapi_ovl_stage_info`, `kapi_ovl_stage_layer` | overlay only, see below |
| `kapi_free_bytes`, `kapi_monotonic_ns` | free memory, time |

## Lifetime and unload

**Invariant:** kernel code reaches a module only (a) through a gated entry (`get_tree`, under the gate of the module generation) or (b) through the slots of a superblock that is counted in the type's `live` count.

- `get_tree` raises `live` before the call; the count is released only after `kill_sb` returned. A mounted volume, a lazily detached mount, an open file, a mapping and a write-back worker each hold the superblock, so each keeps the module.
- Superblock calls skip the gate (two atomic operations per call would hurt the hot paths); the count gives the same safety, like Linux's module reference per superblock.
- `rmmod` is refused ("filesystem in use", "device in use") while `live > 0`, the registry pins the type, or an open file description of the module's character device lives. A mount attempt during an unload fails with `ENODEV`.
- `shutdown` may run concurrently with calls in flight: afterwards every slot stays callable and may answer `EIO`. Free state only in `kill_sb`, which runs when the last reference is gone.
- `invalidate` may be entered from inside any `kapi_serve_*` call on the same thread: it must not take a lock the module holds across such a call.
- The `kapi_serve_*` binding of a superblock is removed before `kill_sb`, so a stale handle never reaches a later mount. A reference that a module-initiated call holds is dropped by kernel-side callers, not on the module's stack. Residual: when another holder drops in the same instant, the drop can still happen on the module's stack.

## Mounting and autoload

`kapi_fs_register` adds a type whose mount resolves the device (when the type asks for one), splits the option string, calls `get_tree` and hands the result to the generic `fstype::serve_mount`. Unmount is the kernel's (`fstype::umount_serve`), the same as for built-in types ([VFS](../servers/vfs.md#mounts-and-their-flags)).

A module declares aliases in its `module!` line; `kmodpost.py` validates them and writes them to `modules.alias`:

| Alias | Effect |
|---|---|
| `fs <type>` | `mount -t <type>` and `fsopen("<type>")` load the module. Asked only after the caller's right to mount was checked, so unprivileged input never reaches the loader |
| `char <major> <minor>` | an open of a device node with that number loads the module |
| `devnode <name> <major> <minor> <mode>` | `/dev/<name>` exists from boot as a placeholder; its first open loads the module (`/dev/fuse` is `devnode fuse 10 229 0666`) |

`modules.blacklist=` takes module and type names and `kmod=0` is honoured; the result is `ENODEV`. `fuse.<sub>` resolves to `fuse`. `/proc/filesystems` is generated from the registry, so a type is listed while its module is loaded.

## Overlay: the kernel stages the layers

Overlay stacks other mounts, and only the kernel can resolve paths and pin mounts. So `mount -t overlay` parses the options in the kernel, resolves every layer, registers the mounter's credential and pins the layer mounts. For the module it then *stages* the result and passes a token as the `ovl.stage=N` parameter. The module fetches it:

- `kapi_ovl_stage_info(token, &KOvlStage)`: layer count, upper/work/`userxattr`/read-only, the mounter's `Cx`, redirect mode and flags (`OVL_F_VOLATILE`, `OVL_F_METACOPY`).
- `kapi_ovl_stage_layer(token, idx, &KLayer)`: one layer. A `KLayer` is the reverse of a module superblock: the kernel's file system object behind the same slot table, which the module wraps in the adapter. It carries callbacks for the layer's page-cache read, name invalidation, the real mapping target (`real`) and running a function with the mounter's credential (`run_as`).

A mapping of an overlay file is registered on the real layer file, so it holds no reference to the overlay module: `umount` and `rmmod overlay` succeed while such a mapping lives.

## Tests

- Host: `cargo test -p kmod-fs --target x86_64-unknown-linux-gnu`. `roundtrip.rs` drives every slot through shim and adapter over a RAM file system and fails when a slot is added and not wired on both sides. `abi_golden.rs` compares every slot (index, name, signature) and every struct field with [`lib/kmod-fs/abi.golden`](../../lib/kmod-fs/abi.golden); to append, run it with `ABI_GOLDEN_BLESS=1`.
- Guest suites, each with a private module kernel: `fsabi` (hellofs: every kernel service, autoload by type and by device node, unload and reload), `fsmod` (xfs), `fusemod`, `ovlmod`, `fatmod`, `ext4mod`, `f2fsmod`. They cover autoload, `rmmod` refused while mounted or open, reload, mount/unmount loops against a concurrent `rmmod`, and `modules.blacklist=`.

## Open points

- A task whose only reference to a lazily detached mount is its cwd does not keep it alive (Linux does); `vfs.cwdref=1` (off) changes that.
- `iomap_begin/end` and `read_pages` slots do not exist; nothing needs them yet.
