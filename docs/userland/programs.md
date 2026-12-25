# Programs

What is in `/bin` and where it comes from: the in-tree programs under
[userland/](../../userland/), the shells, the ported utilities, and the larger applications.
The regression-test crates that also live in `userland/` are documented with the test suites
in [../development/testing.md](../development/testing.md); they are summarised at the end of
this page.

## In-tree programs

| Program | Description |
|---|---|
| `init` | PID 1; mounts the root filesystem, supervises the graphical login, the serial getty and the VT 2..6 logins, and handles power-off ([below](#init)) |
| `login` | Authenticates against `/etc/shadow`, sets supplementary groups, drops privilege via `setresgid`/`setresuid`, sets `XDG_RUNTIME_DIR`, execs the account's shell |
| `utmpd` | Serves `/run/utmps/utmp` on `/run/utmps/.utmpd-socket` using the skarnet `utmps` protocol, which is what Alpine's busybox `who` speaks; started and respawned by init ([below](#utmpx)) |
| `greeter-launch` | `cosmic-comp`'s kiosk child: becomes the `cosmic-greeter` account, verifies the drop by reading `getuid()` back, execs the greeter ([../desktop/login.md](../desktop/login.md)) |
| `poweroff` / `reboot` / `halt` | One binary dispatching on `argv[0]` (hardlinked); asks init for an orderly shutdown over `/run/user/initctl`; `-f` does `sync` + `reboot(2)` directly (root only), and on the Pi 5 `reboot N [tryboot]` sets a one-shot boot partition (`reboot 3` = MBR partition 3, as on Raspberry Pi OS) and `tryboot`, `tryboot-commit`, `tryboot-hold` and `tryboot-release` drive the firmware trial-boot deadline, all directly without init. `-f` is also the fallback when init is unreachable. As a non-root user with a D-Bus session in the environment it execs `leandros-sysbus power`, so the request goes through login1 like `systemctl poweroff` on Linux |
| `w`, `users`, `lastlog` | utmp/lastlog readers ([below](#utmpx)) |
| `ps` | Process status from `/proc`, procps-compatible ([below](#ps)) |
| `meminfo` | One-line `sysinfo` sample of buddy-allocator total/free, so a session script can read a series rather than a point |
| `shell` | The original built-in CLI with Unix-style commands and VFS integration, on leandros-libc |
| `aplay` | Command-line audio player (WAV, MIDI, test tone); claims the single-writer audio device, so it answers `EBUSY` while a PipeWire session holds it ([../audio.md](../audio.md)) |
| `mount` / `umount` / `fstab` | Filesystem mount management. `mount` is ours (no util-linux in the image) and follows mount(8): `/etc/fstab` with its options, `-a` (`-t`, `-O`), `remount` on top of the present options, `/sbin/mount.<type>` helpers (`-i` skips them), exit codes 1/2/32/64; no arguments: the mounts with their flags. Devices also by `LABEL=` (f2fs), `UUID=` (f2fs, XFS, FAT) and `PARTUUID=`, looked up by the kernel; with `nofail` one that is not there is no failure. Options are parsed in [`lib/mntopts`](../../lib/mntopts), which `init` uses too |
| `lsblk` / `lspci` / `lsusb` | Device enumeration with real block-device capacity from the kernel's block registry; `lsusb --summary` is what init prints above the login prompt |
| `ping` | ICMP echo over the smoltcp stack: a raw socket as root, the unprivileged ICMP "ping socket" (`SOCK_DGRAM`/`IPPROTO_ICMP`) otherwise |
| `loadkmap` | Loads a console keymap (kbd's `loadkeys -b` format) into the kernel with `KDSKBENT`; init runs it for `KEYMAP=` in `/etc/vconsole.conf` ([ports/kbd-keymaps](../../ports/kbd-keymaps/README.md)) |
| `xattr-util` | Get/set/list/remove extended attributes and POSIX ACLs |
| `tput` | Terminal capability query |
| `dbusprobe` | A raw-wire D-Bus client for `ListActivatableNames`, `StartServiceByName`, implicit activation and busd's `ServiceUnknown` fast path (for scripts there is `busctl`, below) |
| `hello` | Minimal "Hello, world!" demonstration of leandros-libc |
| `leandros-install` | The privileged installer backend; the installer GUI drives it through `sudo` ([installer.md](installer.md)) |
| `sshd` | The SSH server, `/usr/sbin/sshd`, built on [russh](https://github.com/warp-tech/russh) (std + tokio, static musl). Started by runit, listens on port 22 ([below](#sshd)) |
| `dmesg`, `kexec`, `serrx` | the kernel log; loads and starts another kernel through `kexec_file_load`; receives a file over the serial console |
| `kmod`, `modprobe`, `rmmod`, `insmod`, `lsmod`, `modinfo`, `depmod` | Linux-compatible module tools, one binary; `kmodctl` is the older front end ([../kernel/modules.md](../kernel/modules.md)) |
| `espctl` | Kernel updates on the EFI system partition with a trial entry that falls back by itself |
| `wdtd`, `klogpersist` | the `/dev/watchdog` feeder; copies the kernel log to `/var/log/klog.persist` |
| `wifiscan`, `brcmfctl` | shell scripts for WLAN scans and the Pi's WLAN chip |

Most link `leandros-libc` and are static `ET_EXEC` images ([libc.md](libc.md)).

### init

[userland/init](../../userland/init/src/main.rs) is a `no_std` program on leandros-libc. At
boot it mounts the f2fs root, `pivot_root`s into it, mounts `/etc/fstab` (with its options, in the order of the file, without `noauto`, swap and `_netdev`; options of the `/` line by a remount), applies
`/etc/vconsole.conf`, seeds `/run/user/<uid>` (0700, owned by the account) for every account
in `/etc/passwd` plus `/run/cosmic-greeter`, and listens on `/run/user/initctl`. Then it
supervises:

- **the graphical login**: `/bin/sh /bin/greeter-real` (greetd and the COSMIC chain), unless
  `/etc/leandros/text-login` exists or `/bin/greetd` is absent. Its stdout/stderr go through a
  pipe to a logger child that writes `/var/log/greetd.log` and rotates it at 4 MiB (a
  `cosmic-panel` once spun on a dead Wayland connection and wrote 8.4 M lines, over a gigabyte,
  before the guest died). Respawns back off 3, 6, 12, 24, then 30 s, drop back to 3 s once a
  chain has stayed up for 60 s, and stop after 20 consecutive short-lived runs. Exit 78 from
  the launcher means "no GPU renderer": init says so once and stops respawning;
- **the serial getty** on `ttyS0`;
- **text logins on `/dev/tty2`..`/dev/tty6`**, each in its own session with the VT as
  controlling terminal, respawned like agetty, with a quick-failure cap so an unopenable node
  cannot become a fork storm.

When `/bin/login` cannot be started, the getty tries again after a few seconds. `init.shell=1` on the
kernel command line gives a root shell in that case, to repair an image.

A **memory-pressure guard** samples `MemAvailable` (every 2 s, every 250 ms when close to the
floor of max(96 MiB, RAM/10) or falling fast) and, when it stays below the floor, `SIGKILL`s
the process with the largest resident set on the graphical side — never init, the serial
and VT sessions, the logger, sshd or the shell of a remote login (up to 64 MiB; what that shell
starts is a candidate like any other), and the compositor or greetd's worker only as a last resort — as the
kernel OOM killer and systemd-oomd would. After three victims in one episode it kills greetd,
whose exit sweeps the tree and respawns the login under the usual backoff. This contains, rather
than fixes, an unbounded output queue in cosmic-session's launch-pad.

**Boot-time account repair.** Before it supervises anything, init runs `/usr/sbin/shadowfix` (10 s limit, killed on timeout; atomic and idempotent) and sets `/usr/sbin/unix_chkpwd` to `root:root 4755`, so real PAM can authenticate non-root callers ([security.md](../servers/security.md#etcshadow)). `/var/run` is an on-disk symlink to `/run` (tmpfs), as on Alpine.

**Power-off** requests arrive as one line (`poweroff|reboot|halt`) on `/run/user/initctl` and are
authorised from `SO_PEERCRED` ([../desktop/session.md](../desktop/session.md#shut-down-and-restart)).
`session <pid>` on the same socket asks whether a process belongs to the active local session (`ok` or `denied`).

### sshd

[userland/sshd](../../userland/sshd/src/main.rs) is the SSH server: russh 0.64 (ring
crypto) on tokio. The root listener only accepts: it re-execs `sshd -R` once per
connection (socket on fd 3, startup pipe on fd 4), so a crash in one connection kills only
that connection, never the listener or other sessions (and init's restart limit cannot trip).
Each connection is then split into a root monitor and an unprivileged, chrooted, seccomp'd net child (see [../design/sshd-privsep.md](../design/sshd-privsep.md)). The vendored russh (`userland/sshd/vendor/russh`, see its
`LEANDROS-PATCH.md`): the kex signature goes through a host-key signer callback that records
the session id, and every publickey/certificate login has its raw signature re-verified
against that session id (`src/userauth.rs`) before the authorized_keys check. SHA-1 `ssh-rsa` publickey signatures are refused (as OpenSSH 8.8+ does by default); use `rsa-sha2-256`/`rsa-sha2-512`. This is the
reason the monitor can trust the unprivileged child: it cannot vouch for a login the client never signed.

- **Start.** runit starts it at boot (`/etc/service/sshd`) when `/usr/sbin/sshd` exists, unless
  `/etc/ssh/sshd_not_to_be_run` exists or the kernel command line has `sshd=0`. Without runit
  init starts it itself, restarts it with a 1, 2, 4, 8, 16 s backoff and gives up after five
  exits within 60 s. It logs to `/var/log/sshd.log`.
- **Per-connection process.** `ps` shows `sshd-preauth` until the client authenticates and
  `sshd-net` after. The listener enforces `MaxStartups` (a connection counts until its
  process writes to the startup pipe or exits) and kills a process still unauthenticated 2 s
  after `LoginGraceTime`, even if it is hung. Children do not inherit the listener's fds
  (fds 3/4 are close-on-exec in the child so shells do not get them); the monitor and child
  also close every other inherited descriptor with `close_range`, and a stalled monitor is
  backstopped by the listener (measured about 5-6 MB RSS per connection, monitor plus net child;
  details in [../design/sshd-privsep.md](../design/sshd-privsep.md)).
- **Listening.** `0.0.0.0:22` and `[::]:22`. IPv6 sockets are dual-stack unless `IPV6_V6ONLY` is
  set, so the second listener is attempted too and a failure there is only logged.
- **Host key.** An ed25519 key is generated on first boot into
  `/etc/ssh/ssh_host_ed25519_key` (0600, plus `.pub`) and reused afterwards.
- **Configuration.** `/etc/ssh/sshd_config` uses an OpenSSH keyword subset: `Port`,
  `ListenAddress`, `HostKey`, `PermitRootLogin`, `PasswordAuthentication`,
  `PubkeyAuthentication`, `PermitEmptyPasswords no`, `AuthorizedKeysFile`, `MaxAuthTries`,
  `LoginGraceTime` (`90`, `2m`, `1h30m`), `PermitUserEnvironment` (default `no`), `MaxStartups` (`start:rate:full`, default `10:30:100`: unauthenticated connections beyond `start` are dropped with rising probability, all beyond `full`), `Subsystem sftp`, `SetEnv NAME=value ...` (variables set in every session; the session environment is built in OpenSSH's order: `AcceptEnv` client variables, then a key's `environment=`, then `~/.ssh/environment` (both only with `PermitUserEnvironment yes`), then `SetEnv` wins over all). `sshd -t` checks the file and the key. A value of `LoginGraceTime`, `MaxAuthTries` or `MaxStartups` that cannot be read is logged and the default stays.
  Also `AllowTcpForwarding yes|all|no|local|remote` (`local` = `-L`/`-D`, `remote` = `-R`; combined with
  the key's `no-port-forwarding`, the most restrictive wins), `ForceCommand` (wins over a key's
  `command=`; the client's command goes to `SSH_ORIGINAL_COMMAND`; `internal-sftp` allows only the sftp
  subsystem) and `TrustedUserCAKeys`. **`Match`** blocks (criteria `User`, `Group`, `Address`,
  `LocalPort`, or `all`; comma pattern lists with `*`/`?` and `!` negation, CIDR for `Address`) are
  evaluated per connection once the login name is known and may set `PasswordAuthentication`,
  `PubkeyAuthentication`, `PermitRootLogin`, `AllowTcpForwarding`, `ForceCommand`,
  `PermitUserEnvironment`, `AuthorizedKeysFile`, `DevPasswordAuthentication`, `DisableForwarding`, `RevokedKeys` and the four access lists. A matching
  block overrides the global section; among matching blocks the first value of a keyword wins.
- **Who may log in.** `AllowUsers`, `DenyUsers`, `AllowGroups` and `DenyGroups` work as in OpenSSH (`*`/`?`
  patterns, `USER@HOST` with an address pattern or CIDR, several lines add up, the lists of a matching `Match`
  block replace the global ones), and so does `DisableForwarding`. Of any other repeated keyword the first value counts.
  A keyword this server does not implement is logged and ignored only when that lets nobody in
  (`X11Forwarding`, `UsePAM`, `Banner`, `Ciphers`, ...). With an unknown keyword, or one that restricts access and is not
  implemented (`AuthenticationMethods`, `ChrootDirectory`, `PermitTTY no`, an `Include` that names a file, ...), `sshd` runs but
  refuses every login, or inside a `Match` block those the block applies to, and says the line on the console and in
  `/var/log/sshd.log`. OpenSSH does not start in that case; here a changed file takes effect with the next connection,
  without a restart. `sshd -t` prints the lines and exits with 1 (`src/access.rs`).
- **Development passwords.** A password equal to the user name is accepted only in an image built for a virtual
  machine (`DevPasswordAuthentication local`, the default). `build-all.sh` marks its QEMU disk image with
  `leandros.vmimage=1` on the kernel command line; USB, Raspberry Pi and EC2 images and installed systems have no mark,
  whatever network they are on. There, use a key or set a password.
- **User certificates.** `ssh-*-cert-v01@openssh.com` user certificates (ed25519, ecdsa, rsa) are accepted
  when signed by a CA listed in `TrustedUserCAKeys` (principal must include the login name) or by
  a `cert-authority` key in the user's `authorized_keys` (the line may carry `principals="a,b*"`,
  `from=`, `command=`, `expiry-time=`). Checked: signature, validity window, user (not host)
  certificate, principals (a certificate with none is refused), `force-command` (conflicting
  `command=` refuses) and `source-address` critical options; any other critical option refuses the
  login; without the `permit-port-forwarding` / `permit-pty` extensions those are denied. A
  `cert-authority` key itself is never a login key. `AuthorizedPrincipalsFile`, `AuthorizedPrincipalsCommand`
  (+ `AuthorizedPrincipalsCommandUser`, run as that user, tokens `%% %C %D %F %f %h %i %K %k %s %T %t %U %u`),
  `RevokedKeys` (list or KRL; KRL SHA-256 and SHA-1 fingerprint sections are honoured, signature sections are skipped as OpenSSH does) and unix-socket forwarding (`AllowStreamLocalForwarding`, `StreamLocalBindMask`,
  `StreamLocalBindUnlink`) follow OpenSSH.
- **Authentication.** Passwords are checked against `/etc/shadow` in the system's
  sha512-crypt `$6$` format (legacy `$sha256$` fields still verify and are rewritten to `$6$rounds=65536` on the next successful login, atomically via `/etc/shadow.sshd-new` + rename), as `/bin/login` checks them. `keyboard-interactive` is offered with one hidden `Password:` prompt and the same checks as `password` (sshd implements the conversation itself; it does not load `pam-leandros`). Public keys come from
  `~/.ssh/authorized_keys`, with OpenSSH's StrictModes ownership and mode checks. Key and principals files are opened with the user's identity
  and must be regular files of at most 1 MiB. Key options `from=` (globs, `!`
  negation, CIDR), `command=` (forced command; the client's command goes to
  `SSH_ORIGINAL_COMMAND`; sftp is refused), `no-pty`, `no-port-forwarding`, `restrict`, `permitopen="host:port"`, `permitlisten="[host:]port"`, `expiry-time="YYYYMMDD[HHMM[SS]][Z]"` (UTC) and `environment="N=v"` (only with `PermitUserEnvironment yes`) are
  enforced; a line with any other option is skipped, never half-applied. root may log in with a key but not with a password
  (`PermitRootLogin prohibit-password`). Empty passwords, locked (`!`) accounts and
  `false`/`nologin` shells are refused.
- **TCP forwarding.** `ssh -L` (direct-tcpip) connects from the server; `ssh -R` (tcpip-forward, port 0 allocates) listens on the server's loopback only (GatewayPorts no) and opens forwarded-tcpip channels back. `no-port-forwarding`/`restrict` refuse both; `permitopen`/`permitlisten` limit them to the listed destinations. Streamlocal (unix sockets) and `-D` dynamic forwarding clients work only as far as they use direct-tcpip.
- **Sessions.** Each session is a child process. Between fork and exec the child calls
  `setsid`, then (with a pty) `TIOCSCTTY`, then `setgroups`, `setresgid` and `setresuid`.
  It reads the ids back and checks that `setuid(0)` fails before it execs.
  - A shell gets a `/dev/ptmx` pty. It runs as a non-login shell with `argv[0]` set to its
    path, like `/bin/login`.
  - An exec request runs `shell -c cmd` on pipes, with stderr sent as extended data 1.
  - `sftp` runs Alpine's `/usr/lib/ssh/sftp-server` (from the Alpine `openssh-sftp-server` package).
    `scp` works through it.
  - The environment is `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH` (with `/usr/bin` first),
    `XDG_RUNTIME_DIR`, `SSH_CLIENT`, `SSH_CONNECTION`, `SSH_TTY`, `TERM`, and the locale
    variables the client sends.
  - It also handles window-change, signals, exit-status and exit-signal.
  - When a client disconnects, the session's process group gets `SIGHUP`.

### login and accounts

`mkfs-f2fs-populated.py` provisions two accounts, both with `/bin/brush` as shell:

| User | Password | uid | Home | Groups |
|---|---|---|---|---|
| `root` | `root` | 0 | `/root` | — |
| `leandro` | `leandro` | 1000 | `/home/leandro` | `wheel`, `audio`, `video`, `input`, `netdev`, `bluetooth` |

plus the system account `cosmic-greeter` (uid 990, shell `/bin/false`, in `video` and
`input`). The `/etc/shadow` format is sha512-crypt `$6$` (`rounds=65536`), verified by
[`lib/shadowhash`](../../lib/shadowhash/shadowhash.rs) in
[userland/login](../../userland/login/src/main.rs) and sshd, and by Alpine's `pam_unix` for sudo, su and
greetd; a legacy `$sha256$<salt>$<hex>` field still verifies in `login` and sshd and is rewritten on the
next successful login (`shadowfix` converts the development ones at boot, since PAM cannot verify
them, see [security.md](../servers/security.md#etcshadow)). There is no `passwd(1)` to change
a password.

`login` reads the username and password (without echoing itself on a pty, where the line
discipline already echoes), sets the account's supplementary groups before dropping
(`setgroups` needs root), then `setresgid` and `setresuid`, and exports `XDG_RUNTIME_DIR` as
`pam_systemd` would. More on credentials and permission enforcement:
[../servers/security.md](../servers/security.md).

## Shells

### brush

[brush](https://github.com/reubeno/brush) is the bash-compatible Rust shell and the interactive
default: `/bin/brush`, hardlinked as `/bin/sh`, the login shell of every account, and the
interpreter for every launcher script. It has working job control (`^Z`, `fg`, `bg`, `jobs`,
`kill %n`, `cmd &` with a real `$!`). It is upstream `e46b4ae` plus eight LeandrOS patches
([ports.md](ports.md#brush)). Two brush behaviours shape every script in the tree: its exec
search does not fall through `PATH` entries (`/usr/bin` → `/bin`), so scripts name binaries by
absolute path; and a background job whose first command is a builtin or a loop has no pid, as
brush runs it in-process where bash would fork.

Getting brush to run unmodified was the first large Linux-compatibility push in the kernel:
edge-triggered epoll emulation, process-directed signals, real `wait4`, `CLONE_VFORK`, AF_UNIX
semantics, stdio proxy fds, TTY job control, and a crossterm cursor-position handshake over
serial that needed ANSI sequences returned whole by `read(2)`. Those are documented where they
live ([../kernel/signals.md](../kernel/signals.md), [../kernel/event-loop.md](../kernel/event-loop.md),
[../servers/tty-and-vt.md](../servers/tty-and-vt.md)).

### shell

The original `userland/shell` predates brush and is kept as a minimal fallback on
leandros-libc.

## Ported utilities

| Program | Source | Notes |
|---|---|---|
| coreutils (`ls`, `cat`, `cp`, `mv`, `rm`, `id`, `env`, …) | [uutils/coreutils](https://github.com/uutils/coreutils), sibling `../coreutils` | One static musl multicall binary built with upstream's `feat_os_unix_musl` set (which drops `stdbuf`, the one utility that needs a cdylib); every command name is a hardlink, the list derived from the checkout's `Cargo.toml` and `src/uu`. Also installed as `/usr/bin/env`. `sync FILE` fsyncs just that file (a local patch in the sibling checkout; upstream's whole-system `sync` made fsync-heavy scripts pay for a full checkpoint), guarded by the `syncfile` suite. |
| `btm` / `bottom` | sibling `../bottom-leandros` | system monitor, static musl |
| `mkfs.fat`, `mkfs.xfs` | Alpine `dosfstools` and `xfsprogs` | vanilla packages for disks-rs ([ports.md](ports.md#disks-rs-mkfsfat-and-mkfsxfs)) |
| `disktester` | sibling `../disks-rs` | AerynOS's provisioning tester, unmodified |
| `gpuprobe` | [ports/gputests](../../ports/gputests) | reports virtio-gpu capsets and creates a real GBM + EGL context; `/bin/gpu-env` decides the renderer from it |
| `git`, `less`, `nano`, `sftp-server` | vanilla Alpine packages ([lock](../../ports/alpine/)) | Alpine's git (https through libcurl/OpenSSL), its pager, an editor (`/etc/gitconfig` sets `core.editor = nano`) and OpenSSH's sftp server. `git`, `git-upload-pack`, `git-receive-pack`, `git-upload-archive`, `less` and `nano` are also in `/bin`, because the console login's `PATH` is `/bin` |
| `su`, `sudo` | [ports/sudo-rs](../../ports/sudo-rs/README.md) | sudo-rs, set-user-ID root; `/etc/sudoers` lets `root` and `%wheel` run anything ([security](../servers/security.md#su-and-sudo)) |
| `kmscube` | vanilla Alpine package | a KMS/GL smoke test |

The image ships ripgrep as `rg` (vanilla Alpine package), and `grep`, `egrep` and `fgrep` are a thin shim over it ([`userland/grep`](../../userland/grep), host-tested); `grep -c` prints `0` (and `file:0` for every file) when nothing matches, like GNU grep, because the front end passes `--include-zero` to rg; regress checks `-c` and `-v -c` counts and the `-q`/`-l`/missing-file exit codes; `pi-sync` refuses to update a Pi root that lacks rg, grep or dmesg. `busctl` (from [ports/sysbus](../../ports/sysbus): `busctl call`, `--user`/`--system`, `-q`, the usual signature characters) is staged at `/usr/bin/busctl` and is how scripts drive login1, PipeWire's volume path and the like. `leandros-sysbus power <PowerOff|Reboot|Halt|Can*>` is the login1 client behind a regular user's `poweroff`. Other additions since the last survey: `netctl metric` and `netctl watch --stamp` ([../servers/netctl.md](../servers/netctl.md)), the netlink and local-UDP regression programs `netlinktest` and `udpselftest` ([../servers/networking.md](../servers/networking.md)), `btd`, `btctl` and `bthid` for Bluetooth ([../servers/bluetooth.md](../servers/bluetooth.md)), and `kmodctl` for loadable kernel modules. Scripts that run in the guest may rely on `grep`, but still not on `awk` or `sed` beyond what uutils provides.

### ps

`/bin/ps` ([`userland/ps`](../../userland/ps)) reads only `/proc` and uses no allocator. It follows
procps:

| Form | Shows |
|---|---|
| `ps` | processes on the caller's terminal with the caller's effective uid: `PID TTY TIME CMD` |
| `ps -e`, `-A`, `ax`, `-ax` | every process |
| `ps -a` | every process with a terminal, except session leaders |
| `ps -d` | every process except session leaders |
| `ps a` / `ps x` | BSD: every process with a terminal / the caller's own processes, with or without one |
| `ps -f`, `-ef` | `UID PID PPID C STIME TTY TIME CMD` |
| `ps aux` | `USER PID %CPU %MEM VSZ RSS TTY STAT START TIME COMMAND` |
| `ps -l` | long format |
| `ps -o pid,comm,args=CMD` | chosen columns; `=` renames a header, all-empty headers print none |
| `ps -T`, `-L` | one row per thread, from `/proc/<pid>/task/<tid>/stat` |
| `--no-headers`, `h` | no header line |

Selectors combine as a union, as in procps: `-p pid,…`, `-u`/`-U user|uid` (effective/real),
`-g` (session id or effective group), `-G` (real group), `-C comm`, `-t tty` (`pts/N`, `ttyN`,
`ttySN`, `console`, `?`). TTY is decoded from `stat`'s `tty_nr`; `STAT` gets `+` for the
foreground process group; TIME is user + system time; START and STIME are UTC; COMMAND is the
real argv from `/proc/<pid>/cmdline`, or `[comm]` for kernel threads. The simple selections
(`-e`, `-a`, `-d`, `a`, `x`) also join the union. The `/proc` side is in
[../servers/vfs.md](../servers/vfs.md#proc).

## Applications

| Program | What | Page |
|---|---|---|
| COSMIC (`cosmic-comp`, `cosmic-session`, `cosmic-panel`, `cosmic-term`, `cosmic-settings`, `cosmic-launcher`, …) | the desktop | [../desktop/README.md](../desktop/README.md) |
| `greetd`, `fakegreet` | the login daemon and its protocol harness | [../desktop/login.md](../desktop/login.md) |
| `busd`, `leandros-sysbus`, `pop-launcher`, xdg-desktop-portal, PipeWire | session services | [../desktop/session.md](../desktop/session.md) |
| `firefox` | Firefox from Alpine, hardware WebRender | [ports.md](ports.md#firefox) |
| `doom` | doomgeneric, as a Wayland client under COSMIC or on KMS/fbdev on a text VT | [ports.md](ports.md#doom) |
| `mame` | MAME with a LeandrOS OSD | [ports.md](ports.md#mame) |
| `wl-globals` | a `wl_registry` dumper for every Wayland socket (measurement only) | [../desktop/session.md](../desktop/session.md#the-panel-and-its-applets) |
| `podman` | containers, root and rootless | [containers.md](containers.md) |

## Regression tests

The rest of `userland/` is test crates, each named for what it guards and run in QEMU on both
architectures: `vfstest`, `f2fstest`, `permtest`, `privtest`, `memtest`, `uptrtest`, `forktest`,
`exectest`, `waittest`, `jobtest`, `killmt`, `spawnwedge`, `sigtest`, `sigtest2`, `sigchldtest`,
`timertest`, `pthreadtest`, `racetest`, `polltest`, `epolltest`, `wakepolltest`, `smpwaketest`,
`idletest`, `scmtest`, `nettest`, `udptest`, `syscalltest`, `pstest`, `sudotest`, `ptytest`, `vttest`, `drmsmoke`, `venustest`, `evtest2`,
`evsplit`. The table of what each covers, how to run them, and the rules for trusting a result
are in [../development/testing.md](../development/testing.md).

`nettest`, `udptest` and `syscalltest` (Rust) are built both for the guest (static musl) and
for a Linux host, so the two runs' result lines can be diffed — Linux is the oracle.

## Limitations & open work

- No `passwd`; `who`/`last` come from Alpine busybox, `w`/`users`/`lastlog` are native (utmpx below).
- `shell` is legacy; new interactive work goes into brush.

## Code & tests

| Where | What |
|---|---|
| [userland/Cargo.toml](../../userland/Cargo.toml) | the workspace and its members |
| [scripts/build-userland.sh](../../scripts/build-userland.sh) | build, and which programs link musl |
| [scripts/build-all.sh](../../scripts/build-all.sh) | sibling and port builds (`build_brush`, `build_coreutils`, `build_bottom`, …) |
| [scripts/mkfs-f2fs-populated.py](../../scripts/mkfs-f2fs-populated.py) | what is installed where, accounts, hardlinks |

## Service supervision

`init` starts runit (Alpine's `runsvdir`) on `/etc/service`; `sshd`, `utmpd`, `bthid` and the Wi-Fi connect stamper (`netctl-watch`) run under it, and the network services below are there and off. `init` starts a daemon itself only when runit does not own it: no runit in the image, `svc=0`, or a `down` file in the service directory. `btd` (started when `/dev/hci0` appears), `klogpersist` and `wdtd` (both exit when there is nothing to do) stay with `init`; removing their `down` file hands them over. runit detects a new service directory by the directory's `mtime`, which the filesystem now updates on every entry creation or removal (see [../servers/filesystems.md](../servers/filesystems.md#f2fs-on-fscore)). Suite `svc`.

`dnsmasq`, `chronyd` and `tailscaled` (Alpine's packages, about 46 MB installed, nearly all of it Tailscale) are in every image and off: their directories in `/etc/service` have a `down` file, so nothing runs, listens, sets the clock or writes `/etc/resolv.conf`. `sv up /etc/service/chronyd` starts one until the next boot, `sv down` stops it, and `rm /etc/service/chronyd/down` has it started at every boot. The configuration is Alpine's: `/etc/chrony/chrony.conf` (`pool.ntp.org`; `conf.d`, `sources.d`), `/etc/dnsmasq.conf` and `/etc/dnsmasq.d/*.conf`. `tailscaled` runs with userspace networking and sends no logs to Tailscale; `tailscale up` logs in. mkfs writes the accounts of the three (uid/gid 113 to 115).

## See also

- [README.md](README.md), [libc.md](libc.md), [ports.md](ports.md)
- [../getting-started/logging-in.md](../getting-started/logging-in.md)
- [../development/testing.md](../development/testing.md)

## ec2init (EC2 first boot)

`/bin/ec2init` (`userland/ec2init/ec2init.c`) is started in the background by
init at every boot and exits at once unless this is EC2: the kernel command
line has `ec2=1` (or `ec2init.endpoint=HOST:PORT`) or the DMI vendor
(`/sys/class/dmi/id/sys_vendor`, `bios_vendor`) contains "Amazon". On EC2 it
waits for the network (`ec2init.wait=N`, default 90 s), asks the instance
metadata service for an IMDSv2 token (`PUT /latest/api/token`, 6 h TTL; every
later `GET` carries it) and, once per instance id (`/var/lib/ec2-init/instance-id`),
appends the instance's `public-keys/0/openssh-key` to `~/.ssh/authorized_keys`
of `root` and `leandro` (deduplicated, so the russh sshd accepts it), sets the
hostname from `local-hostname` (first label, also written to `/etc/hostname`)
and, with `ec2init.userdata=1`, saves and runs `user-data` when it starts with
`#!`. `ec2init=0` disables it; `ec2init.endpoint=` overrides 169.254.169.254:80.
It never blocks boot, and a failed step leaves no stamp, so the next boot retries.

## utmpx

Login records follow the Alpine/musl `struct utmpx` (400 bytes) so Alpine's busybox
(`/bin/busybox.static who`, `... last`) reads them unmodified. The shared writer is
`lib/utmpx/utmpx.rs` (`core` only, raw syscalls; `#[path]`-included by init, login, utmpd,
sshd and greetd's `session-leandros`).

| File | Content | Reader |
|---|---|---|
| `/run/utmps/utmp` | current sessions; truncated at boot | `who` through `utmpd` |
| `/var/log/wtmp` | append-only history (BOOT_TIME, RUN_LVL, USER_PROCESS, DEAD_PROCESS) | `last` |
| `/var/log/lastlog` | `struct lastlog` (292 bytes) at `uid * 292` | `lastlog` |

Writers: init writes BOOT_TIME and RUN_LVL and closes a session (DEAD_PROCESS) when it reaps
the session leader; `login` records the console/VT login (the shell keeps login's pid);
sshd records pty sessions with the client address as `ut_host`; the PAM shim records greetd
sessions. `su` and `sudo` write nothing, as on Linux (pam_unix records no utmp entry;
only login, sshd, getty and display managers do); `sudotest` guards that.

Native readers (`userland/utmptools`, Linux formats, times in UTC):

| Program | Output |
|---|---|
| `users` | sorted names of the logged-in users on one line |
| `w [-h] [user]` | uptime/load header (`/proc/uptime`, `/proc/loadavg`), then `USER TTY FROM LOGIN@ IDLE WHAT`; IDLE is the tty's atime, WHAT the cmdline of the tty's foreground process |
| `lastlog [-u user]` | `Username Port From Latest` for each `/etc/passwd` account, `**Never logged in**` if the uid has no record |

Writers coordinate with an exclusive `flock` on utmp (readers take a shared one); wtmp is
`O_APPEND` (atomic per record) and each lastlog record is one positional write. `utmptest`
(regress suite `utmp`) runs 20 concurrent login/logout sessions through the shared writer
and checks whole records, no lost sessions, and the readers' output.
