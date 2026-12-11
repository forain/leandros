# f2fsknob: f2fs on fscore (`fscore.fs=f2fs`) against the legacy path (2026-12-11)

Goal: with the knob on, every f2fs perfab row at least as fast as the legacy path, then make fscore the f2fs default.
Result: most rows now are, the metadata-mutation rows are not, so **the default stays OFF** (`fscore.fs=f2fs` or
mount option `fscore=1` turns it on; the revert-style default flip was built, passed the farm and was reverted).

## Method

perfab `--no-a --groups fs --cases fs_f2fs` (L only), x86_64 KVM, 2 vCPUs on one L3, same 2 GiB Linux-mkfs'd image,
one fresh boot per variant and rep, 5 reps interleaved off/on, medians. Host load average 1-2 (other lanes' guests
ran). Profiles: `perf kvm --guest --guestkallsyms=<nm of the kernel> -e cycles:HG -c 200000 -C <L cpus>`, addresses
bucketed with `nm -C` (xl3.md method). Lock counts: `[fslock]` windows in dmesg.

## What was wrong with the knob-on rows

| row | cause | fix |
|---|---|---|
| getdents hot 575 ns/entry (legacy 22) | musl reads dirents with a 2 KiB buffer (~80 entries); `F2fsFs::readdir` snapshotted up to 1024 names (one `Vec` each) per call and the sink refused all but ~80 | `DirSink::room()` hint (fscore getdents sink: free bytes / 24), names in one arena, dirent buffer sized once: 575 -> 53 |
| randread_4k_cold 48 us (legacy 9.5) | plain reads used the request-sized Linux readahead (4 pages for a 4 KiB miss) while f2fs always used the mmap-style 16-page-start window, which on random reads turns most later reads into hits | `AddressSpaceOps::ra_fault_sizing()` (f2fs true): 48 -> 2.1 us (faster than legacy) |
| create_unlink 108 us t4 (legacy 60) | 8.3 F2FS_MOUNTS acquisitions per create+unlink (legacy 4.0): lookup miss, create, open (separate holds), close, parent/child iview = getattr + ACL xattr_get (two holds each) | `release` uses the lock-free close queue (`fast_close`, shared with VFS_CLOSE); `InodeOps::getattr_acl` (attr + access ACL in one hold); f2fs `create_open` (create + open in one hold): 108 -> 75 |

## Final numbers (5 reps interleaved, ns/op unless noted; `on` = fscore, `off` = legacy `fscore.fs=-f2fs`)

| row | legacy | fscore | on/off |
|---|---|---|---|
| stat_hot_t1 | 2245 | 1764 | 0.79 |
| stat_hot_t4 | 6547 | 4032 | 0.62 |
| stat_missing_t1 | 2260 | 1662 | 0.74 |
| open_close_t1 / t4 | 3305 / 8239 | 3312 / 8611 | 1.00 / 1.05 |
| randread_4k_cached | 4476 | 865 | 0.19 |
| randread_4k_cold | 9284 | 2088 | 0.22 |
| seqread_cached MB/s | 9164 | 14899 | 1.63 |
| seqread_cold MB/s | 3147 | 3298 | 1.05 |
| mmap_fault_cached / cold | 324 / 1356 | 303 / 1412 | 0.94 / 1.04 |
| exec_small us | 134 | 122 | 0.91 |
| copy_rw / copy_file_range MB/s | 518 / 467 | 519 / 500 | 1.00 / 1.07 |
| write_fsync_4k us | 9664 | 9694 | 1.00 |
| **getdents hot** | 22 | 53 | **2.41 (slower)** |
| **getdents cold** (ns/entry) | 219 | 242 | 1.11 (slower) |
| **create_unlink_t1** | 14304 | 16741 | **1.17 (slower)** |
| **create_unlink_t4** | 60182 | 74701 | **1.24 (slower)** |
| **untar_sim** us/file (+rm) | 14 (10) | 16 (11) | 1.14 (1.10) (slower) |
| stat_cold | 12513 | 13494 | 1.08 (slower, within noise) |

Before this lane (same method): getdents hot 575 vs 22, randread_cold 48138 vs 9500, create_unlink_t4 108458 vs
60192, create_unlink_t1 17609 vs 14526, untar 16 vs 13.

## Still open (why the default did not flip)

* The remaining gap is lock acquisitions per metadata op. create+unlink still takes ~6 F2FS_MOUNTS holds on fscore
  (legacy 4): the lookup miss (the unlink drops the dentry instead of leaving a negative one: a safe negative
  install needs a per-bucket sequence, the global `inval_seq` moves on every create/unlink of any thread), the
  parent's `drop_inode` after each create/unlink (the next `iview` of the parent refetches attr + ACL), and the
  child iview after `seed` (`seed` skips the inode cache on ACL filesystems because `Entry` has no ACL field).
  Options: an ACL-presence bit in `Entry` / `Attr.attributes` (Entry is `repr(C)`, size-asserted; fusekapi lane
  area), refreshing the parent's cached attr from the op's result instead of dropping it, or per-mount state
  reached without F2FS_MOUNTS (the mount registry is one `IoMutex<[Option<Box<MountState>>; MAX_MOUNTS]>`; all
  of `MountState` lives behind it, so a read-mostly registry only helps once the metadata cache itself is
  shared-read, a much bigger change; with one hot mount per benchmark a per-mount lock alone does not change
  the numbers).
* getdents hot: the profile after the fixes is memcpy 16 % (4 KiB inode-block copy per call, names), memset 6 % (sink
  `resize` zero fill), `Sink::push` 7 %, the readdir closure 5.5 %; the legacy handler writes dirents straight
  into the reply buffer under the lock. Replacing the `resize` with `extend_from_slice` x6 measured slower (80 ns);
  skipping the inode-block copy for non-inline directories measured the same (52 ns). A streaming readdir that
  pushes into the sink while the lock is held (needs the sink callback to be restartable, `with_mount` reruns its
  closure on a metadata miss) is the next step.
* write_fsync_4k, copy rows: equal to legacy.

## Validation

Farm (explicit suite list, default flipped on at the tested commit bf0e01f0): f2fsnid f2fscommit f2fsgc f2fscp
f2fscrash f2fsfull f2fsorphan f2fsstress ostree orphanreuse odirect vfs mnt svc podsmoke memfs ksync: x86_64 and
aarch64 both `overall: PASS`, 0 failed. (f2fsatomic and the f2fs checks inside `regress` run only in the merge
queue; `f2fscrashlx*` need the box and are opt-in.)
