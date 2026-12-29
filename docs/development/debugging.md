# Debugging

The tools and signals for finding out what a LeandrOS guest is doing — especially when it appears to be doing nothing — and the hazards that make an investigation chase a defect that is not there.

## When a boot prints nothing

Check, in this order, before touching kernel code:

1. **QEMU's stderr.** A launch refusal is not a guest hang. Since QEMU 11.1, `-accel hvf` on a GICv2 machine exits immediately with `HVF does not support GICv2 emulation`; every AArch64 boot on a Mac silently failed this way for over a week before it was read. The driver writes stderr to `/tmp/leandros-qemu-stderr.log`.
2. **Image provenance.** A `--rpi5` or `--raspi4b` build overwrites `leandros-limine-aarch64.img`, and that kernel faults on `virt` before printing a byte ([building](../getting-started/building.md#image-provenance-pitfalls)). `run-qemu.sh` warns about images older than the source.
3. **The CPU model.** Under TCG, AArch64's `-cpu max` advertises FEAT_LPA2 and Limine 11.4.1 wedges in its final hand-off, PC fixed on one instruction with the kernel entry in `x0`; the launchers pass `lpa2=off` ([running](../getting-started/running.md#accelerators)).
4. **Kernel stack overflow.** Kernel stacks lie between unmapped guard areas ([`mm/src/kstack.rs`](../../mm/src/kstack.rs)); an overflow stops with `[KERN] kernel stack overflow cpu=…` and names the stack. The build refuses frames over 48 KiB.
5. **Bisect with serial markers.** Early-boot hangs have been located by writing single characters to the UART at each stage of the entry assembly and `kernel_main` ([boot](../kernel/boot.md)).

## Stall diagnostics: `[WDOG]` and `[TIMER]`

Every CPU counts its local timer ticks. A CPU that takes none for 2 s is reported by a live one on the raw UART, repeated every 10 s and kicked with a reschedule IPI each scan:

```
[WDOG] cpuN took no timer tick for ~2 s ...: pid=P (/bin/x) last syscall 0x.. preempt_disable=.. [spinning for LOCK held by cpuM]
```

- `[cpuN irq#I n=K elr=0x.. ] last_irq_ago_ms=T` (always on, aarch64) — the stuck CPU's last INTID, IRQ count, the PC it interrupted and how long ago it last took any IRQ. A large `T` with `pid=P in syscall` = IRQs masked (or the host not scheduling that vCPU); a small `T` = IRQs open but the timer is dead. Resolve `elr` against the kernel symbols.
- `[WDOG] cpuN ticks again after T ms: pid=P interrupted at 0x..` — printed by the CPU itself at its first tick after a report. `P` is the task that ran, or the one that had just parked or ended: a task that keeps interrupts masked until then gets the tick right after its switch-out, with an address in the scheduler. An idle CPU says `pid=0 (idle)`. On aarch64 the address decides: in user code interrupts are always on, so the host did not run that vCPU (or the timer was dead, which `[TIMER]` says); in `irq_window`, its caller or the scheduler, the kernel ran with interrupts masked until there. On x86_64 under KVM with steal time the line adds the time the host gave to others; it counts only time in which the vCPU wanted to run, so a small number does not rule out a stopped QEMU process. `idle for` is the part of the gap in the idle loop's halt.
- `host 1` or `host 0` at the end of that line and of a `# late_tick` line — the verdict: the host did not run the CPU for at least 3/4 of the gap, or it did (or the CPU was halted). It comes from steal time, or on aarch64 with `sched.tickcyc=1` from the cycle counter: time that was neither idle nor executed; or from `open_ms` there: how long the due timer interrupt waited while the CPU was in user code or in the idle loop's halt. Interrupts are open in both and no kernel code ran meanwhile, so only the machine can have held it back. No `host`: not known. Where the hypervisor lets the cycle counter go on during a pause (HVF: `ran_ms` is about the gap even on an idle CPU), only `open_ms` proves one: a pause that hits the CPU inside the kernel still looks like `host 0`, but never a fault like `host 1`. Tests that forgive a pause of the host go by this ([testing](testing.md#a-pause-of-the-host-is-not-a-fault-of-the-kernel)).
- `# late_tick` lines in `/proc/rqhold` — for each CPU the last eight ticks that came 50 ms or more after the one before, numbered per CPU, with the same data and the time (`at_ms`, CLOCK_MONOTONIC); `stolen_ms` only where the host reports steal time, `idle_ms` for the time in the idle loop's halt. They answer whether a CPU was away during a wakeup that took too long; `smpwaketest` prints them after a wait over its limit.
- `pid=0` in a `took no timer tick` line — the CPU is idle with a dead timer (the hypervisor lost the virtual-timer edge); a `[TIMER] cpuN virtual timer silent … re-armed` line follows once the IPI runs its idle loop.
- `pid=P in syscall` — an interrupts-off spin in the kernel. When the lock is one of `RUN_QUEUE`, `PIPEWIRE_STATE`, `FD_TABLES`, `PIPE_RINGS`, `VIRTIO_GPU`, `PORT_TABLE`, `EPOLL`, `ADDRSPACE_BUSY` or a per-process `FD_TABLE`, the line names it and its holder ([`sched/src/lockwatch.rs`](../../sched/src/lockwatch.rs)). `/proc/lockstat` prints, for each of those locks, acquisitions, contended acquisitions and microseconds spent spinning since boot; diff two reads around a workload.
- Only a stall of **all** CPUs at once prints nothing. Then the host is the instrument: sample the QEMU process (`sample <pid>` on macOS) to see which vCPU threads spin in the hypervisor trap and which sleep in WFI.

See [scheduler](../kernel/scheduler.md) for the watchdog's design.

## Storage stalls: `[HUNG]`, `[LOCKHOLD]`, `[IOWAIT]` and the five-second summaries

A machine whose root is a slow USB stick stalls in ways a QEMU virtio disk never does, and the kernel reports each kind with its own line. All go to the console and so to the stick's persisted log ([pc.md](../hardware/pc.md#the-kernel-log-on-the-stick)).

| Line | Meaning |
|---|---|
| `[HUNG] F2FS_MOUNTS: N waiter(s)` / `holder (held X s)` / `usbms disk…: … in flight X s, issued by …` | The hung-task detector (`kernel/src/hungtask.rs`), every 10 s on VT 1 and serial: filesystem-lock waits and holds, and USB commands stuck for 5 s or more |
| `[LOCKWAIT]` / `[LOCKHOLD]` | A sleeping `IoMutex` wait of 500 ms or more, and long holds, printed after release |
| `[F2FS] long hold 505 ms (stat tag 56): I/O under the lock 505 ms: read-miss 1x 505 ms; disk-lock wait 503 ms` | What a long hold of a volume's lock (`F2FS_MOUNTS`, one per f2fs volume) was doing: device I/O by kind and the part spent waiting for the USB disk lock. A healthy boot prints none |
| `[IOWAIT]` | A disk-lock wait of 300 ms or more: the waiter, what was on the wire when it began waiting, and how many writes and reads went first (at most one per second) |
| `[usbms]`, `[fslock]`, `[fsync]`, `[ckpt]`, `[pcache]` | Summaries every 5 s while the subsystem was used: USB command latency histogram with lock waits split into reads and writes and the three tasks blocked longest on a disk lock; block requests issued under the filesystem lock, throttled writers and fsyncs served by a shared checkpoint; fsync callers and delays; checkpoints by reason and per-region cost; page-cache counters |
| `[FW] <path>: <n> bytes crc32=0x…` | Every firmware load, with a CRC to compare against the host's; `CHANGED SINCE LOAD` at release means the in-memory copy was corrupted |

The method that found these: reproduce the *device*, not just the bug. `usbms.delay_us`, `usbms.wdelay_us` and the allocation-unit merge model (`usbms.au_kib`, `usbms.au_open`, `usbms.merge_us`) make QEMU's stick as slow and as bimodal as the PC's (`usbms.delay_us=1500 usbms.au_kib=4096 usbms.au_open=2 usbms.merge_us=1000000` is close to the PC's stick), and `fsbench stallprobe` then fails whenever a cached `stat` waits ([testing.md](testing.md#regression-suites)). Each fix in the table at [filesystems.md](../servers/filesystems.md#performance-on-slow-media) was measured that way before it was tried on hardware. Because both `f2fs.nostall=0` and `usbms.wryield=0` are command-line switches, one stick can bisect a lane on the PC by editing the cmdline between boots.

## Ctrl-T task dump

Typing **Ctrl-T** (byte `0x14`) on the *serial* console dumps the system, SysRq-t style ([`servers/tty/src/lib.rs`](../../servers/tty/src/lib.rs)). It is intercepted before the line discipline, so it works with no foreground process group — the one way to ask a wedged userspace where its threads are parked. It prints, per task: state (`Running` = spinning, `Blocked` = parked in a syscall), CPU, blocked port, futex word value (for a musl lock, the holder's tid) and the user-mode frame; then the buddy-allocator census, the AF_UNIX socket tables (`[SOCK]`/`[CONN]`/`[BOUND]`), and census lines registered by servers (`[FDK]` fds per kind, `[DRMH]` DRM handles, epoll pools, the workqueue). With `sched::pcsample::ENABLED` set ([`sched/src/pcsample.rs`](../../sched/src/pcsample.rs)), it also gives a per-process summary of sampled user PCs.

To symbolize user addresses: position-independent executables load at `0x200000` and `ld-musl` at `0x30000000` — symbolize with that bias, not base 0. Kernel addresses resolve against `target/final-<arch>/kernel` (`nm`, `llvm-addr2line`).

## Never poll the HMP monitor under HVF

On a Mac with HVF and the in-kernel GICv3, HMP `x` and `info registers` — anything that needs `run_on_cpu` on a vCPU — hang QEMU's main loop **permanently** about once in a few hundred calls, even against an idle guest. The monitor stops answering, `quit` and SIGTERM are ignored (SIGKILL works), and because every virtio device is serviced by the main loop the guest sees dead devices: `[GPU] control-queue TIMEOUT`, frozen audio, `[PW] producer gap`, `fork`/`exec` blocked on virtio-blk. **The probe manufactures exactly the whole-guest wedge it was meant to diagnose.** A "silent wedge" investigation in September 2026 did not reproduce in 27 runs once the probe was removed.

Use guest-side liveness instead: the `[WDOG]`/`[TIMER]` lines, a userspace heartbeat, or `liveness-run.py` ([workflow](workflow.md#tools-built-on-the-driver)). Serial output still works during a main-loop hang (the PL011 transmit path runs on the vCPU thread); serial *input* does not.

On TCG and KVM hosts the monitor remains safe and useful: check that the kernel's tick counter advances (`x /gx <symbol address from nm>`, using `x` with kernel virtual addresses, not `xp`), sample `info registers -a` and symbolize the PCs, and walk the run queue. Two live tasks (init and a shell) with idle CPUs is a system at its prompt, not a hang.

## Serial capture pitfalls

Three independent mechanisms make an absent line on the serial log *not* evidence of an absent event:

- **QEMU drops serial output while no client is connected** (`server,nowait` sockets). A test that outlives a polling client prints into the void, the log stops growing, and the run looks like a kernel hang. One afternoon was spent on a phantom x86-64 hang in `racetest` that had in fact finished. Keep one persistent reader for anything longer than a few seconds (`liveness-run.py`, `scripts/scmrun.py`, `driver.py run`), or read QEMU's own log file.
- **On x86-64, output can land on the framebuffer console instead of serial.** The framebuffer is the primary console; a command whose stdout is that console prints nothing on serial, and `driver.py cmd` returns an empty string that looks like a crashed binary. Check serial first, then take a `driver.py screenshot`; only if both are empty is there a real failure.
- **Interleaving.** Kernel diagnostic lines used to be written piece by piece without the console lock and were spliced character by character into user output — `[FOPRasKs]wo rtdg: id=4` is `Password: ` woven into `[FORK] tgid=4`. Harnesses missed prompts and "lost" a root login one boot in ten; no input byte was ever lost. Kernel lines are now staged per CPU and written whole through an 8 KiB outbox by whoever holds the console lock (interrupt context never spins on it); 0 splices in 30 boots per architecture afterwards. Since lane testflakes a kernel line also waits for the end of a user line that a program prints with several writes (so it can come up to about 2 s late, never lost; a panic or a shutdown does not wait), and the `[KTEST]` lines, which used to bypass the lock, go out whole too. A staged line with no trailing newline waits until its CPU prints one, and kernel lines can still be dropped under host back-pressure, by contract. See [console](../graphics/console.md).

Harness-side rules that follow:

- Do not anchor a prompt regex at the end of the buffer: kernel `[FORK]` lines print after the prompt, so every command waits out its timeout (a 1 s dialog once measured as 11 s). Search for the prompt after the echoed command.
- Do not match a completion marker that also appears in the command line; the tty's echo matches first.
- When captured output contains `38;5;14m`, `ESC 7`/`ESC 8`, `[?25h` or a stray `78` (a cursor-position-report tail), suspect the harness before the kernel ([methodology](methodology.md)).
- The guest had no `grep` for a long time (it has `rg` and `grep` now), and probes built on it reported "no matches" for everything; check that a tool exists before trusting its silence.

## Injecting input

- **Pointer: use QMP `input-send-event` with absolute axes, never HMP `mouse_move`.** `mouse_move` emits relative events; the only pointer is an absolute-only virtio tablet, so QEMU's input core finds no handler and drops them without a diagnostic. 280 accepted `mouse_move` commands once produced zero guest events — indistinguishable from a broken driver. `info mice` shows the tell: `QEMU Virtio Tablet (absolute)`.

  ```json
  {"execute":"input-send-event","arguments":{"events":[
    {"type":"abs","data":{"axis":"x","value":12000}},
    {"type":"abs","data":{"axis":"y","value":9000}}]}}
  {"execute":"input-send-event","arguments":{"events":[
    {"type":"btn","data":{"down":true,"button":"left"}}]}}
  ```

- **Key chords need QMP.** HMP `sendkey` presses and releases in one shot, so Ctrl+Alt+Fn has no HMP form. `driver.py chord ctrl alt f2` and `driver.py wheel` use QMP; both `run-qemu.sh` and the driver always attach a QMP socket.
- Use `evtest2` in the guest as the destination probe: it reports what actually arrived.
- Re-capture the screen some seconds later before calling keystrokes lost, and reboot between experiments after a `kill -9` of a compositor that held DRM master.

## Changing the syscall and exception assembly

The hand-written entry and exit paths (`arch/x86_64/src/syscall.rs`, `arch/aarch64/src/exception_asm.s`) use tricks such as "do not reload the saved `rax`, trust the live register". Inserting a function call between where a value is set and where it is trusted clobbers it with no compiler warning, and the symptom can be arbitrarily delayed: one such change booted, ran `execve` and several `write`s correctly, and hung on the first interactive `read`.

After any change to these files:

1. Do not stop at "it boots". Exercise an interactive round trip whose result depends on a return value (a shell command that checks `getpid()`), on both architectures.
2. If anything looks wrong — a garbage PID, a hang, silence — build a clean baseline to compare against rather than reasoning from the assembly: build the parent commit in another worktree (`./scripts/build-all.sh --arch <one>`) and boot it.

A related trap: a missing `cld` on kernel entry left `RFLAGS.DF` set after musl's backwards `memmove`, so kernel copies ran backwards — found only through Firefox crashing on x86-64.

## Procfs counters

Kernel-side CPU questions — "is this process busy, or is the kernel busy on its behalf?" — are answered from a handful of `/proc` files. Those of ours (`PROC_ROOT_FILES`) are for the administrator: mode 0400, `CAP_SYS_ADMIN` in the initial user namespace. All are cumulative since boot: read twice over a fixed window and diff. Pull the files to the host (`remote.py pull`) to compare them.

| File | Lines | Use |
|---|---|---|
| `/proc/<pid>/stat`, `task/<tid>/stat` | `utime` (field 14) and `stime` (15) | `stime` is on-CPU time inside syscalls, `utime` the rest ([scheduler.md](../kernel/scheduler.md#dispatch)). Before 2026-10-17 `stime` was always 0, so a desktop that spent its CPU in `epoll_pwait` looked like busy applications |
| `/proc/sysstat` | `t pid tgid cpu_ns sys_ns` per live thread; `w pid tgid state sc port listen poll_mask in_sc_ns` per live thread; `s tgid nr calls ns zero wall` per (thread group, syscall number); `e tgid calls oncpu_ns wall_ns blocked_ns zero` per thread group | `t`: CPU per thread. `w`: where every thread waits *now* — state (`R` ready, `C` on a CPU, `S` blocked, `T` stopped, `Z` zombie), the syscall it was switched out in (`-1`: none), the IPC port it is blocked on, whether it is parked on the poll listener, its poll mask, and how long it has been inside that syscall; the first thing to read for a hung process. `s`: which syscalls a process spends kernel time in, how many calls, how many returned 0 (an `epoll_pwait` that returns 0 events is a spurious wake or a timeout), and their entry-to-exit wall time, so `wall - ns` is time spent blocked. `e`: the epoll wait syscalls (`epoll_wait`, `epoll_pwait`, `epoll_pwait2`) summed per process ([below](#epoll-cost-per-call)) |
| `/proc/rqhold` | `file:line holds ns_held max_ns ns_spun` per `RUN_QUEUE` acquire site, then `# sigfast ret_fast N ret_slow N intr_fast N intr_slow N miss N miss_pid P` | who takes the global run-queue lock, for how long, and how long CPUs spun waiting for it; `miss` must be 0 ([signals.md](../kernel/signals.md#the-lock-free-signal-hint)) |
| `/proc/wakestat` | `site calls tagged woken allmask` per poll-wake site; `# keyed skipped N fp_hit N unrefined N`; `# epoll calls N miss N probes N unknown N parks N` | how many tasks each wake site makes Ready (ideally about one per call), how often exact keys saved a wake, and how the [epoll ready list](../kernel/event-loop.md#the-epoll-ready-list) is doing. Booting with `sched.wakestat=1` adds an outcome table (`outcome site tgid useful spurious`: whether the woken loop found anything) and each thread's last park (`park pid tgid mask_bits kbits keyed unkeyed`) |
| `/proc/lockstat` | `lock acquisitions contended spin_us` per tracked lock | contention on the global locks ([scheduler.md](../kernel/scheduler.md#per-cpu-tick-watchdog)) |
| `/proc/lockstat` (with `sched.prof=1`) | `tlb`, `prof_mmlock`, `prof_fault`, `prof_sys` lines: TLB shootdown totals, buddy/PAGE_REFS/COW lock contention, page faults by kind, top syscalls by on-CPU time with a log2 histogram | where a parallel build burns kernel time (`scripts/lockprof/`, [sched/src/prof.rs](../../sched/src/prof.rs)) |
| `/proc/pcsample` | `cpu tgid pid sc mode pc` per tick sample since the previous read | a PC profile. Kernel time is under-sampled because syscalls run with interrupts masked, so use `sysstat` for the user/kernel split |

### epoll cost per call

`e` lines answer "how much kernel CPU does one `epoll_wait` of this process cost, and how long does it sleep?". Read `/proc/sysstat` twice over a fixed window (say 10 s of video playback) and diff the `e` line of the process: `Δoncpu_ns / Δcalls` is the on-CPU kernel time per completed call — the number deskbusy2 measured as 613 µs for cosmic-comp over ~41 registrations before the epoll ready list — and `Δblocked_ns / Δcalls` the time each call spent asleep. `Δzero / Δcalls` is the fraction that returned no events. Only completed calls count: a thread parked in `epoll_wait` for the whole window adds nothing to `e`, but its `w` line shows it (`state S`, `sc` the epoll syscall number, `in_sc_ns` growing). The cost is one more relaxed store at syscall entry and one more atomic add at exit (`sched::sysacct`); no lock is taken on the syscall path.

`epoll.ready=0` on the kernel command line turns the epoll ready list off (every wake re-probes every registration again), which is the A/B control for any suspected lost-wake stall in an event loop.

### Counters added in October 2026

- `/proc/lockstat` carries `spin_held <sum over CPUs> <switch violations> <sleep violations>`: the count of `spin::Mutex` guards believed held. A persistent non-zero sum on an idle machine means a release path forgot to decrement ([invariants](../kernel/invariants.md#a-fault-kill-and-a-forgotten-guard-must-leave-the-lock-accounting-balanced)).
- `sched.check=N` runs the scheduler consistency checker every N seconds; wake attribution (`kwake`, `widen`, `dlscan`, `w4scan`, `fdclose`, `fddup`) is in `/proc/wakestat` and `/proc/rqhold`.
- `/proc/pcipm` dumps the LTR/L1SS/AER registers per PCI function, to compare a cold boot with a kexec'd one.
- `/proc/klog` and `dmesg` (also on the Pi); after a kexec the previous kernel's last lines come back as `[prevkexec] ...`, and after a restart of the Pi as `[prevreset] ...`. With `klog.keep=1` the end of the log survives a panic as well: `/proc/klog_prev` and `/var/log/klog.persist.reset` ([boot.md](../kernel/boot.md)).
- `/dev/kmsg`, `/proc/kmsg` and `syslog(2)` give the same log as records in Linux's formats, one per line, to programs such as util-linux `dmesg` and `syslogd` ([`kernel/src/kmsg.rs`](../../kernel/src/kmsg.rs)). A write to `/dev/kmsg` goes to the log, not to the console. With `kernel.dmesg_restrict=1` (sysctl, or `dmesg_restrict=1` on the kernel command line; the default is 0) reading any of them, `/proc/klog` included, needs CAP_SYSLOG.
- Settings under `/proc/sys` that programs expect but that have no effect here are the table in [`servers/vfs/src/sysctl.rs`](../../servers/vfs/src/sysctl.rs): they accept only the value they have, everything else is EINVAL. Settings with an effect are the `SysK` kinds in `servers/vfs/src/lib.rs` and the network table `sched::ns::NETCTL`.
- `[EPOLL] torn|foreign wait snapshot` lines name the failure class of a corrupted epoll snapshot ([event-loop.md](../kernel/event-loop.md#wake-keys-and-the-epoll-wait-snapshot-after-october-2026)); `[SMAP] audit:` lists raw user accesses under `pan=audit`; `[BUDDY] CORRUPT LINK` after a kexec means a bus master was left running.
- **A kernel that wedges with all CPUs spinning:** the QEMU monitor's `info registers -a` on the hung guest (once per CPU, not polled under HVF) showed which CPUs spun in a lock's slow path and which lock; this is how the `ipcregress` livelock was found. On the Pi 5, `piwedge` diagnostics use a lock-free raw-UART path (IRQ trail, stage markers), and a panic resets the board after 5 s (`panic.reset`).

## Other instruments

- **Gated debug output.** Most diagnostics are compile-time constants defaulting to off (render and audio hot paths, `[MMAP]`/`[CPIO]` tracing, EL0 fault backtraces, unix-socket traces, `DRM_STATS` in [`drivers/src/drm_device_interface.rs`](../../drivers/src/drm_device_interface.rs) for the `[DRMSTAT]` census). Turn one on in a private build; leave it off on `main`. After gating any helper, diff a live serial log before and after — a private copy of a print helper in one server once kept printing unlabelled hex digits after the shared one was gated.
- **`ENOMEM` sites.** Every `ENOMEM` from the memory, address-space and exec paths goes through `enomem_site()` with a gated, budgeted trace naming the site ([design principles](../overview/design-principles.md#an-errno-must-name-its-own-cause)).
- **Clock drift.** `clockdrift.py` measures guest time against host time. The guest clock was tick-derived and 5–36 % slow on every accelerator until 2026-09-16; any wall-time baseline recorded before then (settle times, `sleep` durations, MAME run times, `[WDOG]` intervals) is stale. On x86-64 the boot log prints the TSC frequency every clock derives from, once (`[TSC] … MHz (cpuid …); pit measured … MHz`); it is also `cpu MHz` in `/proc/cpuinfo`. See [time](../kernel/time.md).
- **Host sleep.** A Mac on battery idle-sleeps and freezes the guest; the runner holds the Mac awake, but a stall of several minutes with nothing in the guest log is worth checking against `pmset -g log`.
- **D-Bus traffic.** busd has an opt-in per-message census: `touch $XDG_RUNTIME_DIR/busd-stats.on`, then read `$XDG_RUNTIME_DIR/busd-stats` (messages and deliveries per window). It is how "a D-Bus signal storm" was ruled out as the cause of desktop CPU during video playback.
- **Audio.** `LEANDROS_AUDIO_WAV` records what the guest plays; check per-second RMS, not file growth — a streaming-but-silent client grows the file too.

## See also

- [Methodology](methodology.md) — controls and the instrument-was-the-defect cases.
- [Workflow](workflow.md) — the driver and the liveness tools.
- [Kernel invariants](../kernel/invariants.md)
- [Scheduler](../kernel/scheduler.md) — watchdog, lock tracking.

## Console cell grid (`/proc/vtstat`)

For every VT with a session, `/proc/vtstat` carries `vtcur <vt> <col> <row>` and
`vtrow <vt> <r>: <hex code points>` (rows 0-3, 24 cells; `80000000` marks the
right half of a double-width character). The framebuffer console understands
TAB with stops (`ESC H`, `CSI g`, `CSI 3 g`, `CSI I`, `CSI Z`) and draws East
Asian wide/fullwidth and emoji as two cells (placeholder box without a font);
`vttest` asserts both through this file.
