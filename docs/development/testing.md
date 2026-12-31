# Testing

LeandrOS is tested by programs that run inside a QEMU guest on both architectures, driven over the serial console by `runtests.py`, and by host scripts that boot a guest of their own with particular disks, devices or kernel options. The default list, `regress`, has about 390 commands; a longer nightly list and by-hand suites cover what is slow or needs special hardware. This page says how to run them, what the runner does, which suites exist, and the rules that keep a pass meaningful.

## Running the suites

The runner is [`.claude/skills/run-leandros/runtests.py`](../../.claude/skills/run-leandros/runtests.py). On the farm it is started by FleetCI ([workflow](workflow.md#locks-the-regress-farm-and-lane-discipline)); by hand:

```sh
R=.claude/skills/run-leandros
python3 $R/runtests.py aarch64 mytag                      # regress
python3 $R/runtests.py x86_64 mytag --suite vfs --suite mnt
python3 $R/runtests.py x86_64 one /bin/ptytest            # any commands
python3 $R/runtests.py x86_64 t --list                    # the expanded command list; boots nothing
python3 $R/runtests.py --where                            # which run has each suite
```

It boots, logs in as root on the serial console and runs each command through the driver's sentinel-framed `run`, so kernel lines mixed into the output cannot turn a finished command into an unknown status. A command `host:<script> [args]` runs a script of the skill directory on the host instead.

| Option | Effect |
|---|---|
| `--suite NAME` (repeatable) | Add a named list of commands. No commands and no `--suite` means `regress`. `--help` describes every name |
| `--list` | Print the expanded commands, after `--only` and `--skip`, and exit |
| `--only FILE`, `--skip FILE` | Keep or drop the commands listed in a file (one exact command per line), after suite expansion |
| `--where` | For every suite: `regress`, `alonenight`, a kernel with other settings (`kcfg`), or by hand with the reason |
| `--gpu none\|virgl\|venus`, `--virgl`, `--venus` | The guest's GPU (default none) |
| `--cmdline "ARGS"` | Boot a copy of the image with these extra kernel arguments. Several suites set their own |
| `--repeat N` | Boot N times and run the whole list each time |
| `--shards K` | Split the list over K concurrent VMs, longest first by recorded durations, and merge the results |
| `--timeout S` | Per-command timeout before scaling (default 300; host tests have their own in `HOST_TIMEOUTS`) |
| `--mode M`, `--keep` | The driver's start mode; leave QEMU running at the end |

Output goes to `$FFSESSION_OUT/tests-<tag>/` (default `/tmp/ffsession`): `results.txt` with every command's output, the serial log, QEMU's full serial log and `summary.json`. Each command prints one line, `=== <cmd>: RC=<n> [<status>, <secs>s] fails=<k>`. The exit status is 0 only if every command returned 0 with a known status. A suite that expands to zero commands looks like a pass, so check the count when you pass a name.

What the runner does besides running commands:

- **Retry and the flake ledger.** A failed command is retried once (`RUNTESTS_RETRY_FAILED=N`, 0 turns it off). A pass on retry is a flake: the line says `flake=1/2`, the verdict stays PASS, and a row goes to the ledger `RUNTESTS_FLAKE_LEDGER`. The commands in `NO_RETRY` (`fpostest`, `sockrace`, `f2fsdiotest`) are never retried.
- **Evidence.** A command that fails leaves `fail/<NN>-<name>/` with its serial log, its output, the host load and, for a timeout, a CPU sample of the QEMU process (suite `failevid` tests this). A kernel panic ends the command at once with the status `panic`.
- **Guards after every command.** The run fails when `/proc/rqhold` shows a missed signal kick (`miss` above 0), when the task list check reports a bad link, or, with the lock checker on, when the checker printed a new finding ([below](#the-lock-checker)).
- **Strict atomic sleep.** Test boots run with `ksync.atomic_sleep=strict`: a sleep in atomic context panics with its call site. `LEANDROS_ATOMIC_SLEEP=warn` opts out.
- **`vfs.fast=2`** on the command line compares every fast `stat` and `open` answer with the general path; the run fails when one differed.
- **Not applicable.** A suite that cannot run on this architecture, host or kernel build is reported as `skip` with the reason, not as a failure.
- **Sharding.** Each shard has its own VM, run id and reflink copy of the images. Host tests that boot their own VM get a private clone of the boot image, the root image and the UEFI variables. Forwarded ports come from 20000 to 31999 with an offset per tree and a bind check.
- **Disk cache.** The runner sets `LEANDROS_DISK_CACHE=unsafe`, so a guest fsync does not wait for the host's disk; the data survives a killed QEMU, not a host crash.
- `LEANDROS_RUN_CMDLINE` gives host tests the run's extra kernel command line. A VM leaked by one test is reaped before the next.

`runtests.py` also runs on macOS. For one long command by hand, [`scripts/scmrun.py`](../../scripts/scmrun.py) keeps one serial connection open and reads until an optional completion marker; build the marker so that it does not appear in the command line itself, because the tty echoes the command (`echo "M13""RC=$?"`).

### Which run has a suite

| Run | Content |
|---|---|
| `regress` | The default and what the merge queue runs on both architectures |
| `regress2` | Suites that need a kernel command line, RAM or devices of their own, each in its own VM (`host:suitetest.py <suite>`), and the timing suites |
| `alonenight` | What is slow (crash, recovery, unmount, roaming, containers, private kernels), with `regress2`. Several hours; meant to run once a night on `main` |
| `kcfg` | Suites for a kernel built with a fragment of `configs/` (`fleet run <sha> --kcfg <name> --suite <suite>`, or `build-all.sh --kconfig <name>`). On the standard kernel they report that they need it |
| by hand | Needs a host GPU, 16 GB of guest RAM, the network, or is only worth running after a change to one thing; `--where` gives the reason |

`harnesstest.py` (suite `harness`) fails for a suite that is in none of these, so a new suite cannot be forgotten. It also checks that the parts of the tests that are split over several commands (`sshsmoke.py`, `trialwatchtest.py`, `stoplocktest.py`, `usbunplugtest.py`, `hostcratetest.py` and others) add up to the whole test.

### The KVM gate

KVM is built into the default x86-64 kernel and not into the AArch64 one. The AArch64 KVM suites therefore need a kernel built with the `kvm` fragment:

```sh
fleet run <sha> --arch aarch64 --kcfg kvm --suite kvmgate
```

`kvmgate` is a meta-suite: it runs `kvm`, `kvmv2`, `kvmmte` and `kvmvhe`, each in a `runtests` process of its own (up to `--shards` at once), after checking that the kernel has `CONFIG_KVM=y`. It is one command in `--list`, and it is "not applicable" on x86-64 and on a kernel with KVM as a module (`--kcfg kvmmod`, suite `kvmgen`). EL2 exists for a guest only under TCG (`virtualization=on`), so these suites run there.

### The lock checker

`--cmdline lockdep=1` (or `strict`, which panics at the first finding) boots with the lock order checker ([debugging](debugging.md#the-lock-checker)). The option then goes with every suite of the run, also with suites that set a command line of their own, and `scripts/set-image-cmdline.sh` keeps it when a host test replaces the image's line. After each command the runner reads the new part of the serial log: a `[LOCKDEP]` finding that was not seen before fails the run as `lockdep guard`. It also reads `/proc/lockdep` and fails when the checker is not on, and says so when its tables are full. Host tests that boot their own VMs are covered through a note file the driver writes. Suite `lockdep` (`lockdeptest.py`) plants faults and requires that the checker finds them; suite `irqpanic` checks that a panic from interrupt context reaches the console under `lockdep=strict`.

### Failure injection

Two boot options make allocation failures available to tests; both are off by default and `regress` boots with both.

| Option | Control file | What it fails |
|---|---|---|
| `mm.failinj=1` | `/proc/sys/vm/failnth` | Write `N`: the N-th following fallible memory-management allocation of the writer's address space fails once. `N <site>` counts one site only, `N+ <site>` fails that one and every later one. Reading shows what is left and the failures per site ([`mm/src/failinj.rs`](../../mm/src/failinj.rs)) |
| `mm.failinj=2`, `=3` | none | The page-cache flusher, or every write-back, gets no memory (suites `pcachebgfail`, `pagecache-nomem`: nothing may be lost) |
| `kmem.failinj=1` | `/proc/sys/vm/kfail` | Kernel heap and buddy allocations of the writer's thread group: `nth N`, `size S [K]`, `locked 1` (every allocation under a spin lock), `order K`, `pages [N]`, `scatter K`, `scatterfail N`, `atomic 1`, and the slow-path probes `retry` and `starve` ([`mm/src/kfail.rs`](../../mm/src/kfail.rs)) |

The suites built on them are `oomfail` (`oomtest failinj`, `failsites`, `tmpfault`), `oomkfail` and `oomklocked` (a syscall corpus with the heap refusing), `oomkfailkill` (with `kalloc.kill=1`), `oomkscatter`, `oomkslow`, `oomknofail`, `oomklog`, `procseq`, `ckbuf`, `mntgrow`, `socknomem` and `forkrestart`. Block devices have their own injected faults (`blkfault`, `nvmefault`, `blkfua`), and the f2fs and xfs crash tests cut the power by killing QEMU.

## Regression suites

The test programs live in [`userland/`](../../userland) and are installed in `/bin` on the root image. Each prints a `PASS`, `FAIL` or `SKIP` line per case and exits non-zero on failure. New tests are Rust ([conventions](conventions.md#rust-only)); a few older ones are still C (`tcpresv`, `tcpstream`, `bpftest`, `brtest`, `camtest`). `nettest`, `udptest` and `syscalltest` also run on a Linux host (`cargo run -p <name>` in `userland/`), so their expectations are checked against Linux first.

The tables below name the suites people look up; `runtests.py --help` and `--list` are complete.

### Processes, memory and scheduling

| Program or suite | Coverage |
|---|---|
| `memtest` | fork and copy-on-write, `mremap`, buddy churn, `MAP_SHARED`, filling RAM without a leak, W^X refusal. `memtest5`, `memtest25`: repeats |
| `uptrtest`, `uaccesstest` | The kernel reading and writing user memory that is valid but not yet mapped, and bad pointers failing cleanly |
| `shmtest` | Shared anonymous memory across `fork()`, memfd and tmpfs mappings touched lazily |
| `pcachetest` | The page cache: read and write against shared mappings, truncate, `O_APPEND`, durability, eviction |
| `forktest`, `waittest`, `sigchldtest`, `racetest` | Process lifecycle, `wait4`/`waitid`, `SIGCHLD`, SMP races |
| `exectest` | `#!` scripts, the ELF interpreter, programs named by a descriptor, mounts and namespaces on the path (`interp`, `outdir`, `mvmount`) |
| `killmt` | `kill -9` of a multithreaded process; `proclife` (exec against kills and faults), `exec_root` (suite `execroot`), `fs_io`, `fs_exit` |
| `a64root0`, `a64asid`, `userroot` | AArch64: which user page-table root a CPU holds, with `a64.zeroroot=0` and `a64.asid=1` |
| `spawnwedge` | `fork`/`posix_spawn` from a multithreaded process under allocator pressure; run it at 200 spawns |
| `pthreadtest` | Threads, mutex, condvar; `churn 5000` keeps the VMA count and RSS flat |
| `sigtest`, `sigtest2` | Signal delivery, masks, inheritance, stop and continue, the lock-free signal hint (`sigtest sigfast`) |
| `futextest`, `smpwaketest`, `wakelat`, `starve`, `schedstress short`, `schedstress3` | Lost wakeups, cross-CPU wake latency, starvation, scheduler stress |
| `clocktest`, `timertest`, `vdsotest` | Clock ids, POSIX timers, timerfd, `adjtimex`, the vDSO clock. `timertest5`, `deadtimer`: repeats and the dead-tick case |
| `syscalltest` | `splice`/`tee`/`vmsplice`, `rseq`, the pidfd family, work due at the return to user mode (suite `userret`) |
| `abitest`, `membartest`, `privtest`, `permtest` | Errnos of unknown options, `membarrier(2)`, privilege and permission checks with Linux's results |
| `ptrace`, `seccomp`, `landlock` | `ptrace(2)` with `strace` and `gdb`, seccomp, Landlock |
| `ksync`, `ksyncsleep`, `sleepstress`, `kmodkapi` | Kernel self-tests (`ktest=`): locking, sleeps in atomic context, the module API |
| `taskmax`, `oomtest`, `oomtest16` | Task-table limits and out-of-memory behaviour. `taskmax` and `oomtest16` boot a 16 GB guest and run by hand. With the graphical login up, init's memory guard acts before the kernel does: run `oomtest` with `/etc/leandros/text-login` in place |
| `idletest` | The system idles instead of polling |

### Events, terminals and IPC

| Program or suite | Coverage |
|---|---|
| `polltest`, `epolltest`, `wakepolltest` | `poll`/`select`/`epoll` readiness, the ready list (also with `epoll.ready=0`), wake isolation; `epolltest cost`, `abi`, `stat`, `churn`, `bench` |
| `listentag`, `nettag2`, `vfstag`, `kparks`, `pollnarrow` | Waiters park on their own key and wake only on their event |
| `scmtest` | `SCM_RIGHTS`, memfd seals, AF_UNIX; `bind`, `cred`, `mcastns`, `ping` |
| `jobtest`, `ptytest`, `vttest` | Job control, ptys, the virtual consoles |
| `longline`, `rawline`, `serialkbdtest.py`, `conloss` | The serial input path and console lines under a flood |
| `dbusprobe`, `sysbus`, `busdact`, `svc` | D-Bus activation, the system bus, runit supervision of `/etc/service` |

### File systems and block devices

| Program or suite | Coverage |
|---|---|
| `vfstest` (suite `vfs`), `chroottest`, `mountopt`, `mnt`, `mnttree`, `nsrun` | VFS semantics, locks, `openat2`, chroot, the mount API, mount flags and namespaces, with both values of `vfs.mnttree` |
| `proc`, `procdirfd`, `systree`, `cdev`, `pstest` | `/proc`, `/sys`, the device-number table, `ps` |
| `memfs`, `memfdbench`, `fuse`, `libfuse`, `odirect`, `droptest` | tmpfs and memfd, FUSE, `O_DIRECT`, `drop_caches` making reads cold |
| `f2fstest`, `f2fsstress`, `f2fscptest`, `f2fscrashtest`, `f2fsfulltest`, `f2fsorphantest`, `f2fsgctest`, `f2fsdiotest`, `f2fsckpt` | f2fs: block pointers, checkpoints, power cuts, a full volume, orphans, GC, direct I/O. `f2fscrashlx*`: the crashed image is recovered and checked by Linux |
| `xfsro`, `xfsrecov`, `xfsrwmnt`, `xfsrwdata` | xfs read-only, log recovery on crafted images, writable mounts and file data, clones |
| `fatro`, `fatrw`, `sharedmnt`, `ext4ro`, `ext4rw`, `e2fs`, `udisks` | FAT and exFAT, ext2/3/4, e2fsprogs, removable media through udisks |
| `fsabi`, `fsmod`, `f2fsmod`, `fusemod`, `ovlmod`, `fatmod`, `ext4mod` | File systems as kernel modules: autoload, `EBUSY`, reload, races with mount |
| `pagecache-crashtest.py` | Data stored through a shared mapping survives a killed QEMU after each kind of sync |
| `blkslow`, `heldcpu`, `blkmany`, `blkfault`, `blkflush`, `blkfua`, `blkbatch`, `blkzc`, `blkpgreg`, `pinmem` | The block layer: slow media, faults, flush order, batching, zero-copy, partitions at run time |
| `nvmefault`, `nvmeebs`, `nvmeq`, `rootpick`, `stdev`, `pcibridge`, `mcfgseg` | NVMe reset and quirks, root selection, device identity, PCI bridges and segments |
| `usbisoch`, `usbstalltest.py`, `usbunplugtest.py`, `udevhot`, `usbfs`, `usbhelper` | xHCI isochronous pipes, stalls, unplug, hot-plug, usbfs |
| `fsspeed` | `ec2bench speed` on `/tmp` and `/home`: the file-system rows of a `fleet perf` speed test |

`fsbench` ([`userland/fsbench`](../../userland/fsbench/src/main.rs)) is the latency bench for slow media: `statlat`, `dbwrite`, `statfs`, `statwalk` and `stallprobe`, which exits 1 if a cached `stat` ever waits longer than its limit. Run it on the emulated slow stick ([f2fs](../servers/f2fs.md#performance-on-slow-media)).

### Network

| Program or suite | Coverage |
|---|---|
| `nettest`, `udptest`, `tcpresv`, `tcpstream`, `tun`, `ip6` | IPv4 and IPv6 basics, UDP semantics, TCP streams, `tun` |
| `net-e2e`, `netctltest`, `nmtest`, `wifisim`, `netroam` | The network daemon, the NetworkManager shim, simulated Wi-Fi, roaming |
| `nettxtest.py`, `netidle`, `linkmon`, `macvlannic`, `netmetric`, `udppeer`, `inload`, `v6inject`, `leakdns` | The net daemon under load and idle, link changes, a MACVLAN link on e1000e, injected router advertisements |
| `ssh`, `sshfull`, `sshwhole` | The guest sshd from the host's client, in parts and whole |
| `podsmoke`, `podbridge`, `podpasta`, `podpause`, `podovl` | podman: root and rootless, bridge, pasta, overlay storage |
| `bluetooth`, `mt7921sim`, `wifimod` | Bluetooth, the MT7921 simulator, the Wi-Fi stack as a module |
| `trialwatch`, `netwatchtest.py`, `psklog` | The trial-kernel watchdog ([remote](remote.md#the-network-watchdog-netwatch)); no Wi-Fi passphrase in logs |

### Graphics, sessions and devices

| Program or suite | Coverage |
|---|---|
| `drmsmoke` (suite `drm`), `drmfmts`, `vrr`, `i915multi`, `i915hotplug`, `i915infence`, `amdfake` | DRM ioctls and KMS, formats, simulated sinks and the fake i915 and AMD backends |
| `gpuq`, `venustest`, `venusgate` (`venustest` and `drmsmoke` on a Venus device), `vkwl`, `gpugl` | virtio-gpu 3D transport, Vulkan on Wayland; need a host GPU |
| `virgl` (`audio-session`, `video`, `clickmove`, `udevhot`), `gpuev`, `gpuevneg`, `seatdesk`, `autologin`, `portalshot`, `portalloop`, `storeclick`, `flathub`, `ccterm` | Live COSMIC sessions (`virglsessiontest.py`): each boots one and checks one thing |
| `bttest` | The monitor `btm` with all six widgets in `cosmic-term`, and that its columns of glyphs line up on the screen (`termalign.py`; `termalign.py selftest` needs no guest) |
| `lockscreen` | The lock screen: Super+Escape, the panel, `loginctl` and idle lock; a wrong password and an unlock call from a sandbox are refused; a killed lock screen leaves the session locked. Needs a host GPU |
| `lockbus` | The bus services behind it on private buses, without a GPU: the fingerprint relay, login1's unlock calls, services keep their names; and a fingerprint login on the system bus with a stand-in for fprintd |
| `flatpak`, `appstream`, `cosmicapk`, `ffreq`, `pktest` | Packages: Flatpak, the app catalogue, the Alpine and LeandrOS package sets |
| `v4l2comp`, `vdec`, `uvc`, `evtest2`, `vmouse`, `hdmiaud` | V4L2, a fake camera, evdev, a virtio mouse, the Pi 5 HDMI audio logic |
| `kexectest`, `kexecfdt`, `kexecblk`, `kexectryboot`, `kexecel2`, `el2boot` | kexec chains and the EL2 hand-down |
| `kvm*`, `kvmx86`, `kvmx86opt`, `kvmqemu*` | KVM ([above](#the-kvm-gate)), including an unmodified QEMU with `-accel kvm` inside the guest |
| `kmodbuild`, `kmodsuite`, `nvmod` | Every module builds; real `kmodctl` load and unload on a private `=m` kernel |
| `nitrox86`, `nitrolevel`, `ec2init`, `zen4boot`, `wdt`, `s3gs` | EC2-like machines, the 32-CPU AMD boot, `/dev/watchdog`, suspend |
| `instsetup`, `guiwalk`, `rawwrite`, `dbreinstall`, `dbwindows` | The installer ([installer](../userland/installer.md)); by hand |
| `powerctltest.py`, `straysweep`, `memguard`, `oldgreetd` | Power off from the session, init's sweeps and memory guard |

### Build and harness

| Suite | Coverage |
|---|---|
| `hostunit`, `hostcrate` | `cargo test` on the host of the `*-tests` crates and of the system's own crates; a crate with a `#[test]` that is in no list fails |
| `rpi5check` | The Pi 5 kernel compiles ([remote](remote.md#scriptsdevice-updatesh-deploy-verify-promote-in-one-command)) |
| `kerneltag`, `fastbuild`, `fastbuildfull`, `stepaudit` | The build tag, a second build compiling nothing, build steps reading only their declared inputs |
| `harness`, `failevid` | The harness itself |
| `sdcard`, `scripts/sdlocktest.sh` | The SD card driver on QEMU's Pi 4: its nodes, the write window, a foreign card; the write-grant verdict (the script is not in `runtests`) |
| `ahci`, `ahciinst` | SATA disks and optical drives; an install onto SATA |
| `pcmod` | The PC release configuration with its drivers as modules ([modules](../kernel/modules.md#8-testing)) |
| `piinstall`, `textroot` (aarch64) | An install from the Pi 5 stick; the text-only root |

### Release images

The farm cannot boot an ISO. `python3 -B scripts/release/iso/iso-test.py IMAGE --work DIR` does it in QEMU
(KVM, OVMF):

| Step | Proves |
|---|---|
| `usb`, `cd`, `bios` | a live boot from a USB stick, from a CD drive (`--cd usb` or `sata`), and by BIOS; the image is unchanged after the USB boot |
| `install`, `installed` | an install to an empty disk (`--bus nvme`, `virtio` or `sata`); that disk boots alone, with the new account and nothing of the live session |
| `desktop` (only when named) | the icon on the live desktop opens the installer; needs a GL-capable host |

`scripts/release/rpi5/image-test.sh` tests the Pi 5 image builder (part of `hostunit`). The release workflow's
own test is in [releases](releases.md#the-smoke-test).

### Conditions some suites need

- **DRM master.** `drmsmoke`'s KMS cases need exclusive DRM master and skip when the greeter's compositor holds it. To run them: `touch /etc/leandros/text-login; kill $(cat /run/greetd-init.pid)`, and remove the marker afterwards.
- **A host GPU.** `venustest` needs a `--venus` host; without one most phases fail by design.
- **Root.** Most suites are meant to run as root. A failed non-root run can leave residue on the image that makes a later root run fail.
- **Network.** `nettest` resolves `example.com`; `cosmicapk`, `kvmqemu*`, `flathub` and `sshfs` install packages.

### Trials on real hardware

A person runs these at the machine; `scripts/hw_trial_test.py` checks them against stand-ins.

| Script | What it does |
|---|---|
| `wifi-trial.sh` (on LeandrOS) | Connect, move data, count group key changes, reconnect |
| `bt-trial.sh` (on LeandrOS) | The pairing rules with one keyboard or gamepad, with prompts |
| `mt7921-trial.py` (on Linux) | Command line of each MT7921 stage and the verdict on its kernel log (kernel built with `--kconfig mt7921`) |
| `wifibench.py` (over SSH) | Throughput, retries and the rate controller's counts |

## Fresh images

Run the suites against a fresh disk image when the result matters. A suite that already ran against an image can leave state that changes the next run: `vfstest` leaves `/tmp/jail` and xattr files, and `O_TRUNC` clears a file's data but not its xattrs.

A rebuild (`./scripts/build-all.sh --arch <arch>`) writes a fresh root (`f2fs-data0`). It does not touch `f2fs-data1-<arch>.img`, the persistent `/home` volume. Tests do not dirty that either: `driver.py start` boots a throwaway copy-on-write clone (`f2fs-data1-<arch>.run-<RUN_ID>.img`, replaced at every start, removed by `stop`). `LEANDROS_PERSIST_HOME=1` boots the persistent image itself. The f2fs cases of `vfstest`, `permtest` and `exectest` run in their own directories on that volume (`/home/.vfstest`, `/home/.permtest`, `/home/.exectest-redir`).

## Show a new guard failing before you trust it passing

Run a new test against the unfixed kernel first, against a prediction written down in advance, and where possible mutate the fix back out and check that the predicted cases fail with the predicted messages. The common way to ship a useless test is for it to pass by not running: `scmtest`'s `fork_exec_inherit` passed for months while never calling the `shutdown(2)` that was broken.

- **Assert that the assertions ran.** `venustest`'s blob phase carries a gate that says its own assertions executed.
- **Assert on your own objects.** A `drmsmoke` case that compared a device-wide object count failed one run in four, because the greeter's compositor allocates in the same registry. It now asks about the object it created.
- **A test can race too.** Before blaming a change, run the same test on the unmodified kernel (`fleet compare` does this on the farm).
- **Suspect the harness when output looks like escape codes** ([methodology](methodology.md#prove-the-instrument-first)).
- **Wait for conditions, not for time**, and run memory hogs in a child.

## A pause of the host is not a fault of the kernel

A loaded host stops a vCPU for up to seconds. A test with a limit in wall time then fails without a fault. In this order:

- **Do not measure wall time** where the guest's own progress can be judged: burn CPU time (`CLOCK_PROCESS_CPUTIME_ID`), read a counter where it cannot move on (`timer_getoverrun` inside the handler), wait for the line that says the step is done.
- **Ask the kernel's record** where time is the subject: `host 1` in `# late_tick` (`/proc/rqhold`) and in `[WDOG] cpuN ticks again` ([debugging](debugging.md#stall-diagnostics-wdog-and-timer)). `hostpause.py` gives the host tests one shared verdict from the serial log; `smpwaketest` measures anew when such a pause covers a late wait. Without evidence of a pause the failure stands.
- **Repeat** only where the fault would show in every round, and say so in the test.

## See also

- [Workflow](workflow.md): the farm, the driver and the tools built on it.
- [Debugging](debugging.md): when a suite stalls or goes silent.
- [Methodology](methodology.md): controls and refuted premises.
