# Testing

LeandrOS is tested by guest-side regression suites that run inside QEMU on both architectures, driven over the serial console. This page lists the suites, how to run them, and the rules that keep a passing result meaningful.

## Regression suites

The suites live in [`userland/`](../../userland) and are installed in `/bin` on the root image. Each prints a `PASS`/`FAIL`/`SKIP` line per case and exits non-zero on failure.

| Suite | Coverage |
|---|---|
| `memtest` | fork/CoW isolation, `mremap`, buddy allocator churn, `MAP_SHARED`, `fill_ram_no_leak` (allocate/verify/free at guest-RAM scale) |
| `uptrtest` | The kernel reading and writing user memory that is valid but not yet mapped — lazy anonymous mmaps, private file mmaps, the stack, copy-on-write pages after fork — and bad user pointers that must fail cleanly |
| `vfstest` | `rmdir`, cross-mount `rename` (including POSIX replace), `flock`/`fcntl` locking, permissions, chroot, xattrs, tmpfs files |
| `chroottest` | `openat2` (`open_how` versioning, `RESOLVE_*`), `vfork` and `clone(CLONE_VFORK)`, `clone3` (versioning, pidfd, stacks), `CLONE_PIDFD` `EMFILE`, paths longer than 255 bytes (also inside a chroot whose root is itself that long), `/proc` and `/dev` mounted into a chroot, bind mounts; checked against a Linux host |
| `permtest` | Permission enforcement beyond `open(2)`: traversal, creation, removal, AF_UNIX `connect`, shared between tmpfs and F2FS |
| `f2fstest` | Direct, indirect and double-indirect block pointers, directories; `clone`, `cowrand`, `cowtail`, `cowtime`: files that share blocks on XFS (suite `xfsrwdata`) |
| `pthreadtest` | `pthread_create`/`join`, mutex, condvar, TSD, cleanup handlers |
| `clocktest` | clock ids: CPU time of other threads and processes, `CLOCK_TAI`, `clock_getres`, timers on CPU time |
| `timertest` | POSIX timers, `alarm`/`setitimer`, real `SIGALRM` delivery, timerfd `TFD_TIMER_ABSTIME`, sub-tick `clock_gettime`/timerfd intervals, `adjtimex` |
| `sigtest` | `sigaction` struct layout, delivery and return, `sigprocmask`/`sigpending`, `SIG_IGN`, `raise()`, timed futex waits under signals, the lock-free signal hint (`sigtest sigfast [N]`: `RUN_QUEUE` holds per syscall from `/proc/rqhold`, cross-CPU posts that must not be lost) |
| `sigtest2` | Mask and disposition inheritance across `fork`/`pthread_create`, fault-handler `siginfo`, default-action kills, stop/continue/kill-while-stopped |
| `polltest` | `poll`/`select`/`epoll` real fd readiness, `epoll_wait` timeout and wake latency, pipe `POLLHUP` writer refcount across `dup` |
| `epolltest` / `wakepolltest` | epoll edge cases; TCP `EPOLLET` not re-firing on an idle writable socket; wake isolation (unrelated AF_UNIX traffic must not wake a waiter on other sockets, timerfds or a foreign epoll); the ready list (level stays reported, edge once, bursts, ring overflow, nested, `DEL` while parked, `ONESHOT` re-arm, one thread of several gets a one-shot event or an edge) — run it with and without `epoll.ready=0`; `epolltest bench` prints kernel ns per call. `wakepolltest`: same-thread `EPOLLET`/level eventfd re-arm; pipe and AF_UNIX blocking wakes; `FUTEX_WAIT_BITSET` absolute and past-deadline cases |
| `smpwaketest` | Cross-thread wake *latency* (a number, not a boolean): how long a blocked thread takes to return once a peer on another CPU wakes it |
| `scmtest` | `SCM_RIGHTS` fd passing, shared mmap, memfd seals and collisions, AF_UNIX socket nodes, tmpfs mounts, `mincore`, fork+exec fd inheritance |
| `forktest` / `waittest` / `sigchldtest` / `racetest` | Process lifecycle, `wait4`/`waitid`, `SIGCHLD`, SMP races and starvation, process-group wait semantics |
| `shmtest` | Shared anonymous memory across `fork()` ([memory.md](../kernel/memory.md#shared-anonymous-memory)): pages first touched after the fork, in both directions, across several forks, `munmap`, `MADV_DONTNEED`, `mprotect`, threads, `/dev/zero`, memfd, `mremap`, and release on the last reference |
| `exectest` | `#!` scripts through `execve` with Linux `binfmt_script` semantics, nested interpreters, depth limit (`ELOOP`); `exectest interp`: the ELF interpreter is checked like the program and is the one that runs, special files are refused, a program named by a descriptor obeys the flags of its mount, also after a reopen; below a directory of another mount namespace the mount a path ends on counts; a call that holds a file answers for it when its number is reused (`held_*` rows of `/proc/mntselftest`); `exectest outdir`: paths below a directory descriptor outside the caller's mount tree (runs on a Linux host too, as root of a user namespace); `exectest mvmount`: rename of a directory with mounts below it, seen from this and other mount namespaces (also on Linux) |
| `jobtest` | Terminal job control on a PTY: `^Z` stops the foreground group, `SIGTTIN`/`SIGTTOU`, `tcsetpgrp` scoping, orphaned process groups |
| `ptytest` | `/dev/ptmx` + `/dev/pts/N`: the rings, termios line discipline, ioctl routing (also run as a non-root user) |
| `vttest` | The virtual consoles: VT/KD ioctls, switching, per-VT state |
| `killmt` | `kill -9` of a multithreaded process across several modes, including siblings spinning on other CPUs at the moment of the kill |
| `mountopt` | `mount`, `mount -a` with a table of its own, helpers, exit codes; the per-mount flags in `/proc/self/mountinfo` and whether they are in force, also for a mount inside another, for two mounts of one volume, for `/proc` with the usual flags, and for one mount of a volume alone (`remount,bind,ro`, `noatime`, `nosymfollow`; the last two also in another mount namespace). Suite `mnttree` runs it and `mnt` with the value of `vfs.mnttree` that is not the default. Covered mounts and propagation are checked when `/proc/leandros_mnttree` says `mode on` |
| `spawnwedge` | The musl thread/fork lock hand-off regression (`CLONE_PARENT_SETTID`): repeated `fork`/`posix_spawn` from a multithreaded process under allocator pressure. Run it at 200 spawns — the default 20 hid a second bug (an O(n) buddy `free`). |
| `idletest` | The system genuinely idles rather than busy-polling |
| `drmsmoke` | Raw-ioctl DRM smoke test against `/dev/dri/card0`: a real atomic commit, the console/scanout hand-off it must cause, page-flip timestamp classification, framebuffer and buffer-object lifetimes; `--hold` paints a checkable frame and leaves it on the scanout for capture |
| `evtest2` / `evsplit` | evdev virtio-tablet capabilities and poll; two concurrent readers of one evdev node each seeing the whole stream (Linux's per-open queues) |
| `venustest` | Venus/virtio-gpu 3D **transport** conformance: a non-empty host-populated capset, per-open GEM ownership, dmabuf/blob lifetime across `close`, PRIME import of a blob into another open (phase 5b), `SET_SCANOUT_BLOB` scanout of host memory (phase 7) |
| `dbusprobe` | busd `.service` activation over the raw D-Bus wire protocol, including the `ServiceUnknown` fast path |
| `privtest` | Privilege checks that must hold for an unprivileged process — credentials, `kill`, `mount`, capabilities, device nodes — with Linux's results. Run as root it also drops to uid 1000 for the unprivileged cases. |
| `pcachetest` | The unified page cache ([memory.md](../kernel/memory.md#the-unified-page-cache)): write then read, `pwrite` into cached pages, `MAP_SHARED` against `pwrite`/`pread` in both directions with `msync`, a forked child storing through its shared mapping, truncate shrink and grow with zeroed tails (also through a mapping), write past EOF, unlink while open, two processes alternating versions through separate descriptors, `O_APPEND`, `fsync`/`msync(MS_SYNC)` durability, and eviction (big files re-read under memory pressure must keep their checksums while the eviction counter moves). Prints FAIL reasons; the shared-mapping cases SKIP under `pcache=0`. Sub-commands `quick`, `mmapsync`, `mmaphold` and `verify` serve the crash test below |
| `udptest` | UDP semantics and readiness edges, checked 22/22 against a Linux host first: `EPOLLET` edges of UDP, ICMP and TCP listeners, connected-UDP filtering and `connect(AF_UNSPEC)`, `MSG_TRUNC`, `getsockname`, `EADDRINUSE` for UDP and TCP, `shutdown`, socket options, UDP GSO (`UDP_SEGMENT`), `sendmmsg`/`recvmmsg`, a wildcard server connecting to a peer, bursts, large and zero-length datagrams |
| `pstest` | `/proc/<pid>/comm` and `prctl` names (truncation, permissions, exited processes), `/proc/<pid>/task/<tid>/` with raw-clone threads (listing, per-thread `stat`/`status`/CPU, writes through task paths), argv-backed `cmdline` and `environ` including in-place retitles, `tty_nr`/`tpgid` of a pty session, and `ps` (default selection, `aux`, `-ef`, `-o`, `-p`, `-T`/`-L`, `-u`/`-U`/`-C`/`-t`) — 74 checks |
| `sudotest` | su and sudo end to end as root, `leandro` (wheel) and `cosmic-greeter` (not wheel): ids and groups, environments, passwords, the credential cache, policy denial ([security](../servers/security.md#su-and-sudo)) |
| `scmtest bind` | bind, listen, connect and accept ask for the family and the state of the socket (Linux's errors), and thousands of refused calls cost no name and no connection |
| `scmtest cred` | `SO_PEERCRED` of a connector (who called `listen`, before and after the accept), of an accepted, a listening, a pair's and an unconnected socket; `getsockopt` writes no more than `*optlen` bytes |
| `scmtest mcastns` | The multicast options (interface, join, source, filter) take only interfaces of the socket's network namespace: in a fresh one its lo and nothing else |
| `nettest` | IPv4 basics through the net server with Linux's results: ICMP raw and ping sockets, non-blocking and `EINTR` cases, `MSG_PEEK`, UDP, TCP half-close and socket options, DNS over UDP and TCP |
| `abitest` | `setsockopt`, `madvise`, `prctl` and `fcntl` with an option this kernel does not have: the errno Linux gives, so that a program takes its fallback; programs whose headers do not fit together are not run; an interface `ioctl` works in the network namespace of its socket; `ioctl` on a closed descriptor is `EBADF` |
| `scmtest ping` | What a ping socket accepts, through `sendto` and `sendmsg` over 127.0.0.1 and ::1: an echo request of at least 8 bytes with code 0, else `EINVAL`; and an echo is still answered afterwards. As root also short messages on raw ICMP sockets |
| `membartest` | `membarrier(2)`: the query, registration across fork and execve, the store-buffer test with and without the call, eight callers at once; `membartest rate` measures calls per second |
| `syscalltest` | `splice`/`tee`/`vmsplice` (short counts, offsets, blocking and `SPLICE_F_NONBLOCK`, the uutils `cat` broker-pipe shape on tmpfs and on f2fs), `rseq` (registration rules, `cpu_id`, abort on a signal and on preemption, `SIGSEGV` on a bad signature, fork/thread/exec lifetime) and the pidfd family (poll/epoll readiness at exit, `waitid(P_PIDFD)`, `pidfd_send_signal`, `CLONE_PIDFD`, `pidfd_getfd`, of an inet socket and listener too), inet sockets shared across fork (`inet_fork_shared`) and `fstat`/`readlink` of sockets and epoll fds (`fstat_sock_epoll`), with Linux's results |

Not suites but test tools the lanes added:

- **`pagecache-crashtest.py`** (in `.claude/skills/run-leandros/`) is the fsync-ordering check for the page cache. `pcachetest mmapsync`/`mmaphold` store into a file through `MAP_SHARED` and keep it mapped, so the data exists only as a dirty page-cache page; the script then syncs it (`fsync`, `fdatasync`, `syncfs`, `sync` from the mapping process; `sync -d` and `sync(2)` from outside), SIGKILLs QEMU and checks that every byte came back after the reboot (`pcachetest verify`); it also covers `write` + `sync -d` and `msync(MS_SYNC)`. It exists because per-file fsync skips the checkpoint for a file it thinks is clean, so dirty pages must reach f2fs as writes before that decision: with that flush disabled all six cases lose their data, with it all survive.
- **`fsbench`** ([`userland/fsbench`](../../userland/fsbench/src/main.rs)) is the filesystem latency bench. `read`, `walk`, `mmapdir` and `tick` came with lane fsio; `statlat <path> <seconds> [period_ms]` stats a path every period and prints p50/p99/max (the UI thread's view of a filesystem convoy); `dbwrite <file> <rate> [seconds] [file_kib]` is a database-like writer (random 4 KiB `pwrite` + `fsync`) that prints the fsync latencies; `statfs <n> [path]` times `statfs`; `statwalk <dir> <seconds>` does `getdents` + `stat` of every entry and prints per-call latency; `stallprobe <colddir> <file> <seconds> [max_ms]` runs a database-like writer, a 2 MiB + fsync bulk writer and a cold `statwalk` while the parent stats `/` (always cached) every 20 ms, and exits 1 if that stat ever waits longer than `max_ms`. Every output line starts with `FSBENCH`. Run it on the emulated slow stick (`usbms.wdelay_us=500000` or the merge model, [filesystems.md](../servers/filesystems.md#kernel-command-line-knobs)); on a fast virtio disk none of the stalls it hunts exist.
- **`trialwatchtest.py <arch>`** checks the trial watch end to end through `remote.py deploy-kernel` on a VM: a 20 s `set_link net0 off` blip must not reboot the trial, a lasting cut must reboot it after `netwatch.reach=40` and the next boot must be the `good` slot, and a promoted trial with `netwatch.trial_max=1` must print `disarmed (promoted)` and stay up.
- **`netwatchtest.py <arch>`** checks the `netwatch=` trial-kernel watchdog ([remote.md](remote.md#the-network-watchdog-netwatch)): a boot with no NIC (`LEANDROS_NIC=none` in the driver) must print the `[netwatch]` line and reset, and a boot with a NIC must stay up past the deadline.
- **`wifihtbench.py`** sends N MB host → guest over the simulated `wifi0` and prints the `ht:`/`rx_ba:` lines of `/proc/net/nic` — the reorder-buffer bench for [802.11n](../hardware/drivers.md#wi-fi-qos-ht-and-block-ack).
- **`netshape=`** (a kernel knob, [networking.md](../servers/networking.md#netshape-link-emulator)) shapes a QEMU NIC like a Wi-Fi link (rate, queues, delay, loss) for TCP-recovery tests.
- **`killmt`** has `fs_io` and `fs_exit` modes (a thread exiting the group while a sibling is parked in filesystem I/O), the reproducer for lane loginhang.

`vktest` (an external binary built from the Mesa port) is the end-to-end Vulkan check: it `dlopen`s the Venus ICD, enumerates physical devices and creates a logical device on the real host GPU.

Programs link against **static musl** (the `MUSL_LINKED` list in `scripts/build-userland.sh`) for full POSIX behaviour (real `pthread`/`errno`/`sigaction`/`epoll`), against the lighter `leandros-libc` shim for `no_std` Rust programs, or against **musl** for ported software. `spawnwedge` and `killmt` are std/musl crates with their own `build.sh`, because they must exercise musl's own `pthread_create`/`fork` protocol.

`nettest`, `udptest` and `syscalltest` also run on a Linux host, so every expectation is checked against a real Linux kernel first. All three are Rust (std and libc on static musl; on the host: `cargo run -p nettest`, `-p udptest` or `-p syscalltest` in `userland/`); `syscalltest` keeps its raw system call sequences (and the `rseq` section and SYSRET probes as inline assembly) next to the libc calls. More tests in `userland/` are still C and wait for their port (`tcpresv`, `tcpstream`, `bpftest`, `brtest`, `camtest` and others) (`privtest` is a no_std crate on static musl like `exectest`); new tests are Rust ([conventions](conventions.md#rust-only)).

Some suites need particular conditions:

- **DRM master.** `drmsmoke`'s KMS cases (`ATOMIC_COMMIT`, `SETCRTC`, page flip, …) need exclusive DRM master. When the greeter's compositor holds it — the default boot — they **SKIP** with a one-line diagnosis rather than fail. To exercise them, stop the compositor first: `touch /etc/leandros/text-login; kill $(cat /run/greetd-init.pid)` (and remove the marker afterwards). Do not start Mesa clients during a `drmsmoke` run: its v3d block re-arms the device identity for every client while it runs (it takes a lock so two `drmsmoke` instances serialise).
- **A blob-capable GPU.** `venustest` needs a `--venus` host; on a host without one (such as a Mac) most phases report FAIL, not SKIP, by design.
- **Root.** `vfstest`'s permission and chroot cases, `privtest`'s positive cases and most of the suites are meant to run as root; run as `leandro` they fail with `EPERM` by design, and a failed non-root run can leave residue on the persistent image that makes a later root run fail too.
- **Network.** `nettest` reads its gateway from `/proc/net/route` and its DNS server from `/etc/resolv.conf`, so it runs unchanged on SLIRP and on `socket_vmnet`; its DNS cases resolve `example.com`, so the host needs internet access.

## Running the suites

The standard runner is `runtests.py` ([workflow](workflow.md#tools-built-on-the-driver)):

```sh
python3 .claude/skills/run-leandros/runtests.py aarch64 mytag                 # regress suite
python3 .claude/skills/run-leandros/runtests.py x86_64 mytag --repeat 3       # three fresh boots
python3 .claude/skills/run-leandros/runtests.py aarch64 drm --suite drm --virgl
python3 .claude/skills/run-leandros/runtests.py x86_64 one /bin/ptytest       # any commands
```

It boots, logs in as root on the serial console and runs each command through the driver's sentinel-framed `run`, so interleaved kernel lines cannot turn a finished run into an unknown status. A kernel panic ends the command at once with the status `panic`. `runtests.py --where` prints for every suite which run has it: `regress`, `alonenight`, a run on a kernel with other settings (`KCFG`) or none, with the reason (`BY_HAND`). `harnesstest.py` fails for a suite that is in none of these, so a new suite cannot be forgotten. A suite with boot options, RAM or devices of its own is in a list as `host:suitetest.py <suite>`. The named lists (`--suite`, repeatable) are below; `regress` has about 370 commands, the table names a part of them and `--list` prints all:

| Suite | Commands |
|---|---|
| `regress` (default) | `sigtest`, `sigtest2`, `memtest`, `scmtest`, `polltest`, `fdmaxtest`, `pipebw`, `forktest`, `shmtest`, `exectest`, `pthreadtest`, `epolltest`, `timertest`, `jobtest`, `waittest`, `sigchldtest`, `vfstest`, `nettest`, `udptest`, `pcachetest`, `procmax`, `syscalltest`, `abitest`, `membartest`, `chroottest`, `netctltest`, `pstest`, `sudotest`, `nmtest --quick` (mock), host `sshsmoke.py`, and last host `wifisimtest.py` (it reboots into its own VM) |
| `regress2` | Suites that need a kernel command line, RAM or devices of their own, each in its own VM (`host:suitetest.py <suite>`), the timing suites, and `uptrtest`, `idletest`, `racetest`; part of `alonenight` |
| `gpuq`, `venustest` | `gpuqtest` (with `--virgl` or `--venus`) and `venustest` (with `--venus`); host GPU needed |
| `net-e2e` | `netctltest`, `nmtest` (mock, full and `--ro`), host `nmrealtest.py` and host `netroamtest.py` (each in its own boot) |
| `net`, `udp`, `procps`, `netctl` | `nettest`, `udptest`, `pstest`, `netctltest` alone |
| `wifisim`, `netroam` | `wifisimtest.py`, `netroamtest.py` alone |
| `ssh`, `sshfull` | host `sshsmoke.py`, `sshsmoke.py --full` (keys, sftp/scp, git over ssh/https) |
| `drm` | `drmsmoke` (needs `--gpu virgl` or `--venus`) |

Suites added since 2026-10-18 (all in `SUITES` of `runtests.py`, or commands in `regress`). Host-side `*.py` scripts are `host:` commands that boot their own VM with a specific disk, cmdline or fault injection:

| Suite or command | What it guards |
|---|---|
| `uaccesstest` (regress) | Destinations that are valid but untouched (console, pipe, `readv`, file, socket, pty, anonymous mmap) are faulted in rather than `EFAULT`; bad ones fail cleanly |
| `epolltest cost` / `abi` / `stat` / `churn [secs] [tfork]`, `polltest` | Per-call epoll cost, ABI details, the stat table, and the churn stress (waiters, a thread spawner, a pipe poker, children exec'ing from a non-leader thread; `tfork` forks from the spawner thread). Suites `epollcost`, `epollabi` |
| `pthreadtest churn 5000` (regress) | Thread create/join/detach leaves the VMA count, `VmSize` and RSS flat (fails on >16 VMAs, >16 MB, >2 MB growth) |
| `shmtest memfd_lazy`, `shmtest bench` | Lazy `MAP_SHARED` of memfd/tmpfs: two mappings plus `pwrite`/`pread`, a kernel copy into an untouched page, `close(fd)` then touch, a forked child write; a bench of untouched and touched cost |
| `mmapbench [iters]` | `mmap`/`touch`/`munmap` microbench (anonymous and memfd, with busy siblings) used for the shootdown work |
| `mmapbench file [rounds]` | Faults on cached pages of a file on the root and of a memfd: read (in order, shared, sparse), private store, `pread` into a present and an absent buffer |
| `killmt <n> proclife` (regress) | Exec de-thread against `SIGKILL`, a fatal signal, a sibling fault and a concurrent `clone` (`exec_kill`, `exec_exit`, `exec_sibterm`, `exec_sibfault`, `exec_clone`); `exec_umount`: nothing an exec had open stays when its process ends in the middle; `self_kill`, `self_kill_sh`: a process of several threads that sends itself `SIGKILL` or `SIGSTOP` does not come back from the call (suite `selfkillrep`: many rounds) |
| `killmt <n> exec_root` (suite `execroot`) | Which page tables a CPU has loaded while `execve` changes the address space, with the last other user of the old one exiting meanwhile. `exechold` of `/proc/leandros_asfree` stretches that step |
| `pstest` (`test_kthread_exit`) | pid 1 stays init, returning kernel threads leave no process behind |
| `schedstress short`, `futextest` | Scheduler stress; futex lost-wake guard |
| `kexec -l … && kexec -u` (regress); `kexectest`; suites `kexecfdt`, `kexecblk` | Load/unload smoke; chained kexec generations (`kexecfdt` leaves the VM kexec'd gen0..gen4 and checks the FDT block is returned); kexec with the root on a block module |
| `f2fscptest`, `f2fscrashtest` (`--linux`: knob `f2fs.lxchain=1`, crashed image recovered by Linux on the box + `fsck.f2fs`, then Linux reads what `fsync` promised (`f2fstest crashscan`, only when guest and host have the same architecture) and writes on the volume; suite `f2fscrashlx`, opt-in; `--lxcp`: checkpoints in Linux's form, suite `f2fscrashlxcp`; `--full`: on a full volume), `f2fsfulltest`, `f2fsorphantest`, `f2fsgctest`, `f2fsdiotest` (blocks freed under a running O_DIRECT read) (`.py`) | f2fs checkpoint, power-cut, near-full, orphan and GC behaviour |
| `cargo test -p f2fs-server --target x86_64-unknown-linux-gnu` | the f2fs server on the host (x86_64 Linux, needs python3): a volume on a RAM disk, `fsck-f2fs.py`, a power cut after every block written: `RENAME_EXCHANGE`, and an overlay on top that replaces whiteouts |
| `blkslow`, `heldcpu`, `blkmany`, `blkfault`, `nvmefault`, `nvmeebs`, `rootpick`, `stdev`, `pcibridge` | Block layer: slow media, other tasks keep running while a request is slow (`heldcpu`), many devices, injected faults, NVMe reset after a timeout, Amazon EBS quirks (`nvmeebs`: by-id links, auto-writable root disk, 300 s stall cap), the root not depending on virtio probe order, two disks cloned from one image (`stdev`: distinct device identity), PCI-PCI bridge chains on AArch64 |
| `nitrox86` | x86_64 on an EC2 Nitro-like platform: no PIT, HPET, i8042 or display device (serial only); `/bin/timertest` plus a check that the TSC frequency came from CPUID/kvmclock and the PIT was seen absent |
| `nitrolevel` | as `nitrox86` with KVM CPUID level capped at 0xd (no leaves 0x15/0x16): the TSC rate must come from kvmclock and the guest clock must agree with the host within 0.1 % (skips without KVM) |
| `usbisoch`, `usbstalltest`, `usbunplugtest`, `udevhottest` | xHCI isochronous pipes, stalls, mass-storage unplug/re-plug, hot-plugged HID reaching the compositor |
| `ec2init` | `ec2inittest.py`: `/bin/ec2init` against `scripts/fake-imds.py` (IMDSv2 token semantics enforced) behind a slirp `guestfwd` (`LEANDROS_GUESTFWD`); key lands in root's and leandro's `authorized_keys` (ssh login with it), hostname, once per instance id |
| `nettxtest`, `netidle`, `linkmon`, `netmetric`, `udppeer`, `inload` | Net daemon sleep/wake behaviour on a full TX queue and on idle, link-change interrupts, metrics, UDP peers, a heavy-traffic input-load guard |
| `listentag`, `nettag2`, `vfstag`, `kparks`, `pollnarrow` | Narrow parking: a TCP listener's pollers, blocked VFS waiters, console poll/epoll and `VT_WAITACTIVE` park on their own key and wake on their event |
| `trialwatchtest.py`, `psklogtest.py`, `straysweep`, `memguard`, `oldgreetd`, `serialkbd`, `serialxfer`, `powerctltest.py` | The netwatch trial watch; no PSK in logs or `/proc/cmdline`; the memory guard and remote logins; init's stray sweep not killing sshd threads; the session of a greetd without login ids keeping its keyboard over an ssh login (needs a boot without a greeter); serial-console bytes never appearing as keyboard events; serial file push; power off from the greeter and a user session |
| `rpi5check` | The rpi5 kernel compile-checks inside `runtests` |
| `permtest` (suites `priv` and `regress`) | Includes the backlight group cases |
| `bttest`, `kmodctltest`, `netlinktest`, `proctest`, `strtest`, `floattest` | Bluetooth host core, module control, netlink, `/proc`, musl string conformance, hard-float C ABI |

Added in the 2026-11-11 to 11-17 wave:

| Suite or command | What it guards |
|---|---|
| `slow` (group) | The long host tests in one list; some of them are now in `regress` too: `f2fsorphantest`, `f2fscptest`, `f2fscrashtest`, `pagecache-crashtest`, `usbunplugtest`, `powerctltest`, `f2fsfulltest` and `trialwatchtest`. Each has its own timeout (`HOST_TIMEOUTS` in `runtests.py`) because a single 300 s default either killed them or hid a hang. Gate with `--suite slow` |
| `virgl` (group) and `audio-session`, `video`, `clickmove`, `udevhot`, `coreutils` | `host:virglsessiontest.py <name>`: each boots a virgl COSMIC session of its own and checks one thing (audio reaching the sink, video playback, a click moving the pointer, a hot-plugged device, a brush guest running coreutils). `virgl` runs the first four |
| `gpuev`, `gpuevneg` | `host:virglsessiontest.py <name>`: per-process proof that the COSMIC desktop is drawn by the GPU. For the greeter, compositor, panel, notifications, OSD, Files, Store and Terminal it asks for a hardware Mesa driver, an open DRM node (`/proc/<pid>/fd`) and, where the process logs one, a virgl/Venus renderer name; a missing process or a software rasteriser fails. `gpuevneg` adds one Files window forced onto tiny-skia and passes only if that process alone is red. The panel applets are tiny-skia only and are listed, not failed. |
| `cosmicapk` | The COSMIC packages from the Alpine lock: icons resolve, a per-device machine-id, `apk upgrade` leaves our packages alone, packages whose files the image replaces can be reinstalled. Needs the network. |
| `portalshot` | A live session where the portal `Screenshot` call must return response 0 and a non-empty PNG. The probe grants the PermissionStore permission first, as the Access dialog would, otherwise the portal waits on a dialog nobody answers |
| `portalloop` | By hand, about 20 min. One live session in which the portal, its cosmic backend and the permission store are ended and started again for 15 minutes; each time a client asks for a screenshot with a time limit. On a hang it writes down the threads, descriptors and unread socket bytes of the portal, both backends and the bus. At the end it leaves a permission dialog open while another client leaves the bus, which hung the portal up to 1.22.1-r1 |
| `vkwl` | x86-64 `--venus`: a Vulkan swapchain on a Wayland surface into cosmic-comp, frame callbacks counted |
| `longline` and `rawline` | The serial input path: an 85-step command of about 4 KB must run, and (`rawline`) typed as one unpaced burst it must arrive above a minimum end-to-end rate. They exist because of the COM1 receive-FIFO trigger (set to 14 bytes on x86-64 so console input is no longer starved) |
| `execdev` (regress) | an `ET_EXEC` image whose segments sit at the QEMU virt GIC and UART addresses must run: every aarch64 user page-table root used to carry kernel-only identity pages there, which shadowed the user mapping and made MAME (linked at lld's default base) fault forever. Fixed in `arch/aarch64/src/paging.rs` |
| `harness` | `harnesstest.py`: the harness itself (line-buffered output, automatic `-D` when host tracing is on, quoted commands surviving the ssh hop) |
| `podsmoke`, `podbridge`, `podpasta`, `podpause`, `podovl` | Root and rootless `podman run`, the default bridge, pasta port forwarding, pause/unpause, the native overlay storage driver |

Added in the 2026-11-17 to 11-28 wave (suite names as in `SUITES`; `host:` scripts boot their own VM):

| Suite or command | What it guards |
|---|---|
| `flatpak`, `appstream` | `flatpaktest.py`: a network-free Flatpak run against a local OSTree repo and a `--user` remote of its own (install, run under the real `bubblewrap`, on both architectures); `appstreamtest.py`: the appstream refresh against a local `file://` OSTree `appstream2` branch, using the guest's architecture |
| `kmodbuild`, `kmodsuite` | `kmodbuildtest.py` builds the modules; `kmodsuitetest.py` boots a private `=m` kernel (build-id checked) and runs the real `kmodctl` to load and unload `virtio_net`, `nvme`, `iwlwifi`, `brcmf` and `sdhci`. A second boot with `kmod.helper=1` checks that the kernel's own loading obeys `/etc/modprobe.d`. Both are in the default list |
| `v6inject` | `v6injecttest.py`: router advertisements (including the MTU option), DAD claims and a DHCPv6 peer injected from a Linux peer on a second NIC, and a default router that announces itself only when asked or not for a while |
| `leakdns` | Sixteen leaked uid-1001 user-namespace holders must not break DNS and the stack teardown that follows |
| `conloss` | `conlosstest.py` and `/bin/conloss`: console lines survive a flood, and `/proc/sysstat` carries the UART drop counters; it compares only its own run's lines, since a shared VM log holds earlier ones |
| `failevid` | A failing suite saves its serial log, its full output and the host load (and, for a timeout, a CPU sample of the QEMU process) so the failure carries its own evidence |
| `deadtimer` | `timertest deadtick` re-arms a stall inside one boot until the x86-64 LAPIC periodic tick really dies, so the fix is shown to be the thing that keeps it alive |
| `sdcard` (opt-in, aarch64) | `sdcardtest.py` builds the `raspi4b` kernel with `sdhci.discard=1` and boots it from a card with a partition table on QEMU's emulated Pi 4: file systems mounted from loop devices, `fstrim` and the mount option `discard` through the SD card driver |
| `sdlocktest.sh` (not in `runtests`) | [`scripts/sdlocktest.sh`](../../scripts/sdlocktest.sh): boots the QEMU `raspi4b` build with a given image as the SD card and checks the write-grant verdict (granted for an f2fs volume labelled `leandros-root`, locked with a stated reason for anything else) |
| `usbprofile-test.sh`, `scripts/check-usbroot-nosdhci.sh` (not in `runtests`) | The Pi 5 USB-root profile builds without the SD driver and its stick image writer and tryboot staging tools work |

Added in the 2026-11-28 to 12-06 wave (suite names as in `SUITES`; "opt-in" suites are not in the default regress):

| Suite or command | What it guards |
|---|---|
| `futex`, `mmapfixrace`, `faultvma`, `vfs`, `nsrun` | Single-purpose suites: `futextest` alone (the futex plus poll lost-wake guard; a hang is 30 s without a new round trip, so a loaded host does not trip a fixed deadline); `MAP_FIXED`/`MREMAP_FIXED` over more than 8 MiB against a sibling thread's `mmap` (no hole the sibling can land in); an unhandled user fault's kill line must name pid, comm and the VMA; `vfstest` alone (including OFD byte-range locks and `/proc/diskstats`); `mnttest nsrun` (rename and link whose operand goes through an f2fs symlink into `/run` or `/tmp`, in root, mount, user+mount and bind+tmpfs namespaces) |
| `devmem` | `devmemtest`: `/dev/mem` refuses RAM (read, write, `mmap` give `EPERM`), reads device ranges, needs `CAP_SYS_RAWIO`; writes are tried only after a read was refused |
| `blkpgreg` | `blkpgtest`: `BLKRRPART` and BLKPG add/delete make a partition mountable by `/dev` name, `LABEL=` and `PARTUUID=` |
| `ssh` (parts) and `sshwhole` | `sshsmoke.py` split into six phase groups that run as separate commands, so no shard waits on one 20-minute suite; `sshwhole` is the unsplit run. Likewise `trialwatch` (setup, blip, loss, promote) and `f2fsckpt` (count, plain, cfg). `stoplocktest.py`, `espresettest.py` (`--only`), `usbunplugtest.py` (case names) and `hostcratetest.py` (`--part N/M`) are in the lists in parts, too; `harnesstest` checks that the parts of these four are the whole test. Every case runs once across the parts; a part is scheduled by its share of the unsplit run's recorded duration until it has its own record |
| `v4l2comp`, `vdec`, `uvc` | `v4l2-compliance` (Alpine `v4l-utils`) against the `vdec-test` node with asynchronous jobs; `vdec` (`vdectest` and the UVC probe) covers the V4L2 m2m framework (stateful and stateless nodes, media controller, `EXPBUF`, events) and `uvc` a fake UVC camera (`uvc.fake=1`) through the real capture path. `jobtest` restores the terminal after each case and bounds its `WCONTINUED` poll |
| `kvm`, `kvmv2`, `kvmvhe`, `kvmmte`, `kvmgate` | The aarch64 KVM implementation, which exists only in kernels built with `CONFIG_KVM=y` (off by default on aarch64): `kvmtest all` on a GICv3 or GICv2 machine, the VHE variant, and guest MTE. `kvmgate` is the meta-suite (`kvm`, `kvmv2`, `kvmmte`, `kvmvhe`) with a `CONFIG_KVM` preflight; run it as `fleet run <sha> --arch aarch64 --kcfg kvm --suite kvmgate` ([workflow.md](workflow.md#locks-the-regress-farm-and-lane-discipline)). EL2 exists for the guest only under TCG (`virtualization=on`), so HVF and KVM hosts skip |
| `kvmgen` | KVM as a module (`--kcfg kvmmod`), both architectures: its hooks called from inside another module while a guest loses its RAM and closes its VM; a refused call of the module fails it |
| `kvmqemu`, `kvmqemuv2`, `kvmqemumig` | Opt-in: unmodified QEMU with `-accel kvm` inside the guest runs an Alpine guest (two vCPUs, virtio over MSI-X); `kvmqemumig` is only the save and restore (migrate to a file and back) case. Needs `CONFIG_KVM=y` and network for `apk` |
| `el2boot`, `kexecel2` | A non-KVM kernel entered at EL2 with E2H set and the MMU on must boot and drop to EL1; the EL2 stub hands EL2 down kexec chains (`kexecel2`, TCG with `virtualization=on`, a KVM-sibling build) |
| `kexectryboot` | A kexec-started kernel ignores an inherited `leandros.tryboot=1` (no deadline reset); `kexec --reuse-cmdline` drops it |
| `mcfgseg`, `nitrolevel` | x86-64 only: an MCFG record with its segment and bus range is kept and a device behind a `pxb-pcie` expander is enumerated; the Nitro-like guest with CPUID leaves 0x15 and 0x16 hidden (`-cpu host,level=0xd`, knob `LEANDROS_X86_KVM_LEVEL`) gets its TSC rate from kvmclock |
| `ffreq`, `e2fs` | The packages that come from the LeandrOS APK repository ([ports.md](../userland/ports.md#how-ports-are-built)): the libavcodec family on both arches (and on aarch64 `rpi-ffmpeg9`, with the `hevc_v4l2request` hwaccel), and `e2fsprogs-leandros` as the image's e2fsprogs |
| `flathub`, `storeclick` | A real Flathub app (Flatseal) installs and runs sandboxed on virgl, and installs through the COSMIC Store's own UI (search, card, Install) |
| `ccterm`, `bttest`, `autologin` | A coding CLI under `cosmic-term` on both arches; `btm` with all six widgets in `cosmic-term` (needs `/proc/diskstats`); greetd `initial_session` autologin from `lib/instsetup` with a renamed user |
| `seatdesk` | The greeter and the desktop with `seat=1 greeter=user`: no compositor runs as root, `leandros-seat` gives them their keyboard, another program of the session does not get it (`EACCES`), and a switch of the virtual terminal and a logout work |
| `instsetup`, `guiwalk`, `rawwrite`, `dbreinstall`, `dbwindows` | Opt-in installer suites ([../userland/installer.md](../userland/installer.md)): a personalized wipe-mode install on NVMe (about 25 minutes per arch), the installer GUI's setup pages in a live GPU session against a fake backend, raw block-write MB/s floors on virtio-blk and NVMe, and the keep-home dual-boot reinstall (x86_64 only, needs the fixture), and an installation next to a Windows on a disk made for it (a hibernated one is refused, its partitions stay the same byte for byte) |
| `f2fscrashlxext`, `f2fscrashlxbig`, `f2fscrashlxh1` (group `f2fscrashlxv`) | `f2fscrashtest.py --linux` with the volume made by Linux `mkfs.f2fs` (extra attributes, 2 GiB, directory-heavy): the default-on `f2fs.lxchain` recovers and Linux `fsck.f2fs` agrees |
| `nvmod`, `kmodkapi`, `sleepstress`, `ksyncsleep` | The NVIDIA module (opt-in; builds, refuses without a display function, `EBUSY` once DRM is registered); the module API self test in the kernel (`ktest=kmodkapi`, in the default run); six kernel threads looping `msleep` under a busy-waiting watcher; IRQ-completion waits under a `spin::Mutex` sleep instead of spinning |
| `vrr`, `i915multi`, `i915hotplug`, `i915infence`, `hdmiaud` | DRM: a simulated VRR sink (`drm.vrrsim=1`); three CRTCs on the stub pipes B and C with per-CRTC events, vblank and fences; fake external sinks through `DRM_DEBUG_FAKE_HPD`; NONBLOCK atomic commits with a pending `IN_FENCE_FD` (the fake engine holds fences for `i915.fake_exec_ms`) and PREAD/PWRITE of a busy object whose handle is closed or whose caller is stopped or killed; the Pi 5 HDMI audio logic (host only) |

Test boots run with `ksync.atomic_sleep=strict` (Linux's `CONFIG_DEBUG_ATOMIC_SLEEP`): a sleep in atomic context panics with its call site instead of logging one line; `LEANDROS_ATOMIC_SLEEP=warn` opts out. Harness forwarding ports come from 20000-31999 with a per-tree offset and a bind check, and a QEMU "Could not set up host forwarding rule" exit retries with new ports, so concurrent farm runs do not collide; the session harnesses delete their `/tmp` image copies on every exit path.

**Running the whole regress faster.** `runtests.py --shards K` splits the command list over K concurrent runs, longest first by the durations recorded from earlier runs (`$RUNTESTS_DURATIONS`, default under `~/.cache/leandros/`), each with its own VM, run id and reflink copy of the images, and then merges them into the same `=== ` lines and one summary; every command still runs, and the overall result is PASS only if every shard passes. Self-booting host suites each get a private fsynced clone of the tree's boot image, root image and UEFI variables: before that, QEMU's image write locks made concurrent suites die instantly with no output. Their output is captured to `logs/<suite>.log`. A full x86-64 regress including the build took about 1030 s sharded against about 2600 s before.

**Harness behaviour worth knowing before trusting a result.**

- *Long command lines are staged.* brush repaints the whole edit line for every input burst, so typing an N-byte line costs O(N^2) serial output. Lines longer than `LEANDROS_LONG_LINE` (default 600) are written to a guest file in 300-byte typed pieces and run with `.`; `raw` mode (the `rawline` suite) never stages. Before this, a 3.7 KB line was cancelled and retried until the suite timed out with the guest idle.
- *The prompt is found under kernel log lines.* A prompt glued to a timestamped kernel line (`[   26.096999] [USB-MSC] ...`, any tag, any case) used to hide it, so the driver waited out a 3 s timeout per command; that looked like an echo stall on x86-64 and was the harness.
- *Arch-only host suites skip* on the other architecture instead of failing, and `runtests` re-boots its VM after a host script that booted its own.
- *Lines the harness parses are written with one `write()` each* (init's status and reboot-request lines), so another writer cannot splice into them. Splicing was the real cause of two sightings once read as lost output: an aarch64 diagnostic that bypassed the console lock ("lost console line") and long x86-64 console lines, which are now staged and written whole up to 2048 bytes.
- *Output is line-buffered* and farm runs do not depend on the waiting client (see [workflow](workflow.md#locks-the-regress-farm-and-lane-discipline)).
- `ffsession.py --noterm` skips the cosmic-term step, which the session tests (`blanktest`, `portalshot`, the virgl suites) do not need and which was their main flake; `ffsession` runs under an inner time budget and prints `DIAG` lines (serial tail, `steps.json`) when it is killed, so a timeout carries its own evidence.

Known flakes (re-run once under the lock before investigating): the `nettag2test` wake-count cases, `sigtest timed_wait_stop_resumes_remainder`, `timertest realtime_is_not_uptime`, `scmtest tcp_connect_refused`, `sshsmoke ssh_hostkey`. A wedged `socket_vmnet` bridge (one stalled VM deafens the others) makes `runtests` fall back to SLIRP.

`portalshottest.py <arch> [tag]` (suite `portalshot`, also in `regress`) boots the same session, then as `leandro` runs `leandros-sysbus portal screenshot 90`: it grants the PermissionStore "screenshot" permission (otherwise the portal waits on an Access dialog nobody answers) and requires Screenshot response 0 and a non-empty PNG. About 1.5 min per arch.

`portallooptest.py <arch> [tag]` (suite `portalloop`, by hand) runs `portalloop.sh` as root in such a session. `PORTALLOOP_SECONDS` (900) is the length of the loop, `PORTALLOOP_LIMIT` (90) the time a client has. Read the lines `PL LOOP`, `PL HANG` (with the wait of the portal's main thread), `PL RECOVER` (what ended the hang) and `PL DIALOG`; the dump follows between `DUMP-BEGIN` and `DUMP-END`. LeandrOS has no `/proc/<pid>/stack`, so it holds no stacks. `/bin/proctest sockq PID...` prints the unread bytes of every socket of a process.

The graphical session has its own tests outside `runtests.py`, because `regress` boots without a compositor. `blanktest.py <arch> [tag]` boots a GPU session (`ffsession.py --nofirefox`) and runs `/bin/blanktest` against cosmic-comp. The test powers every output off and checks four things: frame callbacks keep coming at about 1/s, a window mapped while the outputs are off gets its first callback, an idle inhibitor on such a window does not resume idle, and the compositor leaves the outputs off ([ports/cosmic-comp](../../ports/cosmic-comp/README.md)).

A command `host:<script> [args]` runs a script from the skill directory on the host. Output goes to `$FFSESSION_OUT/tests-<tag>/` (default `/tmp/ffsession`): every command's output, the serial log, QEMU's full serial log and `summary.json`; the exit status is 0 only if every command returned 0 with a known status.

For a single long command by hand, [`scripts/scmrun.py`](../../scripts/scmrun.py) keeps one serial connection open and reads until an optional completion marker. A persistent reader is necessary: QEMU drops serial output while nothing is attached, and a long test run then looks like a hang. Build the marker so that it does not appear in the command line itself — the tty echoes the command, and a marker matched from the echo ends the read before the test has printed anything (`echo "M13""RC=$?"` is typed as `M13""RC=` and printed as `M13RC=`).

Integration verification of a wave runs the full battery on both architectures — every suite above, a graphical session on each GPU path, VT switching, power-off and restart, `privtest` as root and as `leandro` — and checks the serial logs for `panic`, `[WDOG]`, `[PF]`/SEGV (other than the suites' intentional faults) and `[BUDDY]` lines ([workflow](workflow.md#lanes-and-waves)).

## Suites added in December 2026

Keys of `SUITES` in `runtests.py` (the earlier suites are above). The help text (`runtests.py --help`) describes most keys. `--list` prints the expanded commands and boots nothing, `--only FILE` keeps only the commands listed in a file and `--skip FILE` drops them; both filters apply after suite expansion. A suite that runs zero commands looks like a pass, so check the count when you pass a key; the key is a `runtests` suite name (`kmodsuite`), not a `host:*.py` script.

| Key | What it guards |
|---|---|
| `proc`, `procdirfd` | `/proc` semantics (`proctest`, `pstest`, `procdirfdtest`: stable inodes, zombies, `(deleted)` links, open-time gates, pid-namespace listings, crun-style dirfd-relative opens in user+mount+pid namespaces); `proctest bench` is the perf gate for migrated paths |
| `systree` | the synthetic `/sys` tree: skeleton, symlinks, stat/readdir agreement, inode stability, read-only |
| `cdev` | the device-number table and `/dev` on memfs (`cdevtest`; `cdev.selftest=1` hot-plug hooks) |
| `memfs`, `memfdbench`, `mnt`, `vfs` | tmpfs on memfs, memfd costs, the mount API and mount namespaces, the VFS cases |
| `fsabi`, `fsmod`, `fusemod`, `ovlmod` | the filesystem-module ABI (`hellofs`), xfs as a module, FUSE as a module (autoload, `EBUSY`, daemon, reload, blacklist), overlay as a module (including mount/`rmmod` races) |
| `fuse`, `odirect`, `f2fsstress` | FUSE data path and shared mappings, `O_DIRECT`, an eight-process f2fs stress with a watchdog |
| `xfsro`, `xfsrecov` | xfs read-only and recovery on crafted images (13 dirty images, two boots per image; long host timeouts); crash matrices are checked against Linux |
| `hostunit`, `hostcrate` | host only: `cargo test` of the stand-alone test crates (`*-tests`) and the harness (`hostunittest.py`), and of the crates of the system themselves (`hostcratetest.py`, x86_64 runs; a crate with a `#[test]` that is in none of its lists fails). A file that needs the kernel around it but whose tests do not gets a `*-tests` crate that includes it |
| `droptest` | `drop_caches` makes reads cold: asserts sectors read after level 3, f2fs on the root, xfs on a read-only fixture |
| `blkzc`, `blkflush`, `nvmeq`, `pinmem` | block-layer zero-copy, flush ordering, NVMe multi-queue, DMA-pinned page semantics |
| `tun`, `tcpresv`, `tcpstream`, `tcpstream0`, `loshardtest` | `tun`, TCP reserve/commit copies, loopback TCP streams (with and without placement), loopback shards |
| `wakelat`, `starve`, `schedstress3`, `ksync` | wakeup latency limits, starvation diagnostics, scheduler stress, the kernel locking self-tests (including the spinning `IoMutex` contention case) |
| `memtest5`, `memtest25`, `timertest5` | repeat suites for flaky-by-race cases |
| `x86exit`, `x86exitnull`, `vdsotest`, `kvmx86`, `kvmx86opt` (its options that are off by default, on), `kvmqemux86` | non-canonical-RIP exits, the vDSO clock, the x86 KVM backend and an unmodified QEMU guest on it |
| `svc` | runit supervision of `/etc/service` (sshd under runit); dnsmasq, chronyd and tailscaled are off after a boot, and start and stop through `sv` |
| `taskmax`, `oomtest` | task-table limits, out-of-memory census. `taskmax` boots a 16 GB guest, so nothing runs it by itself: run it after a change to the task tables. Its cases that fit in every guest (`limits`, `loops`, `mounts`, `ptys`, `devpts`) are in `regress`. `oomtest16` is `oomtest` in a guest of 16 GB, also by hand. On a machine with the graphical login up, init's memory guard ends programs before the kernel does and some cases of `oomtest` fail: run it with `/etc/leandros/text-login` in place |
| `alonenight` | what is slow (crash, recovery, unmount, roaming, containers, kernels of their own), `regress2`, and what is fast but has not passed on both architectures yet. Several hours of machine time in all. Not in `regress`; the farm has to start it by itself once a night on `main` |
| `kvm*`, `nfs`, `usbfs`, `usbhelper` | need a kernel with other settings: `--kconfig kvm`, `nfs`, `usbfsmod` or `usbfsy` (`fleet run --kcfg <name>`). On the standard kernel they can only fail |
| `wdt`, `zen4boot` | `/dev/watchdog` (host logic test and boots), the 32-CPU AMD boot test |
| `amdfake`, `drmfmts`, `mt7921sim` | the fake AMD UAPI backend, DRM format and framebuffer checks, the MT7921 simulator |

A host machine does not have to be Linux: `runtests` failure evidence works on macOS (no `/proc/loadavg`, BSD `ps`), `wdttest.py` takes `WDT_HOST_TARGET` and `WDT_CARGO_TARGET_DIR` so its host-logic `cargo test` runs natively on a Mac, and `imgclone` uses `/bin/cp -c` there so a gnubin `PATH` does not turn APFS clones into dense copies.

`runtests.py` also changed in December 2026: it cleans its output directory at start and merges the shard results into one top-level `results.txt` (no stale FAIL line beside a PASS); a host test that times out gets `TERM` so its cleanup stops its VM, and a VM leaked by a previous test is reaped before the next one; `LEANDROS_RUN_CMDLINE` exports the run's extra kernel command line to host tests (a suite that needs a different desktop setting boots a private image). New guards include kernel stack guard and race tests, a USB flush test, a wait/reap suite and a block-layer batch test. [farmvm](farmvm.md) describes the big KVM guest that hosts aarch64 shards.

## Fresh images

Run the suites against a **fresh disk image** when the result matters. Images persist across boots, and a suite that has already run against one can leave state that changes the next run's outcome — `O_TRUNC` clears a file's data but not its xattrs, which is exactly the sort of thing that manufactures a phantom architecture-specific failure. `vfstest` in particular leaves residue (`/tmp/jail`, xattr test files) and should run once per fresh image.

A rebuild (`./scripts/build-all.sh --arch <arch>`) writes a fresh root (`f2fs-data0`). It does **not** touch `f2fs-data1-<arch>.img`, the persistent `/home` volume: that is the user's data. Tests do not dirty it either: `driver.py start` boots a throwaway copy-on-write clone of it (`f2fs-data1-<arch>.run-<RUN_ID>.img`, replaced at every start, removed by `stop`), so concurrent runs never share one writable home image and nothing a suite writes there survives the run. `LEANDROS_PERSIST_HOME=1` boots the persistent image itself, for checking that something persists. The f2fs cases of `vfstest`, `permtest` and `exectest` run in their own directories on that volume (`/home/.vfstest`, `/home/.permtest`, `/home/.exectest-redir`), so they still cross a mount point as they did on `/data`. For parallel runs, clone the root copy-on-write rather than sharing one ([workflow](workflow.md#build-outputs-and-image-provenance)).

## Show a new guard failing before you trust it passing

Every recent guard in this tree was run against the unfixed kernel first, against a prediction written down in advance, and several were falsified afterwards by mutating the fix back out and checking that the *predicted* subtests failed with the *predicted* messages. That matters because the most common way to ship a useless test here is for it to pass by not running: a passing test bounds only what it executed, and `scmtest`'s `fork_exec_inherit` passed for months while never once calling the `shutdown(2)` that was broken.

Related practices:

- **Assert that the assertions ran.** `venustest`'s blob phase carries a gate asserting its own assertions executed, which is what distinguishes "passed" from "silently skipped". "The ioctl returned 0" proves nothing when the risk is a silently wrong wire protocol.
- **Assert on your own objects.** A `drmsmoke` case that compared a device-wide object count flaked one run in four, because the greeter's compositor allocates in the same registry; it now asks the kernel about the specific object it created (refcount 2 with handle and framebuffer, 1 after destroy, 0 after close).
- **A test can race too.** `waittest`'s `wait_on_process_group` "kernel flake" was a race in the test (the child's `setpgid(0,0)` against the parent's `waitpid(-pid)`), deterministic on one host. Before blaming a change, run the same test against the unmodified kernel (one way: `mcopy` a baseline `kernel.elf` into a copy of the boot image).
- **Suspect the harness when output looks like escape codes.** A coreutils score of 51/105 was the harness: it returned before the command ran and dropped the one output line glued to a bracketed-paste sequence. The true score was 104/105 ([methodology](methodology.md)).

## A pause of the host is not a fault of the kernel

A loaded host stops a vCPU for up to seconds. A test with a limit in wall time then fails without a fault. In this order:

- **Do not measure wall time** where the guest's own progress can be judged: burn CPU time (`CLOCK_PROCESS_CPUTIME_ID`), read a counter where it cannot move on (`timer_getoverrun` inside the handler), wait for the line that says the step is done instead of sleeping.
- **Ask the kernel's record** where time is the subject: `host 1` in `# late_tick` (`/proc/rqhold`) and in `[WDOG] cpuN ticks again` ([debugging](debugging.md#stall-diagnostics-wdog-and-timer)). `hostpause.py` judges the serial log for the host-side tests; `smpwaketest` measures anew when such a pause covers a late wait. Without evidence of a pause the failure stands, as do a lost wakeup, a CPU that answers the NMI and one that never ticks again.
- **Repeat** only where the fault would show in every round, and say so in the test (`conloss_atomic`).

## See also

- [Workflow](workflow.md) — the driver and runners.
- [Debugging](debugging.md) — when a suite stalls or goes silent.
- [Methodology](methodology.md) — controls, refuted premises.
- [Programs](../userland/programs.md) — the non-test userland.
