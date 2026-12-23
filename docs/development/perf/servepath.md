# servepath: cutting the vfs -> fscore dispatch cost of metadata ops (2026-12-11)

> **Historical numbers** (2026-12-11). `fscore.fs=f2fs` in the method is the default now and the switch is gone.

Goal: `stat_hot_t1` <= 1.5 us on tmpfs (memfs) and f2fs (`fscore.fs=f2fs`), no row worse. Start: tmpfs 2.4-2.5 us, f2fs
1.9 us (Linux 0.85); open_close 3.3-3.5 us (Linux 1.3).

## Method

x86_64 KVM guest from `scripts/perfab/perfab.sh --no-a --groups fs up` (`PERFAB_CPUS="5 3 2 8 9 10"`, both vCPUs on
one L3, `PERFAB_DIR=/data/perfab-servepath`, cmdline `fscore.fs=f2fs`), rows run by hand over ssh
(`ec2bench fs stat_hot1 /mnt/t 2`; tmpfs filled with `fsmkdata`). Profile: `perf kvm --guest
--guestkallsyms=<nm of the kernel> record -e cycles:HG -c 100000 -C 8,9`, report `--sort sym`, addresses folded
into symbols with `nm -n -C` (see xl3.md). A/B: images of each step saved side by side, booted alternately (3 reps).

## What one stat cost (tmpfs, % of guest cycles, before)

memcpy 14.5 (rep movsq startup on every small copy, Message = 472 B copied ~15 times per call), spin-held hook 9.6
(`lock inc` per spin-lock acquire), `Serve::walk_inner` 8.3 (Vec<Vec<u8>> per component), `lookup_child` 7.5 (the
per-CPU cache slot copied out by value: ~200 B), `tmpfs_root_of` 3.7 + `starts_with` + `should_lookup_ramfs`
+ `parse_cpio_hex` / `find_in_initrd` 2.5 (a linear CPIO walk per stat), memset 2.8 (every `Message::empty()`).
The vfs stat prologue ran ~12 special-case probes (proc, mqueue, ramfs, tmpfs pool, initrd, dynamic devices) for
a path that can only belong to a mounted file system; for a tmpfs mount (memfs instance under `/.leandros-sb/tmpfs`)
it also took the MOUNTS lock and scanned every mount (`mounted_inside_tmpfs`).

## Commits (each measured, ns/op, medians of 3 interleaved boots, t = tmpfs, f = f2fs fscore on)

| step | t stat | f stat | t open_close | f open_close | t create_unlink | f create_unlink |
|---|---|---|---|---|---|---|
| start (f2fsmnt 703310ec) | 2480 | 1890 | 3490 | 3530 | 9940 | 18200 |
| memcpy/memset small paths, word memcmp, non-locked spin count, initrd index, one path read | 2361 | 1854 | 3317 | 3467 | 9431 | 16478 |
| Message::empty zeroed, reply helpers inlined, walk_fast (allocation-free) | 2000 | 1460 | 2916 | 3008 | 8565 | 15766 |
| first-component gate, lc_get in place, tmpfs_root_of reject | 1880 | 1390 | 2800 | 2940 | 8220 | 15430 |
| memfs-instance gate + mounted_inside_tmpfs via route table | 1500 | 1380 | 2800 | 2920 | 8210 | 15410 |
| open: lazy root_buf (was 8 KiB zeroed Vec per open) + gate | 1516 | 1395 | 2303 | 2763 | 7544 | 15367 |
| f2fs close: reclaim only listed orphans | 1482 | 1405 | 2250 | 2518 | 7563 | 15492 |

## Final A/B (5 reps, interleaved boots, same host, ns/op, base = f2fsmnt 703310ec)

| row | base | servepath | ratio |
|---|---|---|---|
| tmpfs stat_hot_t1 | 2550 | 1488 | 0.58 |
| f2fs stat_hot_t1 | 2160 | 1447 | 0.67 |
| tmpfs open_close_t1 | 3458 | 2326 | 0.67 |
| f2fs open_close_t1 | 3562 | 2523 | 0.71 |
| tmpfs create_unlink_t1 | 9903 | 7700 | 0.78 |
| f2fs create_unlink_t1 | 17256 | 15410 | 0.89 |

stat_hot_t1 target (<= 1.5 us on both) met; no row worse. Linux: stat 0.85, open_close 1.3 us: still 1.7x / 1.8x.

## What was changed

* `kernel/src/mem_x86.rs`: memcpy/memmove/memset up to 128 bytes are straight-line `mov`s (loads first, so also
  overlap-safe); `rep movs/stos` only above. memcmp compares eight bytes at a time. `kernel/memtest` covers 0..=140.
* `sched/src/spinheld.rs`: the per-CPU held count is incremented with a plain `add [mem], 1` on x86_64.
* `ipc::Message::empty()` is one `zeroed()`; the vfs/fscore reply helpers are `#[inline(always)]`. The struct
  literal was a rodata image memcpy'd twice (472 B each) per reply.
* `fscore::Serve::walk_fast`: allocation-free walk (no jail, `..`, trailing slash, symlink); `Host::jailed()`
  replaces building the chroot path. `lc_get` compares the per-CPU slot in place.
* vfs `mount_only_path` (first path component not owned by RAMFS / tmpfs pool / /proc /sys /dev / initrd / put_old
  / hidden pools): stat and open skip the special-case chain. Memfs instance paths (`/.leandros-sb/tmpfs/N/...`
  below a mount inside a tmpfs root) are mount-only too. `mounted_inside_tmpfs` asks the route table first.
  `find_in_initrd` is a BTreeMap built once. stat reads the path once (was three times). `tmpfs_root_of` rejects
  on the first bytes. open no longer allocates and zeroes an 8 KiB buffer per call.
* f2fs `handle_close`: reclaim only for inodes in `ms.orphans` (it scanned open files, took MMAP_PINS and read the
  inode block on every close).

## Where the rest goes (profile after, f2fs open_close / tmpfs stat)

* kmod-linked servers (f2fs) reach `spin::Mutex` accounting through the `kapi_spin_held` export (an indirect call
  per acquire and release): 15 % of f2fs open_close. Fewer locks per op is the fix (ino_is_open and MMAP_PINS were
  two); inlining the hook for kmods needs `lib/kmod-abi` (fusemod6b territory, not touched).
* Message is 472 bytes and still copied / zeroed ~6 times per stat (handle_as `let mut m = *msg`, return by value
  through dispatch / call_port / Serve::handle); a `&mut Message` reply convention would remove them.
* Per call, the ns layer (`resolve_ns`, `callctx_set/get/clear`, `mnt::ns0::translate/mount_at`, `orphans_any`) is
  ~8 %; `current_fs_ctx` 1.7 %; `Registry::route_port` runs 2-3 times per call.
* `read_cstr_raw` is a byte loop plus a Vec per call (2-3 calls per op).
