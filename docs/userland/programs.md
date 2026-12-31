# Programs

What is in the image and where it comes from: the in-tree programs under
[userland/](../../userland/), the shells, the ported utilities and the applications. The
test programs that also live in `userland/` are in
[../development/testing.md](../development/testing.md).

## In-tree programs

Most link `leandros-libc` and are static ([libc.md](libc.md)).

| Program | Description |
|---|---|
| `init` | PID 1: mounts the root, supervises the logins and services, shuts the machine down ([below](#init)) |
| `login` | the text login ([below](#login-and-accounts)) |
| `greeter-launch` | becomes the `cosmic-greeter` account and starts the greeter ([../desktop/login.md](../desktop/login.md)) |
| `sshd` | the SSH server, `/usr/sbin/sshd` ([below](#sshd)) |
| `poweroff` / `reboot` / `halt` | one program. It asks init for an orderly shutdown over `/run/user/initctl`; a normal user with a session bus goes through login1 (`leandros-sysbus power`). `-f` syncs and calls `reboot(2)` directly (root only, also the fallback when init does not answer). On the Pi 5, `reboot N [tryboot]` chooses the boot partition for one boot, and `tryboot`, `tryboot-commit`, `tryboot-hold`, `tryboot-release` drive the firmware's trial boot |
| `mount` / `umount` / `fstab` | `mount` follows mount(8): `/etc/fstab` with its options, `-a` (`-t`, `-O`), `remount`, `/sbin/mount.<type>` helpers (`-i` skips them), loop devices, exit codes 1/2/32/64; without arguments it lists the mounts. Devices also by `LABEL=`, `UUID=` and `PARTUUID=`; with `nofail` a missing one is no failure. `nodev`, `noexec`, `nosuid` and `ro` are flags of the mount. Options are parsed in [`lib/mntopts`](../../lib/mntopts), which init uses too |
| `ps` | process status from `/proc`, as procps ([below](#ps)) |
| `w`, `users`, `lastlog`, `utmpd` | login records ([below](#utmpx)) |
| `lsblk` / `lspci` / `lsusb` | device lists; `lsusb --summary` is what init prints above the login prompt |
| `dmesg`, `meminfo` | the kernel log; one line of memory totals |
| `kmod`, `modprobe`, `rmmod`, `insmod`, `lsmod`, `modinfo`, `depmod` | Linux-compatible module tools, one program; `kmodctl` is the older front end ([../kernel/modules.md](../kernel/modules.md)) |
| `kexec`, `espctl` | starts another kernel (`kexec_file_load`); kernel updates on the EFI system partition with a trial entry that falls back by itself |
| `netctl`, `ping`, `wifiscan`, `brcmfctl` | network configuration ([../servers/netctl.md](../servers/netctl.md)); ICMP echo (a raw socket as root, a ping socket otherwise); WLAN scripts |
| `btd`, `btctl`, `bthid` | Bluetooth ([../servers/bluetooth.md](../servers/bluetooth.md)) |
| `wdtd`, `klogpersist` | feeds `/dev/watchdog`; copies the kernel log to `/var/log/klog.persist` |
| `loadkmap` | loads a console keymap (kbd's `loadkeys -b` format); init runs it for `KEYMAP=` in `/etc/vconsole.conf` ([ports/kbd-keymaps](../../ports/kbd-keymaps/README.md)) |
| `aplay` | plays WAV, MIDI or a test tone on the kernel's audio device; `EBUSY` while PipeWire holds it ([../audio.md](../audio.md)) |
| `grep`, `egrep`, `fgrep` | a front end to ripgrep ([`userland/grep`](../../userland/grep)) with GNU grep's options and exit codes (`-c` prints `0` when nothing matches, `-h` leaves file names out) |
| `xattr-util`, `tput`, `serrx` | extended attributes and POSIX ACLs; terminal capabilities; receives a file over the serial console |
| `dbusprobe` | a raw D-Bus client for tests of busd's activation (for scripts there is `busctl`) |
| `shadowfix` | repairs `/etc/shadow` at boot ([../desktop/login.md](../desktop/login.md#real-linux-pam)) |
| `ec2init` | first boot on EC2 ([below](#ec2init-ec2-first-boot)) |
| `leandros-install` | the installer backend ([installer.md](installer.md)) |
| `claude`, `alpine-run` | start a program inside the Alpine root `/opt/alpine` ([ports.md](ports.md#the-claude-code-cli)) |
| `shell`, `hello` | the first built-in shell, kept as a fallback; a minimal example |

### init

[userland/init](../../userland/init/src/main.rs) is a `no_std` program on leandros-libc.
At boot it mounts the f2fs root (`root=`, `rootwait=<seconds>`; `root.fail=reboot`
restarts instead of waiting when there is no root), `pivot_root`s into it and mounts
`/etc/fstab` in the order of the file, with its options (not `noauto`, swap and
`_netdev`; the options of the `/` line by a remount). It applies `/etc/vconsole.conf`,
runs `shadowfix`, creates `/run/user/<uid>` (0700) for every account, starts the
services and then supervises:

- **the graphical login**, `/bin/sh /bin/greeter-real`, unless `/etc/leandros/text-login`
  exists or greetd is absent. Its output goes through a logger child to
  `/var/log/greetd.log` (four boots, 4 MiB each). Restarts wait 3, 6, 12, 24, then 30 s,
  go back to 3 s once a login has stayed up for 60 s, and stop after 20 short runs in a
  row. Exit status 78 means "no GPU renderer": init says so once and stops
  ([../desktop/login.md](../desktop/login.md#when-the-greeter-dies-young));
- **the serial getty** on `ttyS0`;
- **text logins on `/dev/tty2` to `/dev/tty6`**, each in a session of its own with the VT
  as controlling terminal. At the end of a login session the terminal is hung up
  (`vhangup`), so nothing of the old session keeps it.

| Kernel command line | Effect |
|---|---|
| `init.shell=1` | a root shell when `/bin/login` cannot be started (to repair an image); without it the getty tries again |
| `svc=0` | no runit; init starts the daemons itself |
| `sshd=0`, `dbus=0`, `udev=0` | that service stays off |
| `bt=0`, `bthid=0`, `klog.persist=0`, `wdt.user=0`, `espctl=0` | that daemon or boot step stays off |
| `dm.precheck=0` | init does not check the GPU before it starts the graphical login |

**Shutdown.** A request is one line (`poweroff`, `reboot` or `halt`) on the socket
`/run/user/initctl`, authorised from the peer's credentials
([../desktop/session.md](../desktop/session.md#shut-down-and-restart)). init serves the
socket without waiting for a client and takes at most two waiting connections of one
user. `session <pid>` on the same socket asks whether a process belongs to the active
local session (`ok` or `denied`); the polkit service uses it. Ctrl-Alt-Del on a text
console (`SIGINT` to init) restarts the machine, and `SIGUSR2` from the kernel (critical
temperature or battery) powers it off.

**Critical battery.** init reads `/sys/class/power_supply` every 2 s and powers the
machine off 20 s after the charge reaches 5 %, unless a charger comes back
([../desktop/session.md](../desktop/session.md#battery-levels)). It works with nobody
logged in and without a desktop.

**Memory guard.** init samples `MemAvailable` every 2 s, and every 250 ms near the floor
of max(96 MiB, RAM/10) or when it falls fast. When it stays below the floor for a second,
init kills the process with the most resident memory and page tables on the graphical
side, as the kernel's OOM killer and systemd-oomd would. Never killed: init, the serial
and VT sessions, the logger, sshd and the shell of a remote login (up to 64 MiB; what
that shell starts is a candidate). The compositor and greetd's worker go last. After a
kill, by the guard or by the kernel, the victim gets 2 s to return its memory. After
three victims in one episode init kills greetd, which takes the whole session down and
brings a new login. When to act is in `memguard.rs` (host tests); suite `memguard`.

### Service supervision

init starts runit (Alpine's `runsvdir`) on `/etc/service`
([userland/svc/service](../../userland/svc/service/)):

| Service | State |
|---|---|
| `sshd`, `utmpd`, `dbus`, `udevd`, `bthid`, `netctl-watch` (stamps Wi-Fi connects) | on |
| `btd`, `klogpersist`, `wdtd` | started by init (`btd` when `/dev/hci0` appears; the other two exit when there is nothing to do); removing their `down` file hands them to runit |
| `dnsmasq`, `chronyd`, `tailscaled` | in every image and off: nothing runs, listens, sets the clock or writes `/etc/resolv.conf` |
| `netlog`, `farm-resume` | off; for the test farm |

A `down` file in a service directory keeps the service off. `sv up /etc/service/chronyd`
starts one until the next boot, `sv down` stops it, and removing the `down` file starts it
at every boot. init starts a daemon itself only when runit does not own it (no runit,
`svc=0`, or a `down` file). The configuration of the network services is Alpine's:
`/etc/chrony/chrony.conf`, `/etc/dnsmasq.conf`, `/etc/dnsmasq.d/*.conf`; `tailscaled`
runs with userspace networking and sends no logs to Tailscale. Suite `svc`.

### sshd

[userland/sshd](../../userland/sshd/src/main.rs) is built on
[russh](https://github.com/warp-tech/russh) 0.64 (tokio, static musl). It listens on
`0.0.0.0:22` and `[::]:22` and logs to `/var/log/sshd.log`. runit starts it unless
`/etc/ssh/sshd_not_to_be_run` exists or the kernel command line has `sshd=0`. An ed25519
host key is made at the first boot (`/etc/ssh/ssh_host_ed25519_key`).

**Processes.** The listener only accepts. It starts `sshd -R` once per connection, so a
crash ends one connection only. Each connection is a root monitor and an unprivileged,
chrooted net child under seccomp ([../design/sshd-privsep.md](../design/sshd-privsep.md));
`ps` shows `sshd-preauth` until the client has authenticated and `sshd-net` after. The
monitor can trust the child because every public-key login is verified again against the
session id that the host key signed (the vendored russh, `userland/sshd/vendor/russh`,
see its `LEANDROS-PATCH.md`). The listener enforces `MaxStartups` and ends a process that
is still unauthenticated 2 s after `LoginGraceTime`.

**Authentication.**

- Passwords are checked against `/etc/shadow` (`$6$` sha512-crypt) as `/bin/login` checks
  them; `keyboard-interactive` asks one hidden `Password:` with the same checks. sshd does
  not use PAM.
- Public keys come from `~/.ssh/authorized_keys`, with OpenSSH's ownership and mode
  checks. Key files are opened as the user and must be regular files of at most 1 MiB.
- root may log in with a key, not with a password (`PermitRootLogin prohibit-password`).
  Empty passwords, locked accounts and `false`/`nologin` shells are refused. SHA-1
  `ssh-rsa` signatures are refused; use `rsa-sha2-256` or `rsa-sha2-512`.
- **Development passwords.** A password equal to the user name is accepted only in an
  image built for a virtual machine (`DevPasswordAuthentication local`, the default):
  `build-all.sh` marks its QEMU image with `leandros.vmimage=1` on the kernel command
  line. USB, Raspberry Pi and EC2 images and installed systems have no mark; there, use a
  key or set a password.
- Key options enforced: `from=`, `command=`, `no-pty`, `no-port-forwarding`, `restrict`,
  `permitopen=`, `permitlisten=`, `expiry-time=`, `environment=` (with
  `PermitUserEnvironment yes`). A line with any other option is skipped.
- **User certificates** (`ssh-*-cert-v01@openssh.com`; ed25519, ecdsa, rsa) are accepted
  when signed by a CA in `TrustedUserCAKeys` or by a `cert-authority` key in
  `authorized_keys`. Checked: signature, validity, principals (a certificate without any
  is refused), `force-command` and `source-address`; any other critical option refuses
  the login.

**`/etc/ssh/sshd_config`** takes a subset of OpenSSH's keywords. A changed file takes
effect with the next connection; `sshd -t` checks the file and the key.

| Group | Keywords |
|---|---|
| Listening | `Port`, `ListenAddress`, `HostKey` |
| Authentication | `PermitRootLogin`, `PasswordAuthentication`, `PubkeyAuthentication`, `PermitEmptyPasswords no`, `AuthorizedKeysFile`, `MaxAuthTries`, `DevPasswordAuthentication` |
| Limits | `LoginGraceTime` (`90`, `2m`, `1h30m`), `MaxStartups` (`start:rate:full`, default `10:30:100`) |
| Who may log in | `AllowUsers`, `DenyUsers`, `AllowGroups`, `DenyGroups` (patterns, `USER@HOST`, CIDR) |
| Certificates | `TrustedUserCAKeys`, `AuthorizedPrincipalsFile`, `AuthorizedPrincipalsCommand`, `AuthorizedPrincipalsCommandUser`, `RevokedKeys` (a list or a KRL) |
| Sessions | `ForceCommand` (`internal-sftp` allows only sftp), `Subsystem sftp`, `SetEnv`, `PermitUserEnvironment` (default `no`) |
| Forwarding | `AllowTcpForwarding yes\|all\|no\|local\|remote`, `DisableForwarding`, `AllowStreamLocalForwarding`, `StreamLocalBindMask`, `StreamLocalBindUnlink` |
| `Match` | criteria `User`, `Group`, `Address`, `LocalPort`, `all`; a matching block overrides the global section, and among matching blocks the first value of a keyword counts |

A keyword that sshd does not implement is logged and ignored only when ignoring it lets
nobody in (`X11Forwarding`, `UsePAM`, `Banner`, `Ciphers`, …). With an unknown keyword, or
one that restricts access and is not implemented (`AuthenticationMethods`,
`ChrootDirectory`, `PermitTTY no`, an `Include` that names a file), sshd runs but refuses
every login, or inside a `Match` block those the block applies to, and names the line on
the console and in the log. A value of `LoginGraceTime`, `MaxAuthTries` or `MaxStartups`
that cannot be read is logged and the default stays.

**Sessions.** Each session is a child process that calls `setsid`, takes its pty as
controlling terminal, sets groups and ids, reads the ids back and checks that `setuid(0)`
fails before it execs.

- A shell gets a `/dev/ptmx` pty; a command runs as `shell -c cmd` on pipes.
- `sftp` and `scp` use Alpine's `/usr/lib/ssh/sftp-server`.
- The environment is `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `XDG_RUNTIME_DIR`,
  `SSH_CLIENT`, `SSH_CONNECTION`, `SSH_TTY`, `TERM` and the locale variables of the
  client; then, in OpenSSH's order, a key's `environment=`, `~/.ssh/environment` and
  `SetEnv`.
- `ssh -L` connects from the server; `ssh -R` listens on the server's loopback only.
- When a client disconnects, the session's process group gets `SIGHUP`.

### login and accounts

`mkfs-f2fs-populated.py` provisions two accounts with `/bin/brush` as shell:

| User | Password | uid | Home | Groups |
|---|---|---|---|---|
| `root` | `root` | 0 | `/root` | |
| `leandro` | `leandro` | 1000 | `/home/leandro` | `wheel`, `audio`, `video`, `input`, `netdev`, `bluetooth` |

and the system accounts (`cosmic-greeter` 990, `messagebus` 106, those of the network
services). `/etc/shadow` holds sha512-crypt `$6$` hashes (`rounds=65536`), verified by
[`lib/shadowhash`](../../lib/shadowhash/shadowhash.rs) in `login` and sshd and by
`pam_unix` for sudo, su and greetd. There is no `passwd(1)`.

`login` reads the name and password, sets the groups of the account, drops to it with
`setresgid` and `setresuid`, sets `XDG_RUNTIME_DIR`, records the login and execs the
shell. A damaged shadow line counts as a locked account. More in
[../servers/security.md](../servers/security.md).

### ps

`/bin/ps` ([`userland/ps`](../../userland/ps)) reads only `/proc` and follows procps:

| Form | Shows |
|---|---|
| `ps` | processes on the caller's terminal with the caller's effective uid: `PID TTY TIME CMD` |
| `ps -e`, `-A`, `ax`, `-ax` | every process |
| `ps -a` | every process with a terminal, except session leaders |
| `ps -d` | every process except session leaders |
| `ps a` / `ps x` | BSD: every process with a terminal / the caller's own processes |
| `ps -f`, `-ef` | `UID PID PPID C STIME TTY TIME CMD` |
| `ps aux` | `USER PID %CPU %MEM VSZ RSS TTY STAT START TIME COMMAND` |
| `ps -l` | long format |
| `ps -o pid,comm,args=CMD` | chosen columns; `=` renames a header |
| `ps -T`, `-L` | one row per thread |
| `--no-headers`, `h` | no header line |

Selectors combine as a union: `-p pid,…`, `-u`/`-U user|uid`, `-g`, `-G`, `-C comm`,
`-t tty`. START and STIME are UTC; COMMAND is the real argv, or `[comm]` for a kernel
thread. The `/proc` side is in [../servers/vfs.md](../servers/vfs.md).

### utmpx

Login records use musl's `struct utmpx` (400 bytes), so Alpine's busybox `who` and `last`
read them. The shared writer is `lib/utmpx/utmpx.rs`.

| File | Content | Reader |
|---|---|---|
| `/run/utmps/utmp` | current sessions; emptied at boot | `who`, through `utmpd` (the `utmps` protocol on `/run/utmps/.utmpd-socket`) |
| `/var/log/wtmp` | history, append-only | `last` |
| `/var/log/lastlog` | one record of 292 bytes per uid | `lastlog` |

Writers: init (boot, and the end of a session when it reaps the session leader), `login`
(console and VT logins), sshd (pty sessions, with the client's address) and greetd's
session worker. `su` and `sudo` write nothing, as on Linux.

| Program | Output |
|---|---|
| `users` | the names of the logged-in users |
| `w [-h] [user]` | uptime and load, then `USER TTY FROM LOGIN@ IDLE WHAT` |
| `lastlog [-u user]` | `Username Port From Latest` for each account |

Writers take an exclusive `flock` on utmp. Suite `utmp` (`utmptest`) runs 20 logins at
the same time through the writer and checks records and readers.

### ec2init (EC2 first boot)

`/bin/ec2init` ([userland/ec2init](../../userland/ec2init/ec2init.c)) is started in the
background by init at every boot and exits at once unless this is EC2: the kernel command
line has `ec2=1` or the DMI vendor contains "Amazon". On EC2 it waits for the network,
gets an IMDSv2 token from the instance metadata service and, once per instance id
(`/var/lib/ec2-init/instance-id`):

- appends the instance's public key to `~/.ssh/authorized_keys` of `root` and `leandro`;
- sets the hostname from `local-hostname` (also in `/etc/hostname`);
- with `ec2init.userdata=1`, saves and runs `user-data` when it starts with `#!`.

| Kernel command line | Effect |
|---|---|
| `ec2init=0` | off |
| `ec2init.wait=N` | seconds to wait for the network (default 90) |
| `ec2init.endpoint=HOST:PORT` | another metadata address than 169.254.169.254:80; also counts as "this is EC2" |

It never blocks the boot; a failed step leaves no stamp, so the next boot tries again.

## Shells

[brush](https://github.com/reubeno/brush), a bash-compatible shell in Rust, is `/bin/brush`
and `/bin/sh`: the login shell of every account and the interpreter of every script. It
has job control (`^Z`, `fg`, `bg`, `jobs`, `kill %n`, `cmd &` with a real `$!`, `wait
PID`). It is a pinned upstream commit plus the patches in `ports/brush`
([ports.md](ports.md#brush)). One behaviour shapes the scripts of this tree: brush's
search for a program does not go on from one `PATH` entry to the next (`/usr/bin`, then
`/bin`), so scripts name programs by absolute path.

`userland/shell` is the first shell, kept as a minimal fallback on leandros-libc.

## Ported utilities

| Program | Source | Notes |
|---|---|---|
| coreutils (`ls`, `cat`, `cp`, `mv`, `rm`, `id`, `env`, …) | [uutils/coreutils](https://github.com/uutils/coreutils), sibling `../coreutils` | one static program built with upstream's `feat_os_unix_musl`; every command is a hard link. `sync FILE` syncs just that file (a local patch; suite `syncfile`) |
| `btm` | sibling `../bottom-leandros` | system monitor |
| `rg`, `git`, `less`, `nano`, `sftp-server` | Alpine packages | also linked into `/bin`, because the console login's `PATH` is `/bin`; `/etc/gitconfig` sets `core.editor = nano` |
| `ss`, `ethtool`, `iw`, `nft` | Alpine packages | sockets, link settings, Wi-Fi and the firewall as the Linux tools show them |
| `su`, `sudo` | [ports/sudo-rs](../../ports/sudo-rs/README.md) | sudo-rs, set-user-ID root; `/etc/sudoers` lets `root` and `%wheel` run anything ([security](../servers/security.md#su-and-sudo)) |
| `busctl`, `pkcon` | [ports/sysbus](../../ports/sysbus) | D-Bus calls from scripts; the PackageKit client |
| `apk` | [ports/apk](../../ports/apk/) | Alpine's package manager on the running root ([ports.md](ports.md#live-root-apk)) |
| `who`, `last`, `eject`, `adduser`, … | Alpine `busybox-static` | `/bin/busybox.static <command>`; `eject` (for udisks2) and the `adduser` family (for package scripts) have links |
| `mkfs.fat`, `mkfs.xfs`, the e2fsprogs tools | Alpine `dosfstools`, `xfsprogs`; `e2fsprogs-leandros` | formatters, and the ext4 tools the installer's shrink uses |
| `gpuprobe` | [ports/gputests](../../ports/gputests) | reports what the GPU offers; `/bin/gpu-env` decides the renderer from it |
| `kmscube`, `disktester` | Alpine package; sibling `../disks-rs` | a KMS/GL smoke test; AerynOS's provisioning tester |

Scripts that run in the guest may rely on `grep` and `sed` (Alpine's GNU sed, checked by the
`coreutils` suite), but not on `awk`.

## Applications

| Program | What | Page |
|---|---|---|
| COSMIC | the desktop | [../desktop/README.md](../desktop/README.md) |
| `greetd`, `fakegreet` | the login daemon and its test harness | [../desktop/login.md](../desktop/login.md) |
| `busd`, `leandros-sysbus`, xdg-desktop-portal, PipeWire | session services | [../desktop/session.md](../desktop/session.md) |
| `firefox` | Firefox from Alpine | [ports.md](ports.md#firefox) |
| `doom`, `mame` | games | [ports.md](ports.md#doom), [ports.md](ports.md#mame) |
| `podman` | containers, root and rootless | [containers.md](containers.md) |
| `flatpak` | sandboxed applications | [../desktop/flatpak.md](../desktop/flatpak.md) |

## Code

| Where | What |
|---|---|
| [userland/Cargo.toml](../../userland/Cargo.toml) | the workspace and its members |
| [scripts/build-userland.sh](../../scripts/build-userland.sh) | the build, and which programs link musl |
| [scripts/build-all.sh](../../scripts/build-all.sh) | sibling and port builds |
| [scripts/mkfs-f2fs-populated.py](../../scripts/mkfs-f2fs-populated.py) | what is installed where, accounts, hard links |

## See also

- [README.md](README.md), [libc.md](libc.md), [ports.md](ports.md)
- [../getting-started/logging-in.md](../getting-started/logging-in.md)
- [../development/testing.md](../development/testing.md)
