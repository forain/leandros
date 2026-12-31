# Scheduler and SMP

The `sched` crate runs every task of the system (user threads and kernel threads) from per-CPU run queues with an EEVDF policy, on up to 64 CPUs of both architectures. Real-time policies are stored always and have an effect with `sched.rt=1`. Processes, signals, futexes and time have their own pages: [processes.md](processes.md), [signals.md](signals.md), [threads-and-futex.md](threads-and-futex.md), [time.md](time.md).

## Reference

| Item | Value | Where |
|---|---|---|
| Policy | EEVDF, nice −20..19 with Linux's weight table | [sched/src/runqueue.rs](../../sched/src/runqueue.rs), [sched/src/task.rs](../../sched/src/task.rs) |
| Run queues | one per CPU, `RQ[c]`, each under its own lock | [sched/src/cpuq.rs](../../sched/src/cpuq.rs) |
| Task table | one, with the pid index and the wait registry, under the `RUN_QUEUE` lock | `runqueue.rs` |
| Tasks (threads) | `MAX_TASKS` = 32768; the table's memory grows 512 slots at a time ([mm/src/tasktab.rs](../../mm/src/tasktab.rs)) | `runqueue.rs` |
| Processes | `MAX_PROCESSES` = 16384 | `runqueue.rs` |
| CPUs | `MAX_CPUS` = 64, dense index, 0 is the boot CPU | [sched/src/lib.rs](../../sched/src/lib.rs) |
| Tick | 100 Hz per CPU on an absolute grid, plus a one-shot deadline timer per CPU | [time.md](time.md#the-tick-and-one-shot-deadlines) |
| Slice | `BASE_SLICE_TICKS` = 4 ticks at nice 0 | `task.rs` |
| Kernel stack | 128 KiB per task (`KERNEL_STACK_ORDER` = 5), guard region below, canary | `lib.rs`, [mm/src/kstack.rs](../../mm/src/kstack.rs) |
| Task states | `Ready`, `Running`, `Blocked`, `Stopped`, `Zombie` | `task.rs` |

### Boot options

| Option | Default | Effect |
|---|---|---|
| `sched.rt=1` | off | FIFO, RR and IDLE policies have an effect ([below](#scheduling-policies)) |
| `sched.killunwind=0` | on | killed threads no longer leave their system call by themselves ([processes.md](processes.md)) |
| `sched.kwakelocal=1` | off | a task that an interrupt wakes onto its own idle CPU is not also offered to another idle CPU |
| `sched.strandpull=0` | on | an idle CPU no longer pulls a task left on a CPU its affinity forbids |
| `sched.wakeidx=0\|2` | 1 | poll-channel wakes walk every parked task instead of the wake index; `2` also counts what the index would miss |
| `sched.check=N` | 100 | run the consistency check of the per-CPU queues every N ticks (0: never) |
| `sched.fsctx=0` | on | see [processes.md](processes.md) |
| `sched.prof=1`, `sched.wakestat=1`, `sched.wakelog=1`, `sched.sysacct=1`, `idlestat=1` | off | profiling counters, poll-wake attribution, its log, the per-syscall census from boot, the idle census |
| `sched.tickcyc=1` (AArch64) | off | a late tick also records how long its CPU ran and how long interrupts were open |
| `ksync.atomic_sleep=strict` | warn | a sleep in atomic context is a panic that names the site; test boots set it |
| `idle=hlt\|mwait\|poll`, `cpuidle.off=1`, `cpuidle.max=N`, `intel_idle.max_cstate=N`, `idle.max_latency_us=N`, `cpuidle.governor=ladder\|teo` (x86-64) | `hlt` | [idle states](#idle-states) |
| `nosmp` (x86-64) | off | start no other CPU |
| `wdog.klog=0\|1` | 1 on the Pi 5 | watchdog reports also go to the kept kernel log |
| `wedge=1` | on for the Pi 5 build | reports that go straight to the UART without any lock ([sched/src/wedge.rs](../../sched/src/wedge.rs)) |
| `ktest=all` or a list | none | self-tests of the kernel facilities at boot |

### Files in `/proc`

| File | Content |
|---|---|
| `/proc/rqhold` | holds of `RUN_QUEUE` per site, reschedule IPIs per call site (`ipi_sites`), starvation figures, `rt_picks` and `rt_held_back`, the last eight late ticks of each CPU (50 ms or more), the `# sigfast` line |
| `/proc/sysstat` | CPU time per thread and per (process, syscall) |
| `/proc/lockstat`, `/proc/wakestat` | counters of `sched.prof=1` and `sched.wakestat=1` |
| `/proc/cpuidle` (x86-64) | idle states with use and time per CPU |
| `/proc/stat`, `/proc/loadavg`, `/proc/<pid>/stat` | as on Linux; steal time under KVM is in `/proc/stat` |

## How it works

### The task table, the run queues and EEVDF

Every runnable task has a weight (from its nice value; one level is about 1.25 times the CPU share), a `vruntime` that advances inversely to the weight while it runs, and a virtual deadline one slice ahead. A task is eligible when its `vruntime` is at or below the weighted average of its queue, and `pick_next` takes the eligible task with the earliest deadline. This is the policy of Linux 6.6 and later.

`RQ[c]` owns the ready set of CPU `c`, as a bitmap of table slots, and its dispatch state. An ordinary context switch takes only this lock. The rules:

- Lock order is `FUTEX_TABLE` → `RUN_QUEUE` → `RQ[i]`. The holder of an `RQ` lock never takes `RUN_QUEUE`, never allocates and never lets interrupts in. No CPU waits for a second `RQ` lock while it holds one; balancing and stealing use `try_lock`.
- A task goes between ready and running only on the CPU that owns it. A wake, which holds `RUN_QUEUE`, marks the slot, and `flush_woken` puts it on its target's queue at the latest when `RUN_QUEUE` is released.
- A task that changes queue keeps its lag against the old queue's reference, at most four ticks (`LAG_MAX`), and is placed against the reference of the new queue. A sleeper woken on its own queue keeps at most one slice of lead.
- An idle CPU steals from the others. The tick moves a task when another queue lags by more than two ticks of virtual time (`VT_PULL_THRESH`). Tasks that only yield do not count as load, and no task is moved to a CPU that has had preemption off for two ticks or more.
- A task left `Ready` on a CPU its affinity forbids is pulled by an idle CPU.

The task table is an array of slots that is walked only through accelerators, so its size costs nothing:

- an occupancy bitmap (`RunQueue::live_slots()`); no loop runs over `0..MAX_TASKS`;
- a pid → slot index (open addressing, backward-shift deletion); a miss is final;
- the wake index: a superset of the tasks a wake scan must find (parked on a port or wait channel, or in a timed futex wait), as bitmaps with a summary of their non-zero words. A wake therefore costs the number of candidates, not of sleeping tasks. Threads in untimed futex waits are not in it.

### Dispatch

Each CPU runs `scheduler_run_loop` on its own scheduler context:

1. Open an `irq_window()`, so a CPU that hosts only kernel wait loops still takes its tick.
2. Under the CPU's `RQ` lock: pick or steal, set `on_cpu` and `Running`. A task stays claimed by `on_cpu` until its CPU has switched back and its saved registers are complete, so it is never dispatched twice.
3. Publish the per-CPU identity (`CURRENT_PID`, `CURRENT_TGID`, `CURRENT_REPLY_PORT`, `CURRENT_AS`, the signal hint), set the kernel stack, load the task's page table and switch to it.
4. On switch-back: clear the identity and detach from the task's page table (`arch_load_kernel_page_table`: the boot CR3 on x86-64, the all-zero user root on AArch64), so no CPU has a table loaded that can be freed. Then, under the `RQ` lock (plus `RUN_QUEUE` only for a zombie or a stopped task), charge `vruntime` and CPU time and release `on_cpu`. A zombie's exit status goes to the exit log before its slot is removed, and its kernel stack is freed.
5. With nothing to run, enter an [idle state](#idle-states).

The `RQ` hold of step 4 is kept for the pick of the next round, so a context switch takes the lock once. Zombie teardown, the idle path and the interrupt window drop it first.

**CPU time.** Each CPU keeps a syscall clock that is carried across context switches (`sched::sysacct`): `stime` is the time on the CPU inside system calls, `utime` the rest (kernel threads count as `utime`). Time the host took from a guest is taken out of a dispatch and, in proportion, of its syscall part, and out of naps (`sched::cpusplit`, host tests in `sched/cpusplit-tests`). A thread's time moves to its leader when it is reaped, and a waited-for child's total to the waiter (`cutime`, `cstime`). The load average is sampled every 5 s by whichever CPU's tick comes first.

### Preemption and the kernel's interrupt model

The kernel runs with interrupts masked from syscall entry to syscall exit and in fault handlers. Every CPU's tick sets its own `PREEMPT_NEEDED`, and `preempt_check` acts on it at the return to user mode or where kernel code lets interrupts in. A wake for another CPU sends the reschedule IPI (x86-64 vector 0x40, AArch64 SGI 1). A tick that was put off inside the kernel, and a real-time wake on the waker's own CPU, set `RESUME_RESCHED` in a per-CPU byte that the return path reads anyway, so the switch happens at the return to user mode.

Kernel code is preemptible only at explicit points:

- `yield_now`;
- the commit of a blocking primitive;
- `irq_window()`, which lets a pending tick in and is therefore a scheduling point.

Inside `preempt_disable()`/`preempt_enable()` ticks are still taken and tick hooks run, but the switch waits. That is for long waits under a lock (`virtio_gpu::submit`). Tick hooks must therefore only try locks, and must not touch `VIRTIO_GPU` or the framebuffer console.

A wake on the poll channel and a signal place a single woken task on the waker's CPU and put off the kick of an idle CPU to the syscall return; the kick is left out while the waker has run for less than 50 µs, so a request and reply pair sends no IPI.

### Blocking: the three-phase protocol

Every blocking primitive uses the same sequence, which cannot lose a wake:

1. `block_on_port_prepare(channel)`: publish `Blocked` on a wait channel before the condition is checked.
2. Check the condition; if it holds, `block_on_port_cancel()`.
3. `block_on_port_commit()`: yield. A wake in between has already made the task `Ready`.

Wait channels are IPC port ids (`unblock_port(port)` wakes the owner) and three fixed ones: `POLL_WAIT_CHANNEL` (`0xFFFF_FF01`: poll, select, epoll, wait4, timed waits, with a hash mask per waiter, see [event-loop.md](event-loop.md)), `VFORK_WAIT_CHANNEL` (`0xFFFF_FF02`) and `KWAIT_CHANNEL` (`0xFFFF_FF03`, the kernel's sleeping locks, woken by pid). Futexes have their own table.

### Context switch and the FP/SIMD policy

`cpu_switch_to` ([sched/src/context.rs](../../sched/src/context.rs)) saves the callee-saved integer registers, the stack pointer, the thread pointer and the whole FP/SIMD state. A switch goes through the CPU's scheduler context, which uses neither FP/SIMD nor the thread pointer, so the way in only saves that state and the way out only loads it: one save and one load per task switch.

| Arch | Integer | FP/SIMD |
|---|---|---|
| x86-64 | rbx, rbp, r12–r15, rsp; FS base read and written with `RDFSBASE`/`WRFSBASE` | 512-byte `FXSAVE64` area; the upper halves of YMM0–15 where the CPU has AVX. A new task starts with FCW `0x037F`, MXCSR `0x1F80` |
| AArch64 | x19–x30, sp, `tpidr_el0` | q0–q31, FPSR, FPCR |

The vector state must be saved because preemption interrupts a thread at any instruction. The kernel itself uses no FP/SIMD: both kernel targets are soft-float ([targets/](../../targets)), and only the switch assembly touches vector registers. AVX-512 is not offered. Test: `sigtest user_registers_survive_task_switches`.

### CPU bring-up and dense CPU indices

<a id="dense-cpu-indices-decided-at-bring-up"></a>
Every per-CPU table is indexed by `cpu_id()`, a dense index: 0 is the boot CPU and the online CPUs are `0..active_cpu_count()`. An index is given out only when a CPU comes online. Hardware ids are sparse on real machines (APIC ids 0, 2, 4, 6; the core number in Aff1 on the Pi 5; x2APIC ids above 255) and are used only as addresses: IPI and MSI targets and SMT sibling detection.

| | x86-64 | AArch64 |
|---|---|---|
| Enumeration | ACPI MADT entries of type 0 and 9 that are enabled; no MADT means one CPU | MADT GICC entries, else device-tree `/cpus/cpu@*`, else Aff0 1..7 |
| Start | INIT to every target, then SIPI twice per CPU; the trampoline at physical `0x7000` takes its parameter block only if the published id is its own | PSCI `CPU_ON`, one at a time |
| Index | given when the CPU is online; one that does not answer is left out | given before `CPU_ON`, taken back if that fails |
| `arch_cpu_id()` | one load from the per-CPU block through GS; `RDTSCP` (`IA32_TSC_AUX` holds the index) on the paths that cannot trust GS | `mpidr_el1` and a table lookup |

Other CPUs park in `sched::ap_entry` until the boot CPU calls `sched::run()`. Processors beyond `MAX_CPUS` stay parked and are logged; 64 is also the width of the x86 shootdown acknowledgement mask. Details: [arch-x86_64.md](arch-x86_64.md), [arch-aarch64.md](arch-aarch64.md).

### Lock-free per-CPU identity

`current_pid()` and its relatives are on every syscall path and take no lock: dispatch publishes per-CPU slots for the running task's pid, tgid, reply port and address space. `tgid_of` for another pid reads a lock-free pid → tgid table that is written only under `RUN_QUEUE`. The address-space slot lets the running task's page faults and memory calls take only the address space's `busy` flag ([memory.md](memory.md)).

### Idle-CPU selection and affinity

When work becomes runnable, `wake_up_an_idle_cpu` prefers an idle CPU whose whole physical core is idle (SMT siblings from the x86 topology), then any idle CPU, and sends it a reschedule IPI.

`sched_setaffinity` stores a mask per thread, inherited by `clone` and `fork`. Placement, stealing and balancing use only allowed CPUs; a caller that excludes its own CPU has moved when the call returns; a mask without an online CPU is `EINVAL`. `sched_getaffinity` reports one bit per CPU the thread may use (programs size their thread pools by it), `getcpu` the CPU it runs on.

### Idle states

An idle CPU waits for an interrupt: `hlt` on x86-64, `wfi` on AArch64. On Intel hardware `idle=mwait` selects MWAIT C-states ([arch/x86_64/src/cpuidle.rs](../../arch/x86_64/src/cpuidle.rs)): the governor takes the deepest state whose residency fits the time to the next timer, and states deeper than C1E only when the local timer keeps running in them. `cpuidle.governor=teo` also learns from wake-ups that come before the timer. A guest always halts. [scripts/idle-power.py](../../scripts/idle-power.py) compares two modes on a real machine; its `series` command boots and measures every mode in turn as a trial kernel.

### The `Stopped` state

`SIGSTOP`, `SIGTSTP`, `SIGTTIN` and `SIGTTOU` stop the whole thread group, `SIGCONT` resumes it. A stopped task is not runnable and no wait channel wakes it; only `SIGCONT` and `SIGKILL` move it. A thread that was `Blocked` when stopped resumes as a spurious wake and parks again, because every blocking primitive checks its condition again. A sibling on another CPU gets `stop_pending` and parks at its switch-back. See [signals.md](signals.md#job-control-stops).

### Per-CPU tick watchdog

A CPU that spins with interrupts masked takes no tick and prints nothing. Each CPU counts its ticks; every 50 of its own ticks it compares the counters of the others. A counter that stood still for 4 scans (about 2 s) is reported on the raw UART, once and then every 10 s, by the lowest CPU that still ticks:

```
[WDOG] cpuN took no timer tick for ~S s (IRQs masked or timer dead): pid=P (exe) last syscall 0x..
       preempt_disable=D spinning for LOCK held by cpuM local_ticks=T (seen from cpuK)
[WDOG]   cpuM holds LOCK
[WDOG] cpuN ticks again after G ms: pid=P ...
```

The last line comes from the CPU itself at its first tick afterwards and says what the interrupt found it doing and whether the host had kept the CPU (`host 1`: a pause of the virtual machine, not a fault of the kernel). The silent CPU also gets a reschedule IPI at every scan, which arms a dead local timer again (`[TIMER] cpuN virtual timer silent … re-armed`).

Ticks that come 50 ms or more late, below the watchdog's 2 s, are kept, eight per CPU with the task that ran, in `/proc/rqhold`. Tests read the `host` verdict of these records to tell a paused host from a late kernel.

`lockwatch` ([sched/src/lockwatch.rs](../../sched/src/lockwatch.rs)) lets the report name the lock: `RUN_QUEUE`, `FD_TABLES`, `PIPE_RINGS`, `VIRTIO_GPU`, `PORT_TABLE`, `EPOLL`, `PIPEWIRE_STATE` and the address-space `busy` flag are `TrackedMutex`es that publish their holder and what each CPU waits for. A contended `lock()` serves pending TLB flushes while it spins. `lockdep=1` records the order in which locks are taken and logs an inversion, `lockdep=strict` makes it a panic; `/proc/lockdep` shows the classes.

Ctrl-T (byte 0x14 on the serial console) prints every task's state, CPU, wait channel, last syscall and last user frame, and a memory census. Reading all of this: [../development/debugging.md](../development/debugging.md).

### Kernel threads, sleeping locks and deferred work

Facilities for in-kernel drivers, each with a Rust API and where needed a C entry point (`kfacil_*`).

| Context | How code gets there | May sleep |
|---|---|---|
| hard IRQ | interrupt handlers, IRQ-mode hrtimer callbacks | no |
| task, atomic | under a spin lock or `TrackedMutex`, or inside `preempt_disable` | no |
| task | syscall, fault handler, kernel thread, work item, worker-mode hrtimer | yes |
| boot | before `sched::run` | no (waits spin) |

- **`irqctx`**: `in_irq()`, `can_sleep()`, `might_sleep()`. Holders of a plain `spin::Mutex` count as atomic too.
- **`ksync`**: `KSpinLock`, `RawSpinLock`, `KMutex` (FIFO), `KRwLock` (writers first), `KSemaphore`, `KWaitQueue`, `KCompletion`. Waiters park on `KWAIT_CHANNEL`; a wake only tries `RUN_QUEUE` and otherwise waits for the next tick, so it is safe from an interrupt. A sleep where none is allowed spins instead and logs once per site: `[KSYNC] sleep in atomic context (<reason>) at <file>:<line> …`.
- **`iolock::IoMutex`** ([sched/src/iolock.rs](../../sched/src/iolock.rs)): the sleeping mutex of the block and file-system paths. Sleepers queue FIFO. A caller that cannot sleep queues too but may overtake sleepers at most 16 times; `lock_bounded()` gives up after 20 s, which the virtio-blk write path turns into `EIO`. With `new_spinning` a release that sees a spinner leaves the lock to it, and a spinner that gives up passes a free lock on ([sched/src/iospin.rs](../../sched/src/iospin.rs), host tests `sched/iospin-tests`).
- **`kthread`**: `spawn(name, closure)` returns `None` without memory; `msleep`, `udelay`, `cond_resched`, stop and join. Kernel threads start with interrupts masked; a long loop must call `cond_resched()`.
- **`workqueue`**: one worker per queue, FIFO, task context; the system queue is the `[kworker]` task.
- **`hrtimer`**: one-shot and periodic timers, callback in IRQ or worker mode, 128 armed timers ([time.md](time.md#kernel-high-resolution-timers)).

## Scheduling policies

`sched_setscheduler`, `sched_setparam` and `sched_setattr` give a thread SCHED_OTHER, FIFO, RR, BATCH or IDLE. Policy, real-time priority and `SCHED_RESET_ON_FORK` are kept in `Task::sched`, inherited by `fork` and `clone`, and shown in `/proc/<pid>/stat` (fields 18, 19, 40, 41). Rights follow Linux (`RLIMIT_RTPRIO`, `RLIMIT_NICE`, `CAP_SYS_NICE`).

They have an effect only with `sched.rt=1` ([sched/src/rt.rs](../../sched/src/rt.rs)):

- A FIFO or RR thread goes before every fair thread of its CPU, highest priority first. A preempted thread keeps its place among equals; one that wakes, yields or, with RR, has used its 100 ms goes to the end.
- When such a thread wakes and no CPU is idle, it goes to its own CPU or to the one that runs the lowest priority, which picks again at once.
- Per CPU, real-time threads get at most 950 ms of each second while a fair thread waits.
- IDLE is weight 3 in the fair class. BATCH is the same as OTHER.

With the option off a pick tests one counter that is always 0.

## Design decisions

- **Per-CPU queues, one task table.** The task table, pids, wait channels and signals stay under one `RUN_QUEUE` lock; only the ready sets are per CPU. Measurement showed that the single lock had no long holder (99.9 % of holds under 1 µs) but too much traffic, so the hot paths were first taken off the lock (per-CPU identity, the signal hint) and then the pick was split.
<a id="kernel-overhead-is-measured-at-the-instruction-not-guessed"></a>
- **Measure before a redesign.** A planned wait channel per epoll instance was refuted: once the scans were bounded, the global wake channel cost 0.7 %. Do not build it without a new measurement. When sampling, leave halted CPUs out.
- **`sched_getaffinity` reports every CPU.** Rust's `available_parallelism()` counts that mask; a mask with one bit made every thread pool single-threaded.
- **A guarded 128 KiB kernel stack and a frame budget.** `scripts/check-stack-frames.py` fails the build for a frame above 48 KiB, and the canary is checked at every syscall return ([invariants.md](invariants.md)).

## Limits

- The real-time policies are off by default; there is no SCHED_DEADLINE and no priority inheritance.
- More than 64 CPUs need a wider TLB acknowledgement mask.
- The round trip of a pipe is above its 20 µs target (`wakelat`).

## Code and tests

| What | Where |
|---|---|
| Dispatch, blocking, preemption, watchdog, per-CPU state | [sched/src/lib.rs](../../sched/src/lib.rs) |
| Task table, queues, EEVDF, real time | [sched/src/runqueue.rs](../../sched/src/runqueue.rs), [sched/src/cpuq.rs](../../sched/src/cpuq.rs), [sched/src/task.rs](../../sched/src/task.rs), [sched/src/rt.rs](../../sched/src/rt.rs) |
| Context switch | [sched/src/context.rs](../../sched/src/context.rs) |
| CPU time | [sched/src/sysacct.rs](../../sched/src/sysacct.rs), [sched/src/cpusplit.rs](../../sched/src/cpusplit.rs) |
| Lock tracking, profiles, late ticks | [sched/src/lockwatch.rs](../../sched/src/lockwatch.rs), [sched/src/lockdep.rs](../../sched/src/lockdep.rs), [sched/src/wedge.rs](../../sched/src/wedge.rs), [sched/src/idlestat.rs](../../sched/src/idlestat.rs), [sched/src/pcsample.rs](../../sched/src/pcsample.rs), [sched/src/gdwake.rs](../../sched/src/gdwake.rs) |
| Kernel facilities | [sched/src/irqctx.rs](../../sched/src/irqctx.rs), [sched/src/ksync.rs](../../sched/src/ksync.rs), [sched/src/kthread.rs](../../sched/src/kthread.rs), [sched/src/workqueue.rs](../../sched/src/workqueue.rs), [sched/src/hrtimer.rs](../../sched/src/hrtimer.rs), [kernel/src/ktest.rs](../../kernel/src/ktest.rs) |
| CPU bring-up | [arch/x86_64/src/smp.rs](../../arch/x86_64/src/smp.rs), [arch/x86_64/src/cpus.rs](../../arch/x86_64/src/cpus.rs), [arch/aarch64/src/smp.rs](../../arch/aarch64/src/smp.rs) |

Tests ([../development/testing.md](../development/testing.md)):

| Test | Checks |
|---|---|
| `smpwaketest` | futex and eventfd ping-pong across CPUs under load, WFI wake, a poller herd; every part reports `lost=0` |
| `wakelat` (suite) | `fork`+`wait`, pipe, socket, poll, epoll, futex, signal, `nanosleep` and affinity round trips |
| `racetest`, `idletest`, `pthreadtest`, `killmt`, `jobtest` | port blocking races, a system that really idles, threads, kills of multithreaded processes, stops |
| `polltest poll_timeout_wake_latency` | 1000 polls of 10 ms: p90 ≤ 5 ms, p99 ≤ 20 ms, none early |
| `ktest=all` | `irqctx`, `lockdep`, `sync`, `kthread`, `workqueue`, `hrtimer`, `atomicpool`, `kva`, `pci`, `msi`, `firmware`, `gpulock`; by name also `sleepstress` and `userroot` |
| `perfab`, rows `ctxsw` | cost of the pick path, for example between `sched.rt=0` and `sched.rt=1` |

SMP changes are also run under a topology with sparse ids: `LEANDROS_SMP=6,sockets=2,cores=3`.
