# Time

The kernel has one monotonic clock, the free-running counter of the architecture (CNTVCT on AArch64, the TSC on x86-64) at the rate `adjtimex` gave it, and one wall clock that is the monotonic clock plus an offset. Every timed wait is an absolute deadline in monotonic nanoseconds, released by a one-shot timer per CPU with the 100 Hz tick as a fallback: a wait is never early and is late by microseconds. All of it works on both architectures.

## Clocks

| Clock id | Source |
|---|---|
| `CLOCK_MONOTONIC`, `CLOCK_MONOTONIC_COARSE` | `sched::monotonic_ns()`: the counter against the epoch at the rate of the clock; never goes back; stands still while the machine sleeps |
| `CLOCK_MONOTONIC_RAW` | `sched::monotonic_raw_ns()`: the counter at its own rate, whatever the other clocks are steered to |
| `CLOCK_BOOTTIME`, `CLOCK_BOOTTIME_ALARM` | `sched::boottime_ns()`: monotonic plus the time asleep (S3), from the battery clock in whole seconds |
| `CLOCK_REALTIME`, `CLOCK_REALTIME_COARSE`, `CLOCK_REALTIME_ALARM` | `sched::realtime_ns()` = `monotonic_ns() + REALTIME_OFFSET_NS` |
| `CLOCK_TAI` | `CLOCK_REALTIME` plus the seconds set with `ADJ_TAI` (0 at boot) |
| `CLOCK_PROCESS_CPUTIME_ID`, `CLOCK_THREAD_CPUTIME_ID` | CPU time of the task; the process clock sums the group's threads, exited ones included |
| negative ids (`pthread_getcpuclockid`, `clock_getcpuclockid`) | `cpu_clock()` in [kernel/src/syscall.rs](../../kernel/src/syscall.rs): a thread of the caller's process, or any process the caller's pid namespace shows, a zombie included. No further permission check, as on Linux; a thread of another process or a pid without a process is `EINVAL` |
| anything else | `EINVAL` |

- **Wall clock at boot.** `time_init()` in [kernel/src/main.rs](../../kernel/src/main.rs) reads the battery clock: the PL031 on the AArch64 `virt` machine ([arch/aarch64/src/rtc.rs](../../arch/aarch64/src/rtc.rs)), the CMOS RTC on x86-64 ([arch/x86_64/src/rtc.rs](../../arch/x86_64/src/rtc.rs)). It prints `[RTC] epoch seconds: …`. A board without one (Raspberry Pi) starts the wall clock at the boot instant. No daemon steers the clock by default.
- **Setting it.** `clock_settime(CLOCK_REALTIME)` and `settimeofday` step it and need `CAP_SYS_TIME` in the initial user namespace. Other clocks are `EINVAL`, a CPU-time clock named by pid `EPERM`. A step changes only the offset. `gettimeofday`, `time`, file timestamps and every `CLOCK_REALTIME` deadline use the same `realtime_ns`.
- **`clock_getres`** reports the resolution of the arch timer for every clock that exists.
- **`clock_nanosleep`** sleeps on `REALTIME`, `MONOTONIC`, `BOOTTIME`, `TAI` and the two `ALARM` clocks (those need `CAP_WAKE_ALARM`), and relative on a process CPU-time clock (that sleep is one of real time). `CLOCK_THREAD_CPUTIME_ID`, `MONOTONIC_RAW` and the `COARSE` clocks are `EOPNOTSUPP`; an absolute sleep on a CPU-time clock is `EINVAL`.
- **TSC frequency (x86-64)** is resolved once at boot (`resolve_tsc_khz` in [arch/x86_64/src/timer.rs](../../arch/x86_64/src/timer.rs)): a frequency stated by CPUID leaves 15H/16H or the hypervisor is preferred, a PIT window confirms it or stands in for it. It is printed as `[TSC] … MHz`.

### Boot options

| Option | Default | Effect |
|---|---|---|
| `vdso=0` | on | no vDSO in the auxiliary vector |
| `vdso.tsc=0\|1` (x86-64) | by TSC quality | `0`: every vDSO call is the syscall; `1`: read the TSC in user mode even where it is not known to be coherent |
| `pvclock=0` (x86-64) | on | do not use the KVM clock records to align the TSCs |
| `timer.tscdeadline=0` (x86-64) | on | no TSC-deadline mode for the local timer in a guest |
| `timer.fixmask=<m>`, `timer.dead_delay=<cpu>` (x86-64) | 7, off | debug: parts of the dead-tick repair, and a stall that provokes it |

## How it works

### The clock state

[sched/src/clock.rs](../../sched/src/clock.rs) turns a counter reading into nanoseconds: `((counter - epoch) * mult) >> shift`, in one cache line under a sequence count. `sched::set_clock_rate(rate)` takes a new `mult` and an epoch that gives the same time at that counter value, so nothing jumps. The writer makes the count odd before it reads the counter and readers wait while it is odd, so a reading at the old rate cannot come after one at the new. An NMI or fault on the writer's CPU, and the last CPU of a panic or power-off, use the old numbers, which are kept for that. The raw clock uses the epoch and `mult` of the boot. The 100 Hz grid and the pvclock follow the counter, not the steered clock.

Host tests: `cd sched/clock-tests && cargo test --target x86_64-unknown-linux-gnu`.

### Steering the clock

`adjtimex` and `clock_adjtime` (wall clock only; another clock is `EOPNOTSUPP`) take Linux's modes: frequency (±500 ppm), tick length (9000 to 11000 µs), an offset worked off by the PLL or FLL, `adjtime`'s single adjustment at 500 µs a second, `ADJ_SETOFFSET`, TAI, status, errors and leap seconds. Reading needs no right, the rest `CAP_SYS_TIME` in the initial user namespace. There is no PPS. The rules are in [sched/src/ntp.rs](../../sched/src/ntp.rs) (no clock of its own, so host tests run days of it); the calls, the lock and the timer are in [kernel/src/timex.rs](../../kernel/src/timex.rs).

As on Linux, frequency and slewing change `CLOCK_MONOTONIC` too. An offset is handed out second by second by one kernel timer that runs only until the offset is gone. A leap second steps the wall clock at midnight UTC. `clock_settime`, `settimeofday` and `ADJ_SETOFFSET` drop what was still to be worked off and mark the clock as not synchronised.

Differences from Linux: the seconds of slewing start with the call, not with the wall clock's second, and the clock changes by at most 140 ms a second beyond frequency and tick.

### The tick and one-shot deadlines

The **100 Hz tick** drives scheduling, the watchdog and tick hooks. It is an absolute grid: on AArch64 deadline *k* is `EPOCH + k × interval` written to `CNTV_CVAL_EL0`; on x86-64 the LAPIC runs periodic against a TSC grid, or in TSC-deadline mode in a guest that offers it. When more than one grid point has passed, the handler skips to the next future point and credits the missed ticks to `TIMER_TICKS`, so `sched::ticks()` stays a true 10 ms count without a burst of interrupts.

**Deadlines** do not wait for the tick. Every timed park goes through `sched::register_poll_deadline`, which folds the deadline into the lock-free `NEXT_POLL_DEADLINE` and arms the one-shot timer of the current CPU (`arch_timer_arm_deadline`). The arch keeps the earliest pending instant per CPU.

- **AArch64:** `CNTV_CVAL = min(next grid point, deadline)`.
- **x86-64:** a deadline, and the realignment to the grid after it, are one-shot countdowns in a per-CPU state machine (`ST_PERIODIC`, `ST_DEADLINE`, `ST_REALIGN`), with a late bias of 1/256. A short countdown is never programmed in periodic mode, and the return to periodic writes the full count before it changes the mode: a periodic timer with a tiny count makes QEMU's main loop spin for ever.

When a one-shot fires, `sched::timer_deadline_irq()` serves the kernel's hrtimers and then `poll_deadline_service(now)` in [kernel/src/syscall.rs](../../kernel/src/syscall.rs): it wakes every parked waiter whose deadline is due or whose interest set names an expired timerfd, serves POSIX timers, and returns the next deadline to arm. It only tries `RUN_QUEUE` (50 µs) and otherwise comes back 200 µs later. The hint is computed again under the lock in the same hold; a plain reset would race with a deadline that is published at that moment. The tick of CPU 0 runs the same service as the fallback, and the tick of another CPU does when CPU 0 has not ticked for 20 ms.

### Converting user time

All timespecs are read by `read_user_timespec` (`EFAULT` for a bad pointer, `EINVAL` for a negative field or `tv_nsec ≥ 10⁹`). A relative timeout becomes `monotonic_ns().saturating_add(rel)`; `u64::MAX` means no deadline. A conversion rounds up, never down. The millisecond timeouts of `poll` and `epoll_wait` are read from the low 32 bits.

| Call | Timeout |
|---|---|
| `nanosleep`, relative `clock_nanosleep` | relative. At a signal the time left is written to `rmtp` (the request is read first, since both may be one pointer), then `EINTR` if a handler ran, else the rest of the sleep goes on |
| `clock_nanosleep(TIMER_ABSTIME)` | absolute on the named clock; a wall-clock deadline is translated again when the clock is stepped; a past deadline returns 0 |
| `FUTEX_WAIT` / `FUTEX_WAIT_BITSET` | relative / absolute ([threads-and-futex.md](threads-and-futex.md#timeouts)) |
| `poll`, `ppoll`, `select`, `pselect6` | ms, timespec, timeval, timespec; all but `poll` write the time left back; `poll(NULL, 0, ms)` is a sleep |
| `epoll_wait`, `epoll_pwait`, `epoll_pwait2` | ms, ms, timespec |
| `rt_sigtimedwait` | relative timespec |

### POSIX timers and itimers

`timer_create`, `timer_settime`, `timer_gettime`, `timer_delete`, `timer_getoverrun`, `setitimer`, `getitimer` and `alarm` use a timer table per process in [servers/tty/src/lib.rs](../../servers/tty/src/lib.rs) (`TIMER_TABLES`, `MAX_TIMERS` = 8 per process).

- **Handles** are `slot + 1`, because musl refuses a `timer_t` of 0.
- **Values** are nanoseconds against `monotonic_ns()`, so a 5 ms timer is 5 ms.
- **Overruns.** A timer that missed periods catches up in one step and counts them for `timer_getoverrun()`. An expiry whose signal is still pending counts as an overrun too.
- **`alarm()` and `setitimer(ITIMER_REAL)`** share one reserved slot; `ITIMER_VIRTUAL` and `ITIMER_PROF` have one each.
- **CPU-time clocks.** A timer can measure the caller's process or thread, another thread or another process. It is looked at when a thread of the measured group returns to user space, at most once per millisecond. When the measured task has ended, the timer never expires and `timer_settime` is `ESRCH`, also after another task got its pid.
- **`sigevent`.** `SIGEV_SIGNAL` (to the process, with `si_value`, `si_timerid`, `si_overrun`, code `SI_TIMER`), `SIGEV_THREAD_ID`, `SIGEV_NONE`. `SIGEV_THREAD` is accepted and never signals (the libc builds it on `SIGEV_THREAD_ID`). `NULL` means `SIGALRM`; a bad signal number is `EINVAL`.
- **Delivery** is from the one-shot interrupt (`service_timers_irq`, tries locks only), so a process in `pause()` or `sigsuspend()` gets its signal. The check at every syscall return (`check_timers`) remains as a fallback.

### timerfd

`timerfd_create`, `timerfd_settime` and `timerfd_gettime` are in the VFS ([servers/vfs/src/lib.rs](../../servers/vfs/src/lib.rs)), in a pool that grows up to 65536. Clocks: `CLOCK_REALTIME`, `CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, and the two `ALARM` clocks, which need `CAP_WAKE_ALARM` for creation and every `settime` and do not wake the machine. `TFD_TIMER_ABSTIME` is honoured on every clock; `gettime` reports the time left. Arming publishes the deadline, and the deadline service wakes exactly the pollers whose interest mask has that timerfd. Missed periods are added to `expirations` in one step, the same for `read`, `FIONREAD` and `poll`. `TFD_NONBLOCK` and `TFD_CLOEXEC` are recorded at creation.

An absolute `CLOCK_REALTIME` timerfd keeps its wall instant: a step of the clock moves its deadline (`vfs::timerfd_clock_was_set`), and one armed with `TFD_TIMER_CANCEL_ON_SET` is cancelled: it polls readable and `read` answers `ECANCELED` until the next `timerfd_settime`.

### Sleep of the machine

`CLOCK_BOOTTIME`, `/proc/uptime`, `sysinfo` and process start times count the time asleep; `CLOCK_MONOTONIC` does not. On resume from S3 ([kernel/src/pm_s3.rs](../../kernel/src/pm_s3.rs)) `sched::clock_slept(ns)` moves `CLOCK_BOOTTIME` and `CLOCK_REALTIME` on by the same amount, so `btime` in `/proc/stat` stays. Before any other task runs, `clock_slept_waiters` brings every deadline on these two clocks nearer: timerfds, POSIX timers, `clock_nanosleep` and `FUTEX_CLOCK_REALTIME` waits. S3 needs a single CPU (`nosmp`). Test: `suspendtest --clocks`.

### Kernel high-resolution timers

[sched/src/hrtimer.rs](../../sched/src/hrtimer.rs) gives kernel code one-shot and periodic timers, driven by the same one-shot interrupt. A callback runs in hard-IRQ context (`TimerMode::Irq`: short, no sleep) or on the system work queue (`TimerMode::Worker`). A periodic timer skips missed periods, and a callback that still runs at its next period skips that one. At most 128 timers (`MAX_ACTIVE`) are armed at a time.

<a id="a-stalled-one-shot-to-periodic-flip-must-not-kill-the-tick-x86-64"></a>
### The dead-tick repair (x86-64)

On a KVM guest whose vCPU the host stops between the two writes that switch the LAPIC from one-shot to periodic, the tick of that CPU could stop for good. Three independent repairs, the bits of `timer.fixmask` (default 7):

1. a third write of the initial count after the mode change, which starts the countdown in whatever mode is current;
2. `check_alive`, called from the idle and interrupt-window paths: a CPU without a timer interrupt for 4 ticks restores periodic mode. It logs nothing; the counts are in `/proc/leandros_timer` (`dead_recovered`);
3. a one-shot deadline more than 4 ticks in the past is ignored (`stale_ignored`).

`timer.dead_delay=<cpu>` (also through `/proc/leandros_timer`, root only) stalls 15 ms once between the two writes. Tests: `deadtimertest.py` and `timertest deadtick`; with `timer.fixmask=0` the stall kills the tick, which is the failing case the test expects.

## vDSO fast path

Every executed program gets a vDSO (`AT_SYSINFO_EHDR`, [kernel/src/vdso.rs](../../kernel/src/vdso.rs)) at `0x7fff_fe00_1000` with a read-only data page one page below. It exports `__vdso_clock_gettime`, `__vdso_gettimeofday`, `__vdso_time`, `__vdso_clock_getres`, `__vdso_getcpu` and their unprefixed aliases on x86-64 (`rustix` panics on a vDSO without `getcpu`, which is always the syscall), and `__kernel_clock_gettime`, `__kernel_gettimeofday`, `__kernel_clock_getres` on AArch64. The image is made at boot, without a build step.

The data page holds a seqlock, the `(epoch, mult, shift)` of the monotonic clock, the epoch and `mult` of the raw clock, and the wall-clock offset. The kernel computes with the same numbers, so a vDSO reading and a syscall reading of one counter value are equal. `MONOTONIC`, `MONOTONIC_COARSE`, `BOOTTIME`, `REALTIME` and `MONOTONIC_RAW` are answered in user mode; CPU-time clocks and unknown ids go to the syscall. The counter is read with `lfence; rdtsc` or `isb; mrs cntvct_el0`. On a KVM x86-64 guest a `clock_gettime(MONOTONIC)` costs 17 ns through the vDSO and 150 ns as a syscall.

**One timeline across CPUs (x86-64).** The clock is the TSC, so the TSCs of all CPUs must agree. `timer::tsc_coherent()` says whether they do:

| Case | What happens |
|---|---|
| KVM with a stable pvclock (CPUID `0x40000001` EAX bits 3 and 24) | [arch/x86_64/src/pvclock.rs](../../arch/x86_64/src/pvclock.rs) registers a time record per vCPU; each CPU computes its TSC's distance from the boot CPU's and removes it through `IA32_TSC_ADJUST` (`[TSCSYNC] cpu N pvclock-aligned, residual X ns`). The vDSO then reads the TSC directly |
| invariant TSC (CPUID `80000007H` EDX[8]), no pvclock | the ping-pong sync of `smp.rs`, good to about 100 ns on real hardware |
| neither | `monotonic_ns` clamps to the last value given (`MONO_LAST`), so the syscall never goes back across CPUs, and the vDSO calls the syscall unless `vdso.tsc=1` |

The boot CPU compares all pvclock records once a second (`pvclock::watch`). When the host drops the stable flag, or the TSCs are more than 10 µs apart in three checks in a row, the clock falls back to the clamp and the vDSO to the syscall; 30 good checks undo that. The TSCs are not aligned again, and a changed TSC rate (live migration) is only logged.

Measured on EC2 (25 December 2026, ns per `clock_gettime(CLOCK_MONOTONIC)`, vDSO against syscall): t3a.micro 40 and 288, c6id.large 23 and 145, t4g.micro 33 and 285, c7gd.large 25 and 239.

## Design decisions

- **A tick counter is not a clock.** `monotonic_ns()` reads the counter; the tick stays on an absolute grid. A clock that counted ticks, with a tick reloaded from "now", ran 5 to 36 % slow under emulation.
- **Deadlines are absolute nanoseconds.** Deadlines in ticks made every wait under 10 ms return at once and released others up to a tick early.
- **A one-shot per deadline, not a finer tick.** A finer tick costs every CPU interrupts all the time; a one-shot costs one interrupt per pending deadline.
- **Round up.** A sleep that truncates passes every correctness test and breaks programs that depend on duration (Mesa's ring back-off).
- **One wall clock.** Every reader of real time uses `monotonic + offset`, and absolute wall-clock deadlines are translated to the monotonic clock.

## Limits

- Wake latency is the one-shot's granularity plus contention on `RUN_QUEUE`: tens of microseconds on KVM, more under emulation.
- After a host changed the TSC rate of a guest the clock keeps the rate of start-up.
- The alarm clocks do not wake a sleeping machine.
- A move of a running VM between two hosts is untested. Suite `vmmove` saves the VM's state and starts it in a second QEMU on the same host while `vdsotest watch` checks that no reading goes back. QEMU can save neither virtio-sound nor the virgl display, and does not load our virtio input devices: boot with `LEANDROS_SND=hda LEANDROS_VIRGL=0 LEANDROS_USB_INPUT=1`, as the suite does.

## Code and tests

| What | Where |
|---|---|
| `monotonic_ns`, `realtime_ns`, `register_poll_deadline`, `timer_deadline_irq`, `service_poll_deadlines` | [sched/src/lib.rs](../../sched/src/lib.rs) |
| Clock state, steering rules | [sched/src/clock.rs](../../sched/src/clock.rs), [sched/src/ntp.rs](../../sched/src/ntp.rs), host tests in `sched/clock-tests` |
| `adjtimex` calls | [kernel/src/timex.rs](../../kernel/src/timex.rs) |
| Arch timers | [arch/aarch64/src/timer.rs](../../arch/aarch64/src/timer.rs), [arch/x86_64/src/timer.rs](../../arch/x86_64/src/timer.rs) |
| Clock and sleep syscalls, timerfd syscalls, `timer_create` | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| POSIX timer table, timerfd pool | [servers/tty/src/lib.rs](../../servers/tty/src/lib.rs), [servers/vfs/src/lib.rs](../../servers/vfs/src/lib.rs) |

| Test | Checks |
|---|---|
| `timertest` | POSIX timers, `alarm`, `setitimer`, `SIGALRM` delivery, timerfd on every clock, `timerfd_cancel_on_set`, overruns, and the never-early cases (`nanosleep_500us_never_early`, `poll_1ms_never_early`, `epoll_wait_1ms_never_early`, `select_1ms_never_early`, `futex_wait_relative_3ms`, `itimer_subtick_arms_never_early`) |
| `timertest adjtimex` | rights, rates against the raw clock, no clock goes back while the rate changes, `adjtime`, steps, TAI |
| `vdsotest` | symbols, vDSO against syscall for every clock, monotonic on one CPU and across CPUs, wall clock after a step, fork and exec; run it with `vdso.tsc=0` too |
| `polltest poll_timeout_wake_latency`, `wakepolltest`, `idletest` | lateness of timed waits; an idle system idles |
| `ktest=sleepstress` | sleeps go on while CPU 0 has interrupts masked |
| `clockdrift.py` | drift of the guest clock against the host |

## See also

- [event-loop.md](event-loop.md): the poll wait channel of every timed park
- [signals.md](signals.md#syscall-restart): how interrupted sleeps restart
- [scheduler.md](scheduler.md): tick, watchdog, idle
