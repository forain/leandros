# Design records

A design record explains why one part of the system is built the way it is: the decision, the alternatives that were dropped, and the rules the code must keep. How the part works and how to use it is on the handbook page named in the last column. A record whose plan the code has overtaken is folded into that page and removed.

| Record | Decision it records | Current description |
|---|---|---|
| [Dynamic binaries in the ELF loader](k3-elf-design.md) | Why the kernel loads `PT_INTERP` and `ET_DYN` images itself and what the dynamic linker gets in the auxiliary vector | [Kernel › Processes](../kernel/processes.md) |
| [Swap memory](swap.md) | Anonymous memory on a swap partition (`vm.swap=1`) and the interface for hibernation. **Not built yet** | [Kernel › Memory](../kernel/memory.md) |
| [fscore: `Serve`](fscore-serve.md) | One trait pair under every file system; FUSE and f2fs on it | [Servers › fscore](../servers/fscore.md) |
| [fscore: mount API and type registry](fscore-mount.md) | `fsopen`/`fsmount`/`mount(2)` on one path, one registry of types, stacking | [Servers › fscore](../servers/fscore.md), [VFS](../servers/vfs.md#mounts-and-their-flags) |
| [fscore: file data](fscore-filemap.md) | The page cache of a served file: read, write, mappings, `O_DIRECT` | [Servers › fscore](../servers/fscore.md), [Kernel › Memory](../kernel/memory.md#the-unified-page-cache) |
| [fscore: memfs](fscore-memfs.md) | tmpfs, anonymous files and the built-in trees as one in-memory file system | [VFS › tmpfs](../servers/vfs.md#tmpfs) |
| [fscore: synthetic trees](fscore-synth.md) | `/sys` and other generated trees, and how registry events reach them | [VFS › /sys](../servers/vfs.md#synthetic-sys) |
| [fscore: procfs](fscore-procfs.md) | `/proc` on the synthetic tree: rights, namespaces, lifetime | [VFS › /proc](../servers/vfs.md#proc) |
| [File-system module ABI](fs-module-abi.md) | What crosses the boundary between the kernel and a file system built as a module | [Kernel › Modules](../kernel/modules.md), [Servers › fscore](../servers/fscore.md#filesystem-modules) |
| [Range operations](fs-range-ops.md) | `fallocate`, `copy_file_range`, clones, dedupe, `FIEMAP`, per file system | [Servers › Filesystems](../servers/filesystems.md) |
| [devtmpfs](devtmpfs.md) | `/dev` as a memfs instance with devices found by number | [VFS › Devices](../servers/vfs.md#devices-and-the-console) |
| [overlayfs](overlay.md) | Behaviour, options, limits and differences from Linux | [Servers › Filesystems](../servers/filesystems.md#overlayfs) |
| [sshd privilege separation](sshd-privsep.md) | Process model, monitor protocol and sandbox of `sshd` | [Userland › Programs](../userland/programs.md#sshd), [Servers › Security](../servers/security.md) |
| [MediaTek Bluetooth set-up sequence](btmtk-wmt-sequence.md) | What the controller answers during set-up, the basis of the `btmtk` driver | [Servers › Bluetooth](../servers/bluetooth.md) |

Records folded into handbook pages: the event-loop design is in [Kernel › Event loop](../kernel/event-loop.md#design-decisions), the DRM design in [Graphics › DRM and KMS](../graphics/drm-kms.md#design-decisions), the AArch64 boot investigation in [Kernel › AArch64](../kernel/arch-aarch64.md#the-virtual-timer), cache shrinking in [Kernel › Memory](../kernel/memory.md#shrinkers-and-drop_caches), special files in [VFS](../servers/vfs.md#special-files), and `O_DIRECT` in [fscore: file data](fscore-filemap.md#o_direct).

## Where the older records are

Design notes, and notes that the code or the handbook names, stay in `artifacts/`; older lane notes are in the git history only, and the history of design decisions and the roadmap is kept outside this repository. The dated milestones are on the [history](../overview/history.md) page.

## See also

- [Handbook home](../README.md)
- [Development › Methodology](../development/methodology.md): how a claim is measured and checked before it is written down
