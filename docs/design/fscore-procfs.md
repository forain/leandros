# /proc handles and lifetime semantics (lane procfs, 2026-12-11)

> **Record.** Built; the synth port is the default and has done part of the list under "Not done". Current description: [fscore](../servers/fscore.md).

FS plan row 17 asked for /proc on `fscore::synth`. /proc is still answered by the VFS path intercepts (about 200
`/proc` branches in `servers/vfs/src/lib.rs`, snapshots parked in ephemeral tmp slots by `proc_snapshot`), not by a
synth mount. This lane fixed the user-visible semantics row 17 names inside that structure and added the tests
that a synth port must keep green. What such a slot is, and what a write to it sets, is a value the kernel gives it (`tmppool::Snap`), never
its name; the right to is asked of who opened it and of who writes. The synth port has since landed in steps (see "Synth port"; `procfs.synth=1` is the default).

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

## Synth port (lane procsyn1, step 1)
* **Partial mount**: `servers/procfs` registers a `fscore::synth` filesystem at `/proc` (`vfs_server::register_partial_mount`). The
  registry `Mount` has a `claim` predicate (`Registry::set_claim`): a partial mount covers a path only if `claim(path[prefix..])`
  accepts it, so `/proc` itself and every unmoved name keep routing to the "/" mount and the VFS path intercepts. The mount is
  not in `MOUNTS`, so `/proc/mounts` and mountinfo print their old /proc line only. Families are added by extending
  `vfs_server::PROC_SYNTH_NAMES` (one list: claim, intercept bypass, RAMFS bypass) and the synth tree in `servers/procfs`.
* **Moved (step 1)**: `version` (static text), `uptime loadavg meminfo stat cpuinfo interrupts partitions diskstats`. The generator
  text stays in `gen_proc_system_content` (`vfs_server::proc_global_show` calls it; the synth `show` is the seq-file snapshot), but
  the intercepts are bypassed when the mount exists: the `handle_open` `gen_proc_system` arm, the `PROC_SYSTEM_FILES` stat answer
  and the RAMFS `version`/`cpuinfo` entries for open/stat/access (`proc_synth_owned`). `/proc/cmdline` (root-dependent redaction)
  and `mounts` / `self` / `sys/*` / `nvrm_state` stay on the intercepts.
* **Knob**: `procfs.synth=0` (or `off`) on the kernel command line mounted nothing: the old path answered everything. Removed, see the last section.
  st_size of the moved files is 0 as on Linux (sysfs attributes report 4096).
* **Measured** (x86_64 KVM, 1000 iterations of a shell loop, ms synth=1 / synth=0): `read < /proc/meminfo` 67 / 61, `[ -e
  /proc/meminfo ]` 36 / 35, `read < /proc/self/stat` 137 / 138, `[ -e /proc/self/stat ]` 41 / 40 (self/stat is not moved).
* **Next**: (1) make `show` caller-aware (synth `Cx`) so `cmdline`, `mounts`, `self` and the pidns/mntns-relative files can move;
  (2) `/proc/sys/**` as a synth subtree with `store` (sysctls, drop_caches, the nslimit/inotify files); (3) `/proc/net` provider;
  (4) `/proc/<pid>` and `task/<tid>` as `DirProvider`s revalidated against pid liveness (needs partial-mount claim by
  pid-directory predicate and the pidns view), then delete the 200 intercepts and make the mount total.

## Synth port (lane procsyn2, step 2)
* **Caller-aware show**: `fscore::synth` gained `Kind::AttrCx` / `Spec::attr_cx` / `attr_cx_rw` (`ShowCx = Fn(&mut Vec<u8>, &Cx)`); `Cx`
  carries pid, uid/gid, caps and the user namespace, so `show` and `store` see the reader. Positional reads that reach
  `read_user` without a request context get the current task through `Synth::set_caller` (procfs installs `sched::current_pid`).
  Generic: /sys can use it the same way. `Show`/`Spec::attr` are unchanged.
* **Moved**: `cmdline` (redaction by `host_root_of(pid)` + `cmdline.raw=1`) and `mounts` (the reader's mount namespace) via
  `vfs_server::proc_show_cx`; the old intercepts remain only for `procfs.synth=0`. `self` stays on the intercept (symlink getattr/readlink
  carry no `Cx` yet).
* **/proc/sys**: `vfs_server::proc_sys_{claim,files,show,store}` own the static net sysctls (`sched::ns::NETCTL`, value per reader's netns,
  write needs CAP_NET_ADMIN over the netns owner), `user/max_*_namespaces` (per user namespace), `fs/inotify/*`, `vm/drop_caches`,
  `net/ipv6/dhcp6_duid`. The claim is exact-path, so directories, hostname/domainname, `fs/{nr_open,file-max,file-nr,mqueue}`, `kernel/*`,
  `kernel/random/*` and per-interface `net/ipv{4,6}/conf/<if>/*` still answer through the VFS (old arms, now gated by `proc_synth_owned`).
* **Perf**: the synth path built its text in a heap-zeroed 8 KiB buffer plus a path Vec and a window `to_vec()` per read, and took four
  locks per read. Now a stack buffer, shared `Arc` snapshot, one lock on the cached path. x86_64 KVM, 1000x `read < /proc/meminfo`, ms,
  synth=0 / synth=1: before (procsyn1) 61 / 67; after 50-56 / 57 (run-to-run noise about 5 ms; synth is within noise of the old path, not
  clearly below it: the rest is the Serve walk/open/close round trip shared by every synth mount).
* **Next**: `self`/`thread-self` (Cx in getattr/readlink), hostname/domainname + `kernel/*` + `fs/*` sysctls, per-interface conf
  `DirProvider` keyed by caller netns, then `/proc/net`, `/proc/<pid>`.

## Synth port (lane procsyn3, step 3: self-link groundwork, blocked)
* **Done**: `fscore::synth` symlinks can see the reader: `LinkTarget::DynCx` / `Spec::link_cx` (`LinkFnCx = Fn(&mut Vec<u8>, &Cx)`);
  `getattr` size and `readlink` evaluate it with the caller (`Synth::set_caller`, same hook as positional reads). `vfs_server::proc_self_link_text`
  produces the pid-namespace-relative target of `/proc/self` ("<tgid>") and `/proc/thread-self` ("<tgid>/task/<tid>").
* **Tried and reverted**: claiming `/self` and `/thread-self` in the partial mount. `readlink` worked (after bypassing the `proc_stat_kind` EINVAL arm
  in `handle_readlink`, which answers before the mount lookup), but `lstat` is then served by the synth port (fast path) with the synth mount's own
  `st_dev`, and `openat2(/proc fd, "self/cgroup", RESOLVE_NO_XDEV)` (kernel `resolve_scoped`, `ns_lstat` dev compare) fails EXDEV: procdirfdtest
  `hostproc_*_openat2_self_cgroup*` (22 cases) went red. proctest `proc_self_link` and pstest/ns/systree passed.
* **Prerequisite for every further move** (`self`, `/proc/<pid>`, `task/<tid>`, per-pid files): the partial /proc mount must report the same
  `st_dev` as the VFS /proc (Linux: one proc superblock), without becoming the target of `Registry::by_dev`. Then NO_XDEV walks across moved
  and unmoved names agree. Leaf files moved so far (meminfo...) are never walked through, so they did not hit it.
* **Not started**: `/proc/<pid>` and `task/<tid>` `DirProvider`s and the per-pid families (status/stat/statm/cmdline/environ/comm/maps/fd/...). The
  claim predicate must accept `/<pid>/<moved leaf>` only while the pid is live; listing and `proc_ino` stability need the same dev fix first.
  The intercepts for these are path-literal (`/proc/self/...` and `/proc/<pid>/...` suffix matches, ~100 sites), moved one family at a time.

## Synth port (lane procsyn4, step 4: shared st_dev, /proc/self on synth)
* **Done**: `Registry::add_claim` registers a partial (claim) mount that reports the `st_dev` of the non-claim mount at the same prefix (Linux has one
  proc superblock). `Registry::by_dev` skips claim mounts, so `mnt_id_of_dev` and dev lookups still land on the VFS /proc. `Route::partial` marks a
  claim route; `stat_dev_of_path` returns the shared dev for it (before, `lstat /proc/self` fell back to the default dev 1). `register_partial_mount`
  uses `add_claim`. Generic in fscore.
* **Done**: `/proc/self` and `/proc/thread-self` are synth `link_cx` symlinks (`vfs_server::proc_self_link_text`); the claim accepts exactly `/self` and
  `/thread-self`, so `/proc/self/<file>` still goes to the VFS intercepts through the symlink. `handle_readlink` already answers these two names before
  the `proc_stat_kind` EINVAL arm, so the VFS readlink path is unchanged. procdirfdtest (openat2 RESOLVE_NO_XDEV over self) passes on both arches.
* **Perf (x86 KVM, 1000 iterations, procfs.synth=1 vs 0)**: `read x < /proc/self/stat` 131-142 ms vs 132-144 ms; `readlink /proc/self` x300 (fork bound) 920-927 ms vs 955-976 ms.
* **Not done: `/proc/<pid>` as a synth DirProvider.** A `readdir("/proc")` is still the VFS listing (pid dirs, zombies, RamFS entries, moved names are merged
  there), so a pid provider also needs the /proc root directory itself on synth (or a merged-listing hook) and `proc_ino()`-stable inode numbers from the
  provider (synth allocates its own). Moving status/stat/statm/comm then needs the ptrace/dumpable permission checks (`proc_dump_owner`, hidepid) in the
  provider's `Cx`. Next lane: put the /proc root listing on synth first.

## Synth port (lane procsyn5, step 5: /proc root listing and /proc/<pid>/{status,stat,statm,comm} on synth)
* **Generic synth additions**: `DirProvider::ino_of(name)` (provider-chosen inode number, so `d_ino`, `stat` and `fstat` agree with numbers that are
  already visible elsewhere), `DirProvider::entry_from(cursor)` (opaque, key-based enumeration cursor; default = index order), `Synth::add_ino`,
  `Synth::set_magic` (statfs magic; proc reports PROC_SUPER_MAGIC 0x9fa0).
* **Root on synth**: the claim accepts `""`/`"/"`; `servers/procfs` sets a `RootProv` provider on the synth root: pid directories (real-pid cursor, pid-namespace
  relative names, zombies via `sched::process_pids_from`) then the legacy names (RAMFS dirs/files under /proc not owned by synth) as placeholder dirs/files,
  all with `ino == proc_ino(path)`. The VFS open and stat of `/proc` itself skip the RAMFS_DIRS entry (`proc_root_on_synth`).
* **Per-pid family**: `/proc/<vpid>` is a synth dir (`PidProv`) with `status stat statm comm`; the claim accepts `/<digits>/<file>` only for a live pid
  of the reader's namespace. The node belongs to the pid namespace that numbers it (see "One directory per pid namespace"); text comes from
  `gen_proc_self_content`, owner from `proc_dump_owner`, `comm` store keeps the owner/CAP_DAC_OVERRIDE rule (checked at write, the old path checked at open).
  `/proc/self/*`, `task/<tid>/*`, `<pid>/fd|maps|...` still use the VFS intercepts; the old arms stay for `procfs.synth=0`.
* **Open**: step 3 (task/<tid> dirs) not started; `d_ino` of the static `sys` dir differs from `stat` (see TODO); `self`/`thread-self` d_ino is a synth number.
* **Perf (x86 KVM, 1000 iterations, ms, synth=1 / synth=0, two runs each)**: `ls -f /proc` (fork+exec bound) 3346,3403 / 3180,3233 (+5 %);
  `read x < /proc/self/stat` 154,158 / 155,167; `read x < /proc/1/status` 69,72 / 70,73; `read x < /proc/meminfo` 85,81 / 78,84 (noise-level on an
  idle-ish host). The root listing builds one `PidProv` per pid per `getdents` (spec refresh in `intern`) and scans pids one at a time: batching is the next win.
* **Tests**: local x86_64 + aarch64 (proc systree ns, x86 also vfs mnt svc) and farm both arches (proc systree ns vfs mnt svc, 12 suites, 0 bad). podman/ptrace suites not run.

## Synth port (lane procsyn6, step 6: batched root listing, task dirs)
* **Batched listing**: `DirProvider::entries_from(cursor, max, out)` (default loops `entry_from`); `Synth::readdir` fetches 64 entries per round and
  interns them under one lock hold (token/ino_of computed before the lock). `RootProv` overrides it with `vfs_server::proc_root_pids_from`, one
  `process_pids_from` scan per batch instead of one scan per pid.
* **Task dirs**: `PidProv` gained `task` (`TaskProv`, tid-keyed cursor via `proc_task_tid_from`) whose children are `PidProv`s with a thread name;
  claim accepts `/<pid>/task/<tid>/{status,stat,statm,comm}` for a tid of that pid's group. Show/owner/comm-store take `Option<tname>`. The
  `/proc/<pid>` and `/proc/<pid>/task` directories themselves (open/getdents) and `/proc/self/task`, `thread-self/*` still answer through the VFS intercepts.
* **Remaining**: cmdline, environ, maps, fd/fdinfo, exe/cwd/root, mountinfo, cgroup, limits, ns/ and `/proc/self/<file>` through the providers (the VFS path
  intercepts resolve `self` textually before the mount claim; needs a self-rewrite in the claim or dir-level claims). Not started: these need open-time
  permission checks (ptrace-read for environ/maps/fd) that attr_cx show callbacks do not have.
* **Perf (x86 KVM, 1000 iterations, ms, synth=1 / synth=0, two runs)**: `ls -f /proc` 3028,3083,3307 / 3005,2949; `ls /proc/self/fd` 3007,3122,3151 / 3097,3396;
  `cat /proc/self/maps` 2751,2829,3252 / 2820,3331; `read x < /proc/self/status` 37,42,49 / 37,44. Run-to-run noise ~10 %; `ls -f /proc` is still not clearly at
  parity (legacy-name enumeration `proc_root_legacy(idx)` is O(n) per entry and is the next thing to batch).

## Synth port (lane procsyn7, step 7: open-time gates, reads by handle, environ/maps on synth)


* **Gates.** `Spec::gated(Gate)`; `Gate = Fn(Access, &Cx) -> R<u64>`, `Access = Open(flags) | Search | Readlink | Follow`.
  `Synth::open` runs the gate once (outside the lock) and keeps the returned token in the handle; `Kind::AttrTok` shows/stores
  receive it. `Synth` sets `ATTR_GATED` in `Attr.attributes` for gated nodes and implements the new `InodeOps::gate`; `Serve`
  asks it on every walk through a gated directory (also on dcache hits), before following a gated link and in `readlink`.
  `walk_fast` bails on a gated directory. `read_user` (no handle: page fault, exec) of a gated node is EACCES.
* **Reads by handle.** `FsFeatures::HANDLE_READ` (set by `Synth`, so sysfs too): `Serve::read_fid` calls `read_file` with the fid's
  handle and the reader's `Cx` (kernel `ServeFast::read_fid` builds it from the pid only for such filesystems). Chunked reads of
  one descriptor cut one snapshot instead of regenerating the text per 4 KiB.
* **`proc_ptrace_gate(caller, target) -> Result<token, errno>`** (vfs): `ptrace_read_check` (READ_FSCREDS incl. dumpable) and the
  token `tgid << 32 | sched::exec_seq(tgid)`. `exec_seq` is a per-group generation bumped at fork and at execve (before the
  close-on-exec sweep, so "cloexec fd closed" implies the new generation). From the
  change of the ids to the switch of the address space the generation is marked as unsettled, and a gate waits for the end
  (`sched::exec_change_begin`, `exec_seq_settled`). A show whose token no longer matches yields an empty
  file (Linux: the mm captured at open is gone). `proc_environ_allowed` and the kernel's exe/cwd/root `proc_link_allowed` are now
  this helper (the host-capability shortcut and the euid-equality rule are gone). `/proc/<pid>/ns/*` lstat/readlink keep the old
  same-euid rule (`proc_ns_link_allowed`): nstest `setns_userns_owner` reads the ns links of a child that dropped ids from root
  and is therefore non-dumpable; procsyn9 moves ns to the gate with the magic links.
* **Moved to synth** (`PROC_PID_SYNTH_FILES` now: status stat statm comm environ maps smaps smaps_rollup), gated ones in
  `PROC_PID_GATED_FILES`: environ (0400), maps, smaps, smaps_rollup (0444), owner = dump owner. **Security fix:** maps/smaps/
  smaps_rollup had no permission check at all; the synth gate and the legacy arms (`procfs.synth=0`) both check now.
* **`proc_claim`** (vfs) is the single predicate: the registry claim, `proc_synth_owned` and the open bypass
  (`proc_open_on_synth`) all use it, so they cannot disagree. Claimed paths skip the VFS intercept chain in `handle_open` (before
  this lane only the global names did; `/proc/<pid>/status` still opened a /tmp snapshot). `self/<moved file>` is claimed and the
  Serve walk follows the synth `self` link (walk_fast now follows a single-name link). `Serve::canon` is on for /proc, so a
  directory fd opened through `/proc/self` records `/proc/<tgid>` (proctest `self_fork_dirfd`).
  procsyn10a: `thread-self/<moved file>` and write opens of `comm` are on the synth mount too. `Serve::strict_samedir` also
  accepts the exact link text `<digits>/task/<digits>`; `proc_claim` claims `thread-self/<moved file>`. `comm` open is DAC against
  the dump owner; the store follows Linux `comm_write` (renames only the caller's own thread group, EINVAL otherwise, root
  included: host-checked). pstest changed accordingly (child sets PR_SET_DUMPABLE after setresuid; foreign rename is EINVAL).
* **Root listing.** The legacy names are static synth children added once at mount (`proc_root_legacy_all`); the root provider
  only enumerates pids and `lookup` is digits only. Linux order (names, then pids). The O(n^2) scan per listing is gone.
* **caller_cx** (`procfs`) carries the real fsuid/fsgid/groups/caps of the reading task (was `caps = u64::MAX`).
* Tests: fscore host tests (`gate_runs_once_per_open_and_token_reaches_reads`, `gated_dir_checked_on_cached_lookup`), proctest
  `environ_fdpass`, `maps_other_uid`, `environ_after_exec`, `self_fork_dirfd`, `openat2_self_nosymlinks`.

## Synth port (lane procperf, perf gate for the migrated paths)

Rule: a migrated path must be no slower than `procfs.synth=0`. `/bin/proctest bench [iters]` (median of 3, ns/op, one process) is the
gate; shell loops hid the gap. Before this lane, x86 KVM `open+read /proc/self/status` was 6021 ns (legacy 3885), `/proc/<pid>/stat`
5844 (4052); aarch64 TCG 131 us / 138 us (legacy 92 / 88).

* **Where it went** (rdtsc probes in the Serve/Synth/procfs path, x86 KVM cycles per open+read+close): the generator itself
  (`gen_proc_self_content`) 5.8k, shared with legacy. The rest, ~9k before: a general walk (canon forced `walk_inner`, which skipped
  `walk_fast`, with Vec/VecDeque allocations per component) 2.6k; `revalidate` twice per open (a full provider `lookup`: two Arcs, name
  clones, owner lookup, `ino_of` hashing) 2.8k; credentials built for `read` and `close` 0.4k each; per-open BTreeMap node allocation
  for the handle (the dominant cost on TCG); path Vec and `fmt` for `/proc/self` text; double snapshot copies.
* **Fixes (all generic)**: `walk_fast` also builds the canonical path (no general walk for plain paths); a per-mount **walk memo**
  (`Serve::walk_memo_ns`, 20 ms on /proc): same path + caller pid + credentials + flags, valid while no cache changed (`cgen`), the
  namespace epoch and strict-links state are the same; `DirProvider::alive` lets a revalidation of a plain node skip rebuilding its spec
  (names copied to the stack; `ino_of` no longer recomputed for an existing node); `VFS_CLOSE` and (opt-in `Serve::lean_read`, /proc)
  `VFS_READ` do not build credentials; Synth handles live in a slab (generation-tagged numbers, a shared empty snapshot: no allocation per
  open); `Serve::may` returns early when owner, group and other all grant the request and there is no ACL (exact: every credential passes);
  `proc_self_link_text` formats without `fmt`; `sched::proc_exists` is the liveness test of a /proc lookup (no state letter / parent).
* **Result** (ns/op, synth vs legacy `procfs.synth=0`, same build, median of 3):

| row | x86 KVM synth | x86 legacy | aarch64 TCG synth | aarch64 legacy |
|---|---|---|---|---|
| open+read /proc/self/status | 4325 | 3835 | 82.8-86.3 us | 86.7 us |
| open+read /proc/<pid>/stat | 4620 | 4022 | 83.8-85.0 us | 89.9 us |
| getdents /proc/self/fd | 2644 | 2601 | 44.5-47.4 us | 44.8 us |
| getdents /proc/<pid>/task | 3641 | 3567 | (not in the 5000-iter run) | 70.1 us |
| stat /proc/<pid> | 992 | 886 | 17.0-17.3 us | 17.3 us |
| getdents /proc/<pid> | 2693 | 2734 | (not in run) | 53.3 us |
| readlink /proc/self/fd/0 | 838 | 849 | 18.0-19.0 us | 18.7 us |
| stat /proc/self | 980 | 971 | 18.3-19.1 us | 18.6 us |
| open+read /proc/self/cmdline | 2945 | 2967 | 61.4-62.0 us | 63.5 us |

  aarch64 numbers are 5000 iterations on TCG (noise about 5 %). **Open gap on x86 KVM**: status/stat remain 13-15 % above legacy
  (about 2.3k cycles of ~19k): the remaining non-generator cost is spread thin (credentials for the open, 2 pid resolutions
  (`revalidate` + snapshot), snapshot Vec + Arc, the OFile path, add_file). The next step would be an Fs-level token that carries the
  resolved tid from open to read, and a lazy credential for the open of a world-readable memoised path.
* **Pid/task directory claim** stays OFF (lane procdirs, retried): now the runtime knob `procfs.piddirs=1` (`vfs_server::pid_dirs_on_synth`,
  default off, kept so the code is testable: proc/procps/procdirfd suites pass with it on, x86).
  Generic pieces landed in `fscore::synth` and benefit any provider directory:
  * `DirProvider::dir_ents(cursor, max, known, out)`: batched listing; the provider resolves the task once per batch, hands back the
    token and wanted inode number with each entry, and answers `spec: None` for a child already interned with the same token (no
    `Spec`/closure allocation, no per-entry `lookup`, `ino_of` or `token`). `PROC_PID_ENTRIES` names are `Cow::Borrowed` (no allocation).
  * `DirProvider::listing_key()`: a complete listing is cached on the node and replayed with no provider call while the key holds
    (`/proc/<pid>`: static table; `/proc/<pid>/task`: `sched::task_gen()` (bumped at task enqueue/remove and leader promotion) x reader pid ns).
  * `DirProvider::fresh(name, tok, uid, gid)`: revalidation of a child *directory* in one call (`sched::cred::proc_fresh`: one task-table
    lock for liveness, start token and dump owner) instead of rebuilding its spec.
  Profile (x86 KVM, rdtsc, cycles): before, per `getdents /proc/<pid>` 12.5k ns = 25 entries x (family lookup + owner + token +
    `ino_of` path hash + 2 Arcs + name Vec); after the batch 7.5k; readdir body 8.3k cyc (revalidate 2.2k, provider 2.7k x 1.5 calls, intern/push 3.2k);
    with the listing cache a replay is ~1.7k cyc incl. a 0.85k revalidation. Remaining gap is per-call overhead of a claimed path (claim predicate:
    pid parse + 2 locks, walk memo, dispatch, revalidation) x 4 syscalls per bench iteration, about +0.2 us each (stat /proc/<pid> 0.9 -> 1.1 us).
  Result (ns/op, x86 KVM, 20000 iterations, median of 3; aarch64 TCG 5000 iterations, noisy host):

| row | x86 synth default | x86 piddirs=1 | x86 legacy (synth=0) | a64 synth default | a64 piddirs=1 | a64 legacy |
|---|---|---|---|---|---|---|
| getdents /proc/<pid> | 2741 | 4101 | 2739 | 65.2 us | 110 us | 57.0 us |
| getdents /proc/<pid>/task | 3569 | 3905 | 3592 | 86.5 us | 109 us | 80.6 us |
| stat /proc/<pid> | 913 | 1044 | 893 | 21.1 us | 27.3 us | 20.4 us |
| open+read /proc/self/status | 4327 | 4371 | 3806 | 109.6 us | 109.6 us | 94.5 us |
| open+read /proc/<pid>/stat | 4587 | 4607 | 4059 | 114.1 us | 110.8 us | 93.8 us |
| open+read /proc/self/cmdline | 3035 | 3031 | 3043 | - | - | - |
| readlink /proc/self/fd/0 | 847 | 841 | 849 | - | - | - |
| stat /proc/self | 1021 | 1145 | 993 | 42.6 us | 26.4 us | 21.0 us |

  The gate (every row <= `procfs.synth=0`) is not met: piddirs=1 is ~1.5x on `getdents /proc/<pid>`, still 10 % on the task directory, and the
  x86 status/stat gap (+13 %, see above) is untouched. So the claim, the dump owner + start token on pid dirs, the `fd/`/`fdinfo/` families and
  deleting the legacy arms stay undone; `pid_reuse_dirfd` still SKIPs (`reuse clone3`: the test cannot force the pid number back). The next
  step is to cut the per-call cost of a claimed path (cache the claim decision per (pid, TASK_GEN); a combined claim+revalidate lock) rather than
  the listing.
* **Pid/task directory claim, round 2 (lane procdirs2)**: still OFF. Changes (all generic or tied to `task_gen`):
  * `vfs_server::proc_vname_pid` / `proc_task_tid` resolve through a 4-entry lock-free (seqlock) memo keyed by (`sched::task_gen()`,
    caller pid, name): the claim predicate, walk and revalidation each resolved the same name (pid parse + `pidns_of` lock + `from_v`
    lock + `proc_exists` lock) up to 3x per syscall. `TASK_GEN` now also moves when a zombie is reaped (`wait_reported`), an exit
    record is inserted or consumed, so a cached "alive" / "gone" never outlives `waitpid` (proctest `zombie` caught the first cut).
  * Provider listings are cached with a pre-encoded `linux_dirent64` blob (`DirSink::blob`, taken by `Serve::getdents`): a replay is
    one copy instead of 25 `push`es (rep 1.5k -> 0.13k cycles). A `getdents` at the end of a key-matching cached listing returns at
    once, and a key-matching replay of a directory with no static children skips `revalidate` (the key carries `task_gen`, which proves
    the directory is alive and the same object). `/proc/<pid>` now keys its listing on `task_gen` too.
  * Profile (x86 KVM, rdtsc, cycles per bench iteration of `getdents /proc/<pid>`, 2 getdents calls): readdir body 3.4k -> 1.2k; remaining
    per iteration: Serve getdents shell (2 `files` locks + 4 KiB `Vec` alloc) ~0.5k, revalidation at open ~0.6k, open/close of the handle.
  * Result (ns/op, 20000 iterations median of 3; a64: 5000 iterations on TCG, one QEMU at a time, noisy):

| row | x86 piddirs=1 | x86 legacy | a64 piddirs=1 | a64 legacy |
|---|---|---|---|---|
| open+read /proc/self/status | 4215 | 3826 | 83.5 us | 86.7 us |
| open+read /proc/<pid>/stat | 4303 | 4100 | 75.1 us | 92.4 us |
| getdents /proc/self/fd | 2502 | 2626 | 44.3 us | 46.7 us |
| getdents /proc/<pid>/task | 3116 | 3449 | 71.3 us | 76.7 us |
| stat /proc/<pid> | 992 | 926 | 23.2 us | 20.1 us |
| getdents /proc/<pid> | 3199 | 2574 | 69.2 us | 59.8 us |
| readlink /proc/self/fd/0 | 887 | 888 | 19.2 us | 18.2 us |
| stat /proc/self | 1104 | 1033 | 25.0 us | 23.2 us |
| open+read /proc/self/cmdline | 2853 | 2831 | 64.6 us | 66.2 us |

  Gate still not met (`getdents /proc/<pid>` +25 % x86, +16 % a64; `stat /proc/<pid>` +7 % / +15 %; x86 status/stat +10 % / +5 % from the
  non-claim path), so the claim stays behind `procfs.piddirs=1`, the owner/start-token dump, `fd/` + `fdinfo/` and deleting the legacy arms
  are not done. Next step: a per-open fast path for claimed directories (open + close of a Synth dir handle without `files` lock round
  trips and with the revalidation folded into the walk), then the same lazy-credential treatment as f2fshot for the synth open.
* **Pid/task directory claim, round 3 (lane procdirs3)**: still OFF. `Fs::open_dir_fast` (provider directory with no gate: no `Cx`
  built, no handle, `Synth::revalidate_ev` reports "plain current dir" from its single lock), `Synth::release` skips fh 0, the
  `Serve::getdents` buffer grows lazily (was `count`-sized), `cred::proc_fresh` looks the task up once. `proctest bench` gained
  `open+close /proc/<pid>` and `lseek+getdents held /proc/<pid>` rows. x86 KVM, 20000 iterations, min of 5 boots (ns, piddirs=1 / legacy):
  getdents /proc/<pid> 2724 / 2496 (+9 %), open+close 1511 / 1310 (+15 %), held-fd getdents 1034 / 1023 (+1 %), task 2795 / 3244 (-14 %),
  status 3781 / 3792, stat 3911 / 3911, stat /proc/<pid> 998 / 997, cmdline 2711 / 2680, fd 2332 / 2340. a64 TCG (5000 it, min of 3,
  us): getdents pid 56.4 / 52.4 (+8 %), task 59.7 / 69.1 (-14 %), open+close 33.1 / 31.6, stat pid 19.0 / 19.9, status 74.4 / 75.1,
  stat 69.3 / 74.3. Experiment: dropping the revalidation from the open takes open+close to +3 %, so the remaining gap is the
  `RUN_QUEUE` lock in `proc_fresh` (owner uid/gid and start token cannot be proven by `task_gen` alone: setuid/dumpable do not move it).
* **Pid directory credential generation (lane credgen)**: `sched::cred::CRED_GEN` is bumped (after the write, before the syscall returns)
  by every writer of what /proc ownership and visibility derive from: effective ids, dumpable, user namespace id and uid/gid maps:
  `commit_id_change`, `set_dumpable` (PR_SET_DUMPABLE), `exec_commit_ids` (only when an effective id or dumpable actually changes,
  so plain execs do not flush the /proc cache), the exec leader promotion (`de_thread`), `ns::write_map` and the user-namespace swap
  of `unshare` and `setns`. The caller's capabilities and groups are checked live in `mayl` and are not part of the generation (the
  bumps in `capset`/`setgroups` are kept, harmless). Task creation, exit and reap move `task_gen`; a reused pid also fails the start
  token. One consumer: the /proc `Serve` folds `CRED_GEN` into its cache epoch (`Serve::set_ext_epoch`, an `Option<fn() -> u64>` set once
  before `register()`, only when `procfs.piddirs` is on). A lock-free memo of positive `cred::proc_fresh` answers was tried and dropped:
  its seqlocked writer was unsound on aarch64 and it saved only ~50 ns; `proc_fresh` is the plain RUN_QUEUE-locked check. The epoch fold fixed a bug the new `proctest` cases `cred_dirfd_gen` / `cred_dirfd_exec` found in the claim
  itself, independent of the memo: a dynamic directory had a 1 s attribute TTL, so `fstat` of a freshly opened `/proc/<pid>` kept the
  old owner for up to a second after setuid/dumpable/exec (legacy reports the new one at once). The cases walk uid 0 -> setresuid ->
  dumpable 1/0 -> seteuid(0) and a setuid-root exec, checking the fresh `stat`, a fresh open + `fstat` and `openat(dirfd, "status")`
  three times each (memo warm). A directory fd held across the change is not asserted: legacy keeps the owner of its open there.
  Result: the memo alone saves ~50 ns of the open (1531 -> 1480 ns, memo off/on), not the ~150 ns of the profile; x86 min of 5
  (ns, piddirs=1 / 0): open+close 1462 / 1313 (+11 %), getdents /proc/<pid> 2687 / 2459 (+9 %), held getdents 1026 / 958 (+7 %), task
  2766 / 3297 (-16 %), status 3807 / 3756, stat 3921 / 3918, stat /proc/<pid> 991 / 996, cmdline 2750 / 2720, fd 2339 / 2336. Gate still
  not met (the rest of the open is in `Synth::revalidate_ev`: node lock + map lookup + name copy + `proc_vname_pid` memo, and the held
  getdents +7 % has no open in it), `procfs.piddirs` stays default OFF.
* **Pid directory revalidation stamp and direct open (lane procrev)**: profile (x86, TSC cycles per `revalidate_ev` hit): node lock + two
  map lookups + provider clone ~150, `proc_vname_pid` memo ~40, `cred::proc_fresh` (RUN_QUEUE lock) ~200, so ~400 of ~1000 cycles of the
  open were the revalidation; the rest of `Serve::open_x` was walk memo ~470 + finish ~250 + message dispatch.
  Design: (1) `Synth` keeps a `Stamp { ino, v: AtomicU64 }` per provider directory node and a 64-slot direct-mapped table of
  `AtomicPtr<Stamp>`; `Synth::set_memo_key(f)` gives one number `K` that moves whenever anything `DirProvider::fresh` depends on outside the tree
  moves; procfs: `(task_gen + CRED_GEN) << 24 | caller tid`. Both generations only grow, so their sum changes whenever either does, and the key
  is read BEFORE the check, so a change during the check can only make the stamp stale-looking, never current. A hit is: read `K`, Acquire-load
  the table slot, `ino` equal (immutable after publish), Acquire-load `v == K`, no lock, no multi-word state. (2) Publish and reset run under the
  tree lock with Release stores (publish re-verifies tok/uid/gid/gate/dead of the node are what the check saw; `intern` resets only when one of
  those changed, `retire_dyn` and `remove` always). Stamps are leaked (nodes are never freed), so a reader's pointer never dangles. No seqlock, no
  Relaxed data stores. A node with no memo key (piddirs off) or an unmemoizable key (sum >= 2^40, tid >= 2^24) takes the locked path.
  (2b) Writers' ordering: CRED_GEN/`task_gen` are bumped after the write with Release and read with Acquire, so a task that returned from setuid
  or exec sees the new key in its next open, as the Serve epoch already relied on. (3) `Serve::open_direct` on a canonical-path mount (opt-in
  `set_direct_open`, procfs with piddirs on): only a walk-memo hit is answered without the message (never O_CREAT/O_TRUNC/O_TMPFILE, never
  when the path was not remembered); `close_direct` and a new `getdents_direct` (VFS `MountedFile` directory fd) skip the message too; an
  `ESTALE` answer returns `None` so the message path maps it to ENOENT as before. Not `set_direct`: stat and the rest keep going through
  `dispatch`, which maps ESTALE.
  Result, piddirs=1 / 0 (x86 ns min of 7; a64 TCG us min of 5, 5000 it): open+close 1311 / 1324 (-1 %), a64 28.5 / 31.4 (-9 %); getdents
  /proc/<pid> 2252 / 2450 (-8 %), a64 44.8 / 51.3 (-13 %); held getdents 898 / 962 (-7 %), a64 13.6 / 14.2 (-5 %); task 2348 / 3303 (-29 %), a64
  48.0 / 63.8 (-25 %); open+read status 3693 / 3821 (-3 %), a64 73.9 / 76.5 (-3 %); /proc/<pid>/stat 3833 / 3968 (-3 %), a64 69.9 / 72.8 (-4 %);
  stat /proc/<pid> 1006 / 1011, a64 20.7 / 20.7; cmdline 2696 / 2710, a64 59.9 / 60.8; fd listing 2356 / 2351 (+0.2 %, same code both ways),
  a64 42.0 / 41.3 (+1.6 %); readlink 885 / 882, a64 +3.9 % (first run -5.6 %: TCG noise); stat /proc/self 1096 / 1097, a64 22.5 / 21.6 (+4.3 %;
  +1.6, +6.3, +4.3 over three runs: not touched by this change, a general walk through the symlink, left open). x86 meets the gate; a64 TCG
  does not cleanly (only rows this change cannot affect), so `procfs.piddirs` stays default OFF.
* **Route claim without pid resolution (lane pdstat2)**: piddirs=1 cost aarch64 HVF +1.4..2.3 % on `stat /proc/self`, `stat /proc/<pid>`, `readlink /proc/self/fd/0`
  (x86 at parity). A counter in the guest showed 2 `proc_claim` calls per stat of either path, and with piddirs=1 each ran `proc_vname_pid`
  (2 resolutions per stat, 0 with piddirs=0; the pidc seqlock read, `task_gen`, `current_pid`). The `/proc/<pid>`, `<pid>/task` and
  `<pid>/task/<tid>` claims are now syntactic (`proc_name_syntax`: 1-9 digits): the route test does no resolution, the mount answers liveness
  when it builds the node (`proc_pid_name_live` / `proc_task_tid` in its lookup, ENOENT for a dead one as the legacy path). The moved-file claims
  (`<pid>/status`, `task/<tid>/stat`, ...) still resolve: they are the same with piddirs on or off. Tests with piddirs=1: x86_64 proc, procdirfd,
  ns, fsabi and aarch64 proc, procdirfd pass.
  Result, piddirs=1 / 0 (min of 5 boots, 5000 it, ns). a64 HVF: stat /proc/self 841 / 844 (-0.4 %), stat /proc/<pid> 747 / 760 (-1.7 %), readlink 814 / 813
  (+0.1 %), fd listing 1816 / 1801 (+0.8 %), cmdline 2051 / 2045 (+0.3 %), status 4486 / 4493, /proc/<pid>/stat 2689 / 2741 (-1.9 %), task getdents -27 %,
  getdents /proc/<pid> -13 %, open+close -13 %, held getdents -10 %. x86 KVM: stat /proc/self 1141 / 1162 (-1.8 %), stat /proc/<pid> 1062 / 1066,
  readlink 909 / 931 (-2.4 %), fd listing -0.5 %, cmdline 2973 / 2943 (+1.0 %), the rest -3..-29 %. The only rows above 0 (fd listing, cmdline,
  readlink) run the same code both ways: noise. A strict "every row <=" gate is not met, so `procfs.piddirs` stays default OFF; the flip is the
  orchestrator's call (two constants: `PID_DIRS` in servers/vfs, `PIDDIRS` in servers/procfs).
* **`Serve::strict_samedir` review**: it only matters when `host.strict_links()` (a task in a mount namespace; the namespace walker
  re-resolves links textually) and is set on the /proc Serve only. It allows exactly the links whose target text is one plain name
  (no `/`, not `.`/`..`): `/proc/self` -> `<tgid>`, plus exactly `<digits>/task/<digits>` (`thread-self`, procsyn10a); anything absolute still fails closed. The
  synth tree holds only these two links (fd/exe magic links are on the intercepts), so the loosening applies to nothing else.
  RESOLVE_NO_SYMLINKS / NO_MAGICLINKS are decided before the Serve walk (openat2 flags in the VFS), unrelated to strict links:
  `openat2_self_nosymlinks` (ELOOP on `/proc/self`) passes; `/proc/self` is a plain symlink in Linux too, so NO_MAGICLINKS follows it.

* Review fixes (lane procrevfix): `getdents_direct` returns None unless `direct_open` and no owner gate; PIDC seqlock writer fences its data stores after the odd-seq CAS (aarch64 torn read).

* **Default flip (lane pdflip, 2026-12-13): `procfs.piddirs` is now ON by default.** Measured on x86 and aarch64 (min of 5), every row is
  faster than or equal to legacy except three rows within +1.0 % that run identical code in both modes (getdents /proc/self/fd, cmdline),
  accepted as noise. `procfs.piddirs=0` still selects the legacy path. The claim is syntactic, so dead pids are covered by the proctest
  `dead_pid` case: stat/open of `/proc/<reaped pid>`, `/proc/<pid>/status`, `/proc/self/task/<dead tid>` give ENOENT and the pid is absent
  from the `/proc` listing, identical in both modes.

## No large kernel blocks (lane procbuf)
* `maps`, `smaps`, `environ` are `Kind::Seq` (`servers/vfs/src/procmem.rs`): made about one page at a time while they are read.
  `maps`/`smaps` go on at the next address, so entries are in order and never overlap, and a mapping that is there the whole
  time is listed once, also while others come and go. The VMA table is not sorted, so one scan of it gives the order of the next
  512 mappings (2048 from the second piece on when there are more). That list stays with the handle and is searched by address as
  long as `AddressSpace::shape` is equal, a counter that moves whenever a mapping appears, goes, moves or is resized; the figures
  of a mapping are read when its line is made. No lock is held while text is formatted or copied out.
* `mounts`, `mountinfo`: `Kind::Pages`, a snapshot per open file in pieces; nothing is cut at 8 KiB any more.
* The generators still behind the VFS intercepts write into `Text` and are copied piece by piece into the snapshot file. A
  failed allocation is ENOMEM at `open`. `/proc/<pid>/cmdline` is no longer cut at 64 KiB.
* `/proc/<pid>/net/*`: the text is in pieces; the list of sockets is still one block (taken under the socket table lock), ENOMEM
  when it cannot be had.
* Fixed-size buffers up to 32 KiB stay (sysfs attributes, `vtstat`, `cpufreq`): the allocator retries those.
* Test: `oomtest procseq` (suite `procseq`, also in `regress`); timing: `oomtest procbench`.

## All of /proc/sys (card proc-synth-gaps)
* The mount claims `/proc/sys` and everything below it (`proc_sys_claim`), names that do not exist included. Only
  `fs/ovl_selftest` stays with the VFS: its text comes from mounting and writing overlays, which must not run inside a /proc read.
* New on the tree: `kernel/{hostname,domainname}` (the reader's UTS namespace), `fs/{nr_open,file-max,file-nr}`,
  `kernel/random/{boot_id,uuid}` (`SysK::Gen`), every fixed value of the RAMFS table (`SysK::Fixed`) and `net/ipv{4,6}/conf/<link>/*`
  (`ConfProv`, `LinkProv`: the links of the reader's network namespace; `DirProvider::per_caller` keeps the serve layer from remembering a name, or its
  absence, for a second as it does for other provider names). An open file or directory keeps the network (`net/*`) or user
  namespace (`user/*`) of whoever opened it, like Linux, which finds the table once: the open gate returns `sched::ns::token` and
  `proc_sys_show`/`proc_sys_store` take it (ENOENT when that namespace has ended). `eth0` of two namespaces are two nodes
  (`DirProvider::key`), so nothing one namespace does ends an open file of the other. Files without a
  store are 0444 and refuse a write open (EACCES) for root too, as on Linux.
* What changes for programs: the directories list what is in them (`/proc/sys/fs` and `fs/inotify` did not exist as directories,
  `kernel`, `vm`, `user` left out every file that was not in the RAMFS table, `conf` left out the links), they are 0555, and
  `d_ino`, `stat` and `fstat` agree. `stat vm/drop_caches` answers for the node that is opened (it said 0444).
* Checked and already done before: `d_ino` of `/proc/sys` (proctest `proc_root_dirino`), the reopen of an unlinked f2fs/xfs file through
  `/proc/self/fd/N` (`Serve::reopen_fid`, proctest `deleted_fd[/root]`), owner and start token of pid directories (`procfs.piddirs`),
  `limits`, `cgroup`, `mountinfo`, `wchan`, `syscall`.
* `uid_map`, `gid_map`, `setgroups`, `oom_score_adj`, `loginuid` (`PROC_PID_SET_FILES`) and `sessionid`: a write has the rights of whoever
  opened the file, so the open leaves a `ProcSetter` with the handle (`Kind::AttrBy`, `OpenBy`). They answer below `task/<tid>` and
  `thread-self` too. They and `net` are on the tree without an option; there is no intercept left for them. Test: proctest `id_net_files`.
* `<pid>/cmdline` is on the tree with `procfs.cmdline=1` on the kernel command line. Off by default: it was slower there when it was last
  measured. `proctest bench 20000`, row `open+read /proc/self/cmdline`, with and without the option decides the default.
* `fdinfo` is on the tree with `procfs.fdinfo=1` (`FdinfoProv`). Off by default until its speed is measured. With it a file tells position and
  flags at the read, not at the open, and other users get EACCES for going through the folder too, as on Linux. Tests: suite `procopt`,
  proctest `fdinfo_now`.
* `fd` is on the tree with `procfs.fd=1` (`FdProv`): the folder, and lstat and readlink of the links in it. Off by default until its speed is
  measured. The gate of the folder decides alone (`Spec::gate_decides`: a process may always look into its own), and the text of a
  link comes from `vfs_server::proc_link_show` with the rights of the reader at that moment (`Spec::link_try`, which may refuse).
  With and without the option a link has the mode in which the descriptor is open and size 64, and who may not search the folder gets EACCES
  for every name in it. Tests: proctest `fd_links`, `fd_rights`, `fd_list_changes`, `fd_other_mntns`. The last whole listing of `fd` and `fdinfo` (up to 60
  descriptors) stays with the folder (`Kids::nums`). Every read asks for the open descriptors again; with the same numbers, and no node retired
  in between, the entries are copied from there. Host test: fscore `number_listing`.
* `ns` is on the tree with `procfs.ns=1` (`NsProv`), in the same way: folder, lstat, readlink. Any user finds the names (0511), its owner lists
  them, and the text needs the right to look into the process. Tests: proctest `ns_links`, `ns_rights`.
* `exe` is on the tree with `procfs.exe=1`: lstat and readlink. Tests: proctest `exe_link`, `exe_rights`.
* `cwd` is on the tree with `procfs.cwd=1`: lstat and readlink. With and without the option the text for a process in another mount namespace is
  a path of that one, as on Linux. Tests: proctest `cwd_link`, `cwd_rights`, `cwd_other_mntns`.
* `root` is on the tree with `procfs.root=1`, as `cwd`. Tests: proctest `root_link`, `root_rights`, `root_other_mntns`.
* Following such a link stays with the kernel and the VFS, with every option: it leads to an open file or to a mount and an inode (a deleted
  file, a pipe, a file of another mount namespace), which its text does not name, and the tree hands out only texts. The mount claims the
  folders, not the links; `lstat_magic_link` and `readlinkat_once` ask the tree (`proc_link_stat`, `proc_link_read`).
* What keeps that cheap: `/proc/<pid>/<link>` and `/proc/self/<link>` have one way to them, which the kernel has gone already when it knows
  process and link, so `proc_link_plain` answers them without the tree: the same rights functions (`proc_fd_list_allowed`, the text's own
  check), mode, owner and inode number as the tree would give. Every other form (`task/<tid>`, `thread-self`, a detour) is walked. The fast
  walk asks the gate of a local gated directory itself. A listing builds no node for a name that has one, and those of `ns` are kept
  while no task comes or goes; `lookup` keeps a child that is `fresh`. The link of a descriptor is always looked at anew.
* Still on the intercepts: the links `fd`, `ns`, `exe`, `cwd`, `root` and `fdinfo` without
  their options, the LeandrOS diagnostic files (`PROC_DIAG_FILES`). All of them answer for one thread too (`task/<tid>/cwd`, proctest
  `task_links`).
* Tests: proctest `proc_sys_tree`, `proc_sys_conf_netns`, `proc_sys_fd_netns`; fscore `one_name_two_callers_two_nodes`.

## /proc/net (card proc-synth-gaps)
* As on Linux `/proc/net` is a link to `self/net`, and `/proc/<pid>[/task/<tid>]/net` (`NetProv`) has the files of the network
  namespace that task is in. An open file keeps the namespace it was opened in (the open gate returns `sched::ns::token`); when the
  namespace has ended it is empty. The files belong to root of the user namespace that owns the network namespace.
* The names are `vfs_server::PROC_NET_FILES`, the text comes from `net_server::procnet::generate(ns, name, out)`: a new file needs an
  entry in both. It must show `ns` and never ask for the reader's namespace.
* The NICs belong to the initial namespace, so `nic`, `wifi`, `dhcp6` and `loshard` are empty in every other one.
* An open file goes on when its process has ended (`DirProvider::outlived`), as on Linux and unlike the other files of a process directory.
* Tests: proctest `proc_net_netns`; fscore `an_open_file_outlives_its_directory`.

## One directory per pid namespace (card proc-pid-nodes-per-pidns)
* `/proc/5` of two pid namespaces are two processes, so they are two nodes: the initial namespace keeps the digits as the name, any
  other one puts its token (`sched::ns::token`) before them (`DirProvider::key`, `vfs_server::proc_caller_vname`). Before, one node
  served both and was resolved for whoever asked: a lookup in a container retired the node the host had open.
* Everything that has such a name (liveness, owner, start token, text, the sweep) resolves it in its own namespace, never in the
  caller's. `task/` lists the numbers of that namespace too. A namespace that has ended has no processes: its nodes are retired.
* Dentries of the root: `Serve::set_own_names` keeps a caller outside the initial pid namespace from reading or filling the names
  that expire. Callers of the initial one use the cache as before; everything below a process directory is cached for everybody.
* The inode number hashes the token as well (`proc_pid_ino`, `proc_ino`), so `stat`, `fstat` and `d_ino` agree inside a namespace.
* Tests: fscore `a_root_name_of_ones_own_is_not_cached_for_others`, nstest `proc_dirs_per_pidns`.

## The old path is gone (card procfs-synth0-tests-fail)
* `procfs.synth=0` and `procfs.piddirs=0` are removed with the code only they reached. The old path had not been run since the default
  changed and failed proctest and pstest: it knew neither the newer files nor the open-time checks. Options that are still given are ignored.
* Deleted: the arms of `handle_open` for `/proc/sys/**`, `<pid>`, `environ`, `maps`, `smaps*`, `mounts`, `mountinfo`, `cgroup`, `wchan`,
  `syscall` and for writing `comm`, their snapshot makers, the per-process part of the `/proc` listing, and the six tests for their
  snapshots that every `write(2)` to a tmpfs file went through.
* The rows "legacy" of the tables above can no longer be measured: compare two commits (`proctest bench`).

## Route test and misses (card proc-synth-open-close-perf)
* The claims of files below a process are syntactic like those of its directories: with the old path gone nobody else could answer for a
  dead one. An open or stat of `/proc/<pid>/status` runs the route test at least twice, and each resolved the pid name (two for a
  `task/<tid>` file: process and thread).
* A miss in a pid directory is not remembered (`DirProvider::per_caller`). It was, for one second and for every caller: a pid looked up in one
  pid namespace, or before a process got it, was ENOENT for the process that had it. Test: proctest `pid_miss_then_live`.
* `cred::proc_fresh` and its task-table lock are not on the way of a repeated open any more since the stamps of lane procrev.
* To measure (nothing measured yet): `/bin/proctest bench 20000`, min of 5 boots, this branch against its base; rows `open+read
  /proc/<pid>/{status,stat}`, `open+close /proc/<pid>`, `stat /proc/<pid>`; x86 KVM, aarch64 on a quiet machine (HVF or Pi KVM, not TCG). Expected: the file
  rows down by the resolutions, none above +2 %.
