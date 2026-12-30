# fscore design: /proc on the synthetic tree

`/proc` is a [`synth`](fscore-synth.md) tree ([`servers/procfs`](../../servers/procfs), texts and rights from `servers/vfs`). It moved there one family of files at a time from about 200 path intercepts in the VFS; the old path and the options that brought it back are deleted. The magic links (`fd`, `ns`, `exe`, `cwd`, `root`), `fdinfo` and `<pid>/cmdline` are on the tree behind options that are off by default; without them, and for the diagnostic files, the VFS still answers. The overview is [fscore](../servers/fscore.md); what `/proc` contains is in [VFS](../servers/vfs.md).

Related records: [`Serve`](fscore-serve.md), [page cache](fscore-filemap.md), [mount API](fscore-mount.md), [memfs](fscore-memfs.md).

## What is where

| On the tree | |
|---|---|
| root listing | pid directories of the reader's pid namespace, zombies included, then the other names |
| global files | `version`, `uptime`, `loadavg`, `meminfo`, `stat`, `cpuinfo`, `interrupts`, `partitions`, `diskstats`, `cmdline`, `mounts`, `sysvipc/*`, `bus/input/devices` |
| links | `self`, `thread-self`, `net` (to `self/net`) |
| `/proc/sys` | all of it, except `fs/ovl_selftest` |
| `<pid>`, `<pid>/task`, `<pid>/task/<tid>` | the directories and `status`, `stat`, `statm`, `comm`, `environ`, `maps`, `smaps`, `smaps_rollup`, `limits`, `cgroup`, `mountinfo`, `mounts`, `wchan`, `syscall`, `uid_map`, `gid_map`, `setgroups`, `oom_score_adj`, `loginuid`, `sessionid`, `net/*` |

| Kernel command line | Default | Puts on the tree |
|---|---|---|
| `procfs.cmdline=1` | off | `<pid>/cmdline` |
| `procfs.fdinfo=1` | off | `fdinfo/`: a file tells position and flags at the read, not at the open |
| `procfs.fd=1` | off | `fd/`: the directory, and `lstat` and `readlink` of its links |
| `procfs.ns=1`, `procfs.exe=1`, `procfs.cwd=1`, `procfs.root=1` | off | the same for `ns/`, `exe`, `cwd`, `root` |

Each option is off until its speed has been measured against the intercept (`proctest bench 20000`); suite `procopt` boots with all of them on and must pass before a default changes. Still answered by the VFS with every option: the diagnostic files of LeandrOS (`PROC_DIAG_FILES`: `sysstat`, `kmemstat`, `kobjcount` and others) and the following of a magic link.

## Why

The intercepts were path literals spread over open, stat, getdents and readlink. Their content was parked in temporary tmpfs slots, `stat` and `fstat` disagreed on inode numbers, and `maps` and `smaps` had no permission check at all. A tree gives one node per name, one inode number for all calls, and rights that are decided at open.

## How the move was made

- **A claim mount.** `servers/procfs` registers its tree at `/proc` as a partial mount (`Registry::add_claim`): it covers a path only if the predicate `vfs_server::proc_claim` accepts the rest of the path; every other name keeps going to the VFS. One predicate serves the registry, the bypass of the intercepts and the open path, so they cannot disagree. A family moved by extending the predicate and the tree, and its intercept was deleted.
- **One `st_dev`.** A claim mount reports the `st_dev` of the mount it shares the prefix with, and `Registry::by_dev` skips it. Linux has one proc superblock; with two device numbers, `openat2(RESOLVE_NO_XDEV)` across a moved and an unmoved name failed with `EXDEV`. This had to come before any directory could move.
- **The old inode numbers.** `proc_ino(path)` is a hash of the canonical path (`/proc/self` is `/proc/<tgid>`), so `/proc/self` and `/proc/<pid>` are one inode. The tree asks its providers for these numbers (`DirProvider::ino_of`), so `stat`, `fstat` and `d_ino` agree across moved and unmoved names. statfs reports `PROC_SUPER_MAGIC`.
- **Claims are syntactic.** A claim for `/proc/<digits>/...` does not resolve the pid: the route test runs at least twice per call, and the mount answers liveness when it builds the node (`ENOENT` for a dead pid). A miss in a pid directory is not remembered: it used to be, for a second and for every caller, so a pid looked up before a process got it was `ENOENT` for that process.

## Rights

- **Open-time gates.** `environ`, `maps`, `smaps` and `smaps_rollup` run `proc_ptrace_gate` at open: the ptrace read check of Linux (credentials and dumpable). The gate returns a token, the thread group and its `sched::exec_seq`, a generation that is bumped at fork and at `execve` before the close-on-exec sweep. A read whose token no longer matches yields an empty file, as on Linux where the address space captured at open is gone. From the change of ids to the switch of the address space the generation is marked unsettled and a gate waits.
- **A write has the rights of whoever opened the file.** `uid_map`, `gid_map`, `setgroups`, `oom_score_adj` and `loginuid` keep the opener with the handle (`Kind::AttrBy`), so passing the descriptor to a privileged process does not lend its rights.
- **`comm`**: the open is checked against the owner of the process; the store renames only the caller's own thread group, `EINVAL` otherwise, root included, as Linux's `comm_write`.
- **Owner changes show at once.** The owner of a pid directory follows effective ids and dumpable. `sched::cred::CRED_GEN` is bumped by every writer of those (set*id, `PR_SET_DUMPABLE`, exec when an id or dumpable changes, uid/gid maps, a change of user namespace) and is folded into the cache epoch of the mount (`Serve::set_ext_epoch`). Without it a fresh `fstat` kept the old owner for up to a second.
- **`/proc/sys`.** An open file or directory keeps the network (`net/*`) or user (`user/*`) namespace of whoever opened it, as Linux, which finds the table once at open; `ENOENT` when that namespace has ended. Files without a store are 0444 and refuse a write open for root too. A `net/*` write needs `CAP_NET_ADMIN` over the owner of the namespace.
- **Strict links.** For a task in a mount namespace, `Serve::strict_samedir` (set on `/proc` only) allows exactly the links whose target is one plain name (`self`) or `<digits>/task/<digits>` (`thread-self`). Anything absolute still fails closed, and the tree holds no other link.

## Namespaces

- **One directory per pid namespace.** `/proc/5` of two pid namespaces are two processes, so they are two nodes: the initial namespace keeps the digits as the key, any other puts its token before them (`DirProvider::key`). With one shared node, a lookup in a container retired the node the host had open. Liveness, owner, text and the inode number are resolved in the node's own namespace, never in the caller's. A caller outside the initial pid namespace neither reads nor fills the root's expiring names in the cache (`Serve::set_own_names`).
- **Links per network namespace.** `net/ipv{4,6}/conf/<link>` lists the links of the reader's namespace; `eth0` of two namespaces are two nodes, so nothing one namespace does ends an open file of the other.
- **`/proc/net`** is a link to `self/net`, and `<pid>/net` has the files of the network namespace that task is in (`PROC_NET_FILES`; text from `net_server::procnet::generate`, which must show the namespace it is given and never the reader's). An open file keeps its namespace and goes on when its process has ended (`DirProvider::outlived`). The NICs belong to the initial namespace, so `nic`, `wifi`, `dhcp6` and `loshard` are empty elsewhere.

## Magic links

The tree hands out texts only. Following `fd/N`, `exe`, `cwd` or `root` leads to an open file or to a mount and an inode (a deleted file, a pipe, a file of another mount namespace), which the text does not name, so following stays with the kernel and the VFS with every option. With an option on, the tree owns the directory and `lstat` and `readlink`: the gate of the directory decides alone (a process may always look into its own), and the text comes with the rights of the reader at that moment (`Spec::link_try`).

`/proc/<pid>/<link>` and `/proc/self/<link>` have one way to them, which the kernel has gone already when it knows process and link, so `proc_link_plain` answers those without the tree, with the same rights functions, mode, owner and inode number. Every other form (`task/<tid>`, `thread-self`, a detour) is walked.

## Lifetime

- **Zombies.** A zombie is listed; `stat` and `status` show `Z`, `cmdline` and `environ` read empty, `exe` is `ENOENT`. Once reaped it is `ENOENT` everywhere and absent from the listing.
- **Unlinked files.** `stat("/proc/self/fd/N")` of an unlinked file is `fstat` of the open inode, and opening it reopens that inode by handle (`Serve::reopen_fid`), never by the dead name.
- **No large kernel blocks.** `maps`, `smaps` and `environ` are made about a page at a time while they are read (`Kind::Seq`, `servers/vfs/src/procmem.rs`). `maps` goes on at the next address, so entries are in order and never overlap, and a mapping that is there the whole time is listed once while others come and go. No lock is held while text is formatted or copied out. `mounts` and `mountinfo` are a snapshot per open file in pieces (`Kind::Pages`). Nothing is cut at a fixed size.

## Speed

The rule for every move was that a migrated path must be no slower than the intercept it replaces, measured with `/bin/proctest bench [iterations]` (nanoseconds per call in one process; shell loops hid the differences). The pid directories met it only after the changes below, all of them generic in `Serve` and `synth`. The old path can no longer be measured; compare two commits.

- **Walk memo.** The walk of a path is remembered for 20 ms for the same caller, credentials and flags while no cache changed, so `open` of `/proc/<pid>/status` does not build the same nodes again.
- **No credentials where none are checked.** `close` and (on `/proc`) `read` do not build them; a node that owner, group and other may all access needs none for the check either.
- **Listings.** A provider returns a batch per call and facts per process once per batch. A complete listing is kept with the node, already encoded as directory entries, and replayed while its key holds; the key of a pid directory is `sched::task_gen()`, which moves when a task appears, exits or is reaped. The last listing of `fd` and `fdinfo` (up to 60 descriptors) stays with the directory.
- **Revalidation without a lock.** A pid directory is current while `task_gen + CRED_GEN` has not moved (see [stamps](fscore-synth.md#providers)). Both only grow, so their sum changes when either does. A memo with a seqlock was tried first and dropped: its writer was unsound on aarch64.
- **Direct open.** A walk-memo hit on `/proc` is opened, listed and closed without a message (`Serve::open_direct`, `getdents_direct`), never for `O_CREAT`, `O_TRUNC` or `O_TMPFILE`.
- **Handles** of the tree live in a slab; an open allocates nothing.

## Tests

- Suite `proc`: `proctest`, `pstest`, `procdirfdtest`. Cases by topic: lifetime `task_dir`, `zombie`, `deleted_fd`, `dead_pid`, `pid_miss_then_live`; numbers `proc_stable_ino`, `proc_root_dirino`; reads `proc_seq_short`; rights `environ_fdpass`, `maps_other_uid`, `environ_after_exec`, `cred_dirfd_gen`, `cred_dirfd_exec`, `id_net_files`; links `self_fork_dirfd`, `openat2_self_nosymlinks`, `fd_links`, `fd_rights`, `fd_list_changes`, `fd_other_mntns`, `ns_links`, `ns_rights`, `exe_link`, `cwd_other_mntns`, `root_link`, `task_links`; `/proc/sys` and `/proc/net`: `proc_sys_tree`, `proc_sys_conf_netns`, `proc_sys_fd_netns`, `proc_net_netns`.
- `nstest`: `proc_dirs_per_pidns`.
- Suite `procopt`: the same programs with every option above on.
- Suite `procseq` (`oomtest procseq`, also in `regress`): the same text for any read size, long tables whole, `ENOMEM` and no panic under allocation failure.
- Host tests in `servers/fscore/tests`: `synth.rs`, `serve_walk.rs`, `number_listing.rs`, `getdents.rs`.
