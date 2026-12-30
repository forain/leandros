# Debugging

The tools and signals for finding out what a LeandrOS guest is doing, especially when it seems to do nothing, and the hazards that make an investigation chase a defect that is not there. All of it is in `main` and works on both architectures unless a line says otherwise.

## When a boot prints nothing

Check, in this order, before touching kernel code:

1. **QEMU's stderr.** A launch refusal is not a guest hang. `-accel hvf` on a GICv2 machine exits at once with `HVF does not support GICv2 emulation`. The driver writes stderr to `/tmp/leandros-qemu-stderr.log`.
2. **Image provenance.** A `--rpi5` or `--raspi4b` build overwrites `leandros-limine-aarch64.img`, and that kernel faults on `virt` before printing a byte ([building](../getting-started/building.md#image-provenance-pitfalls)). `run-qemu.sh` warns about images older than the source.
3. **The CPU model.** Under TCG, AArch64's `-cpu max` advertises FEAT_LPA2 and Limine wedges in its final hand-off; the launchers pass `lpa2=off` ([running](../getting-started/running.md#accelerators)).
4. **Kernel stack overflow.** Kernel stacks lie between unmapped guard areas ([`mm/src/kstack.rs`](../../mm/src/kstack.rs)); an overflow stops with `[KERN] kernel stack overflow cpu=…` and names the stack. The build refuses frames over 48 KiB.
5. **Bisect with serial markers.** Write single characters to the UART at each stage of the entry assembly and `kernel_main` ([boot](../kernel/boot.md)).

## Stall diagnostics: `[WDOG]` and `[TIMER]`

Every CPU counts its local timer ticks. A CPU that takes none for 2 s is reported by a live one on the raw UART, repeated every 10 s, and kicked with a reschedule IPI each scan:

```
[WDOG] cpuN took no timer tick for ~2 s ...: pid=P (/bin/x) last syscall 0x.. preempt_disable=.. [spinning for LOCK held by cpuM]
```

| In the report | Meaning |
|---|---|
| `[cpuN irq#I n=K elr=0x.. ] last_irq_ago_ms=T` (AArch64) | The stuck CPU's last interrupt, the PC it interrupted and how long ago. A large `T` with `pid=P in syscall` means interrupts are masked or the host does not run that vCPU; a small `T` means interrupts are open but the timer is dead. Resolve `elr` against the kernel symbols |
| `pid=P in syscall` | A spin in the kernel with interrupts off. For the tracked locks (`RUN_QUEUE`, `PIPEWIRE_STATE`, `FD_TABLES`, `PIPE_RINGS`, `VIRTIO_GPU`, `PORT_TABLE`, `EPOLL`, `ADDRSPACE_BUSY`, a per-process `FD_TABLE`) the line names the lock and its holder ([`sched/src/lockwatch.rs`](../../sched/src/lockwatch.rs)) |
| `pid=0` | The CPU is idle with a dead timer: the hypervisor lost the virtual-timer edge. A `[TIMER] cpuN virtual timer silent … re-armed` line follows |
| `[WDOG] cpuN ticks again after T ms: pid=P interrupted at 0x..` | Printed by the CPU itself at its first tick after a report. An address in user code means the host did not run the vCPU; an address in `irq_window`, its caller or the scheduler means the kernel ran with interrupts masked until there |
| `host 1` / `host 0` at the end of that line and of `# late_tick` lines | The verdict: the host did not run the CPU for at least three quarters of the gap, or it did. It comes from steal time (x86-64 KVM), from the cycle counter with `sched.tickcyc=1` (AArch64), or from `open_ms`, the time the due timer interrupt waited while the CPU was in user code or halted. No `host` word means not known. Under HVF only `open_ms` proves a pause. Tests that forgive a host pause go by this ([testing](testing.md#a-pause-of-the-host-is-not-a-fault-of-the-kernel)) |
| `# late_tick` lines in `/proc/rqhold` | For each CPU the last eight ticks that came 50 ms or more late, with `at_ms`, `stolen_ms` (where the host reports steal time) and `idle_ms` |

Only a stall of all CPUs at once prints nothing. Then the host is the instrument: sample the QEMU process (`sample <pid>` on macOS), or use the monitor's `info registers -a` once per CPU (not under HVF, see below). On the Pi 5 a lock-free raw-UART path prints the IRQ trail and stage markers, and a panic resets the board after 5 s (`panic.reset`).

See [scheduler](../kernel/scheduler.md) for the watchdog's design.

## The lock checker

`lockdep=1` (also `on`, `log`) on the kernel command line turns on the lock order and IRQ-safety checker ([`sched/src/lockdep.rs`](../../sched/src/lockdep.rs); the logic is the host-tested `lockdep-core` crate). It logs each finding once as a `[LOCKDEP]` line with the lock class and the two code sites; `lockdep=strict` panics at the first finding. The default is off and costs one relaxed load per hook.

- A lock class is the key given at the acquire (one static for all locks of a kind, such as the rings of all pipes), or else the lock's address, named after the first acquire's `file:line`. Two locks of one key held together are a finding unless the second acquire is marked as nested.
- Hooked: every `spin::Mutex`, `RawSpinLock`/`KSpinLock`, the run-queue locks, `irq_save`/`irq_restore` pairs, IRQ entry and exit, syscall exit. Not hooked: `spin::RwLock`, the `spin` copies inside loadable modules, and sleeping locks (`might_sleep` covers those).
- `/proc/lockdep` prints a summary line (`lockdep <off|log|strict> classes N edges N overflow N edge_full N …`), the reports, the classes with their IRQ-usage flags, the order edges, and the sites that made most classes. A non-zero `overflow` or `edge_full` means the tables are full and later locks went unchecked: give a key to the kind of lock that fills them.

`runtests.py --cmdline lockdep=1` makes every finding fail the run ([testing](testing.md#the-lock-checker)). Two cheaper checks are always available: `/proc/lockstat` carries `spin_held <sum over CPUs> <switch violations> <sleep violations>` (a non-zero sum on an idle machine means a release path forgot to decrement, see [invariants](../kernel/invariants.md#a-fault-kill-and-a-forgotten-guard-must-leave-the-lock-accounting-balanced)), and `ksync.atomic_sleep=strict` panics at a sleep in atomic context (the default logs `[KSYNC] sleep in atomic context` once per site).

## Storage stalls: `[HUNG]`, `[LOCKHOLD]`, `[IOWAIT]` and the five-second summaries

A machine whose root is a slow USB stick stalls in ways a QEMU virtio disk never does. The kernel reports each kind with its own line, on the console and so in the stick's persisted log ([pc.md](../hardware/pc.md#the-kernel-log-on-the-stick)).

| Line | Meaning |
|---|---|
| `[HUNG] F2FS_MOUNTS: N waiter(s)` / `holder (held X s)` / `usbms disk…: … in flight X s, issued by …` | The hung-task detector (`kernel/src/hungtask.rs`), every 10 s: file-system lock waits and holds, and USB commands stuck for 5 s or more |
| `[LOCKWAIT]` / `[LOCKHOLD]` | A sleeping `IoMutex` wait of 500 ms or more, and long holds, printed after release |
| `[F2FS] long hold 505 ms (stat tag 56): I/O under the lock 505 ms: read-miss 1x 505 ms; disk-lock wait 503 ms` | What a long hold of a volume's lock was doing: device I/O by kind and the part spent waiting for the USB disk lock. A healthy boot prints none |
| `[IOWAIT]` | A disk-lock wait of 300 ms or more: the waiter, what was on the wire, and how many writes and reads went first |
| `[usbms]`, `[fslock]`, `[fsync]`, `[ckpt]`, `[pcache]` | Summaries every 5 s while the subsystem was used: USB command latency, requests under the file-system lock, fsync callers and delays, checkpoints by reason, page-cache counters |
| `[FW] <path>: <n> bytes crc32=0x…` | Every firmware load, with a CRC to compare against the host's; `CHANGED SINCE LOAD` at release means the copy in memory was corrupted |

To work on such a stall, reproduce the device and not only the bug. `usbms.delay_us`, `usbms.wdelay_us` and the allocation-unit model (`usbms.au_kib`, `usbms.au_open`, `usbms.merge_us`) make QEMU's stick as slow and as bimodal as a real one (`usbms.delay_us=1500 usbms.au_kib=4096 usbms.au_open=2 usbms.merge_us=1000000` is close to the PC's stick), and `fsbench stallprobe` then fails whenever a cached `stat` waits ([testing](testing.md#file-systems-and-block-devices)). `f2fs.nostall=0` and `usbms.wryield=0` are command-line switches, so one stick can bisect on the PC by editing the command line between boots ([filesystems](../servers/filesystems.md#performance-on-slow-media)).

## Ctrl-T task dump

Typing **Ctrl-T** (byte `0x14`) on the serial console dumps the system ([`servers/tty/src/lib.rs`](../../servers/tty/src/lib.rs)). It is intercepted before the line discipline, so it works with no foreground process group. It prints, per task: state (`Running` = spinning, `Blocked` = parked in a syscall), CPU, blocked port, futex word value (for a musl lock, the holder's tid) and the user-mode frame; then the buddy-allocator census, the AF_UNIX socket tables (`[SOCK]`/`[CONN]`/`[BOUND]`), and census lines registered by servers (`[FDK]` fds per kind, `[DRMH]` DRM handles, epoll pools, the workqueue).

To symbolize user addresses: position-independent executables load at `0x200000` and `ld-musl` at `0x30000000`. Kernel addresses resolve against `target/final-<arch>/kernel` (`nm`, `llvm-addr2line`). `driver.py state <file>` saves the CPU registers and the kernel's task list of a guest that no longer answers.

## Never poll the HMP monitor under HVF

On a Mac with HVF and the in-kernel GICv3, HMP `x` and `info registers` (anything that needs `run_on_cpu` on a vCPU) hang QEMU's main loop for good about once in a few hundred calls, even against an idle guest. The monitor stops answering, `quit` and SIGTERM are ignored, and because every virtio device is serviced by the main loop the guest sees dead devices: `[GPU] control-queue TIMEOUT`, frozen audio, `fork`/`exec` blocked on virtio-blk. The probe manufactures the whole-guest wedge it was meant to diagnose.

Use guest-side liveness instead: the `[WDOG]`/`[TIMER]` lines, a userspace heartbeat, or `liveness-run.py` ([workflow](workflow.md#tools-built-on-the-driver)). Serial output still works during a main-loop hang; serial input does not.

On TCG and KVM hosts the monitor is safe: check that the kernel's tick counter advances (`x /gx <symbol address from nm>`, with `x` and kernel virtual addresses, not `xp`), sample `info registers -a` and symbolize the PCs. Two live tasks (init and a shell) with idle CPUs is a system at its prompt, not a hang.

## Serial capture pitfalls

An absent line in the serial log is not evidence of an absent event:

- **QEMU drops serial output while no client is connected.** A test that outlives a polling client prints into the void and looks like a kernel hang. Keep one persistent reader for anything longer than a few seconds (`liveness-run.py`, `scripts/scmrun.py`, `driver.py run`), or read QEMU's own log file.
- **On x86-64, output can land on the framebuffer console instead of serial.** A command whose stdout is that console prints nothing on serial. Check serial first, then take a `driver.py screenshot`.
- **Line order.** Kernel lines are staged per CPU and written whole by whoever holds the console lock, so they are not spliced into user output. A kernel line waits for the end of a user line that a program prints with several writes (up to about 2 s, never lost; a panic or a shutdown does not wait). A staged line without a newline waits until its CPU prints one, and interrupt-context lines can be dropped under host back-pressure, by contract ([console](../graphics/console.md)).

Rules for a harness that follow:

- Do not anchor a prompt regex at the end of the buffer: kernel lines print after the prompt. Search for the prompt after the echoed command.
- Do not match a completion marker that also appears in the command line; the tty's echo matches first.
- When captured output contains `38;5;14m`, `ESC 7`/`ESC 8`, `[?25h` or a stray `78`, suspect the harness before the kernel.
- Check that a tool exists in the guest before trusting its silence.

## Injecting input

- **Pointer: use QMP `input-send-event` with absolute axes, never HMP `mouse_move`.** `mouse_move` emits relative events; the only pointer is an absolute virtio tablet, so QEMU drops them without a diagnostic. `info mice` shows `QEMU Virtio Tablet (absolute)`.

  ```json
  {"execute":"input-send-event","arguments":{"events":[
    {"type":"abs","data":{"axis":"x","value":12000}},
    {"type":"abs","data":{"axis":"y","value":9000}}]}}
  {"execute":"input-send-event","arguments":{"events":[
    {"type":"btn","data":{"down":true,"button":"left"}}]}}
  ```

- **Key chords need QMP.** HMP `sendkey` presses and releases in one shot. `driver.py chord ctrl alt f2` and `driver.py wheel` use QMP; `run-qemu.sh` and the driver always attach a QMP socket.
- Use `evtest2` in the guest as the destination probe: it reports what arrived.
- Reboot between experiments after a `kill -9` of a compositor that held DRM master.

## Changing the syscall and exception assembly

The hand-written entry and exit paths (`arch/x86_64/src/syscall.rs`, `arch/aarch64/src/exception_asm.s`) trust live registers. A function call inserted between where a value is set and where it is trusted clobbers it with no compiler warning, and the symptom can come late: one such change booted, ran `execve` and several `write`s, and hung on the first interactive `read`.

After any change to these files:

1. Do not stop at "it boots". Exercise an interactive round trip whose result depends on a return value (a shell command that checks `getpid()`), on both architectures.
2. If anything looks wrong, build the parent commit in another worktree and compare, instead of reasoning from the assembly.

## Procfs counters

Kernel-side questions ("is this process busy, or is the kernel busy on its behalf?") are answered from `/proc` files. Those of ours (`PROC_ROOT_FILES`) are mode 0400 and need `CAP_SYS_ADMIN` in the initial user namespace. All are cumulative since boot: read twice over a fixed window and diff.

| File | Lines | Use |
|---|---|---|
| `/proc/<pid>/stat`, `task/<tid>/stat` | `utime` (field 14), `stime` (15) | `stime` is on-CPU time inside syscalls ([scheduler](../kernel/scheduler.md#dispatch)) |
| `/proc/sysstat` | `t pid tgid cpu_ns sys_ns`; `w pid tgid state sc port listen poll_mask in_sc_ns`; `s tgid nr calls ns zero wall`; `e tgid calls oncpu_ns wall_ns blocked_ns zero` | `t`: CPU per thread. `w`: where every thread waits now (state `R` ready, `C` on a CPU, `S` blocked, `T` stopped, `Z` zombie; the syscall, the port, the poll mask); the first thing to read for a hung process. `s`: kernel time and calls per syscall of a process; `wall - ns` is time blocked. `e`: the epoll wait calls summed per process |
| `/proc/rqhold` | `file:line holds ns_held max_ns ns_spun` per `RUN_QUEUE` acquire site; `# sigfast … miss N`; `# late_tick` | Who takes the run-queue lock and for how long; `miss` must be 0 ([signals](../kernel/signals.md#the-lock-free-signal-hint)) |
| `/proc/wakestat` | `site calls tagged woken allmask`; `# keyed …`; `# epoll …` | How many tasks each wake site makes ready (ideally one per call) and how the [epoll ready list](../kernel/event-loop.md#the-epoll-ready-list) is doing. `sched.wakestat=1` adds whether the woken loop found anything |
| `/proc/lockstat` | `lock acquisitions contended spin_us`; `spin_held`; with `sched.prof=1` also `tlb`, `prof_mmlock`, `prof_fault`, `prof_sys` | Contention on the global locks; with `sched.prof=1` TLB shootdowns, page faults by kind and top syscalls by on-CPU time ([`sched/src/prof.rs`](../../sched/src/prof.rs), `scripts/lockprof/`) |
| `/proc/lockdep` | see [above](#the-lock-checker) | Lock order findings |
| `/proc/pcsample` | `cpu tgid pid sc mode pc` | A PC profile ([profiling](profiling.md)) |
| `/proc/klog`, `/dev/kmsg`, `/proc/kmsg`, `syslog(2)` | the kernel log | `dmesg`; after a kexec the previous kernel's last lines come back as `[prevkexec]`, after a restart of the Pi as `[prevreset]`. With `klog.keep=1` the end of the log survives a panic (`/proc/klog_prev`). `kernel.dmesg_restrict=1` requires `CAP_SYSLOG` |
| `/proc/pcipm` | LTR, L1SS and AER registers per PCI function | Compare a cold boot with a kexec'd one |
| `/proc/vtstat` | `vtcur <vt> <col> <row>`, `vtrow <vt> <r>: <hex code points>` | The console cell grid of every VT with a session; `vttest` asserts through it |
| `/proc/leandros_shrink`, `/proc/vmstat` | one line per shrinker; `drop_pagecache`, `drop_slab`, `pgpgin` | What `drop_caches` and memory pressure freed ([perfab](perfab.md#drop_caches)) |

`sched.check=N` runs the scheduler consistency checker every N seconds. `epoll.ready=0` turns the epoll ready list off, the control for a suspected lost wake in an event loop.

### epoll cost per call

Read `/proc/sysstat` twice over a fixed window and diff the `e` line of the process: `Δoncpu_ns / Δcalls` is the on-CPU kernel time per completed call, `Δblocked_ns / Δcalls` the time each call slept, and `Δzero / Δcalls` the fraction that returned no events. Only completed calls count; a thread parked in `epoll_wait` for the whole window shows in its `w` line instead.

## Other instruments

- **Gated debug output.** Most diagnostics are compile-time constants that default to off (render and audio hot paths, `[MMAP]`/`[CPIO]` tracing, EL0 fault backtraces, `DRM_STATS`). Turn one on in a private build. After gating a helper, diff a live serial log before and after: a private copy of a print helper can keep printing.
- **`ENOMEM` sites.** Every `ENOMEM` from the memory, address-space and exec paths goes through `enomem_site()`, which can name the site ([design principles](../overview/design-principles.md#an-errno-must-name-its-own-cause)).
- **Named failure lines.** `[EPOLL] torn|foreign wait snapshot` names a corrupted epoll snapshot; `[SMAP] audit:` lists raw user accesses under `pan=audit`; `[BUDDY] CORRUPT LINK` after a kexec means a bus master was left running.
- **Clock.** `clockdrift.py` measures guest time against host time. On x86-64 the boot log prints the TSC frequency every clock derives from (`[TSC] … MHz`); it is also `cpu MHz` in `/proc/cpuinfo` ([time](../kernel/time.md)).
- **Host sleep.** A Mac on battery idle-sleeps and freezes the guest; the runner holds it awake, but check `pmset -g log` for a stall of minutes with nothing in the guest log.
- **D-Bus traffic.** `touch $XDG_RUNTIME_DIR/busd-stats.on`, then read `$XDG_RUNTIME_DIR/busd-stats` (messages and deliveries per window).
- **Audio.** `LEANDROS_AUDIO_WAV` records what the guest plays; check per-second RMS, not file growth.
- **Settings without effect.** `/proc/sys` entries that programs expect but that do nothing accept only the value they have ([`servers/vfs/src/sysctl.rs`](../../servers/vfs/src/sysctl.rs)).

## See also

- [Methodology](methodology.md): controls and the cases where the instrument was the defect.
- [Workflow](workflow.md): the driver and the liveness tools.
- [Kernel invariants](../kernel/invariants.md)
- [Scheduler](../kernel/scheduler.md): watchdog, lock tracking.
