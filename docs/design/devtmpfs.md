# devtmpfs on memfs + a device-number table (FS plan lane 15)

> **Record.** Built; `/dev` is always a memfs instance now and the `devtmpfs.memfs=` knob is gone. Some names below differ from the code. Current description: [VFS](../servers/vfs.md).

Base: `lane/fusemmap` 1d747fcf. Reference semantics: Linux `drivers/base/devtmpfs.c`, `fs/char_dev.c`
(`cdev_map`). Goal: /dev becomes an ordinary memfs instance and a device is reached by (type, rdev) from
ANY filesystem's node. Steps S1..S5; this file records the design parts S1 implements and what S1 did.

## S1 "cdevtab" (done)

`servers/vfs/src/cdev.rs`: a growable `BTreeMap<(major, minor), Cdev>` behind one spin lock replaces the
32-slot `DYNAMIC_DEVICES`. Entries are `Builtin(Bi)` (mem, null, zero, full, random, urandom, watchdog,
tty, console, ptmx, tty0..6, fb0, loop-control, inserted lazily on first use with today's numbers),
`Port { port, dev_id, notify_open }` and `Pending` (declared number, driver not loaded).

- `register_device*`, `unregister_device`, `dynamic_device_major/number`, `lookup_device_rdev` stay as
  wrappers (drivers unchanged); `create_boot_chardev(path, major, minor)` declares a `Pending` number.
  `(0, 0)` registrations get a dynamic number from 234..=254 (none exist in the tree: pipewire is 116:16).
  A re-registration of a number or of a path replaces the old entry. getdents keeps registration order.
- `cdev::dev_open(pid, is_blk, maj, min, flags, via)`: device cgroup check by number (replaces
  `open_dev_identity(path)` for these nodes; the path-based /dev open runs the same check by the
  node's number before its own permission checks and calls `dev_open_nocg`), block devices through
  `block::dev_for_rdev`, char devices through the table. A `Pending` or missing number runs the autoload
  hook (`cdev::set_char_autoload`) once and retries, then ENXIO. No permission check inside: the
  filesystem that owns the node checked its mode/ACL and `nodev`.
- The open bodies of /dev/null, zero, full, mem, random, urandom, watchdog, tty, console, ttyN, fb0,
  ptmx, raw block nodes and port devices (incl. the VFS_OPEN notify) moved out of `handle_open`.
- `devnode_open` (mknod nodes on f2fs, tmpfs, overlay) calls `dev_open` directly and installs the fd
  itself (`install_dev_fd`): no re-entry into `handle_open`. devpts slaves (majors 136..143) are served
  by the pty pool. A node on any filesystem now reaches /dev/loop-control, /dev/fb0, ttyN as well.
- Merged with lane/fusemmap (cdevtab2): module `devnode` aliases call `create_boot_chardev(name, mode, maj, min)` at
  boot, which is `cdev::add_pending` (one implementation; the old DEVNODE_PENDING/DEVNODES placeholders in
  lib.rs are deleted). `Pending` entries stat/list/open like ports (`port_by_path`, `port_paths`); the open
  goes `handle_open` -> `cdev::dev_open_nocg`, which runs the kernel `char_hook` once (`set_char_autoload`)
  and retries. A module registering the number replaces `Pending`; `unregister_device` (`remove_port`)
  restores it for boot-declared numbers, so the next open reloads the module. No re-entry into handle_open.
- Not yet (later steps): node permissions from the node's own mode for /dev paths (the /dev paths still use
  `dyn_dev_meta`/`fb_meta`/`blockdev_meta`), devtmpfs memfs (S2).
- The `/dev/input/testdrm` debug registration (port 999, 0:0) was dropped: it never opened.
- Tests: `cdevtest` (suite `cdev`, implies `cdev.selftest=1`): mknod of 1:3 1:5 1:7 1:8 1:9 5:0 5:1 4:2
  29:0 13:64 226:0 10:229 10:232 10:237 and b 7:0 on /tmp (tmpfs) and /home (f2fs) opens with the same
  result as the /dev name, null/zero/full behave, an unserved number is ENXIO; with `cdev.selftest=1` 64
  registered port devices (`/dev/cdevself0..63`, 240:i; the old table held 32) stat as char devices with
  their number and all list in /dev. Device cgroup by number on a tmpfs node: bpftest `enforce`.
  The evdev server itself has 16 slots, so >32 devices cannot be made with uinput; the selftest
  registers them directly.

## S2 "devtmpfs-memfs" (done, knob `devtmpfs.memfs=1`; default ON since S3)

- `servers/memfs`: `Node.kmade`; `St::mk_raw` (fixed serials, the counter skips 0x3000_0000..0x6000_0000);
  `dev_mknod` / `dev_remove` (the design's `k_mknod` / `k_remove`: missing parents are made kmade 0755, EEXIST leaves
  the entry alone, remove only deletes a kmade inode of the same kind and rdev, then empty kmade parents; a chmod does
  not protect a node, a user mknod/rename/replace does); `devtmpfs_init()` mounts the one instance at `/dev` through
  `mount_inner(.., "devtmpfs")` (a normal registry mount, mode 0755) and hands the two functions to
  `vfs_server::devtmpfs::start`. Called from kernel/src/init.rs only when the knob is on.
- `servers/vfs/src/devtmpfs.rs`: no DEVQ. `settle()` diffs the device tables (`cdev::snapshot`, `block::visible_nodes`)
  against what it made (`TRACK`) and creates/removes the nodes (same result as Linux's FIFO queue, idempotent, no
  ordering state). It runs synchronously from `cdev::add_port/remove_port/add_pending` (`changed()`), lazily on a
  block-registry change (`mark_dirty`, `block::stale`) at the top of `handle_as` and of every `/dev` path
  resolution (`should_lookup_ramfs`). Fixed entries: `pts` (0755), `shm`/`mqueue` (1777), symlinks `fd`, `stdin|out|err`
  -> `/proc/self/fd/N`, `core`. `console` and `ttyN` carry `CONSOLE_INO` / `VT_INO_BASE+n`. inotify IN_CREATE/IN_DELETE are
  emitted for kernel-made nodes. `watchdog0` is a second node for 10:130.
- `should_lookup_ramfs`: with the instance on only `dev_special` (`/dev/pts|shm|mqueue|.devpts`, whole components) stays
  VFS-served; everything else under /dev reaches the mount table. Switched off while on: the `PSEUDO_MOUNTS` /dev row (and
  the ns0 mount-list row), `devfs_owns` (legacy rename/unlink/link tables), `devfs_canon`, the /dev block of `handle_access`;
  `stat_dev_of_path` answers the memfs mount's device so console/tty fstat agree with stat.
- Deviations: `/dev` is not mounted nosuid (a bind of /dev/null inherited it and a following remount hit the locked-flag
  EPERM, mnttest `bwrap_dev_null_bind_opens_in_nodev_tmpfs`); `/dev/dri`, `/dev/input`, `/dev/net` exist only while a node
  needs them (as Linux); `stat /dev/tty` is the node (no per-caller ctty answer).
- Tests: `cdevtest` `devtmpfs_memfs` (mounts line, chmod persists, user mknod/mkdir/unlink under /dev, console/tty1
  fstat-vs-stat identity, `/dev/stdin` symlink reopens a pipe, pts/shm stay dirs); mnttest's pivot case accepts a
  `/dev/stdin` that is already a symlink. `devtmpfs_dynamic` (lane devtmpfs3): `dev_hotplug_settle`, `dev_kmade_removed_after_chmod`, `dev_user_mknod_kept`,
  `dev_subdir_gc`. They drive a generic test hook: with `cdev.selftest=1`, `/proc/sys/kernel/cdev_selftest` (root) takes
  `+<path> <minor>` (register port device 241:<minor> at `<path>`, like a hot-plugged node) and `-<minor>` (unregister).
- **S3 done (lane devtmpfs3)**: `devtmpfs.memfs` defaults ON (`=0`/`off` restores the VFS-served /dev); boot log prints
  `[INIT] devtmpfs on memfs`. Perf (`cdevtest bench`, knob on vs off, ns): x86_64 KVM open+close 1722 vs 1471 (1.17x),
  stat 1287 vs 1006 (1.28x) (earlier run 1.11x); aarch64 TCG open+close 33-35k vs 25-27k (1.27-1.30x), stat 24.6-25.2k vs
  19.4k (1.26-1.30x). Inside the 1.3x gate, no dcache needed.
- **Perf lane devperf/devperf2 (2026-12-11)**: lock-free direct-handler lookup and fscore mount prefix, RwLock fscore registry,
  single-copy fscore stat, /dev stat sent straight to the mount (`stat_mount_call`). Now (memfs=1 vs 0): x86_64 KVM stat
  /dev/null 0.98x, stat card0 0.89x (faster than the old VFS-served /dev); open+close /dev/null 1.15x, /dev/tty 1.12x;
  aarch64 TCG open+close /dev/null 1.38x, /dev/tty 1.55x (TCG is noisy). The residual is the open itself: memfs=0 skips the
  mount round trip, memfs=1 pays one more memfs walk + permission + cred + dispatch prologue. Open gap NOT closed to 1.0x.
  Candidate: a VFS-side cache of resolved /dev nodes (kind, rdev, mode, uid, gid) keyed by path and invalidated by a new
  per-mount attribute generation bumped on every memfs mknod/unlink/rename/chmod/chown/setattr (fscore `ns_gen` alone is not
  enough: mutate.rs invalidates per entry and chmod does not bump it), plus `devtmpfs::changed`. chmod on a node must stay
  immediate, so the generation must be bumped inside the fscore setattr path.
- **Regressions fixed in devperf**: `/dev/tty` stat answers the caller's ctty (pstest st_rdev); BLKPG/BLKRRPART and every
  loop ioctl (PARTSCAN rescan in LOOP_SET_STATUS64) settle /dev before returning; loop partitions got minor = parent minor +
  pno, which equals another loop's number, so the rdev-keyed /dev resolved `/dev/loop0p1` to `/dev/loop1`: loop partition
  minors are now 0x400 + loop*16 + pno (mbrtool selftest).
- **Deviation closed/re-judged**: nosuid /dev is NOT added. mnttest `bwrap_dev_null_*` binds /dev/null inside a fresh user
  namespace, where the copied /dev mount carries MNT_LOCK_NOSUID; the bind copies the lock bits (Linux clone_mnt does too)
  and the test's remount that drops nosuid is EPERM on Linux as well, so the existing mnt semantics already match Linux and
  the test expects an un-nosuid /dev. Leave /dev rw,relatime until that test is changed. Per-caller `/dev/tty` stat answer
  stays open (needs a ctty-aware fstat/stat path; low value).

## Design reference (from the plan)

## (a) Device dispatch by (type, rdev): `servers/vfs/src/cdev.rs` (new)

**Table.** `static CDEV: RwLock<CdevTab>`; `CdevTab { by_num: BTreeMap<(u32 maj, u32 min), Cdev>,
by_port: BTreeMap<(port, dev_id), (maj, min)> }` (growable, O(log n), read-mostly). Block devices stay in
`block.rs` (`BDEVS`, 512) — only a lookup by rdev is added (`block::dev_for_rdev(maj, min) -> Option<u16>`,
from the existing `path_for_rdev` logic).
```
struct Cdev { name: Box<str>,          // devtmpfs name relative to /dev: "input/event3", "dri/card0", "null"
              mode: u16, uid: u32, gid: u32,   // node defaults (Linux ->devnode), from devnode_mode()
              ops: CdevOps, devnode_decl: bool }  // devnode_decl: declared by a module `devnode` alias
enum CdevOps { Builtin(Bi), Port { port: u32, dev_id: u32, notify_open: bool }, Pending }
enum Bi { Mem, Null, Zero, Full, Random, Urandom, Watchdog, Tty, Console, Ptmx, Vt(u8), Fb0, LoopControl }
```
Builtins are inserted by `cdev::init()` with today's numbers: 1:1,3,5,7,8,9; 5:0,1,2; 4:0..6; 29:0; 10:130 (+
watchdog0's current rdev); 10:237. pts (136-143) is NOT in the table: devpts serves it (section c).

**API (replaces the DYNAMIC_DEVICES functions, same signatures kept as thin wrappers so callers in
servers/{drm,evdev,pipewire,fuse,net}, kernel/{kvm,v4l2,init.rs,kmod/exports/{hci,fsk}.rs} do not change):**
- `register_device_ex(path, port, dev_id, maj, min, notify)` -> `cdev::add(name_of(path), maj, min, Port{..})`;
  replaces a `Pending` entry of the same number (today: same path). `(0,0)` is no longer accepted silently:
  it gets a dynamic number from `cdev::alloc_dynamic()` (char majors 234..254 then 511..384, Linux ranges);
  check `servers/pipewire` DEV_MAJOR/MINOR and give it a fixed one if still 0:0.
- `unregister_device(port, dev_id)` -> entry back to `Pending` if `devnode_decl`, else removed.
- `create_boot_chardev(name, mode, maj, min)` -> `cdev::add(.., Pending, devnode_decl=true)` with the alias mode.
- `dynamic_device_major/number`, `lookup_device_rdev` -> `by_port` lookups. sysfs `/sys/dev/char`, `class/*`
  synthesisers that iterate `DYNAMIC_DEVICES` -> `cdev::for_each(|maj, min, &Cdev|)`.
- every add/remove calls the devtmpfs hook (b) and `sysfs_ev::emit` as today.

**Open.** One entry point, path-free:
`fn dev_open(pid, is_blk, maj, min, flags, mode, via: &NodeRef) -> Result<VnodeKind, i32>`
1. device cgroup (`sched::bpfcg::dev_check`) by (is_blk, maj, min) — replaces `open_dev_identity(path)`;
2. block: `block::dev_for_rdev` -> `VnodeKind::BlockDev{dev,pos}` (O_APPEND pos as today), else ENXIO;
3. char: look up `by_num` (read lock, clone the small ops value, drop lock);
   `Pending` or miss -> `char_autoload(maj, min)` (no lock held), retry once, still none -> ENXIO (-6);
   `Builtin(b)` -> `builtin_open(b, pid, flags, via)` = the bodies moved verbatim out of the handle_open
   path branches (ctty resolution of 5:0, `tty_server::vt::session_open` of 5:1/4:n, wdtdev, DevMem
   CAP_SYS_RAWIO, ptmx: `alloc_in(inst)` with `inst` = devpts instance of `<dir of via>/pts` if one is mounted
   there, else 0 (Linux `devpts_acquire`), loop-control);
   `Port{..}` -> `device_open_alloc` + optional VFS_OPEN notify (the code at lib.rs ~10768 moved here).
4. NO permission check here: the filesystem that owns the node already checked the inode's mode/ACL (memfs
   `Serve`, f2fs) and `nodev` (memfs: EACCES). `dyn_dev_meta` survives only as `devnode_mode(maj,min)`
   (initial mode/uid/gid of devtmpfs nodes) and for `dyn_dev_may_write` (pipewire IPC port check).
`devnode_open(pid, is_blk, rdev, flags, mode)` (the `-(DEVNODE_BASE+..)` sites at lib.rs ~10844/10874)
calls `dev_open` directly — no re-entry into `handle_open`, so no loop, and every node on f2fs, memfs,
overlay, a container tmpfs or a FUSE-less bind reaches its driver.

## (e) Migration — 5 fast-worker lanes (≤150 calls each), knob `devtmpfs.memfs=0|1`

Knob parsed in vfs like `tmpfs.memfs` (`devtmpfs::enabled()`); `=0` keeps the RamFS /dev path; S1 is
knob-independent.

**S1 `cdevtab`** — cdev.rs table + `dev_open` + `builtin_open`; DYNAMIC_DEVICES/DEVNODES/DEVNODE_PENDING
become wrappers over CDEV; `devnode_open` calls `dev_open` (no handle_open re-entry); the path-based general
branch in `handle_open` and the /dev builtin branches become `name -> rdev -> dev_open` (same behaviour);
`open_dev_identity` -> number-based. Tests: devtest (incl. `ls_dev_input`), vttest, mqtest, shmtest, chroottest
(regress subset), `fsabi` (devnode placeholder autoload hellofs 10:230), `fusemod` (/dev/fuse autoload),
`kvm` smoke, `drm` (drmsmoke), `udevhot`, `usbunplug`, `inotify`; NEW devtest cases: `mknod_any_fs` (mknod
c for 1:3, 5:0, 13:64, 226:0, 10:229, 10:232 and b loop0 on tmpfs AND f2fs, open each, expect same driver
as /dev/X), `cdev_many` (create 40 uinput devices: all get nodes/opens; was 32-slot ENOSPC),
`devcg_by_num` (device cgroup denies a mknod'd copy too). x86 per lane; both arches at merge.

**S2 `devtmpfs-memfs`** — memfs `k_mknod/k_remove/kmade/fixed_ino` + `mount_at`; devtmpfs.rs (init,
population, DEVQ/settle, block hooks); `dev_special` in `should_lookup_ramfs` behind the knob; stdin/out/err/fd
symlinks + any /proc/self/fd reopen fix; `mount -t devtmpfs` unchanged. (historical: the knob defaulted to 0 at this point; it is ON since S3) run the whole lane
test set with `--cmdline devtmpfs.memfs=1`. NEW devtest cases: `dev_chmod_persists`, `dev_user_mknod_kept`
(user node with a registered name survives unregister), `dev_kmade_removed_after_chmod` (Linux rule),
`dev_subdir_gc` (last input node removed -> `/dev/input` gone only if kernel-made and empty),
`dev_hotplug_settle` (open right after the uinput create returns), `ttyname_console`, `ttyname_vt`,
`stdin_pipe_symlink`, `bash_procsubst`, `dev_mounts_line`. Plus: ptys (`vttest`, `script -c tty`), `shmtest`,
`mqtest`, `chroottest`, `mnt`, `ns`, `podsmoke`, `flatpak`, `fsabi`, `fusemod`, `usbunplug`, `drm`, `inotify`
(`/dev/input` watch sees IN_CREATE on hotplug), `stdev`.

**S3 `devtmpfs-on`** — default `devtmpfs.memfs=1`; full regress both arches (queue), desktop boot (COSMIC
login: libinput + DRM + PipeWire), Firefox sandbox (`/dev` broker paths), `podbridge`/`podpasta`, KVM suites;
real laptop (USB hid hotplug, Wi-Fi, i915) and Pi (V3D, brcmf) via device-update. Perf gate (perf-parity
goal): `open+close /dev/null` and `stat /dev/dri/card0` loops (devtest `bench`) ≤1.3x of S1, else add a
`/dev` negative/positive dcache in `Serve` before merge.

**S4 `devtmpfs-rm`** — DONE (lane devts4): the `devtmpfs.memfs=` knob, the PSEUDO_MOUNTS /dev row, the RAMFS /dev rows,
the `devfs_*` name table (alias/gone, rename/link/unlink of static nodes) and the `!devtmpfs::on()` branches are gone; /dev is
served only by the memfs devtmpfs. The mode/owner of every /dev node is the node's own (memfs inode), so `chmod`/`chown`
decide the open for registered devices too (cdevtest `dev_node_owner`, `dev_dyn_chmod`); `dyn_dev_meta` is only the
creation-time default (`desired()`) plus the legacy non-/dev and pipewire-IPC checks.

**S5 `devorigin`** — DONE for nodes of served mounts (memfs /dev, f2fs, ...). The open answers the device number together with
the node's inode and generation (`fscore::serve::DevNode`; in a message reply behind the result code), and the description keeps
them (`ofd::alloc_dev`): fstat asks that inode for its attributes, so it reports the identity, mode, owner and times of the node
that was opened, also of a copy made by mknod. A path is stored only where the kind of the device does not tell it (block and
registered devices, `/dev/console`, `/dev/random`, mknod copies): an open of `/dev/null` allocates nothing. An unlinked node reads
as `<path> (deleted)`; its fstat falls back to what the kind of the device tells. A rename of the
node or of a directory above it moves the stored path along (`ofd::renamed`; a node opened by the name its kind tells gets one then);
in a mount through which no device was ever opened a rename looks at no description.
Not covered: nodes of the tmpfs pool (`/tmp`, `/dev/shm`, `/run`), pty ends (their pair is the identity) and `/dev/tty`, which still
reports the terminal it stands for (Linux: the 5:0 node). Tests: cdevtest `dev_fd_identity`, `dev_fd_copy`, `dev_fd_rename`.

## Open perf profile (lane openfast2, 2026-12-11)

rdtsc probes in `handle_open` (x86 KVM, `cdevtest bench`, open+close `/dev/null`, cycles per call, rdtsc overhead
~25 per probe included; probes removed before commit):

| step | memfs=0 | memfs=1 before | memfs=1 after |
|---|---|---|---|
| read path + prelude (proc/mqueue/root/bpf checks) | 101+61 | 103+70 | 101+55 |
| RAMFS chain (`should_lookup_ramfs`, `mount_only_path`) | 207 | 126 | 48 (prefix + `dev_special`) |
| route: `builtin_by_path` / `find_mount_port` | 81 | 105 | 31 (memoized per registry generation) |
| settle check | in chain | ~70 | 29 (dirty flag only) |
| `with_direct` + LazyCred + `tmpfile_src` | - | 49 | 32 |
| `walk_fast` (pcache hit) | - | 180-197 | 199 |
| `open_finish_v` (perm, device code) | - | 46 | 46 |
| `dev_open` (cgroup check + BTreeMap + builtin) | 162 | 157 | 168 |
| fd install (`get_or_create`, alloc, `ofd`, `fds.set`) + reply | ~1500 | ~1500 | ~1500 |
| close | 502 | 531 | ~500 |

Findings:

- The biggest cost was shared: `FdVec::clear` freed chunk 0 when the last fd closed, so every open/close on an
  otherwise empty table allocated and zeroed a 64-entry chunk (`fds.set` ~1100 cycles). Chunk 0 now stays allocated:
  open+close /dev/null 1311 -> 1022 ns (memfs=1), 1230 -> 930 (memfs=0).
- memfs=1 paid the route scan (4 locked RMWs in `Registry::read`) plus the RAMFS chain per open. Plain `/dev/<name>`
  opens now skip both: `dev_route_port()` memoizes `Registry::sole_port_at("/dev")` per routing generation, and
  the open goes straight to the mount's `open_direct`; the result feeds the unchanged devnode/fifo/error handling.
- `settle_if_pending` polled two driver counters per open. A flagged change still settles first; the driver poll
  (new disks, removed disks) runs only when the open returns ENOENT or a block node, then retries once. Exact:
  a missing node or a node that may have gone away is the only place a stale registry is visible.
- What is left (~3 %): `walk_fast` hit (hash, per-CPU cache CAS, 120-byte `Node` copies), the `SERVES` read lock in
  `with_direct`.
- Since then (card devtmpfs-open-perf, not measured yet) a character device that everybody may open in the asked mode is answered by
  `vfast::dev_open`: one pointer per CPU to the /dev `Serve` and its per-CPU path cache, which `cgen` and the epoch keep valid. That
  skips the `SERVES` lock, the reference count on the `Serve`, the credentials cell and the general open. Every other case (block
  nodes, 0600/0620/0660 nodes, chroot, a miss) goes the way above. To measure: `/bin/cdevtest bench`, min of 5 boots, this branch
  against its base, x86 KVM and aarch64 (not TCG); `/dev/null` should gain, no row may lose more than 2 %. There is no memfs=0 any more
  to compare with.


## Default node modes (lane devmodes)

Defaults follow udev/Linux: `/dev/console` root:root 0600, `/dev/tty0..6` root:tty (gid 5) 0620, media
controller nodes (major 239: `media*`, `media-request`) root:video 0660. `/dev/input/hotplug` (10,240) stays 0666:
it is a read-only uevent stream read by the libudev stand-in in processes outside the `input` group. Non-root
openers of the tightened nodes were checked: the libseat shim runs as root, greetd/COSMIC sessions inherit their
stdio, and Firefox/ffmpeg decode users are in `video`.

`fstat` on a dynamic-device fd and `dyn_dev_may_write` (pipewire's legacy IPC gate) report/check the devtmpfs
node's own mode and owner (`dyn_dev_node_meta`: the node is looked up by its registered path on the /dev mount), so
chmod/chown of `/dev/pipewire` etc. take effect; the by-number table is only the fallback. A failing
`devtmpfs_init` now panics at boot instead of leaving a degraded /dev.
Tests: `cdevtest` `dev_default_modes`, `dev_open_warm`.
