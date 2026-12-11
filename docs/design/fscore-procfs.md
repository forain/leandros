# /proc handles and lifetime semantics (lane procfs, 2026-12-11)

FS plan row 17 asked for /proc on `fscore::synth`. /proc is still answered by the VFS path intercepts (about 200
`/proc` branches in `servers/vfs/src/lib.rs`, snapshots parked in ephemeral tmp slots by `proc_snapshot`), not by a
synth mount. This lane fixed the user-visible semantics row 17 names inside that structure and added the tests
that a synth port must keep green. The synth port itself is NOT done (see "Not done").

## Done
* **Stable handles**: `proc_ino(path)` = hash of the canonical path (`/proc/self` -> `/proc/<tgid>`,
  `/proc/thread-self` -> `/proc/<tgid>/task/<tid>`). stat, fstat of the opened snapshot (the tmp slot's ino is
  overwritten at open) and every lookup report one number; `/proc/self` and `/proc/<pid>` are the same inode.
  RamFS pseudo-directories and files (`/proc`, `/proc/version`, `/dev`...) use `path_ino(path, 3)` in both stat and
  fstat (stat used the address of the path string, fstat reported 0).
* **Zombies**: a zombie is listed in `/proc` (sched `process_pids_from` also walks unconsumed EXIT_LOG process
  records), `stat`/`status` show Z, `cmdline`/`environ` read empty, `exe` is ENOENT; reaped = ENOENT everywhere.
* **"(deleted)"**: fd links of unlinked tmpfs/memfs files already had the suffix; `stat("/proc/self/fd/N")` of an
  unlinked mounted-fs file (f2fs/xfs) and of a tmpfs file is now `fstat` of the open inode (kernel
  `proc_own_deleted_fd`, `proc_own_tmp_inode_fd`), so ino/size/nlink 0 match.
* **Tests** (`userland/proctest/proctest.c`, suite key `proc` = proctest + pstest + procdirfdtest, Linux-checked on
  the host): `task_dir`, `zombie`, `deleted_fd[dir]`, `proc_stable_ino`, `proc_seq_short` (5-byte reads, lseek, pread
  reproduce one stream).

## Not done
* The synth port (`procfs.synth=` knob, generators as `show` attributes, `/proc/<pid>` as a `DirProvider` revalidated
  against pid liveness, `task/<tid>` provider, seq-file offsets from the synth handle snapshot). Needs the 200 intercepts
  (caller-relative `self`, pid/mount-namespace views, writable files such as comm/oom_score_adj/uid_map, `/proc/net`,
  `/proc/sys`) moved one family at a time behind the synth mount, and the VFS `/proc` branches deleted as lane 16 did for
  `/sys`. The knob is not added because nothing yet sits behind it.
* Reopen through `/proc/self/fd/N` of an unlinked file on a mounted filesystem (f2fs/xfs): ENOENT (the reopen goes by the
  dead path). proctest `deleted_fd[/root]` SKIPs that step. Needs open-by-handle in the reopen.
* Seq-file offsets: snapshot files are already read at correct offsets from one snapshot per open (`proc_seq_short`);
  `pread` on a synthetic file returns the same snapshot, not a fresh one as the synth `read_user` does.
