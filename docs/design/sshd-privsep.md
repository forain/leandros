# sshd privilege separation

> **Record.** Built as described here. Overview: [Security](../servers/security.md).

Every SSH connection is served by two processes: a root monitor that holds every secret, and an unprivileged, confined child that speaks the SSH protocol with the network. A fault in the protocol code (russh) then exposes no host key and no password hash, and costs one connection. This is OpenSSH's design; how to configure and run `sshd` is in [programs.md](../userland/programs.md#sshd).

## Process model

```
sshd (listener, root)            accepts TCP, MaxStartups, LoginGraceTime kill
 `- sshd -R (per connection)     monitor, root: host key, auth, sessions
     `- sshd-preauth (net child) uid/gid 22, chroot /var/empty, NNP, seccomp
```

- The listener (`userland/sshd/src/main.rs`) only accepts. It re-execs `sshd -R` for each
  connection (socket on fd 3, startup pipe on fd 4), so a crash costs one connection.
  It enforces `MaxStartups start:rate:full` (the slot is released when the child signals
  authentication or exits) and kills a child still unauthenticated after `LoginGraceTime`.
- The monitor (`monitor.rs`) is root, single-threaded, nonblocking, with deadlines. A child
  that stalls, speaks out of turn or attaches unexpected fds is killed.
- The net child (`netchild.rs`, comm `sshd-preauth`) runs russh (kex, packet parsing, auth
  state machine, channels, forward I/O). It holds no secret.
- Monitor and child talk over two SEQPACKET socketpairs, framed by `rpc.rs`: `sign` (host-key
  signatures only) and `ctl` (everything else, fds passed by SCM_RIGHTS), plus a log pipe.

## What stays in the monitor

- **Host-key signing.** The child gets only the public key and a stand-in `PrivateKey`
  with a zero private half (`stand_in`); russh's `host_key_signer` hook sends
  `SIGN(alg, hash, blob, digest)` on `sign` and the monitor signs. Only ed25519 host keys work
  this way. No host-key descriptor exists in the child.
- **Authentication checks.** Password verify (`/etc/shadow`, `$sha256$` rehash), authorized_keys
  lookup and `KeyOpts` parsing, and the raw publickey signature re-verify against the kex
  session id (`userauth.rs`) all run in the monitor; the child only relays attempts and
  receives the verdict.
- **Session setup.** pty open, fork+exec as the user (setgroups/setresgid/setresuid), utmp,
  cgroup scope (`cgsession.rs`), exec/subsystem/sftp, and opening `-L`/`-R` forward
  sockets (including privileged-port binds) are monitor operations; the child receives the
  resulting fds (pty master, pipes, accepted sockets) and only does channel I/O.
- **Session environment.** Built in the monitor with OpenSSH precedence (`do_setup_env`):
  client variables (`AcceptEnv`) < authorized_keys `environment=` < `~/.ssh/environment` <
  the admin's `SetEnv NAME=value ...`, which wins over all. `~/.ssh/environment` is read as the
  user, after the privilege drop (forked child, regular files only, anything else yields no
  data), and only when `PermitUserEnvironment` allows it: `yes`, `no`, or a pattern list that
  restricts the accepted variable names.
- **Remote unix forward cleanup.** The monitor remembers the socket files it bound for `-R`
  unix forwards. When the forward is cancelled the child sends the one-way
  `STREAMLOCAL_CANCEL` RPC on `ctl`; the monitor also unlinks the files when the session
  closes. The unlink runs as the user and only if the path is still a socket.

## Sandbox of the net child

`sandbox::confine(22, 22, "/var/empty", keep)` (`sandbox.rs`), in this order:
1. close every fd from 3 up except tcp, sign, ctl and the log fd (`close_except`, [below](#stalled-monitor-and-descriptor-hygiene));
2. `chroot("/var/empty")`, `chdir("/")` (needs root, so before the id drop);
3. `setgroups(0)`, `setresgid`, `setresuid` to 22, read back, and prove `setuid(0)` fails;
4. `PR_SET_NO_NEW_PRIVS`, `PR_SET_DUMPABLE 0`, `RLIMIT_CORE 0`.

Then `sandbox::install_seccomp` installs the filter. The allow-list is the `COMMON` table in
`userland/sshd/src/sandbox.rs` (names with x86_64 and aarch64 numbers; x86_64 also allows
`poll`). It covers socket I/O, epoll/ppoll/eventfd, futex, clocks, memory (mmap family,
`mprotect` without PROT_EXEC), signals, `getrandom`, exit, `fcntl`, `socketpair`, and
`mlock`/`munlock` (russh-cryptovec). `prctl` is limited to `PR_SET_NAME`; `ioctl` to
`FIONBIO`, `FIONREAD`, `TIOCSWINSZ`. Anything else, or a wrong audit arch, is
`SECCOMP_RET_KILL_PROCESS`, which ends only that connection. The `/var/empty` directory and
uid 22 come from the image builder (`docs/servers/security.md`).

## Debugging

- `SSHD_SECCOMP=log` in the sshd environment makes the filter log (`SECCOMP_RET_LOG`) instead
  of kill, for finding a missing syscall; a wrong arch still kills. Add the syscall to
  `COMMON` (both numbers) and re-run the unit test.
- `SSHD_TEST_HOOK=badsyscall` makes the child issue a forbidden `socket()` after the filter
  (test only).
- Per-connection messages go to the sshd log with the peer address (`cannot confine ...`,
  `handshake failed`, `still unauthenticated after LoginGraceTime`, `dropping connection (MaxStartups)`).
- Inside the guest, `comm` is `sshd-preauth` for the child until the client has authenticated and `sshd-net` after; `/proc/<pid>/status` shows `Seccomp: 2`,
  `NoNewPrivs: 1`, and `/proc/<pid>/root` is `/var/empty`.
- Tests: host unit crate `userland/sshd/unit` (filter checked with the seccomp-bpf interpreter
  for both arches: allow-list, wrong arch, argument filters); `.claude/skills/run-leandros/sshsmoke.py`
  (runtests suites `ssh`, `sshfull`, and part of `regress`) with steps `privsep_preauth_uid`,
  `privsep_preauth_chroot_nnp`, `privsep_preauth_seccomp`, `privsep_no_hostkey_fd`,
  `privsep_postauth_uid`, `privsep_hooks` (incl. `privsep_forbidden_syscall_kills_conn`,
  `privsep_forged_auth_refused`), `privsep_grace`/`privsep_grace_kill`, `privsep_crash_isolated`, `privsep_count`, `privsep_listener_survives_count`.

## Stalled monitor and descriptor hygiene

- While a connection is unauthenticated the listener arms a backstop of `LoginGraceTime + 10 s`;
  if the monitor (which normally enforces the grace time itself) is stopped or wedged, the
  listener kills the `sshd -R` process and the client sees EOF. Test `privsep_stalled_monitor_backstop`
  (SIGSTOP of the monitor only).
- `sandbox::close_except` closes every fd from 3 up with `close_range(2)` (loop to RLIMIT_NOFILE
  if the syscall is missing) in the net child before chroot/id drop and in the forward-socket
  fork, so descriptors above 1023 cannot leak. Test `privsep_confine_closes_high_fds`
  (hook `SSHD_TEST_HOOK=highfd` opens `/etc/shadow` at fd 1100 in the monitor; the net child must not have it).

## Cost

One connection costs about 5 to 6 MB of memory (monitor plus net child), before the user's shell. `sshsmoke` step `privsep_perf_measured` measures memory and throughput.

## Decisions

- **A re-exec for each connection**, not a fork of the listener: the monitor starts from a clean image, and a crash costs one connection.
- **The host key never enters the child.** russh takes a private key in its configuration, so the child gets a stand-in with a zero private half and a signing hook that asks the monitor. That hook is a local change to the vendored russh.
- **The monitor does every privileged step itself** (pty, fork and exec as the user, forward sockets) and passes descriptors. OpenSSH instead lets the child take the user's identity after authentication; here the child stays uid 22 for its whole life, so its seccomp list never has to allow `setuid`, `open` or `socket`.
- **A fixed, `serde`-free RPC** between monitor and child, so the parser the monitor exposes to a hostile child is small.
