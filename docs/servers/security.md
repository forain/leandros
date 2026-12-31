# Users, credentials and permissions

LeandrOS runs real multi-user sessions: accounts in `/etc/passwd`, `/etc/group` and a hashed `/etc/shadow`, logins that drop privilege with real `setresuid`/`setresgid`/`setgroups`, filesystem permissions and POSIX ACLs enforced on every path operation through one evaluator, and Linux's privilege rules on signals, process groups, devices, ports and system calls. This page describes that model and lists where it is still thinner than Linux ([Open gaps](#open-gaps)).

## Accounts

The image builder ([`scripts/mkfs-f2fs-populated.py`](../../scripts/mkfs-f2fs-populated.py)) seeds:

| Account | uid:gid | Home | Shell | Password | Supplementary groups |
|---|---|---|---|---|---|
| `root` | 0:0 | `/root` | `/bin/brush` | `root` | — |
| `leandro` | 1000:1000 | `/home/leandro` | `/bin/brush` | `leandro` | `wheel` (10), `audio` (29), `video` (44), `input` (104), `netdev` (108) |
| `cosmic-greeter` | 990:990 | `/home/cosmic-greeter` | `/bin/false` | none (cannot log in) | `video`, `input` |

Groups give the desktop session its rights without making it root. Group numbers follow Debian's.

| Group | gid | Gives |
|---|---|---|
| `wheel` | 10 | `sudo` |
| `audio` | 29 | `/dev/pipewire` |
| `video` | 44 | the DRM primary node, `/dev/fb0`, and writing `backlight/*/brightness` ([vfs.md](vfs.md#synthetic-sys)) |
| `input` | 104 | evdev nodes |
| `netdev` | 108 | changing the network through `/dev/netctl` (`root:netdev 0664`); everybody else reads only ([netctl.md](netctl.md#permission-model)) |
| `bluetooth` | 112 | `btd.sock` and `bthid.connect` (`root:bluetooth 0660`); `leandro` is a member ([bluetooth.md](bluetooth.md)) |

These are development credentials, well known by design; [Logging in](#logging-in) says where they work over SSH. `cosmic-greeter` is a system account below `UID_MIN`, so the greeter does not offer it as a login choice, and its `/bin/false` shell excludes it a second, independent way.

### /etc/shadow

`/etc/shadow` is mode `0600`. The hash format is sha512-crypt, `$6$[rounds=N$]<salt>$<hash>`; the image builder writes `rounds=65536`. A legacy `$sha256$<salt>$<hex>` field still verifies in `/bin/login` and sshd, which rewrite it as `$6$` on the next successful login. There is no `passwd(1)`.

Who verifies a password:

| Program | Through |
|---|---|
| `/bin/login`, sshd | [`lib/shadowhash`](../../lib/shadowhash/shadowhash.rs), without libc `crypt` and without PAM |
| sudo, su, greetd | real Linux-PAM: `pam_unix` and its helper `unix_chkpwd` ([su and sudo](#su-and-sudo)) |

**A record must be what musl's `getspnam` accepts**: exactly nine fields, digits or nothing in the numeric ones, a final newline and no CR. Otherwise `unix_chkpwd` reports "cannot retrieve authentication info". The image builder writes such records, and init runs [`shadowfix`](../../userland/shadowfix/src/main.rs) at every boot (10 s limit) to repair a file that does not conform:

- it pads short records, fixes a missing newline or a CR, and drops empty extra fields;
- it replaces a `$sha256$` development hash that verifies against its account's own name by a `$6$` one of the same password, because PAM cannot verify `$sha256$`;
- it adds a `name:*::0:99999:7:::` record (no password, not locked, so key logins work) for a passwd account without one;
- it never adds a root record or locks root, refuses an empty or root-less file, and reports a record it cannot repair without touching it.

**`unix_chkpwd` is set-user-ID root** (`4755`), because `/etc/shadow` is `0600 root:root`. Alpine ships it `2755 root:shadow` for a shadow file that this group may read. The image's package `linux-pam-leandros` installs it with the right mode, and init sets the mode again at every boot in case an `apk upgrade` brought Alpine's back.

## Logging in

There are four ways in. init ([`userland/init`](../../userland/init)) starts and restarts the first three; [../getting-started/logging-in.md](../getting-started/logging-in.md) describes them from the user's side.

- **Serial getty** — `/bin/login` on the console in a fresh session. It reads `/etc/passwd` and `/etc/shadow`, verifies the password, parses `/etc/group` member lists and calls `setgroups` (initgroups without a libc), then `setresgid` and `setresuid`, and execs the account's shell. The test harness logs in this way.
- **Text VTs** — the same `/bin/login` on `/dev/tty2..6` ([tty-and-vt.md](tty-and-vt.md#virtual-terminals)), with `setsid` and `TIOCSCTTY`.
- **Graphical login** (the default) — `greetd` runs `cosmic-comp` in kiosk mode **as root**, whose child `/bin/greeter-launch` looks up `cosmic-greeter`, `setgroups`/`setresgid`/`setresuid`s to it, **reads `getuid()` back** to prove the drop, and execs `cosmic-greeter`. Authentication crosses greetd's IPC to its session worker, which uses real Linux-PAM (`/etc/pam.d/greetd` includes Alpine's `base-auth`) and starts the session entirely as the user. A launcher that reports a drop it did not perform would produce a login screen indistinguishable from a correct one, which is why the uid is checked. Details: [../desktop/login.md](../desktop/login.md).

`touch /etc/leandros/text-login` disables the graphical login.

**SSH** is the fourth. `/usr/sbin/sshd` listens on port 22 from boot; its configuration and options are in [../userland/programs.md](../userland/programs.md#sshd).
- It checks passwords against the same `/etc/shadow` hash as `/bin/login`, and keys against `~/.ssh/authorized_keys`. Beyond that it supports `AuthorizedPrincipalsFile`, `RevokedKeys` (a plain list or a binary KRL) and `Match` on `Host`, `LocalAddress`, `LocalPort` and `RDomain`.
- The login's utmp record is written in the child before it execs, as OpenSSH does, so `w` and `who` in the first command see the session, and a failed exec leaves no stale row.
- It allows root to log in with a key but not with a password.
- It forwards TCP (`-L`, `-R`) unless the key line has `no-port-forwarding`/`restrict`; `permitopen=`/`permitlisten=` restrict the destinations. The listener and monitor run as root, but the russh network code runs in a per-connection child (uid 22, chroot `/var/empty`, no_new_privs, seccomp allow-list) that holds no host key; see [../design/sshd-privsep.md](../design/sshd-privsep.md).
- Its children drop privilege the way `login` does (setgroups, then setresgid, then setresuid) and read the ids back.
- The development passwords above work over SSH only in the disk image `build-all.sh` makes for virtual machines (`leandros.vmimage=1` on its kernel command line), and there from every network the VM is on: with SLIRP that is only the host's loopback, with `socket_vmnet` or a bridge it is more. Change them, or disable sshd with `touch /etc/ssh/sshd_not_to_be_run`, before exposing such a VM. All other systems refuse them and need a key or a password of their own.

## su and sudo

`/bin/su` and `/bin/sudo` are [sudo-rs](../../ports/sudo-rs/README.md) v0.2.15, dynamic musl programs linked against Alpine's real `libpam.so.0` ([`scripts/lib/realpam.sh`](../../scripts/lib/realpam.sh)), installed `04755 root`. How to use them is in [../getting-started/logging-in.md](../getting-started/logging-in.md#switching-user-su-and-sudo).

- **Policy**: `/etc/sudoers` (`0440`, from [`ports/sudo-rs/data/sudoers`](../../ports/sudo-rs/data/sudoers)) grants `root` and `%wheel` everything, with `env_reset`, a `secure_path`, `env_keep` for `WAYLAND_DISPLAY`, `XDG_SESSION_TYPE`, `XDG_SESSION_DESKTOP`, `XDG_CURRENT_DESKTOP`, the locale and `TERM`/`COLORTERM`, and `timestamp_timeout=5`. One command needs no password: `leandros-pk-helper update`, which refreshes the package lists for the store; every other package change from the desktop asks for it ([flatpak.md](../desktop/flatpak.md#the-password-for-package-changes)). `wheel` is gid 10; `leandro` is its only member, so `cosmic-greeter` is refused. `/etc/shells` lists the login shells.
- **PAM**: the stacks are in [`ports/pam-rundir/data`](../../ports/pam-rundir/data) (`su`, `su-l`, `sudo`, `sudo-i`, and `leandros-packages` for package changes from the desktop: password only) and [`ports/greetd/data/pam.d-greetd`](../../ports/greetd/data/pam.d-greetd): they include Alpine's `base-auth`/`base-account`/`base-session-noninteractive`, `su` adds `pam_rootok` (a real uid of 0 needs no password), and `ports/pam-rundir/pam_rundir.c` is the provider for the `-session optional pam_rundir.so` slot, which exports `XDG_RUNTIME_DIR=/run/user/<target uid>` from `pam_open_session` when that directory exists, the job `pam_systemd` does on Linux. greetd's own session worker is `session-leandros` (utmpx records). Every other stack includes the pluggable fingerprint slot [`leandros-fprint`](../../ports/pam-rundir/data/leandros-fprint) at the top of `auth`: shipped empty (password path unchanged); [`fprint-login enable`](../../ports/pam-rundir/data/fprint-login) (root; the `fprintd` and `fprintd-pam` packages are in the image) puts a `-auth sufficient pam_fprintd.so` line there, which can only authenticate on a match and otherwise falls through to `base-auth`. `sudotest` checks this, a failing `required` module, locked accounts and `AT_SECURE` (`LD_PRELOAD` is ignored by set-user-ID programs).
- **Credential cache**: timestamp records live in `/run/user/.sudo-rs/ts` (tmpfs, so they do not survive a reboot). sudo scopes a record by the parent process and its start time, so `starttime` in `/proc/<pid>/stat` must be the real creation time.
- **Local patches** ([`ports/sudo-rs/patches`](../../ports/sudo-rs/patches)): only a standalone-workspace patch and one that makes a bare `-E` keep every caller variable under `SETENV` (`PATH` stays `secure_path`). `/var/run` is a symbolic link to `/run` (tmpfs), as on Alpine, so sudo's own paths need no patch.
- `/etc/profile` returns right after setting `PATH` and `XDG_RUNTIME_DIR` when `XDG_SEAT` is unset, so `su -` and `sudo -i` do not run the graphical session's start-up steps.

## Credentials in the kernel

- Each task carries real, effective and saved uid and gid plus up to 32 supplementary groups. All are copied by `fork` and `clone` and survive `execve`. Any new per-task security property must be added both to the task constructors and to the inheritance paths in `sched/src/clone.rs` (`fork_current`, `clone_thread`); missing the latter lets every `fork()` escape.
- `setresuid`/`setresgid` are real (musl's `setuid()` goes through them), as are `setreuid`/`setregid` with Linux's rules, `setuid`/`setgid`, `getres*id`, and `setgroups` (root only → `EPERM`; more than 32 → `EINVAL`) / `getgroups`.
- `umask` is applied kernel-side in `openat`/`mkdirat` and inherited across `fork`. When a parent directory has a default ACL the umask is *not* applied (Linux `posix_acl_create`), so it travels with the create request and each filesystem applies it through the shared `xattr::acl_create`.
- `execve` honours the set-user-ID and set-group-ID bits (and `PR_SET_NO_NEW_PRIVS`). The set-user-ID root programs in the image are `/bin/su` and `/bin/sudo` ([su and sudo](#su-and-sudo)), PAM's helper `unix_chkpwd` ([/etc/shadow](#etcshadow)) and the in-guest CLI launcher described in [../userland/ports.md](../userland/ports.md). Capabilities are real, per thread (effective, permitted, inheritable, bounding, ambient): `capset` drops take effect and are inherited, and sandbox-relevant gates (`chroot`, namespace creation, mounts, network configuration) ask `ns_capable`. Host-wide operations (module and `kexec` loading, `reboot`, setting the clock, `mknod`, block-device ioctls) ask for the matching capability in the initial user namespace (`host_capable`). File capabilities (`security.capability`) are not honoured by `execve`. See [../kernel/namespaces.md](../kernel/namespaces.md#capabilities-and-host-root).

## Filesystem permission enforcement

One evaluator decides every filesystem permission question: `xattr::may_access` / `xattr::access_check` in [`servers/xattr`](../../servers/xattr) — mode bits, the stored POSIX ACL (named users and groups, mask), supplementary groups, and the root bypass (which still requires at least one execute bit to execute). The walk that every file system shares ([fscore](fscore.md#serve-one-handler-per-mount)) and the VFS's own objects call it at every site, with credentials built by one constructor (`vfs_server::cred_of`). Because there is one evaluator, ACLs apply automatically wherever a new check is added.

| Operation | Check |
|---|---|
| Path traversal | search (`MAY_EXEC`) on every directory component, **before** the lookup, so an unsearchable directory answers `EACCES` whether or not the leaf exists (no existence leak through `ENOENT`); `ENOTDIR` for a non-directory mid-path |
| `open` | read/write per the access mode; `O_TRUNC` needs write even on an `O_RDONLY` open |
| Create (`open(O_CREAT)`, `mkdir`, `mknod`, `symlink`, `link`, AF_UNIX `bind`) | write + search on the parent, *after* the `EEXIST` probe (so `mkdir` of an existing name is `EEXIST`, not `EACCES`, as on Linux) |
| Remove (`unlink`, `rmdir`, `rename`) | write + search on each parent; the sticky rule (`EPERM` unless the caller owns the entry or the directory); write on a directory that changes parents |
| AF_UNIX `connect` | write on the socket inode |
| `chmod` | owner or root |
| `chown` | uid change root-only; gid only to a group the caller belongs to |
| `utimensat` / `utimes` / `futimesat` / `utime` | explicit times need ownership or root (`EPERM`); "now" needs write or ownership (`EACCES`) |
| `execve` | the execute bit on the final ELF or interpreter, not only on `#!` scripts |
| `access` / `faccessat` | the **real** ids, unless `AT_EACCESS` asks for the effective ones |
| `link` to another user's file | refused unless the caller could read and write it (`protected_hardlinks`), on every filesystem |
| Following a symlink that ends a path, in a sticky directory everyone may write to | only for the link's owner, or when the directory's owner made it (`protected_symlinks`); `EACCES`, for root too. `link/.` counts as ending in the link (Linux: as leading through it), because paths are normalised before the walk |
| `open(O_CREAT)` of an existing file or FIFO of another user in a sticky directory everyone (or, with 2, its group) may write to | `EACCES` unless the directory's owner owns it, for root too (`protected_regular` = 2, `protected_fifos` = 1). For a file that is bind-mounted alone the directory of its mount point counts. All four rules are switched in `/proc/sys/fs/` |
| `chmod`/`chown` of a tmpfs mount root | `EPERM` (root: a no-op only if unchanged) |

Device nodes follow udev's defaults: block devices and `/dev/loop-control` `root:disk 0660`; evdev `root:input 0660`, and for keyboards and mice the login session on screen as well, which is stricter than Linux ([../input.md](../input.md)); the DRM primary node and `/dev/fb0` `root:video 0660`; `/dev/pipewire` `root:audio 0660`; render nodes `0666`.

### Why it is built this way

- **One evaluator, not a mode check at each site.** Every path walk, create and remove asks `may_access`, with the parent directory where that is what counts. A check that only looks at an inode that exists already misses traversal and creation: any uid could then create files inside a `0700` directory.
- **Checks in the file system's walk.** Only the walk sees inodes, and it already receives the caller's pid with every request (synchronous dispatch), so it builds the caller's credentials itself when a check needs them and no message carries them.
- **The greeter has a runtime directory of its own.** init makes `/run/user/<uid>` (`0700`, owned by the account) for every passwd account, because `/run/user` is `0755 root`. The greeter phase runs in `/run/user/990`, and `greeter-launch`, still root, gives both socket nodes to the greeter's account before it drops privilege. The greeter therefore needs no access to root's runtime directory.

## Process and system privilege

Measured against a Linux host with the same test program (`userland/privtest`, which runs as a user and, as root, forks root-owned targets and then drops to uid 1000): the unprivileged results are identical to Linux's.

- **Signals**: `kill`, `tkill`, `tgkill`, `rt_sigqueueinfo`, `rt_tgsigqueueinfo` to another uid's process are `EPERM`, with Linux's `SIGCONT`-within-session exemption; `kill(-pgrp)` signals only the permitted members of a mixed group; `kill(-1)` follows `kill_something_info`; a forged `si_code` to another process is `EPERM`.
- **Process groups and sessions**: `setpgid` with Linux's checks (`ESRCH` for a non-child, `EPERM` across sessions or for a session leader); `getsid(pid)` reports the target's session.
- **Scheduling and limits**: `setpriority` on another uid is `EPERM`, lowering nice is `EACCES` (`RLIMIT_NICE` defaults to 0); `sched_setscheduler` to FIFO/RR needs `RLIMIT_RTPRIO` or root; `sched_setaffinity` on another uid is `EPERM`; `setrlimit`/`prlimit` keep per-process limits (fork-inherited, kept over exec), refuse raising a hard limit, and refuse touching another uid's limits. `NOFILE`, `NPROC` (not for root), `FSIZE`, `CPU`, `AS`, `DATA`, `STACK`, `NICE` and `RTPRIO` are enforced; see [Open gaps](#open-gaps) for the rest.
- **System calls reserved to root**: `mount`, `umount2`, `pivot_root`, `chroot`, `sethostname`, `setdomainname`, `settimeofday`/`clock_settime`, `reboot`, `acct`, `vhangup`, `swapon`/`swapoff`, module and `kexec` loading, `iopl`/`ioperm` (x86-64) are `EPERM` for others.
- **Network**: binding a port below 1024 is `EACCES`; `SOCK_RAW` is `EPERM` (ping uses an ICMP datagram socket).
- **`/proc/<pid>/status`** reports the real `Uid` and `Gid` lines, which is how to check that every component of a session runs as the user.

### chroot

`chroot(2)` is real confinement, not a path prefix. The kernel resolver anchors absolute paths at the jail root and clamps `..` at it; f2fs and tmpfs re-anchor absolute symlink targets at the jail root; dirfd paths are translated back into the jail's view. A symlink inside a jail pointing above it (`chroot /home/jail`, link → `/above`) stays inside. See [vfs.md](vfs.md#path-resolution).

### Sandboxing and containers

User, PID, mount, network, UTS, IPC and cgroup namespaces, seccomp-BPF, `no_new_privs`, non-identity uid/gid maps (default; `idmap=off` opts out) and the ptrace/dumpable gate for `/proc/<pid>/ns` and `environ` are implemented; the model and the access rules are in [../kernel/namespaces.md](../kernel/namespaces.md). Two rules matter for this page: permission checks on a file compare the caller's capability *over the inode* in the caller's user namespace (an unmapped owner makes create `EOVERFLOW`), and `mount`, `umount2`, `pivot_root` and `chroot` need the capability over the owner of the *namespace they act on*, not just root. Do not loosen a gate to make a program run; compare with the Linux function (`ptrace_may_access`, `ns_capable`, `may_mount`) first.

### Power-off authorisation

`init` accepts `poweroff`/`reboot`/`halt` requests on a stream socket at `/run/user/initctl` (`/run/user` is a tmpfs directory only root may create entries in, so nobody can squat the name). The request is authorised from the peer's `SO_PEERCRED`: root always, anyone else only if the requesting process belongs to a local session init supervises (the graphical login, the serial login, or a text VT login) — logind's default `allow_active=yes` policy. The session's `login1` service and `/bin/poweroff`/`/bin/reboot`/`/bin/halt` ([`userland/poweroff`](../../userland/poweroff)) forward to it; the actual `reboot(2)` remains root-only. `session <pid>` on the same socket asks whether a process belongs to the active local session (`allow_active`, for the polkit service). One the desktop detached has init as its parent and counts when it is the user's and carries the login session (`/proc/<pid>/sessionid`) of one of the user's processes below the display manager; what detached itself from an ssh login carries another.

How the desktop reaches it:

- **The greeter's Restart and Shut down buttons.** `cosmic-greeter` is built with `--features logind`, and `greeter-launch` starts it under `dbus-run-session` with `DBUS_SYSTEM_BUS_ADDRESS` set to the greeter account's own `/run/user/990/bus`, so `login1` is activated there as uid 990.
- **A user session.** COSMIC's dialog calls `login1` `PowerOff` or `Reboot`, which asks init. `poweroff` and `reboot` run by a user other than root go the same way. `leandros-sysbus power <PowerOff|Reboot|Halt|CanPowerOff|CanReboot|CanHalt>` is the command-line client.
- **Removable media.** Mounting, ejecting or switching off a removable disk through udisks2 is for processes of the active local session, by the same `session <pid>` question.

`powerctltest.py` covers power-off.

## The privilege boundary of the desktop

- **The greeter's compositor runs as root by default.** With `seat=1 greeter=user` on the kernel command line it runs as the greeter's account: its devices come from `leandros-seat` ([tty-and-vt.md](tty-and-vt.md)), and `/etc/profile` starts it through `greeter-launch --compositor`. greetd's `default_session.user` applies to the whole greeter command, which is why the boundary is a separate binary (`greeter-launch`) rather than a configuration line. The greeter client itself is uid 990.
- **The user's session runs entirely as the user**, including its own `cosmic-comp`, inside `/run/user/<uid>`; it reaches the DRM and input nodes through `video`/`input` group membership.
- The greeter cannot reach root's runtime directory or root's sockets: traversal, creation, removal and AF_UNIX `connect` are all checked.

The project's broader list of desktop limitations lives in [../desktop/limitations.md](../desktop/limitations.md).

## Open gaps

| Gap | Notes |
|---|---|
| PAM only for sudo, su and greetd | These use real Linux-PAM. `/bin/login` and sshd still verify `/etc/shadow` themselves (`lib/shadowhash`) and run no PAM account or session stack. |
| utmpx is plain files | `/run/utmps/utmp`, `/var/log/wtmp` and `/var/log/lastlog` are written directly by `login`, init, sshd and the PAM shim (all root) with no locking beyond `flock`; the `utmpd` socket accepts `putline` only from uid 0. See [../userland/programs.md](../userland/programs.md#utmpx). |
| Coarse host privilege | A few older checks still test for euid 0 in the initial user namespace instead of an individual capability ([../kernel/namespaces.md](../kernel/namespaces.md)). |
| Some rlimits only stored | `MSGQUEUE`, `LOCKS` and `RSS` can be set and read but have no effect. |
| No `passwd(1)` | Passwords are set when the image is built or by editing `/etc/shadow`. |
| Keyboard ioctls | VT keymap writes need `CAP_SYS_TTY_CONFIG`; Linux also lets the VT's controlling user write them. |
| `ptrace` is off | Answers `ENOSYS` unless the machine is started with `yama.ptrace_scope=<0-3>`. With it the access rule is Linux's, asked at attach and again for every access to memory. `process_vm_readv`/`writev` and other processes' `/proc/<pid>/mem` are behind the same switch and rule; see [../kernel/processes.md](../kernel/processes.md#ptrace). |

## Code and tests

- [`servers/xattr/src/lib.rs`](../../servers/xattr/src/lib.rs) — `Cred`, `may_access`, `access_check`, `sticky_denies`, `hardlink_denied`, `acl_create`.
- [`servers/vfs/src/lib.rs`](../../servers/vfs/src/lib.rs) — `cred_of`/`real_cred_of`, tmpfs gates, device node ownership (`dyn_dev_meta`, `blockdev_meta`), `unix_bind_node`/connect.
- [`servers/fscore/src/serve.rs`](../../servers/fscore/src/serve.rs) — the traversal checks of the shared walk (`may_search`, `may`); [`servers/f2fs/src/lib.rs`](../../servers/f2fs/src/lib.rs) — f2fs's own gates.
- [`kernel/src/syscall.rs`](../../kernel/src/syscall.rs) — credential syscalls, `exec_permitted`, `sys_faccessat`, `sys_utimensat`, the privileged-syscall checks; [`sched/src`](../../sched/src) — per-task credentials, groups, rlimits, signal permission.
- [`userland/login`](../../userland/login), [`userland/greeter-launch`](../../userland/greeter-launch), [`userland/init`](../../userland/init), [`ports/greetd`](../../ports/greetd).
- [`ports/sudo-rs`](../../ports/sudo-rs) — su and sudo; `/etc/sudoers`.
- Tests: `userland/sudotest` (as root, `leandro` and `cosmic-greeter`: ids and groups, `su -`/`-l` environments, target-password `su`, `env_reset`/`secure_path`/`-E`/`-i`/`-s`, `-S` with right and wrong passwords, `-n` with and without a cached credential, `-K`, `-l`, non-wheel denial, running from root's `0700` home, a stable `starttime`, file modes; in `--suite regress`), `userland/permtest` (traversal, creation, removal, sticky, AF_UNIX, ownership, supplementary groups, exec bit, `utimensat`, default ACLs — on f2fs and tmpfs), `userland/privtest` (the process and system privilege matrix, as root and as a user; also builds and runs on a Linux host for comparison), `userland/vfstest` (`access_real_vs_effective`, chroot confinement), `userland/nettest` (raw-socket `EPERM` as a user).

## See also

- [filesystems.md](filesystems.md#extended-attributes-and-posix-acls) — the xattr/ACL contract.
- [vfs.md](vfs.md) — where the checks sit in path resolution.
- [../desktop/login.md](../desktop/login.md) — greetd, the greeter, PAM.
- [../desktop/limitations.md](../desktop/limitations.md) — what the desktop still cannot do.
- [../kernel/processes.md](../kernel/processes.md) — credentials, chroot and priorities in the process model.
- [../kernel/namespaces.md](../kernel/namespaces.md) — user namespaces, capabilities, seccomp and the mount/PID/network namespaces.
