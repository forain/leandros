# Namespaces, capabilities and sandboxing

LeandrOS implements the Linux namespace and sandboxing surface that Firefox's content sandbox and rootless `podman` need: user, PID, mount, network, UTS, IPC and cgroup namespaces, per-thread capabilities, seccomp-BPF, `setns(2)` and nsfs file descriptors, and a cgroup v2 filesystem. All of it lives in `sched` (identity, tables, checks) with the path-dependent parts in `servers/vfs` and `servers/net`. This page describes the model; container-level behaviour is in [userland/containers.md](../userland/containers.md).

## Overview

| Piece | Summary |
|---|---|
| Namespace table | [`sched/src/ns.rs`](../../sched/src/ns.rs): one lock-free table of `NS_MAX` = 8192 slots shared by every namespace kind; id 0 of each kind is the initial namespace and is never counted. A slot has a refcount, parent, level, owner uid/gid and a per-slot kind. |
| `NsRef` | A counted reference. `Task` holds one per namespace kind; fork and thread clone take their own, task reap drops it, and the parent chain is released when a slot frees. |
| Capabilities | [`sched/src/caps.rs`](../../sched/src/caps.rs): per-thread `[effective, permitted, inheritable, bounding]`, plus ambient, securebits and subreaper (`prctl`). |
| User namespaces | `CLONE_NEWUSER` / `unshare`, composed uid/gid maps, quota. |
| PID namespaces | [`sched/src/pidns.rs`](../../sched/src/pidns.rs). |
| Mount namespaces | [`servers/vfs/src/mnt.rs`](../../servers/vfs/src/mnt.rs): a per-namespace mount tree. |
| Network namespaces | per-netns interface table and stacks in `servers/net`; see [networking.md](../servers/networking.md#network-namespaces). |
| seccomp | [`sched/src/seccomp.rs`](../../sched/src/seccomp.rs) storage, [`lib/seccomp-bpf`](../../lib/seccomp-bpf) checker and interpreter. |
| cgroups | [`sched/src/cgroup.rs`](../../sched/src/cgroup.rs) core, [`servers/vfs/src/cgroupfs.rs`](../../servers/vfs/src/cgroupfs.rs) filesystem, [`sched/src/bpfcg.rs`](../../sched/src/bpfcg.rs) device programs. |

### Per-kind limits

The 8192-slot table (`NS_MAX`, static, ~4.5 MiB BSS, every per-id array indexed directly by the u16 id so lookups stay O(1) and lock-free) is divided into per-kind budgets so one kind cannot starve another (a container runtime churning uts/ipc namespaces used to be able to fill the table and make netns/mntns creation fail). Each kind has a limit exposed and writable at `/proc/sys/user/max_<kind>_namespaces`; creating a namespace of a kind that already holds its limit is `ENOSPC`.

| Kind | File | Default |
|------|------|---------|
| user | `max_user_namespaces` | 2048 |
| mnt | `max_mnt_namespaces` | 1024 |
| net | `max_net_namespaces` | 2048 |
| pid | `max_pid_namespaces` | 512 |
| cgroup | `max_cgroup_namespaces` | 512 |
| ipc | `max_ipc_namespaces` | 1024 |
| uts | `max_uts_namespaces` | 1000 |
| time | `max_time_namespaces` | 8 (reserved: time namespaces are not supported) |

The invariant is that the sum of all limits never exceeds `NS_MAX - 1` = 8191 (defaults sum to 8176; Linux's default is threads-max/2, here bounded by memory), so each kind owns a reservation in the shared table; a write that would break it is `EINVAL` (lower another kind first). Writes need `CAP_SYS_ADMIN` in the initial user namespace; lowering a limit below current use is allowed and only blocks new creations. Counters are atomic reservations released when the slot is freed (mount namespaces when reaped). The limit is a global per-kind budget rather than Linux's per-user ucount value; the per-uid caps below still apply in addition. Test: `nstest` `nslimit_*`.

A fixed table is the same design choice as everywhere else in the servers: a namespace id is a small integer that can be stored in a task, a socket or a mount without allocation, and a leak shows up as a full table (`ENOSPC`) in a test instead of as unbounded memory.

## Capabilities and "host root"

Credentials in the kernel are host (kernel) ids; namespaces only change how ids are *shown* (see [id maps](#id-maps)). Two questions are therefore kept apart:

- `ns_capable(cap)` asks "does this thread hold `cap` in its own user namespace". The new-mount, chroot, `CLONE_NEW*` and `setns` gates use it, evaluated against the namespace that **owns** the object (the mount namespace's owner, the netns's owner), as Linux's `cap_capable` walk does.
- `host_capable(cap)` asks "is this euid 0 in the *initial* user namespace". Host-wide effects (loading kernel modules, `bpf(2)` program load and attach, `settimeofday`, device nodes) use it, so root inside a container cannot reach them. `crun` sees the resulting `EPERM` on `bpf` and treats the container as rootless.

Host-wide syscalls are gated on the specific capability, not on blanket "host root" (lanes capclock/capaudit, 2026-11-15): `host_capable(CAP_SYS_TIME)` for `clock_settime`/`settimeofday`, `CAP_SYS_BOOT` for `reboot`/`kexec`, `CAP_SYS_MODULE` for the module syscalls, `CAP_SYS_RAWIO` for `iopl`/`ioperm`, and `CAP_WAKE_ALARM` for the `CLOCK_*_ALARM` timers. The remaining `host_root()` tests in the kernel and servers were converted the same way, so dropping one capability from a host-root process now removes exactly that power (`captest`).

Capability transitions follow Linux: `capget`/`capset` subset rules, `PR_CAPBSET_READ/DROP`, `cap_emulate_setxuid` on the setuid family, `execve` recomputing sets (set-id bits and file capabilities are ignored when the task's user namespace is not the initial one; the set-id bits also while a process outside the thread group shares the caller's cwd, root and umask through `CLONE_FS`, unless the caller has `CAP_SETUID`). `/proc/<pid>/status` prints `CapInh/CapPrm/CapEff/CapBnd/CapAmb`, `NoNewPrivs` and `Seccomp`/`Seccomp_filters`.

## User namespaces

- `clone(CLONE_NEWUSER)` and `unshare(CLONE_NEWUSER)`. `NEWUSER` with `CLONE_THREAD`, `CLONE_FS` or `CLONE_VM` is `EINVAL`; `unshare` needs a single-threaded caller and stops sharing cwd, root and umask; joining a user namespace with `setns` (nsfd or pidfd) is `EINVAL` while a `CLONE_FS` sharer is alive; nesting deeper than 32 is `EUSERS`; a full table or the kind's limit is `ENOSPC`. The child starts with a full capability set *inside* the new namespace only.
- **Quota.** A new namespace is charged against the creator's kuid **and the owner kuid of every ancestor user namespace** (Linux `inc_ucount`), each checked against 32 per user and 64 in total. Counts are derived by scanning live slots, so release paths need no decrement and cannot drift. Without the hierarchy, a user could exhaust the table by nesting.
- **`CLONE_NEWUSER` for sandboxes.** An unprivileged process may create a user namespace and then, inside it, further namespaces: `CLONE_NEWNS`, `CLONE_NEWNET`, `CLONE_NEWIPC` and the rest are allowed without `CAP_SYS_ADMIN` when combined with `CLONE_NEWUSER` (the check is made in the new namespace).

### Id maps

`/proc/<pid>/uid_map` and `gid_map` hold composed maps (up to `MAP_EXT` extents per namespace). The write rules mirror Linux's `map_write`: one write, a parent-side mapping that must exist in the parent's view, and `CAP_SETUID`/`CAP_SETGID` in the parent for anything more than your own single id (which is how `newuidmap`/`newgidmap` get to write `/etc/subuid` ranges; the stock `leandro:100000:65536` is created for the login user). An extent that translates to kuid 0 follows Linux's `verify_root_map` (uid_map only; gid_map has no such rule): a writer in the parent namespace needs `CAP_SETFCAP` over it, and the namespace's own process may write it only if its creator held `CAP_SETFCAP` in the parent when the namespace was created (the per-namespace `PARENT_SETFCAP` flag, Linux `parent_could_setfcap`, fed by `clone` and `unshare`). It used to be refused outright, which kept `bwrap --unshare-all --uid 0` (it needs `0 0 1`) from running as root. A namespace root mapped onto kuid 0 is still not host root: the host-wide gates test a capability held in the initial namespace, never euid 0 in some namespace (lanes idroot0 and idroot0b: NVIDIA `os_is_administrator`, the DRM debug ioctls, mounted-socket connect DAC and the overlay self-test were converted); `idmaptest ns_euid0_not_host_map0` runs the probes (raw socket, `alarm`, `reboot`, `set_mm`, module load, killing a kuid-1000 host task, host `/proc` knobs) as root in a `0 0 1` namespace and against a host-root control.

**Non-identity maps are the default.** A container with `0 1000 1; 1 100000 65536` really runs its root as host uid 1000 and its file owners show as translated. The kernel cmdline knob **`idmap=off`** restores the old identity-only behaviour (write rule 9 then refuses `upper != lower`); it is an opt-out kept for one release. Translation happens at the user-memory boundary, never inside kernel state:

- `stat` owners and `getuid`-family results are translated on copy to user memory; `set*id`, `chown`, `setgroups` translate on the way in and fail `EINVAL`/`EPERM` for unmapped ids.
- Unmapped ids read back as 65534 (`overflowuid`) and creating a file whose owner would be unmapped is `EOVERFLOW`.
- File permission checks use capability *over the inode* (`CAP_DAC_OVERRIDE`, `CAP_FOWNER`, `CAP_CHOWN` held in a namespace in which the inode's owner is mapped), including f2fs; POSIX ACL named entries are translated through the caller's namespace; `trusted.*` and `security.*` xattrs are host-only.
- `SCM_CREDENTIALS` and `SO_PASSCRED` on AF_UNIX are implemented (they did not exist before) and translated at `recvmsg` into the receiver's pid namespace (an invisible sender reads pid 0) and user namespace (unmapped reads 65534). `SO_PEERCRED` is translated the same way. Senders may only claim their own ids unless they hold `CAP_SYS_ADMIN`/`CAP_SETUID`/`CAP_SETGID` in their user namespace (`scm_check_creds`).
- `signal`, `kill`, `ptrace`-class checks, `prlimit`, `setpriority`, SysV IPC and `waitid` compare credentials in the *target's* user namespace; `devpts` honours `uid=`/`gid=` mount options translated through the mounter's namespace (`EINVAL` if unmapped).

### ptrace and `/proc` access gate

One function, `may_access` (in [`sched/src/cred.rs`](../../sched/src/cred.rs)), answers Linux's `__ptrace_may_access` for every way into another process: `/proc/<pid>/{environ,maps,smaps,smaps_rollup,syscall,wchan,fd,fdinfo,cwd,root,exe,ns/*}`, `pidfd_getfd`, `setns` with a pidfd and `get_robust_list`. The caller's ids must be the target's real, effective and saved ones, unless it has `CAP_SYS_PTRACE` in the target's user namespace; **the target must be dumpable**, unless the caller has `CAP_SYS_PTRACE` over the target's `mm->user_ns`; and the target must be in the caller's user namespace with no capability that the caller lacks, unless the caller has `CAP_SYS_PTRACE` in the target's. So a process inside a user namespace can't look at its user's processes outside, although the ids are the same. Files of `/proc` compare the filesystem ids and effective capabilities (`PtraceMode::ReadFs`), system calls the real ids and permitted capabilities (`ReadReal`, `AttachReal`). New files and calls that show another process must ask it too. Tasks therefore track `mm_userns`; a process that dropped privileges with `setuid(65534)` is non-dumpable and its `mm_userns` stays the initial namespace, so a same-uid sibling cannot open its namespace files (rootless `pasta` depends on exactly this Linux behaviour). Do not "fix" such a denial by setting `PR_SET_DUMPABLE`.

## PID namespaces

`CLONE_NEWPID` makes the child pid 1 of a new namespace. Pids are translated through `pidns::from_cur`/`to_cur` at every syscall and `/proc` boundary: an invisible pid is `ESRCH`/`ENOENT`, `/proc/<n>/exe|cwd|root` magic links of a pid outside the namespace are not followable, and `NSpid:` is reported.

- **Init signal semantics (Linux `sig_task_ignored`).** A pid namespace's init with `SIG_DFL` for a signal drops it, except `SIGKILL`/`SIGSTOP` sent from an *ancestor* namespace. A signal that was **blocked** when sent is not ignored at send time (a blocked signal is never ignored): it is queued, and the delivery loop applies the same filter at dequeue time, so unblocking cannot let a queued `SIGTERM` kill init. This is what keeps `pasta` and `crun` helper "init"s alive while they wait in `sigwaitinfo`.
- **Teardown (`zap`).** When init dies, every task in the namespace is killed, found by `(tid, tgid)` so leaderless thread groups are included; the `SIGKILL` is re-sent on every loop pass (fork races), and `clone` re-checks `pid_dead` under the run-queue lock immediately before enqueueing. If the 5 s bounded wait times out, `[pidns] zap timeout: ns <id> init <tgid> still has <n> live task(s), first: <pids>` is printed (at most once per 10 s) through a `register_log_hook` callback, because `sched` has no logging of its own.
- Orphans reparent to the nearest live reaper (`reaper_for` skips dead namespaces and zombie inits); `PR_SET_CHILD_SUBREAPER` is honoured.

## Mount namespaces

Namespace 0 keeps the original alias table (`alias.rs` is now a shim over `mnt::ns0`) and every path in it resolves exactly as before. The first `CLONE_NEWNS` creates a real tree.

- **Data model.** `MntNs` is a tree of `Mnt` entries keyed by `NsId`: overmount stacks (the top of stack wins), file binds, propagation state (private/shared/slave/unbindable and peer groups), and `MNT_LOCKED` flags for mounts inherited into a less-privileged user namespace. Superblocks are a separate registry; a namespace copy shares them by reference, so a tmpfs created in one namespace is hidden from `/proc` listings of others and lives under the hidden prefix `/.leandros-sb` (never reachable by name; `resolve_ns` answers `ENOENT`).
- **Resolution.** `KPath` carries the mount id and namespace prefix length; the single path resolver (see [syscalls.md](syscalls.md#one-path-resolver)) dispatches to the namespace-aware walk **only** when `current_mntns() != 0`, so ordinary processes pay nothing. Symlinks are resolved in namespace space, so `exec` through links in a pivoted root works; `#!` and `PT_INTERP` resolve in the namespace too.
- **Syscalls.** `mount` handles bind/rbind (files and directories), tmpfs, proc/sysfs/devpts/mqueue/cgroup2 and mounts onto `/proc/self/fd/N`; `MS_REMOUNT`, `MS_MOVE`, propagation flags (`MS_SHARED/PRIVATE/SLAVE/UNBINDABLE`, `MS_REC`); `umount2` (plain, `MNT_FORCE` (ends the calls that wait for a FUSE daemon or a server; a mount in use stays `EBUSY`), `MNT_DETACH`, `UMOUNT_NOFOLLOW`; busy submounts are `EBUSY`, and so is a mount while a file opened through it is open or mapped, whichever other mounts the file system has: a mapping's registry entry names the mount, `MapVia`); `pivot_root` (below); and the new mount API calls **`open_tree`** (including `OPEN_TREE_CLONE`), **`move_mount`** and **`mount_setattr`**. A detached tree is an anonymous mount namespace held by an nsfs-kind fd. `fsopen/fsconfig/fsmount/fspick` configure and create a mount the same way ([fscore-mount.md](../design/fscore-mount.md)).
- **Privilege.** Every mount operation needs `CAP_SYS_ADMIN` over the **owner user namespace of the mount namespace** (`may_mount`). `mqueue` and `cgroup2` also need it over the owner of the caller's IPC or cgroup namespace, whose contents they show. Clones keep `MNT_LOCKED` children; a non-recursive clone that would drop locked children, and any attempt to clear a locked flag, fail (`EINVAL`/`EPERM`). `nosuid` is honoured in non-initial namespaces too (a bind of a setuid binary stays inert).
- **Lazy unmount.** `umount -l` (`MNT_DETACH`) also works for module-served filesystems (xfs, FUSE, overlay as `=m`): the detached mount keeps the module pinned and a reaper thread releases it on the last close; `sync(2)` waits for the unmounts under way, whose data only they still write; an overlay's lower mount is still `EBUSY`. See [fs-module-abi](../design/fs-module-abi.md).
- **`pivot_root`.** `sys_pivot_root_ns` re-parents the old root under `put_old`, makes `new_root` the root, moves `MNT_LOCKED` from old to new, and `sched::rebase_fs_paths` rewrites the string root and cwd of every task sharing that fs state. The Linux checks are mirrored (`new_root` must be a mount point, `put_old` inside it, no shared parent, not locked, refused for a chrooted task). `umount("/")` is accepted for the root overmount stack, so the `crun` sequence `chdir(root); pivot_root(".", "."); umount2(".", MNT_DETACH)` works.
- **Per-mount flags are enforced.** `MS_RDONLY` gives `EROFS` for opens for write, `O_TRUNC`, creating `O_CREAT`, `mkdir/mknod/unlink/rmdir/rename/link/symlink/chmod/chown/utimes` and xattr writes (`mnt_flag_check`, called once from `rewrite_one`); `nodev` makes opening a device node `EACCES`; `noexec` makes `exec` `EACCES`. An open file has the flags of the mount it was opened through and of its file system (`vfs::fd_mount_flags`), whatever became of its name or the mount; a memfd is on no mount and counts as `nosuid`. `PT_INTERP` on a noexec mount is `EACCES`. Descriptors already open for write keep working after a remount read-only, as on Linux. `nosymfollow` makes following a symbolic link on the mount `ELOOP`; `noatime` holds for files opened through the mount. Namespace-0 mounts have per-mount flags as well (docs/servers/vfs.md). Not covered: `fchmod/fchown/futimens` on an fd.
- **Introspection.** `/proc/self/mountinfo` prints mount ids, parent ids, propagation fields (`shared:N`, `master:N`) and per-mount options; `/` starts out `shared:1`. `/proc/mntselftest` exposes `ns_live/ns_dying/sb_count` for leak checks (dead namespaces are reaped when a new one is created).
- **devpts / tmpfs instances.** `devpts` mounts are refcounted superblocks with monotonic ids (`newinstance`, `ptmxmode`), and namespace copies of tmpfs aliases hold a reference to their instance, so an instance outlives the namespace that created it only while someone holds it.

### Memory for the mount tables

An ordinary user can make a user and a mount namespace and mount in it, so none of the tables behind a mount may depend on a large block: under a spin lock the heap refuses one at once when memory is fragmented, and an infallible `push` would then panic the kernel. Tables that a mount can leave at their size (the tree of a namespace, `MOUNTS`, the aliases, the superblocks, the devpts instances) take their memory before the lock ([`fscore::room::lock_room`](../../servers/fscore/src/room.rs)) and answer `ENOMEM` with nothing registered. What an umount or a later step needs (the routing snapshot, the served file systems, detached mounts) is made of single pages: for several pages in a row the heap gives up after a few rounds when memory is fragmented, even where it may wait. The tables that every open, stat and close searches (served file systems, mount references) keep their first 64 entries in one flat array and only the others in a tree ([`fscore::room::Table`](../../servers/fscore/src/room.rs)): as plain trees they made `fstat` and `open` 4 % slower. Lists of all mounts (for `sync`, the flushers, an umount) are gathered into such blocks as well, with the memory taken before the lock (`room::gather`), or walked without a copy. `oomtest mntgrow` mounts, copies namespaces and unmounts while larger blocks are refused.

A served file system enters the list that umount searches only when its mount is complete, and it is unregistered by name and port (f2fs answers `EBUSY` until then): an umount that came in between used to leave a dead entry in the mount table that nothing could remove (`oomtest mntgrow race`, `names`, `f2fs`).

### Renames above a mount

A mount stays on the directory it was made on, wherever a rename takes that directory, in every mount namespace (`mnt::moves`). Mount points and roots are backing paths, so the rename rewrites them, the paths that a gone mount still covers (`Gone`), the upper directories of overlays and the tables of namespace 0.

A rename with a mount point or mount root at or below its names has these names for itself while it runs, as on Linux the locks of the directories see to:

1. `handle_rename` first checks what can be seen to fail (existence, `RENAME_NOREPLACE`, the file system, write access to both parents). Such a rename touches nothing.
2. `begin` enters the names, then waits for the calls that have noted a path at them (`CallCtx`): `EBUSY` after 5 s. A call that translates a path to one of the names later waits in `gate` until the rename is done, and translates again.
3. The file system renames, `finish` changes the tables, and the names are free. `gen` counts these changes per namespace: a call whose translation saw one in between starts again. A path that leads through another mount namespace (`/proc/PID/root`, or below a descriptor from there) counts the renames of all of them (`ANY`). So does a call with two paths when one of them is such a path.

Only namespaces with a mount at the names are concerned, and only calls at the names: other mounts, namespaces and paths go on, also while a FUSE server doesn't answer. A killed task finishes the rename before it goes. A FUSE server gets an `INTERRUPT` then and has 10 s to answer; a `RENAME` that it hasn't read yet is taken back. After a signal that doesn't end the process it gets the `INTERRUPT` too, and all the time it needs. As on Linux a mount point is `EBUSY` for the caller's own namespace only; one of another namespace on a directory that is replaced is unmounted there. A mount whose directory left the bind it was made in has no name until the directory comes back. An overlay renames in its upper directory by inode, so mounts there are looked up by the path of that directory (`upper_set`).

A call that makes a mount notes its places first (`placing`), and every rename notes its names (`renaming`): one of the two sees the other and waits, 5 s at most, then translates again. So a mount is always made on the directory that its name means, also in namespace 0 and on a served file system. A bind mount in a namespace of its own does not wait for a rename that no mount is concerned by, when its mount point is below the old name and its source is not at the names: it is made at once, as on Linux, also while a FUSE server doesn't answer. The rename waits for it before it looks at the tables (`Renaming::close`), and it goes along (`late`). After 5 s the bind gets `EBUSY` instead (`outdated`).

A bind mount in the first namespace is an alias of its source's path, so a file system mounted over the source later shows in it. With `vfs.bindid=1` on the kernel command line (off by default) a bind mount of a directory without `MS_REC` goes by the volume's own door instead and shows that directory only.

The working and root directories of tasks are paths as well, and follow a rename of a directory at or above them in the same step (`taskdirs`). A mount made over such a directory later still covers it for the task: Linux keeps the task in the covered directory.

With `vfs.cwdref=1` on the kernel command line (off by default) `chdir`, `fchdir` and `chroot` also hold the directory open (`cwdref`), as an open description without a number that belongs to the stored path object. Tasks that inherit the path share the object, so `fork`, `clone` and `exec` do nothing more for it; the end of the last task that has it, or its next `chdir`, closes the description. Relative names are looked up below the held directory whenever its path leads elsewhere: something was mounted over it, or its mount was unmounted lazily, which then lives as long as a task is in it. Without `MNT_DETACH` such a mount is `EBUSY`. A new mount namespace starts with the paths only, `getcwd` still gives the path that was, and `chroot` to a hidden directory is `ENOENT`.

Paths of namespace 0 can have symlinks in them: the names of a rename, and those that a mount was made by. They are compared without them (`straight`). A mount that is recorded by a path with a link gets a new name along the same link where it can, or else the plain one (`spelled`). What a FUSE server has below its mount point is not looked up for that: it need not answer.

A rename that no mount is concerned by costs a few lookups in an index of hashes. Its links are looked at only when its last name is on the way to a mount (`names_of`, `may_touch`). It has no names for itself: when mounts were made below them while it ran, their entries are changed right after it (`late`), and only in between do they still have the old name.

Different from Linux: a rename above a mounted volume of the prefix table (`MOUNTS`) is `EBUSY`, because drivers, router and open files know the volume by that path. A file system that changes its tree by itself (a FUSE or network server) takes no mounts along. A task of namespace 0 may for a moment see the covered directory at the new name, because its calls note no path.

### Descriptors and magic links across mounts

Flatpak's `bwrap` and `crun` name mounts through descriptors rather than paths, which needed several rules of how the kernel names a file by the mount it was opened through (lanes flatbwrap, bwrapmnt, flatinst and neighbours):

- A directory descriptor's base path is named through the mount it was opened on, and a file bind-mounted over another is named by the mount it was opened through (`host_to_view_hint`), as Linux's `d_path` does. `readlink` of a bind-covered fd names its mountpoint.
- `mount` with a source or target spelled `/proc/self/fd/N`, including through a procfs mounted elsewhere (`/oldroot/proc/self/fd/N` after `pivot_root`), names the descriptor's own mount point, without a trailing slash; mounts onto an `O_PATH` fd resolve through the fd's mount. A `/proc` descriptor taken from another mount tree keeps its own mount: lookups through it go by the mounts over `/proc/sys` and the like in the tree it was opened in, not by those in the current one.
- `MS_BIND` of an opened nsfs file (`--bind /proc/self/ns/user /run/.userns`) binds the namespace and takes its own namespace reference; `mount_setattr`, `move_mount` and `open_tree` through a descriptor opened on a bound nsfs file name that mount. A change of propagation ignores every other flag (`MS_SILENT|MS_SLAVE`).
- Opening `/proc/<pid>/root` or `/proc/<pid>/cwd` of a process in another mount namespace lands on its root (chroot-aware) or working directory in that namespace, and the rest of the path resolves in that tree; the link text from `readlink` stays refused. This is how `xdg-desktop-portal` reads `<root>/.flatpak-info` for a sandboxed caller. A directory fd opened that way resolves relative lookups in the target's tree (`proc_hop`). An absolute symlink on the way leads to the caller's own root, as on Linux.
- A path below a directory descriptor whose mount still exists, in the caller's namespace outside its `chroot` or in another namespace, is resolved in that tree (`tree_below`), so the mounts below the directory count. A name that leads through such descriptors again and again is `ELOOP` after 40 links, as on Linux (`KPath::from_next`; `/proc/self` is one of them). A `#!` interpreter gets such a script as `/proc/self/fd/N/...`, never by its backing path.
- A directory descriptor whose mount is gone (after `pivot_root` and a lazy unmount, or with its namespace), or that was opened in the first namespace, keeps its mount and that mount's flags. The kernel resolves paths below it one component at a time (`outside_walk`), and the file systems follow no link by themselves: an absolute symlink leads to the caller's own root, `..` ends at the root of the descriptor's mount, or with `EXDEV` at its directory when the root is not known any more. A path that enters another mount is `ENOENT`: for a mount that is gone those are the children that were locked to it (`Gone`, kept while a file of the mount is open), with the same answer on Linux; the other children go with it and what they covered shows again, as on Linux. `chdir`, `chroot` and `openat2` with `RESOLVE_*` flags answer `ENOENT` for a path outside the caller's root, the mount calls `EINVAL`.
- The path recorded for an open file or for `/proc/<pid>/exe` counts in a mount namespace only while it leads to the same inode (`outside_object`), else `ENOENT`.
- Ids of mount namespaces are used again, mount ids are not. A descriptor belongs to a namespace only while its mount still exists there (`tree_below`).
- `fchmodat`/`fchownat` through `/proc/self/fd/N` of a tmpfs inode, including a `mknod`ed device node opened `O_PATH|O_NOFOLLOW`, act on the inode (crun's `/dev/null` setup), and `fchownat(AT_EMPTY_PATH)` reads its path safely.

**Per-namespace user limits.** `user.max_*_namespaces` are held per user namespace (`NSMAX`): a new user namespace inherits its parent's values at creation and the namespace owner (or `CAP_SYS_RESOURCE`) can write them (the write touches that namespace only, never its parent or siblings); the quota walk judges each level of the charge chain by that level's own limit (Linux `inc_ucount`), and a nested level counts only the namespaces charged at exactly that level. This is what lets `bwrap --disable-userns` work; the initial namespace keeps the shared-table sum rule above (`mnttest userns_maxns_per_ns`).

## nsfs, `setns` and namespace files

`/proc/<pid>/ns/{user,pid,mnt,net,uts,ipc,cgroup}` (also under `task/<tid>/ns` and `thread-self/ns`) open as nsfs descriptors and can be `setns`'d, bind-mounted onto a file (how `podman` and `ip netns` pin a netns), and queried with `NS_GET_USERNS`, `NS_GET_PARENT`, `NS_GET_NSTYPE`, `NS_GET_OWNER_UID`. Opening another process's ns file needs the ptrace gate above. `setns(CLONE_NEWNS)` joins a mount namespace by nsfd or pidfd; the pidfd form asks the same gate. Binding an ns file keeps the namespace alive (the bind holds a reference; closing the fd drops it) and `statfs` reports the nsfs magic number.

Internally an ns file is a typed path `/.leandros-ns/<kind>/<id>`. It is **not openable by name**: `resolve_ns` answers `ENOENT` for the prefix, and only the mount translation of a bound nsfs file reaches the VFS's synthetic branch. `hold_checked(kind, id)` rejects out-of-range ids, free or dying slots, and slots of another class before taking a reference, and `put` marks a slot dying by compare-and-swap before clearing parent/owner/level so a recycled slot cannot be stolen through a stale id. (Net, IPC and UTS each have their own slot class: 3, 7 and 8.)

## UTS, IPC and cgroup namespaces

- **UTS** (`CLONE_NEWUTS`): per-namespace `hostname`/`domainname`; `sethostname` needs `CAP_SYS_ADMIN` over the namespace's owner.
- **IPC** (`CLONE_NEWIPC`): [System V IPC](sysvipc.md) and POSIX message queues (`mq_*`, `/dev/mqueue`, `mqueue` sysctls) are per namespace; an `mqueue` mount shows the queues of the namespace it was made in (`mqueue::Root`), and is empty once that is gone; Firefox's socket and content processes unshare it.
- **cgroup namespaces** (`CLONE_NEWCGROUP`): a cgroup root; paths are shown relative to it (with `/..` for outside).

### cgroup v2

[`cgroup.rs`](../../sched/src/cgroup.rs) is a 1024-node tree with atomics for hot state (parent, depth, hierarchical task count, `pids.max/peak/events`, `max.depth/descendants`, CPU time) and one mutex for names and owners (lock order: cgroup tree, then run queue). Fork admission (`fork_check`) charges `pids.max` and fails `EAGAIN`, counting `pids.events max`; zombies count until reaped. `migrate_tgid` enforces the no-internal-process rule (`EBUSY` when the destination has `subtree_control`), the cgns scope (`ENOENT` outside) and `pids.max`. The filesystem is mounted at boot on `/sys/fs/cgroup`, with controllers enabled and child `cpu`, `io`, `memory` and `pids` files; `cgroup.kill` and delegated `cgroup.freeze` work, and `/sys/kernel/cgroup/delegate` lists the delegatable files. A chown of a cgroup directory hands over the directory and those files only; the limits stay with whoever made the directory, unless they are chowned themselves. Rights are those of any inode of the initial user namespace: the owner, or a capability over the inode, so root of a user namespace may write and chown the files whose owner and group are mapped in it. Whose process is moved doesn't matter, only the write access to `cgroup.procs` of the destination and of the common ancestor. As with `nsdelegate` on Linux, a process cannot write the limits of the cgroup its cgroup namespace starts at (`EPERM`), whoever it is. An open control file belongs to the cgroup and the cgroup namespace it was opened in: the namespace and the credentials of the opener decide about that rule and about which processes may be moved where, whoever writes, and once the cgroup is removed a write fails with `ENODEV`, also when a new cgroup has its name. The numbers in `cgroup.procs` are those of the reader's or writer's PID namespace. A new task joins the cgroup its creator is in at the moment it is enqueued, and dies at birth when a `cgroup.kill` has reached the creator (`cgroup::killed`). Login sessions get a `user-<uid>.slice` that is delegated to the user, which is where `crun` creates a sibling cgroup for each container.

**CPU time.** `cpu.stat` exists in every cgroup, the root included, with or without the controller. The time is not counted on the scheduler's hot path: a read adds up the CPU time of the members since they joined, and each cgroup keeps what exited tasks, tasks that moved away and removed children used in it (`cpu_usage_ns`). Neither the user nor the system part ever runs backwards. The kernel threads are in the root's figure.

**CPU limits.** `cpu.max` ("QUOTA [PERIOD]" or "max", µs) and `cpu.max.burst` are enforced for the whole subtree and across CPUs by [`cgcpu.rs`](../../sched/src/cgcpu.rs); a parent's limit always holds. Each limited cgroup has a pool for the period; a CPU takes slices of at most 5 ms from it and counts the run time down in its own copy, so there is no lock on the path of most switches. What a task used beyond the quota is a debt that the next periods pay. A task is stopped only on its way back to user space (or before a vCPU thread enters its guest), where it holds no kernel lock; kernel threads are never stopped. It sleeps until the instant its cgroup can run again, and a changed limit, a move to another cgroup or a signal that ends the process ends that sleep at once (on Linux it takes effect in the next period). There is no refill timer: the first one to look after the end of a period starts the next. `nr_periods`, `nr_throttled`, `throttled_usec`, `nr_bursts` and `burst_usec` are in `cpu.stat`; `throttled_usec` is wall time of the cgroup, not a sum over CPUs. A stopped task shows as sleeping. Not there: `cpu.idle`, `cpu.uclamp.*`, `cpu.stat.local`, `cpu.pressure`. Without a limit on the way to the root a context switch pays two loads, a system call nothing.

**CPU weight.** `cpu.weight` and `cpu.weight.nice` share a contended CPU between sibling cgroups; a cgroup counts in its parent like one task, however many it holds (Linux 7.3 gives one with more runnable tasks more) ([`cgweight.rs`](../../sched/src/cgweight.rs)). The run queues have no level per cgroup: every 10 ms a pass translates the shares into the weight each runnable task has on its CPU's queue, and swaps waiting tasks between CPUs whose queues differ much in weight. This runs only while some cgroup has another weight than 100; until then all tasks compete by their nice value alone, also across cgroups (Linux groups them as soon as the controller is enabled). Shares follow a change of load within some 50 ms.

**Device controller.** `bpf(2)` accepts exactly `BPF_PROG_TYPE_CGROUP_DEVICE` programs (`PROG_LOAD`, `ATTACH`/`DETACH`/`QUERY`, `GET_FD_BY_ID`; `CAP_BPF|CAP_SYS_ADMIN`, `CAP_NET_ADMIN` or `CAP_SYS_ADMIN` in the **initial** user namespace). The in-kernel verifier and interpreter live in [`lib/ebpf-cgdev`](../../lib/ebpf-cgdev). Attached programs are enforced on device `open` and `mknod`, with the effective list computed hierarchically as Linux does.

**Open files and directories** keep that id too (`cgroup::CgKey`), not the slot: once the cgroup is removed reads and writes answer `ENODEV` and lookups `ENOENT`, also when a new cgroup got its slot. A slot is not given away while a call works on it (`CgKey::hold`).

**File handles.** `name_to_handle_at`/`open_by_handle_at` on cgroup2 use a never-reused, kernfs-style id (slot generation plus slot, also reported as `st_ino`) and decode without the path table; a removed cgroup answers `ESTALE` (lane kernfsfh; `inotifytest` cgroup2 cases). Other filesystems' handle classes are in [syscalls.md](syscalls.md#file-handles-are-classed-per-filesystem).

## seccomp

`seccomp(2)` and `prctl(PR_SET_SECCOMP)` accept classic-BPF filters (`SECCOMP_SET_MODE_FILTER`, `SECCOMP_FILTER_FLAG_TSYNC`; `NoNewPrivs` or `CAP_SYS_ADMIN` required). A thread's filter is a refcounted chain, newest first, stored inline in `Task` so the syscall fast path tests it with one acquire load and no lock. The invariant that makes the lock-free read safe: a thread's head is only replaced by a node whose chain *contains* the old head (self-install pushes on top; `TSYNC` requires ancestry), so the old node survives through `prev` while the owning thread is still walking it. Writers hold `RUN_QUEUE`.

Evaluation runs with interrupts masked (the kernel is not preemptible), which with `MAX_INSNS_PER_PATH` = 32768 would be a long latency window. `evaluate` therefore uses `run_ticked`/`run_stack_ticked`, which call an interrupt-window closure every `TICK_INSNS` = 256 instructions inside a filter and between filters. A 4096-instruction filter run by four threads while another `TSYNC`s shows a worst 1 ms-loop gap of 4 ms.

## chroot and the void root

`chroot(2)` needs `CAP_SYS_CHROOT` in the caller's user namespace. A chroot to anything under `/proc` (the idiom Firefox uses with `/proc/self/fdinfo`) maps to `/.leandros-void`, an empty 0555 directory: lookups below it fall to the root mount and fail, `..` clamps, and already-open descriptors keep working. The void name itself is hidden (`ENOENT`) unless the caller's root already is the void.

## Firefox's content sandbox

Firefox's sandboxes (content, GMP, RDD, socket, utility) are **on by default** (`LEANDROS_FIREFOX_SANDBOX=0` in `firefox.sh` turns them off). Each child is created with user, net and (for content/utility/socket) IPC namespaces, the void chroot and a seccomp filter; the parent and fork server are unsandboxed by design. The acceptance harness [`ffsandbox.py`](../../.claude/skills/run-leandros/ffsandbox.py) prints per-process `Seccomp`, `NoNewPrivs`, root and namespace differences and exits non-zero unless every child shows `Seccomp: 2` with no sandbox error lines. Features added for it: `/proc/<pid>/fdinfo`, `SECCOMP_*` status lines, thread-group `TSYNC`, pidns magic-link translation, and `/etc/ld.so.conf` and `/etc/localtime` on disk (the sandbox policy reads them).

## Mount namespace as an isolation boundary

A mount namespace confines root-run workloads: backing paths are resolved in namespace space, filesystems never follow a symlink inside a ns-resolved call (`VFS_ELINKRACE`, redone twice, then `ELOOP`), chroot/`..` clamp at the task root, mount roots and mountpoints are `EBUSY` for rename/unlink/rmdir, and `/proc/self/fd/N` reopens use the fd's mount. Bind mounts are **pinned**: the root of a bind records `(st_dev, st_ino)` at mount time and, after any name-changing op (`rename`, `unlink`, `rmdir`, `symlink`; global `NAME_GEN`), the next ns-resolved call crossing that mount re-stats the root once and fails with `ESTALE` if the identity changed. Documented deviations from Linux: `ESTALE` where Linux keeps following the old dentry, `ELOOP` for a link race, and `/proc/<pid>/{root,cwd}` across mount namespaces stays `EACCES`. Namespace 0 is untouched. Test: `mnttest` `bindpin_*`.

## Limitations and open work

- `NPROC` and inotify limits are charged per kuid, not up the user-namespace tree.
- overlayfs can be mounted in any mount namespace, also by an unprivileged user in a user namespace ([overlay](../design/overlay.md)); podman still uses the `vfs` storage driver by default.
- `keyctl` is `ENOSYS`.
- `CLONE_NEWTIME` is unsupported.

## Code and tests

| Area | Source | Suites |
|---|---|---|
| Namespaces, ids, quota | [`sched/src/ns.rs`](../../sched/src/ns.rs), [`caps.rs`](../../sched/src/caps.rs), [`cred.rs`](../../sched/src/cred.rs) | `nstest`, `idmaptest`, `captest`, `chroottest` |
| PID namespaces | [`sched/src/pidns.rs`](../../sched/src/pidns.rs) | `nstest`, `forktest`, `sigtest` |
| Mount namespaces | [`servers/vfs/src/mnt.rs`](../../servers/vfs/src/mnt.rs), `sys_pivot_root_ns` in [`syscall.rs`](../../kernel/src/syscall.rs) | `mnttest` (incl. `pivot_suite`, `opentree_suite`), `/proc/mntselftest` |
| seccomp | [`sched/src/seccomp.rs`](../../sched/src/seccomp.rs), [`lib/seccomp-bpf`](../../lib/seccomp-bpf) | `seccomptest` |
| cgroups, bpf | [`cgroup.rs`](../../sched/src/cgroup.rs), [`cgcpu.rs`](../../sched/src/cgcpu.rs), [`cgweight.rs`](../../sched/src/cgweight.rs), [`bpfcg.rs`](../../sched/src/bpfcg.rs), [`kernel/src/bpf.rs`](../../kernel/src/bpf.rs) | `cgtest`, `bpftest` |
| Firefox sandbox | `ports/firefox/firefox.sh` | `ffsandbox.py` |

## See also

- [../userland/containers.md](../userland/containers.md) — what runs on top: rootless `podman`
- [../servers/security.md](../servers/security.md) — accounts, credentials and file-permission enforcement
- [../servers/networking.md](../servers/networking.md#network-namespaces) — per-namespace interfaces, veth, bridge, NAT
- [processes.md](processes.md) — `clone` flags, pid reaping
