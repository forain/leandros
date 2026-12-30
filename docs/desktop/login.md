# Graphical login

The default boot ends at a COSMIC login screen: upstream
[greetd](https://github.com/kennylevinsen/greetd) drives `cosmic-greeter`, which runs as
its own system account (uid 990), authenticates through Linux-PAM against `/etc/shadow`,
and hands off to a COSMIC session that runs as the account that logged in. It works on
both architectures. Accounts, passwords and the text logins are in
[../getting-started/logging-in.md](../getting-started/logging-in.md).

## Using it

| What | How |
|---|---|
| Log in | `root`/`root` and `leandro`/`leandro` are provisioned in every development image |
| Text login only | `touch /etc/leandros/text-login`: init does not start the greeter; the serial and VT logins stay. Headless tests use this |
| Autologin | off by default. `leandros-install --autologin` (or the account step of the installer GUI) writes an `[initial_session]` section into `/etc/greetd/greetd.conf` with `command = "/bin/sh /bin/start-cosmic-leandros"` and the user's name. Removing the section brings the greeter back. Suite `autologin` checks both states |
| Fingerprint | off until root runs `fprint-login enable` (needs `fprintd` and its PAM module; `fprint-login status` says what is missing). It adds a fingerprint line to the login screen, `sudo` and `su` |
| Test the greeter alone | `sh /bin/greeter-fake` runs it against upstream's `fakegreet` (user `user`, password `password`, then `7 + 2:` answered `9`), with no daemon and no PAM |
| Logs | `/var/log/greetd.log` and three earlier boots (`.1` to `.3`); the user's session writes `$XDG_RUNTIME_DIR/cosmic-session.log` |

## How it works

```
init
 └─ sh /bin/greeter-real          sources /bin/greeter-env and /bin/gpu-env;
     │                            exit 78 if there is no GPU renderer
     └─ greetd                    vt = "none", source_profile = true,
         │                        control socket /run/greetd-<pid>.sock
         ├─ greeter session (user = "root"):
         │    sh -c '. /etc/profile; exec cosmic-comp /bin/greeter-launch --no-xwayland'
         │      └─ cosmic-comp (kiosk)  binds wayland-N in /run/user/990
         │           └─ greeter-launch  chown sockets → setgroups/setresgid/setresuid(990)
         │                              → getuid() == 990? → dbus-run-session
         │                └─ /bin/cosmic-greeter-login   uid 990
         └─ on success, user session (uid of the account):
              sh -c '. /etc/profile; exec <cosmic.desktop Exec>'   XDG_RUNTIME_DIR=/run/user/<uid>
```

1. **`/bin/greeter-real`** sources `/bin/greeter-env` (shared with `greeter-fake`) and
   `/bin/gpu-env` ([README.md](README.md#rendering)). With no hardware renderer it exits 78;
   init reports that once and stops respawning, so a headless boot keeps its serial login.
   On a PC whose NVIDIA card is still starting, `gpu-env` first polls `/proc/nvrm_state`
   (`absent`, `probing`, `ready`, `failed`) every 250 ms for up to 90 s, and init restarts
   the login once if greetd exited 78 while the state was `probing`.
2. **greetd** starts the greeter session as root: cosmic-comp in kiosk mode, which starts
   its one child with `WAYLAND_DISPLAY` set and exits with the child's status. The kiosk
   child must be the first argument: `cosmic-comp --no-xwayland <exec>` would try to start
   `--no-xwayland`.
3. **`/bin/greeter-launch`** ([userland/greeter-launch](../../userland/greeter-launch/src/main.rs))
   looks the `cosmic-greeter` account up by name, `chown`s the compositor's Wayland socket
   and greetd's `$GREETD_SOCK` to it (sockets only, no link is followed), sets the account's
   groups (`video`, `input`), calls `setresgid`/`setresuid`, reads `getuid()` back, and
   execs `dbus-run-session -- /bin/cosmic-greeter-login`. The greeter gets a bus of its own
   in `/run/user/990`, on which login1 is activated; that is what makes its Restart and
   Shut down buttons work ([session.md](session.md#shut-down-and-restart)).
4. **cosmic-greeter** authenticates over greetd's IPC. greetd's session worker
   authenticates through PAM and starts the session named in
   `/usr/share/wayland-sessions/cosmic.desktop` as the user.
5. **`/etc/profile`** ([ports/greetd/data/profile](../../ports/greetd/data/profile)) gives
   the session `PATH`, `XDG_RUNTIME_DIR`, the desktop identity, `XDG_VTNR=1`,
   `COSMIC_BACKEND=kms`, `COSMIC_DISABLE_XWAYLAND=1` and the render environment of
   `gpu-env`. It prints `profile: session starting, uid=… renderer=…`, because greetd
   itself logs nothing when it starts a session.

`init` creates `/run/user/<uid>` (0700, owned by the account) for every account in
`/etc/passwd` at boot, plus `/run/cosmic-greeter`. A user cannot create the directory:
`/run/user` belongs to root. Console and VT logins get `XDG_RUNTIME_DIR` from `/bin/login`.

greetd's session worker records the user's login in utmpx, wtmp and lastlog (line
`greetd`) and puts the session into a cgroup of its own
(`user.slice/user-<uid>.slice/session-<id>.scope`).

### When the greeter dies young

init respawns the graphical login with a growing delay
([../userland/programs.md](../userland/programs.md#init)). A login that exits within 60 s
(`DM_STABLE_SECS`) is a crash. For the first three such exits init copies the last 3 KiB of
`/var/log/greetd.log` to the console before the restart: whole lines, prefixed
`greetd.log| `, colour sequences removed, lines cut at 200 bytes. The console reaches the
log partition of a USB stick, so a PC with a dead screen still says why the greeter
exited.

### Login diagnostics and the greetd build cache

`greetd.log` keeps four boots, rotated when init's logger starts. Each file is capped at
4 MiB (past the cap the file starts again) and headed `=== boot (uptime N s) ===`. Trace
lines show the IPC sequence (`greetd: ipc <type>`, the command's argv0, `session exited
status=.. after N ms`), the result and time of the PAM authentication (never the secret)
and `start-cosmic: <uptime> step ...`. The kernel logs `drm: SET_MASTER EBUSY open_id N
(holder open_id M)` and `drm: master released open_id N (last close)`; in a healthy login
the master is released before start-cosmic runs.

greetd is staged by a hash of its source inputs, in the out-of-tree staging directory
(`~/code/leandros-artifacts`):
`greetd-lane/<arch>/<srchash>/{greetd,fakegreet,greetd.srchash}`.
`ports/greetd/build.sh` skips cargo when that directory exists (`FORCE=1` rebuilds).
`scripts/mkfs-f2fs-populated.py` uses the directory of its own checkout and builds it when
it is missing (`GREETD_NO_AUTOBUILD=1` disables that), so two worktrees cannot ship each
other's greetd.

## Design decisions

### The greeter's role comes from its account

`cosmic-greeter` has no flag for its role: it is the greeter only when
`getpwuid(getuid())` is named `cosmic-greeter`, and a screen locker otherwise. So
`cosmic-greeter` is a real account (`cosmic-greeter:x:990:990`, shell `/bin/false`), and
`greeter-launch` exists to become it.

- **uid 990.** The greeter lists accounts from uid 1000 up, so it does not offer its own;
  the `/bin/false` shell excludes it a second way.
- **Read the uid back.** A launcher that reports a drop it did not perform gives a login
  screen that looks correct.
- **A separate program, not a greetd option.** greetd's `default_session.user` applies to
  the whole greeter command, compositor included.
- **The file is named `cosmic-greeter-login`**, so that `cosmic-session` cannot start it as
  a locker ([README.md](README.md#few-cosmic-source-patches)).

### `vt = "none"`

Every other `vt` value makes greetd open `/dev/tty0` at start and exit before it binds its
socket. With `none`, greetd skips all terminal calls, and the greeter and the session
inherit greetd's output, which init sends to `greetd.log`. `/etc/profile` and
`greeter-env` set `XDG_VTNR=1` instead of `pam_systemd`: the graphical login is the session
of VT 1. Without it the libseat shim would take the VT that happens to be on screen
([../servers/tty-and-vt.md](../servers/tty-and-vt.md)).

### Where greetd's control socket lives

greetd binds upstream's `/run/greetd-<pid>.sock`. The greeter (uid 990) cannot reach
anything under root's `/run/user/0`, so the greeter session uses **the greeter account's
own runtime directory, `/run/user/990`**: `/etc/profile` selects it for the session that
carries `GREETD_SOCK`, cosmic-comp binds `wayland-N` there, and `greeter-launch` hands both
sockets to the account. `XDG_SESSION_CLASS` cannot tell the two sessions apart: greetd
removes it before it builds the session's environment.

### Real Linux-PAM

greetd, `sudo` and `su` use the real `libpam.so.0` of the package `linux-pam-leandros`
(Alpine's Linux-PAM with a set-user-ID `unix_chkpwd`). `pam_unix` checks `/etc/shadow`
through `unix_chkpwd`. `/etc/pam.d/greetd`
([pam.d-greetd](../../ports/greetd/data/pam.d-greetd)) includes Alpine's `base-*` stacks
and the fingerprint line.

- **Nine-field shadow records.** `unix_chkpwd` reports "no such user" for a short record.
  The image writes full records, and `shadowfix` (run by init at each boot) pads older
  roots. An account without a record gets one with the hash `*`; no account is ever
  unlocked.
- **Only crypt(3) hashes.** Old images stored `$sha256$salt$hex`, which PAM cannot verify.
  `shadowfix` replaces such a hash when it is the image's default password; any other is
  replaced at the first password login on a console or over ssh.
- **`pam_limits` is required**, so `/etc/security/limits.conf` applies to `su`, `sudo` and
  the graphical session.
- **`pam_rundir.so`** ([ports/pam-rundir](../../ports/pam-rundir/)) exports
  `XDG_RUNTIME_DIR=/run/user/<uid>` for `sudo` and `su`. The `greetd` stack leaves it out,
  because the greeter session must keep the greeter account's directory.
- **The session environment comes from PAM only** (`pam_getenvlist`); nothing of greetd's
  own environment is inherited. That is why the render environment reaches the session
  through `/etc/profile` and `source_profile = true`.
- **Failed logins** are slowed by `pam_unix`'s own delay; `/bin/login` does not use PAM and
  waits 1 s after a wrong password.

### The greetd deltas

greetd is pinned at `d6733e9` (0.10.3-22) with four patches
([ports/greetd/README.md](../../ports/greetd/README.md)):

| Patch | Why |
|---|---|
| `0001-leandros.patch` | greetd re-executes itself for each session worker; the path is resolved with `current_exe()` before the fork, so a failure is an error in the parent. Adds the utmpx, wtmp, lastlog and session-cgroup records |
| `0002-fakegreet-leandros.patch` | no `std::fs::canonicalize` in fakegreet |
| `0004-trace-leandros.patch` | the trace lines described above |
| `0005-session-leandros.patch` | moves the utmpx and cgroup records into the `session-leandros` crate; starts the seat process |

`agreety` is not built (`/bin/login` has that role); `fakegreet` is.

## Limitations & open work

- **The greeter's compositor runs as root by default.** With `seat=1 greeter=user` on the
  kernel command line it runs as the greeter's account: the seat process
  (`leandros-seat`, [../servers/tty-and-vt.md](../servers/tty-and-vt.md)) opens its devices,
  and `/etc/profile` starts it through `greeter-launch --compositor`. Without `seat=1`,
  `greeter=user` changes nothing.
- **The greeter's own session is not recorded** in utmpx; only the user's login is.
- **`--no-xwayland` is required**: the session does not use Xwayland
  ([limitations.md](limitations.md#applications-and-toolkits)).
- A message from greetd to its session worker may be at most 212960 bytes (a datagram
  socket pair, as on Linux).
- Two harmless log lines: the greeter's cosmic-comp logs `eglMakeCurrent … BadDisplay`
  while it exits after a login, and a thread of the session's `sh -c` wrapper prints
  `Bad read on self-pipe: EBADF`.

## Code & tests

| Where | What |
|---|---|
| [ports/greetd/data/](../../ports/greetd/data/) | `greetd.conf`, `profile`, `greeter-env`, `greeter-real`, `greeter-fake`, `gpu-env`, `cosmic.desktop`, `pam.d-greetd` |
| [ports/greetd/session-leandros/](../../ports/greetd/session-leandros/) | login records, session cgroup |
| [ports/pam-rundir/](../../ports/pam-rundir/) | `pam_rundir.so`, the `sudo`/`su` PAM stacks, `fprint-login` |
| [userland/greeter-launch/src/main.rs](../../userland/greeter-launch/src/main.rs) | drop to the greeter account, verify, exec |
| [userland/init/src/main.rs](../../userland/init/src/main.rs) | supervision, respawn delays, `/run/user`, the greetd log |
| [userland/login/src/main.rs](../../userland/login/src/main.rs), [userland/shadowfix](../../userland/shadowfix/) | the text login; the repair of `/etc/shadow` |

Tests: suites `autologin`, `powerctl` (the greeter's and a user's power-off), `seatdesk`
(a desktop with `seat=1`), and `permtest`, `vttest` and `sudotest` for the permission, VT
and PAM behaviour the login depends on.

## See also

- [README.md](README.md), [session.md](session.md)
- [../servers/security.md](../servers/security.md): accounts, `/etc/shadow`, permission checks
- [../servers/tty-and-vt.md](../servers/tty-and-vt.md): VTs, DRM master per VT, the seat process
- [../userland/programs.md](../userland/programs.md): `init`, `login`, `greeter-launch`
