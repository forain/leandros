# Namespaces, capabilities and sandboxing

LeandrOS implements the Linux surface that sandboxes and containers are built from: user, PID, mount, network, UTS, IPC and cgroup namespaces, capabilities per thread, seccomp filters, Landlock, `setns(2)` with namespace files, and a cgroup v2 file system. Firefox's content sandbox, flatpak's `bwrap` and rootless `podman` run on it. Identity, tables and checks are in `sched`; what depends on paths is in `servers/vfs`, and network namespaces are in `servers/net`. What runs on top is in [../userland/containers.md](../userland/containers.md).

| Piece | Where |
|---|---|
| Namespace table, id maps, limits | [sched/src/ns.rs](../../sched/src/ns.rs) |
| Capabilities, the access gate | [sched/src/caps.rs](../../sched/src/caps.rs), [sched/src/cred.rs](../../sched/src/cred.rs) |
| PID namespaces | [sched/src/pidns.rs](../../sched/src/pidns.rs) |
| Mount namespaces | [servers/vfs/src/mnt.rs](../../servers/vfs/src/mnt.rs), [servers/vfs/src/mnt/](../../servers/vfs/src/mnt) |
| Network namespaces | `servers/net` ([networking.md](../servers/networking.md#network-namespaces)) |
| seccomp | [sched/src/seccomp.rs](../../sched/src/seccomp.rs), [sched/src/seccomp_notify.rs](../../sched/src/seccomp_notify.rs), [lib/seccomp-bpf](../../lib/seccomp-bpf) |
| Landlock | [sched/src/landlock.rs](../../sched/src/landlock.rs), [kernel/src/landlock.rs](../../kernel/src/landlock.rs) |
| cgroups | [sched/src/cgroup.rs](../../sched/src/cgroup.rs), [cgcpu.rs](../../sched/src/cgcpu.rs), [cgweight.rs](../../sched/src/cgweight.rs), [servers/vfs/src/cgroupfs.rs](../../servers/vfs/src/cgroupfs.rs) |
| Device programs (`bpf`) | [sched/src/bpfcg.rs](../../sched/src/bpfcg.rs), [kernel/src/bpf.rs](../../kernel/src/bpf.rs), [lib/ebpf-cgdev](../../lib/ebpf-cgdev) |

## Kernel command line

| Option | Default | Effect |
|---|---|---|
| `idmap=off` | on | only identity id maps are accepted |
| `landlock=on` | off | Landlock; without it the calls answer `EOPNOTSUPP` |
| `yama.ptrace_scope=N` | | the Yama scope also counts for the access gate |
| `memcg=1` | off | the memory limit of cgroups ([memory.md](memory.md)) |
| `vfs.mnttree=1` | off | init and everything it starts live in a mount namespace with a real tree |
| `vfs.bindid=1` | off | a plain bind mount of a directory in the first namespace shows that directory only |
| `vfs.cwdref=1` | off | tasks hold their working and root directory open |

## The namespace table and its limits

One table of 8192 slots (`NS_MAX`) holds the namespaces of every kind. Id 0 of each kind is the initial namespace. A slot has a reference count, a parent, a level and an owner; a task holds one counted reference per kind. A namespace id is a small number that a task, a socket or a mount can store without an allocation, and a leak shows as a full table in a test.

Each kind has a budget, so that one kind cannot starve another. The budgets are the files `/proc/sys/user/max_<kind>_namespaces`; at the limit a new namespace is `ENOSPC`.

| Kind | Default |
|---|---|
| user | 2048 |
| mnt | 1024 |
| net | 2048 |
| pid | 512 |
| cgroup | 512 |
| ipc | 1024 |
| uts | 1000 |
| time | 8 (time namespaces are not supported) |

- The sum of the limits never exceeds 8191; a write that would break this is `EINVAL`.
- In the initial user namespace a write needs `CAP_SYS_ADMIN`. A limit below the current use only stops new namespaces.
- The values are kept per user namespace: a new one inherits its parent's, and its owner (or `CAP_SYS_RESOURCE`) may write them for itself. Each level of nesting is judged by its own limit. `bwrap --disable-userns` relies on this.

## Capabilities and "host root"

Credentials in the kernel are host ids. Namespaces only change how ids are shown. Two questions are kept apart:

- **`ns_capable(cap)`**: does this thread hold `cap` in the user namespace that owns the object (the mount namespace's owner, the network namespace's owner)? Mounts, `chroot`, `CLONE_NEW*` and `setns` ask this.
- **`host_capable(cap)`**: does it hold `cap` in the initial user namespace? Everything with an effect on the whole machine asks this, so root inside a container cannot reach it.

The host-wide gates ask for the specific capability: `CAP_SYS_TIME` for `clock_settime` and `settimeofday`, `CAP_SYS_BOOT` for `reboot` and kexec, `CAP_SYS_MODULE` for the module calls, `CAP_SYS_RAWIO` for `iopl` and `ioperm`, `CAP_WAKE_ALARM` for the alarm clocks. Dropping one capability from a host-root process takes away exactly that power (`captest`).

Each thread has effective, permitted, inheritable, bounding and ambient sets, securebits and the subreaper flag. Transitions follow Linux: the subset rules of `capset`, `PR_CAPBSET_DROP`, the rules of the `setuid` family, and `execve`. Set-id bits and file capabilities are ignored when the task's user namespace is not the initial one. The set-id bits are also ignored while a process outside of the thread group shares the caller's `CLONE_FS` state, unless the caller has `CAP_SETUID`. `/proc/<pid>/status` shows `CapInh`, `CapPrm`, `CapEff`, `CapBnd`, `CapAmb`, `NoNewPrivs`, `Seccomp` and `Seccomp_filters`.

## User namespaces

- `clone(CLONE_NEWUSER)` and `unshare(CLONE_NEWUSER)`. With `CLONE_THREAD`, `CLONE_FS` or `CLONE_VM` it is `EINVAL`. `unshare` needs a process with one thread. Nesting deeper than 32 is `EUSERS`.
- The child has a full capability set inside the new namespace only.
- An unprivileged process may create a user namespace and, in the same call or inside it, namespaces of the other kinds.
- **Quota.** A new namespace is charged to its creator and to the owner of every ancestor user namespace, each against 32 per user and 64 in total. The counts are derived from the live slots, so they cannot drift.
- `setns` into a user namespace is `EINVAL` while another process shares the caller's `CLONE_FS` state.

### Id maps

`/proc/<pid>/uid_map` and `gid_map` hold up to 5 extents per namespace. The write rules are Linux's: one write; the outer ids must be mapped in the parent; anything more than your own single id needs `CAP_SETUID` or `CAP_SETGID` in the parent, which is how `newuidmap` and `newgidmap` write the ranges of `/etc/subuid` (the login user gets `100000:65536`). An extent that maps onto host uid 0 follows Linux's `verify_root_map`: it needs `CAP_SETFCAP` in the parent, held by the writer or by the creator when the namespace was made.

Root of a namespace that is mapped onto host uid 0 is still not host root: the host-wide gates ask for a capability in the initial namespace, never for uid 0 (`idmaptest ns_euid0_not_host_map0`).

A container with `0 1000 1; 1 100000 65536` really runs its root as host uid 1000. Translation happens where ids cross into or out of user memory:

- `stat` and the `getuid` family translate outwards; `set*id`, `chown` and `setgroups` translate inwards and fail for unmapped ids.
- An unmapped id reads as 65534, and creating a file whose owner would be unmapped is `EOVERFLOW`.
- File permission checks use capabilities over the inode: `CAP_DAC_OVERRIDE`, `CAP_FOWNER` and `CAP_CHOWN` count in a namespace in which the inode's owner is mapped. Named ACL entries are translated. `trusted.*` and `security.*` extended attributes are for the host only.
- `SCM_CREDENTIALS`, `SO_PASSCRED` and `SO_PEERCRED` are translated into the receiver's PID and user namespace. A sender may claim only its own ids without `CAP_SYS_ADMIN`, `CAP_SETUID` or `CAP_SETGID`.
- Signals, `prlimit`, `setpriority`, System V IPC and `waitid` compare credentials in the target's user namespace.

### ptrace and `/proc` access gate

One function, `may_access` in [sched/src/cred.rs](../../sched/src/cred.rs), answers Linux's `__ptrace_may_access` for every way into another process: `/proc/<pid>/{environ,auxv,maps,smaps,smaps_rollup,syscall,wchan,fd,fdinfo,cwd,root,exe,ns/*}`, `pidfd_getfd`, `setns` with a pidfd and `get_robust_list`. New files and calls that show another process must ask it too.

The caller passes when all of these hold, or when it has `CAP_SYS_PTRACE` in the target's user namespace:

- its ids are the target's real, effective and saved ones;
- the target is dumpable;
- the target is in the caller's user namespace and has no capability that the caller lacks.

So a process inside a user namespace cannot look at its own user's processes outside. Files of `/proc` compare the file-system ids and effective capabilities; system calls compare the real ids and permitted capabilities. A process that dropped privileges with `setuid` is not dumpable, and a sibling with the same uid cannot open its namespace files; rootless `pasta` depends on this. Do not "fix" such a refusal with `PR_SET_DUMPABLE`.

## PID namespaces

`CLONE_NEWPID` makes the child pid 1 of a new namespace. Pids are translated at every system call and `/proc` boundary: a pid that is not visible is `ESRCH` or `ENOENT`, and `/proc/<pid>/status` has `NSpid:`.

- **Signals to init** follow Linux: the namespace's init drops a signal whose action is the default, except `SIGKILL` and `SIGSTOP` from an ancestor namespace. A signal that was blocked when it was sent is queued and filtered when it is taken, so unblocking cannot let a queued `SIGTERM` kill init.
- **When init dies**, every task of the namespace is killed, and init waits for them at its own end, without a limit, as on Linux. After 5 s a line `[pidns] zap timeout: ...` names who is left.
- Orphans go to the nearest live reaper; `PR_SET_CHILD_SUBREAPER` is honoured.

## Mount namespaces

Namespace 0 has the original mount tables: a table of volumes by path prefix and a table of aliases for binds. The first `CLONE_NEWNS` makes a real tree, and processes outside of namespace 0 resolve paths in theirs. With `vfs.mnttree=1` init itself gets a tree, and only kernel threads stay in namespace 0.

### What is there

- **Tree.** A namespace is a tree of mounts: stacks of mounts on one point (the top one wins), binds of files, propagation (private, shared, slave, unbindable, peer groups), and `MNT_LOCKED` for mounts that a less privileged user namespace inherited. File systems are a registry of their own that the copies of a namespace share; a tmpfs lives under a hidden prefix that no name reaches.
- **`mount`**: bind and rbind of files and directories, tmpfs, proc, sysfs, devpts, devtmpfs, mqueue, cgroup2, overlay, disk and network file systems (with `CAP_SYS_ADMIN` in the initial user namespace), mounts onto `/proc/self/fd/N`, `MS_REMOUNT`, `MS_MOVE`, and the propagation flags with `MS_REC`.
- **`umount2`**: plain, `MNT_FORCE` (ends the calls that wait for a FUSE daemon or a server), `MNT_DETACH`, `UMOUNT_NOFOLLOW`. A mount with submounts is `EBUSY`, and so is a mount while a file opened through it is open or mapped. `MNT_DETACH` also works for file systems from modules: the detached mount keeps its module until the last user's close, `munmap` or exit, and `sync(2)` waits for the unmounts under way.
- **The new mount API**: `open_tree` (also `OPEN_TREE_CLONE`), `move_mount`, `mount_setattr`, `fsopen`, `fsconfig`, `fsmount`, `fspick` ([fscore-mount.md](../design/fscore-mount.md)). A detached tree is an anonymous mount namespace behind a descriptor.
- **`pivot_root`** with Linux's checks (`new_root` is a mount point, `put_old` is inside it, no shared parent, not locked, not for a task in a `chroot`). The root and working directories of every task that shares them are rewritten. `umount("/")` works for a stack on the root, so crun's `pivot_root(".", ".")` and `umount2(".", MNT_DETACH)` work.
- **Privilege.** Every mount operation needs `CAP_SYS_ADMIN` over the user namespace that owns the mount namespace. `mqueue` and `cgroup2` also need it over the owner of the caller's IPC or cgroup namespace. A copy keeps locked children, and a locked flag cannot be cleared.
- **Flags of a mount are enforced.** `MS_RDONLY` gives `EROFS` for every change through the mount. `nodev` makes the open of a device node `EACCES`, `noexec` an `execve` (also of a `PT_INTERP`), `nosymfollow` makes following a link `ELOOP`, and `nosuid` and `noatime` hold. An open file has the flags of the mount it was opened through, whatever became of its name. A memfd counts as `nosuid`. Descriptors that are open for writing keep working after a remount read-only. Not covered: `fchmod`, `fchown` and `futimens` on a descriptor.
- **A tmpfs has two read-only states**, as on Linux: that of the file system (`mount -o ro`, a remount without `MS_BIND`), which holds through every mount of it and is `EBUSY` while a file on it is open for writing, and that of one mount (`MS_REMOUNT|MS_BIND`, `mount_setattr`).
- **`/proc/self/mountinfo`** shows mount ids, parents, propagation (`shared:N`, `master:N`) and options. `/proc/mntselftest` shows `ns_live`, `ns_dying` and `sb_count` for leak checks.

### The first tree (`vfs.mnttree=1`)

With the option, a mount hides older mounts below its mount point, a mounted volume can be mounted again elsewhere, and mounts propagate between all trees. A tree holds up to 4096 mounts (1024 without the option). `/proc/leandros_mnttree` says what the machine runs with: `mode`, `wanted` and `error` (if the tree could not be made, the machine goes on without one).

Different from Linux: a file system mounted on `/` is seen by all processes at once, and `/dev`, `/proc`, `/sys`, `/run` and `/tmp` stay visible below it; only a disk or a server's file system can go there. The built-in mounts except `/` are private at boot. Firmware and driver settings are still read from the root that the machine booted from.

### Renames above a mount

A mount stays on the directory it was made on, wherever a rename takes that directory, in every mount namespace ([mnt/moves.rs](../../servers/vfs/src/mnt/moves.rs)). The working and root directories of tasks follow in the same step.

- A rename whose names have a mount point at or below them has the names to itself while it runs. Calls that have noted a path there are waited for (`EBUSY` after 5 s), and calls that come later wait until the rename is done and translate their path again.
- A call that makes a mount and a rename that concerns it see each other, so a mount is always made on the directory that its name means.
- Only the namespaces and paths concerned wait; everything else goes on, also while a FUSE server does not answer.
- As on Linux, a mount point is `EBUSY` for a rename in the caller's own namespace only; a mount of another namespace on a directory that is replaced is unmounted there.

Different from Linux: a rename above a mounted volume of namespace 0's prefix table is `EBUSY`. A file system that changes its tree by itself (FUSE, network) takes no mounts along.

### Descriptors and magic links across mounts

`bwrap` and `crun` name mounts through descriptors, so the kernel names a file by the mount it was opened through:

- A descriptor's path is given through the mount it was opened on, as Linux's `d_path` does.
- `mount` with a source or target `/proc/self/fd/N` means the descriptor's own mount point.
- `MS_BIND` of an open namespace file binds the namespace and holds it.
- An open of `/proc/<pid>/root` or `/proc/<pid>/cwd` of a process in another mount namespace lands in that tree, and the rest of the path is resolved there (the caller must pass the access gate). An absolute symbolic link on the way leads to the caller's own root.
- A path below a directory descriptor is resolved in the tree that the descriptor's mount belongs to. When that mount is gone (after `pivot_root` and a lazy unmount), the kernel walks the path one name at a time: `..` ends at the root of the descriptor's mount, and a path that would enter another mount is `ENOENT`.
- A name that leads through such descriptors again and again is `ELOOP` after 40 steps.
- Mount ids are never used again; ids of mount namespaces are.

### The mount namespace as a boundary

File systems never follow a symbolic link inside a call that was resolved in a namespace, `chroot` and `..` stop at the task's root, and mount points are `EBUSY` for `rename`, `unlink` and `rmdir`. The root of a bind mount records the device and inode it was made on; after a change of names, the next call that crosses the mount checks it once and fails with `ESTALE` if it is another file (Linux would follow the old one). Test: `mnttest bindpin_*`.

### Memory for the mount tables

An ordinary user can make a user and a mount namespace and mount in it, so no table behind a mount may need a large block of memory under a lock. The tables take their memory before the lock ([`fscore::room`](../../servers/fscore/src/room.rs)) and answer `ENOMEM` with nothing changed, and what an unmount needs later is made of single pages. `oomtest mntgrow` tests it.

## Namespace files and `setns`

`/proc/<pid>/ns/{user,pid,mnt,net,uts,ipc,cgroup}` (also under `task/<tid>/ns`) open as namespace descriptors. They can be given to `setns`, bind-mounted onto a file (how `podman` and `ip netns` keep a network namespace) and asked with `NS_GET_USERNS`, `NS_GET_PARENT`, `NS_GET_NSTYPE` and `NS_GET_OWNER_UID`. The open of another process's file passes the access gate, and so does `setns` with a pidfd. A bind holds the namespace alive. A namespace file cannot be opened by any other name.

## UTS, IPC and cgroup namespaces

- **UTS:** host and domain name per namespace; `sethostname` needs `CAP_SYS_ADMIN` over its owner.
- **IPC:** [System V IPC](sysvipc.md) and POSIX message queues per namespace. An `mqueue` mount shows the queues of the namespace it was made in.
- **cgroup:** a cgroup root; paths are shown relative to it.

### cgroup v2

The tree has up to 1024 cgroups ([cgroup.rs](../../sched/src/cgroup.rs)). The file system is mounted at boot on `/sys/fs/cgroup`, with the `cpu`, `io`, `memory` and `pids` files.

- **`pids.max`** is charged at `fork` (`EAGAIN`; `pids.events` counts it). Zombies count until they are reaped.
- **Moving a process** (`cgroup.procs`) follows the no-internal-process rule (`EBUSY` when the destination hands out controllers) and stays inside the caller's cgroup namespace (`ENOENT`). Only write access to `cgroup.procs` of the destination and of the common ancestor matters.
- **`cgroup.kill` and `cgroup.freeze`** work. A new task joins its creator's cgroup at the moment it is queued, and dies at birth when a `cgroup.kill` has reached the creator.
- **Delegation.** `/sys/kernel/cgroup/delegate` lists the files that go with a directory when it is chowned; the limits stay with whoever made the directory. As with `nsdelegate` on Linux, a process cannot write the limits of the cgroup that its cgroup namespace starts at (`EPERM`). Login sessions get a `user-<uid>.slice` that is delegated to the user, in which `crun` makes a cgroup for each container.
- **Open files** belong to the cgroup and the cgroup namespace they were opened in, and the opener's credentials decide. Once the cgroup is removed, a read or write is `ENODEV`, also when a new cgroup has the name.
- **File handles** use an id that is never used again, which is also `st_ino`; a removed cgroup is `ESTALE` ([syscalls.md](syscalls.md#file-handles-are-classed-per-filesystem)).

**CPU time (`cpu.stat`)** exists in every cgroup. It is not counted on the scheduler's fast path: a read adds up the time of the members, and the cgroup keeps what ended tasks and removed children used.

**CPU limits (`cpu.max`, `cpu.max.burst`)** hold for the whole subtree and across CPUs ([cgcpu.rs](../../sched/src/cgcpu.rs)). A limited cgroup has a pool per period from which a CPU takes slices of at most 5 ms. A task is stopped only on its way back to user space (or before a vCPU enters its guest), where it holds no kernel lock; kernel threads are never stopped. A changed limit, a move to another cgroup or a fatal signal ends the stop at once. `cpu.stat` has `nr_periods`, `nr_throttled`, `throttled_usec`, `nr_bursts` and `burst_usec`. Not there: `cpu.idle`, `cpu.uclamp.*`, `cpu.stat.local`, `cpu.pressure`.

**CPU weight (`cpu.weight`, `cpu.weight.nice`)** shares a contended CPU between sibling cgroups ([cgweight.rs](../../sched/src/cgweight.rs)). A cgroup counts in its parent like one task. Every 10 ms a pass turns the shares into the weight of each runnable task on its CPU's queue. It runs only while some cgroup has a weight other than 100; until then all tasks compete by their nice value alone.

**Devices.** `bpf(2)` accepts exactly `BPF_PROG_TYPE_CGROUP_DEVICE` programs (load, attach, detach, query), with the capability in the initial user namespace. Attached programs are enforced at the open and `mknod` of a device, through the hierarchy as on Linux.

**Memory.** `memory.max` and `memory.stat` work with the boot option `memcg=1` (off by default); see [memory.md](memory.md).

## seccomp

`seccomp(2)` and `prctl(PR_SET_SECCOMP)` take strict mode and classic-BPF filters (`SECCOMP_SET_MODE_FILTER`, with `SECCOMP_FILTER_FLAG_TSYNC`). A filter needs `NoNewPrivs` or `CAP_SYS_ADMIN`.

- A thread's filters are a counted chain, newest first, that the system-call path reads with one load and no lock. A thread's head is only ever replaced by a node whose chain contains the old head, which is what makes that read safe.
- A filter runs with interrupts masked, so the interpreter lets pending interrupts in every 256 instructions (`TICK_INSNS`).
- **User notification.** A filter installed with `SECCOMP_FILTER_FLAG_NEW_LISTENER` returns a descriptor. `SECCOMP_RET_USER_NOTIF` puts the call to sleep until a holder of the descriptor answers with a value, an error or "continue", or puts a descriptor into the thread's table (`SECCOMP_IOCTL_NOTIF_ADDFD`; not an epoll descriptor). The last close answers every waiting and later call with `ENOSYS`. As on Linux "continue" is no security boundary.
- The reason of a `SIGSYS` that ends a program is in its core file.

## Landlock

With `landlock=on` a program can take rights to files away from itself and its children, without privilege: `landlock_create_ruleset`, `landlock_add_rule`, `landlock_restrict_self`, ABI 1 (the thirteen rights to files).

A confined thread goes its own way through `open`, `execve`, `mkdir`, `mknod`, `symlink`, `link`, `unlink`, `rmdir`, `rename` and the bind of an `AF_UNIX` name. The path is resolved to one without links, each layer is asked about every directory from there to `/`, and the operation runs on that path without following a link. memfds, pipes, sockets and namespaces are free. Mount calls fail with `EPERM`, `open_by_handle_at` with `EACCES`, and the access gate refuses a look into a process that is less confined.

The path may lead elsewhere between the check and the operation. So the check notes the inodes from the root of the volume to the object, and the file system's own walk for the operation must find the same ones. Otherwise nothing is changed and the call begins again, and after 1000 tries it fails with `EACCES`.

Different from Linux: a removed file cannot be opened again through `/proc/self/fd`; a file system on which a rule names a directory cannot be unmounted while the ruleset or a confined process exists; `O_RDONLY|O_TRUNC` through `/proc/self/fd` is refused.

## chroot and the void root

`chroot(2)` needs `CAP_SYS_CHROOT` in the caller's user namespace. A `chroot` to anything under `/proc` (Firefox uses `/proc/self/fdinfo`) leads to an empty, read-only directory: lookups fail, `..` stays, and descriptors that are already open keep working.

## Firefox's content sandbox

Firefox's sandboxes (content, GMP, RDD, socket, utility) are on by default; `LEANDROS_FIREFOX_SANDBOX=0` in `firefox.sh` turns them off. Each child gets user and network namespaces (content, utility and socket processes also an IPC namespace), the void root and a seccomp filter. The parent and the fork server are not sandboxed, by Firefox's design. [`ffsandbox.py`](../../.claude/skills/run-leandros/ffsandbox.py) prints `Seccomp`, `NoNewPrivs`, root and namespaces per process and fails unless every child has `Seccomp: 2`.

## Limitations

- Process and inotify limits are charged per host uid, not up the tree of user namespaces.
- `CLONE_NEWTIME` is not supported, and `keyctl` is `ENOSYS`.
- podman uses the `vfs` storage driver by default, although overlayfs can be mounted in a user namespace ([overlay](../design/overlay.md)).
- Without `vfs.mnttree=1`: in a copied mount namespace, an overlay that namespace 0 mounted inside a tmpfs or another overlay stays reachable by path after its copy is unmounted there (`mountopt` prints it as known).

## Tests

| Area | Tests |
|---|---|
| Namespaces, ids, quota, capabilities | `nstest`, `idmaptest`, `captest`, `chroottest` |
| PID namespaces | `nstest`, `forktest`, `sigtest` |
| Mount namespaces | `mnttest`, `mountopt`, suite `mnttree` (the other setting of `vfs.mnttree`), `oomtest mntgrow` |
| Landlock | suite `landlock` |
| seccomp | suite `seccomp` |
| cgroups, device programs | `cgtest`, `bpftest` |
| Firefox sandbox | `ffsandbox.py` |

## See also

- [../userland/containers.md](../userland/containers.md): rootless `podman`
- [../servers/security.md](../servers/security.md): accounts, credentials, file permissions
- [../servers/networking.md](../servers/networking.md#network-namespaces): interfaces, veth, bridges and NAT per namespace
- [../servers/vfs.md](../servers/vfs.md): the mount tables of namespace 0
- [processes.md](processes.md): `clone` flags
