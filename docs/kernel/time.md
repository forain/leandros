# Time

The kernel has one monotonic clock — the architecture's free-running counter (CNTVCT on AArch64, the TSC on x86-64) at the rate `adjtimex` gave it — and one wall clock defined as the monotonic one plus an offset. Every timed wait (`nanosleep`, `poll`/`select`/`epoll_wait`, futex timeouts, timerfds, POSIX timers) is an absolute nanosecond deadline on the monotonic clock, released by a per-CPU one-shot timer with the 100 Hz tick as a fallback, so a wait is never early and is late by microseconds rather than up to a tick.

## Overview

| Clock id | Source |
|---|---|
| `CLOCK_BOOTTIME`, `CLOCK_BOOTTIME_ALARM` | `sched::boottime_ns()` = `monotonic_ns()` plus the time the machine was asleep (S3), taken from the battery clock on resume in whole seconds |
| `CLOCK_MONOTONIC`, `CLOCK_MONOTONIC_COARSE` | `sched::monotonic_ns()` = `arch_monotonic_ns()`: the counter against the epoch at the rate of the clock, sub-tick, never decreasing. It stands still while the machine sleeps. |
| `CLOCK_MONOTONIC_RAW` | `sched::monotonic_raw_ns()`: the counter at its own rate, whatever the other clocks are steered to |
| `CLOCK_REALTIME`, `CLOCK_REALTIME_COARSE`, `CLOCK_REALTIME_ALARM` | `sched::realtime_ns()` = `monotonic_ns() + REALTIME_OFFSET_NS` |
| `CLOCK_TAI` | `CLOCK_REALTIME` plus the seconds set with `ADJ_TAI` (0 at boot); absolute sleeps and timers on it follow both |
| `CLOCK_PROCESS_CPUTIME_ID`, `CLOCK_THREAD_CPUTIME_ID` | per-task `cpu_ns` accounting; the process clock sums the group's threads, those that have exited included |
| negative ids, from `pthread_getcpuclockid` and `clock_getcpuclockid` | `cpu_clock()` in [kernel/src/syscall.rs](../../kernel/src/syscall.rs): the CPU time of a thread of the caller's own process, or of any process the caller can see (its pid namespace), a zombie included. Like Linux there is no further permission check; a thread of another process and a pid without a process are `EINVAL`, which the libc turns into `ESRCH`. |
| anything else | `EINVAL`, as Linux |

- **The wall clock** is seeded at boot by `time_init()` in [kernel/src/main.rs](../../kernel/src/main.rs) from the board's battery clock: the PL031 RTC on the AArch64 `virt` machine ([arch/aarch64/src/rtc.rs](../../arch/aarch64/src/rtc.rs), mapped next to the GICv3 frames) and the CMOS RTC on x86-64 ([arch/x86_64/src/rtc.rs](../../arch/x86_64/src/rtc.rs): BCD and 12-hour aware, waits out update-in-progress, double-reads). It prints `[RTC] epoch seconds: …`. Boards without an RTC (Raspberry Pi builds) start the wall clock at the boot instant.
- `clock_settime(CLOCK_REALTIME)` and `settimeofday` step it (needs `CAP_SYS_TIME` in the initial user namespace, not merely euid 0; the other clocks are `EINVAL`, a CPU-time clock named by pid `EPERM`). `gettimeofday`, `time` and every `CLOCK_REALTIME` deadline derive from the same `realtime_ns`, so they cannot disagree. Filesystem timestamps (`UTIME_NOW`, `stat`) use it too, through `sched::register_clock_ns`, so `stat` agrees with `clock_gettime(CLOCK_REALTIME)`.
- `clock_getres` reports the arch timer's resolution for every clock that exists (Linux: its tick for the `COARSE` clocks), `EINVAL` for the rest.
- `clock_nanosleep` does not sleep on CPU time: a relative sleep on such a clock is one of real time, an absolute one on ids 2 and 3 is `EINVAL`.
- **x86-64 TSC frequency** is resolved once at boot (`resolve_tsc_khz` in [arch/x86_64/src/timer.rs](../../arch/x86_64/src/timer.rs)): a frequency stated by CPUID leaves 15H/16H or the hypervisor is preferred, and a PIT channel-2 window confirms it or stands in for it; the result is printed as `[TSC] … MHz`. Every kernel clock on x86-64 derives from it, including the audio driver's microsecond clock (`ff3dd7e`).

## How it works

### The clock state

[sched/src/clock.rs](../../sched/src/clock.rs) holds how a counter reading becomes nanoseconds: `((counter - epoch) * mult) >> shift`, in one cache line under a sequence count. `sched::set_clock_rate(rate)` makes the clocks gain or lose against the counter: it takes a new `mult` and an epoch that gives the same time at that counter value, so nothing jumps. Deadlines are kept in monotonic nanoseconds and stay right; a CPU's one-shot armed for the old rate is armed again if it fires early, and the tick bounds how late it can be. The writer makes the count odd before it reads the counter, and readers wait while it is odd: a reading of the old rate can therefore not come after one of the new, even if a host stops the writer's vCPU in between, for then the readers wait. The writer has interrupts masked; an NMI or a fault on its CPU, which cannot wait for it, uses the old numbers, kept for that, and so does the last CPU of a panic or a power-off, since the others may have been stopped inside the writer. `sched::monotonic_raw_ns()` is the same counter with the epoch and `mult` of the boot. The 100 Hz grid, the calibration of a KVM guest's TSC and the pvclock have the rate of the counter, not of the clock.

`sched/clock-tests` runs the file on the host: `cd sched/clock-tests && cargo test --target x86_64-unknown-linux-gnu`.

### Steering the clock

`adjtimex` and `clock_adjtime` (the wall clock only; another clock is `EOPNOTSUPP`) take the modes of Linux: frequency (±500 ppm), tick length (9000 to 11000 us), an offset the PLL or FLL works off, `adjtime`'s single adjustment at 500 us a second, `ADJ_SETOFFSET`, TAI, status, errors, and leap seconds. Reading needs no right; the rest needs `CAP_SYS_TIME` in the initial user namespace. There is no PPS. The state is [sched/src/ntp.rs](../../sched/src/ntp.rs), without a clock of its own, so that the host tests can run days of it; [kernel/src/timex.rs](../../kernel/src/timex.rs) has the lock, the calls and the timer.

As on Linux, the frequency and the slewing change `CLOCK_MONOTONIC` too, and sleeps with it. A frequency or a tick costs nothing afterwards. An offset is handed out second by second by one kernel timer, which runs only until the offset is gone; if it comes late, the next second takes back what was too much. A leap second is due at midnight UTC and steps the wall clock by one second with everything that waits for it. `clock_settime`, `settimeofday` and `ADJ_SETOFFSET` drop what was to be worked off and mark the clock as not synchronised.

Differences from Linux: the seconds of slewing start with the call and not with the wall clock's second, and the clock slows down or speeds up by at most 140 ms a second beyond frequency and tick.

### The tick and one-shot deadlines

**The 100 Hz tick** drives scheduling, the per-CPU watchdog and tick hooks. It is programmed as an **absolute grid**: on AArch64 deadline *k* is `EPOCH + k × interval` in CNTVCT units written to `CNTV_CVAL_EL0`; on x86-64 the LAPIC runs periodic against a TSC grid. When the handler finds more than one grid point has passed (a long IRQ-masked section, a stalled vCPU, a lost timer edge later repaired by the alive check) it does *not* fire the missed ticks back to back: it skips to the next future grid point and credits the elapsed count to `TIMER_TICKS`, so `sched::ticks()` stays a faithful 10 ms count without an interrupt storm. See [arch-aarch64.md](arch-aarch64.md) and [arch-x86_64.md](arch-x86_64.md) for the per-arch timer hardware.

**Deadlines** do not wait for the tick. Every timed park funnels through `sched::register_poll_deadline` (or `block_on_poll_prepare_*`, which records the deadline in `Task::poll_deadline` and calls it), which folds the deadline into the lock-free `NEXT_POLL_DEADLINE` hint and arms the **current CPU's one-shot timer** (`arch_timer_arm_deadline`). The arch keeps each CPU's earliest pending instant and only reprograms when the new one is sooner.

- **AArch64**: `CNTV_CVAL = min(next grid point, deadline)`. A pure deadline interrupt (no grid point passed) returns before the BSP's polling, tick hooks and `timer_tick_irq`.
- **x86-64**: the tick stays LAPIC-periodic; a deadline, and the "realign to the next tick" that follows it, are **one-shot** countdowns, in a per-CPU `ST_PERIODIC` / `ST_DEADLINE` / `ST_REALIGN` state machine. The count is the TSC delta scaled to APIC ticks, with a +1/256 late bias. `arch_timer_check_alive` (once a no-op on x86) restores periodic mode if a one-shot interrupt is lost for 4 ticks.

When a CPU's one-shot fires, `sched::timer_deadline_irq()` services the kernel's high-resolution timers (`sched::hrtimer`) and then the registered deadline hook, `poll_deadline_service(now)` in [kernel/src/syscall.rs](../../kernel/src/syscall.rs): it wakes every parked waiter whose deadline is due or whose interest set names an expired timerfd (`service_poll_deadlines`, under one `RUN_QUEUE` try-lock hold that also recomputes `NEXT_POLL_DEADLINE` exactly), services POSIX timer expiry (`tty_server::service_timers_irq`), and returns the next pending deadline for the arch to re-arm. Everything in IRQ context is try-lock only: if `RUN_QUEUE` cannot be taken within a bounded 50 µs spin, the service retries 200 µs later. The BSP's 100 Hz tick still runs the same service as the fallback, so a lost one-shot costs at most one tick of lateness.

The recompute-under-the-lock is load-bearing. The old service woke due waiters and then stored `u64::MAX` into the hint; that store raced `register_poll_deadline`'s lock-free `fetch_min`, and a deadline published in the window was wiped, stranding a `nanosleep` or finite `epoll_wait` (which have no edge source) until an unrelated deadline happened to fire — seconds late, or never.

### Converting user time

All timespec parsing goes through `read_user_timespec` (`EFAULT` for a bad pointer, `EINVAL` for a negative field or `tv_nsec ≥ 10⁹`, the checks POSIX requires of every consumer), and relative timeouts become absolute deadlines with `deadline_after_ns(rel)` = `monotonic_ns().saturating_add(rel)`; a saturated `u64::MAX` deadline means "no deadline" (a 584-year timeout is one). `poll`'s and `epoll_wait`'s millisecond `int` timeouts are read from the low 32 bits, so a `-1` that arrives zero-extended still means "forever".

| Call | Timeout semantics |
|---|---|
| `nanosleep`, relative `clock_nanosleep` | Relative ns. On interruption: writes the remaining time to `rmtp`, then `EINTR` if a handler ran, else resumes the *remainder* through the restart block |
| `clock_nanosleep(TIMER_ABSTIME)` | Absolute on the named clock; `CLOCK_REALTIME` is translated through the wall-clock offset; CPU-time clocks are `EINVAL`; a past deadline returns 0 at once; restarts with the same absolute time |
| `FUTEX_WAIT` / `FUTEX_WAIT_BITSET` | Relative / absolute (monotonic or `FUTEX_CLOCK_REALTIME`); see [threads-and-futex.md](threads-and-futex.md#timeouts) |
| `poll`, `ppoll`, `select`, `pselect6` | ms / timespec / timeval / timespec; ppoll, pselect6 and select write the time left back, poll does not; `poll(NULL, 0, ms)` is a real sleep |
| `epoll_wait`, `epoll_pwait`, `epoll_pwait2` | ms, ms, timespec |
| `rt_sigtimedwait` | Relative timespec |

Writing `rmtp` is not a nicety: `std::thread::sleep` passes the *same* timespec as both arguments and re-sleeps whatever it finds there, so an unwritten `rmtp` made every `EINTR` restart the full duration from scratch. The request is read out before anything is written back, since callers may pass `rqtp == rmtp`.

### POSIX timers and itimers

`timer_create`/`timer_settime`/`timer_gettime`/`timer_delete`/`timer_getoverrun`, `setitimer`/`getitimer` and `alarm` are backed by a per-process timer table in [servers/tty/src/lib.rs](../../servers/tty/src/lib.rs) (`TIMER_TABLES`, keyed by TGID, `MAX_TIMERS` = 8 per process, one table per process up to `MAX_PROCESSES`).

- **Handle encoding** — `timer_t` values are handed out as `slot + 1`, never the bare index, since a raw `0` cast to a pointer is indistinguishable from `NULL` and musl rejects a `NULL` `timer_t` with `EFAULT`.
- **Nanoseconds, never ticks** — `it_value`/`it_interval` are kept in ns against `monotonic_ns()`. With 100 Hz ticks a 5 ms `it_value` floored to 0 ticks and silently *disarmed* the timer, and sub-tick remainders fired early. Invalid fields are `EINVAL`.
- **Overrun accounting** — a timer descheduled across more than one period has its deadline caught up in a single step; the skipped periods accumulate in a per-timer counter read (and reset) by `timer_getoverrun()`. An expiry that coalesces into an instance of the signal still pending in the group also counts as an overrun.
- **`alarm()`/`setitimer(ITIMER_REAL)`** share one reserved, idempotently re-armed slot (slot 0) rather than allocating a fresh one per call, so repeated use cannot exhaust the table. `ITIMER_VIRTUAL` and `ITIMER_PROF` have one each.
- **CPU-time clocks** — a timer can measure the caller's process or thread, another thread, or another process (the negative ids above). Such a clock advances only while its thread group runs, so `service_cpu_timers` looks at it when one of the group's threads returns to user space, at most once per millisecond, and only for groups that a timer waits for (counted per group, whatever their number); the signal goes to the timer's owner. When the thread or process has ended the timer never expires and `timer_settime` is `ESRCH`, also after another got its pid: the timer knows when the one it measures started.
- **`sigevent`** — `SIGEV_SIGNAL` (process-directed, carrying `sigev_value` into `si_value` with `SI_TIMER`, `si_timerid` and `si_overrun`), `SIGEV_THREAD_ID` (delivered to the named thread), `SIGEV_NONE` (armed and readable via `timer_gettime`, never signals). `SIGEV_THREAD` has no kernel meaning and is accepted silently. A bad signal number is `EINVAL`; a `NULL` sigevent means `SIGALRM`.
- **Delivery** — expiry is serviced from the one-shot deadline interrupt (`service_timers_irq`, try-lock only, keeping an exact `NEXT_TIMER_DEADLINE` hint) and delivered with `sched::try_deliver_signal_process`, which also broadcasts the poll channel under the same `RUN_QUEUE` hold. The original mechanism, a check on every syscall return (`check_timers`), remains as a fallback. Before the IRQ path, a process parked in `pause()`/`sigsuspend()` with no other wake never saw its `SIGALRM`.
- **User memory** — the in-kernel tty server touches user pointers only through `AddressSpace::read_user_buf`/`write_user_buf`, for the same reason `wait`/`waitid`/`flock` do: a supervisor-mode fault on a not-yet-faulted CoW page has no recovery path.

Measured after the IRQ-context delivery landed (`bac8719`; aarch64/HVF, x86_64/TCG): `alarm(1)` + `pause` 1003.4 / 1000.8 ms; `setitimer` 20 ms + `sigsuspend` 20.3 / 20.9 ms; `timer_create` 15 ms + `sigwaitinfo` 15.06 / 16.4 ms; a 5 ms periodic timer ×10 via `sigsuspend` 55.4 / 50.7 ms with zero early expiries.

### timerfd

`timerfd_create`/`settime`/`gettime` live in the VFS ([servers/vfs/src/lib.rs](../../servers/vfs/src/lib.rs), a global pool of refcounted slots that grows on demand, up to 65536): each entry holds `deadline_ns`, `interval_ns`, accumulated `expirations` and `clockid`. `timerfd_create` accepts `CLOCK_REALTIME`, `CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME_ALARM` and `CLOCK_BOOTTIME_ALARM` (the last two need `CAP_WAKE_ALARM`, to create the timer and again for every `settime`, and do not wake the machine), `EINVAL` otherwise. `settime` resolves a relative value to `monotonic + value`, an absolute `CLOCK_MONOTONIC` value as is, and an absolute `CLOCK_REALTIME` value through the wall-clock offset; `gettime` reports the relative remainder in every case. Arming publishes the deadline (`register_poll_deadline`), and the deadline service wakes exactly the pollers whose interest mask carries that timerfd's tag. Missed periods are folded into `expirations` in one step (`timerfd_poll_expirations`), shared by `read`, `FIONREAD` and `poll` so none of them can under-report.

Three bugs shaped it: `TFD_TIMER_ABSTIME` was ignored and relative timerfds could fire early (`9848025`); a periodic interval under 10 ms truncated to 0 and turned the timer into a one-shot (`b7cf240`); and a tick whose `RUN_QUEUE.try_lock()` failed — which it did on more than half of ticks with a desktop compositor up — could drop the poll edge entirely. `TFD_NONBLOCK`/`TFD_CLOEXEC` must be recorded at creation: the `polling` crate (calloop's poller) reads its timeout timerfd expecting `EAGAIN`, and with the flag dropped the kernel's read path yield-spun on it, pinning a single-threaded compositor in one read so it stopped accepting Wayland clients.

### Sleep of the machine

`CLOCK_BOOTTIME`, `/proc/uptime`, `sysinfo` and process start times count the time asleep, `CLOCK_MONOTONIC` does not. On resume from S3 (`kernel/src/pm_s3.rs`) `sched::clock_slept(ns)` moves `CLOCK_BOOTTIME` and `CLOCK_REALTIME` on by the same amount, so `btime` in `/proc/stat` stays the same. Before any other task runs `clock_slept_waiters` brings every deadline on these two clocks nearer: timerfds, POSIX timers, `clock_nanosleep` and `FUTEX_CLOCK_REALTIME` waits. What became due expires then. The Raspberry Pi has no sleep state here; the same two calls serve it when it gets one. `suspendtest --clocks` checks it with a freeze-only cycle whose hold time counts as sleep.

### Kernel high-resolution timers

[sched/src/hrtimer.rs](../../sched/src/hrtimer.rs) gives kernel code one-shot and periodic timers with callbacks, driven by the same per-CPU one-shot interrupt (with the tick as fallback). A callback runs either in hard-IRQ context (`TimerMode::Irq`: short, must not sleep) or on the system work queue (`TimerMode::Worker`). A periodic timer re-arms by skipping missed periods rather than bursting, and a callback still running at its next period skips that period. `MAX_ACTIVE` = 128 armed timers system-wide.

## Design decisions

### A tick counter is not a clock

**Choice.** `monotonic_ns()` reads the free-running counter directly; the tick is kept on an absolute grid with catch-up rather than reloaded from "now" (`67c9ba1`).

**Why (measured).** Until 2026-09-16, `CLOCK_MONOTONIC` was `TIMER_TICKS × 10 ms` plus a sub-tick fraction, and the AArch64 tick reloaded `CNTV_TVAL` (a countdown from *now*) in its handler, so every tick's interrupt latency was added to the period: a tick taken 4 ms late — the cost of a `wfi` wake through Hypervisor.framework — scheduled the next one 14 ms after the previous, and "100 Hz" ran at 71 Hz idle and 85 Hz under load. x86-64's LAPIC was periodic, but TCG coalesces late expiries, so one interrupt meant two periods. Drift against the host:

| Accelerator | Before | After |
|---|---|---|
| aarch64 / HVF | −5…−7% (one run −22%) | ±0.3% |
| aarch64 / TCG | −12…−17% | ±0.3% |
| x86_64 / TCG | −1…−36%, wildly variable | ±0.3% |

The defect was first described as an HVF bug; it was worse on TCG — measure on every accelerator before attributing drift to one (see [../development/methodology.md](../development/methodology.md)). Every wall-time baseline recorded before 2026-09-16 was taken on a 5–36% slow clock and is stale. The desktop panel clock now tracks the host within 1 s over 205 s. `clockdrift.py` in the QEMU driver tooling measures it ([../development/testing.md](../development/testing.md)).

### Deadlines are absolute nanoseconds; the tick bounds lateness, never earliness

**Choice.** One monotonic source and one realtime source for the whole timespec family (`60c2495`).

**Why.** After the counter fix, every timed *wait* still expressed its deadline in 100 Hz ticks, with two consequences measured on the baseline: a relative timeout was floored to whole ticks, so any wait under 10 ms became 0 and returned at once (`poll(…, 1 ms)` returned in 17 µs, `FUTEX_WAIT` 3 ms released on the very next tick); and a deadline of "tick *N*" was released at *N*'s edge, up to 10 ms before the interval had elapsed on the clock userspace measures with (`sleep(200 ms)` measured 196.88 ms). The wall clock was two clocks — `CLOCK_REALTIME` from the counter, `gettimeofday`/`time` from `ticks/100` — up to 10 ms apart. `epoll_pwait2` was routed to `epoll_wait` and read its `timespec *` as milliseconds (a finite timeout waited forever), and `pselect6` read its timespec as a timeval (1000× too long). All fixed together; `timertest` gained nine never-early cases.

### Arm a one-shot timer to each deadline

**Choice.** Per-CPU one-shot deadlines (`78ae75d`), instead of a finer tick.

**Why.** Never-early deadlines plus a 100 Hz release made back-to-back `poll(10 ms)` loops re-arm just past a tick edge and overshoot a whole tick every time. `polltest poll_timeout_wake_latency` (1000 × `poll(idle pipe, 10 ms)`, overshoot in µs):

| | p50 | p90 | p99 | early |
|---|---|---|---|---|
| tick-only, aarch64/HVF | 9728–9944 | 10072–10145 | ≤ 11.2 ms | 0 |
| one-shot, aarch64/HVF | 316–481 | 1339–1793 | 2684–4473 | 0 |
| one-shot, x86_64/TCG steady state | 201–250 | 258–310 | 321–879 | 0 |

Knock-on: the minimum `nanosleep(500 µs)` went from 1.12 ms to 0.53 ms, `FUTEX_WAIT` 3 ms from 6.3 to 3.2 ms, `poll` 1 ms from 4.2 to 1.26 ms. A finer periodic tick would have cost every CPU interrupts all the time; a one-shot costs one interrupt per deadline that is actually pending.

**Hazard found on the way (keep in mind for any LAPIC work).** The first x86 attempt kept the LAPIC periodic and wrote a short initial count. QEMU's `apic_timer` re-arms a periodic timer from its previous `next_time`, so a microsecond-scale period that falls behind makes QEMU's main loop spin in `timerlist_run_timers` under the big lock forever: the guest froze right after `login:` with the monitor and serial sockets refusing connections. Fix one: one-shot mode for short countdowns. Fix two: the restore to periodic must write the full initial count *before* flipping the LVT to periodic — the reverse order left a one-MMIO window of "periodic with a tiny count" and reproduced the wedge about ten minutes in.

### A stalled one-shot-to-periodic flip must not kill the tick (x86-64)

**Symptom.** On a KVM guest whose vCPU was descheduled by the host for one tick or more, a CPU's local APIC tick could stop for good.

**Cause.** `program_periodic` switches the LAPIC from one-shot to periodic with two writes. If the vCPU stalls between the first write and the flip, the one-shot has already expired and its interrupt is pending; the flip does not restart the countdown (KVM keeps the expired timer), the pending interrupt finds `ST_PERIODIC` and programs nothing, and the tick is dead.

**Fix (lanes deadtimer, deadtimer2), three independent parts, bits of `timer.fixmask` (default 7):**

1. a third write of the initial count after the flip (the SDM: a write to the initial count restarts the countdown in whichever mode is current), so the periodic timer is live whatever happened in between;
2. `check_alive` (called from the idle-wake and IRQ-window paths; one `rdtsc` on the live path): a CPU that has taken no timer interrupt for 4 ticks restores periodic mode, with a re-check under IRQs off; it logs nothing because it runs where the console may be held, so the counts are in `/proc/leandros_timer` (`dead_recovered`, by LAPIC state);
3. a stale one-shot deadline, more than 4 ticks in the past, never fires and is ignored (`stale_ignored`) so it cannot shadow later deadlines in `arm_deadline`.

**Test.** The debug knob `timer.dead_delay=<cpu>` (re-armable through `/proc/leandros_timer`, root only) stalls 15 ms once between the two writes; `stall_consumed` must be exactly 1. `deadtimertest.py` and the strict `timertest deadtick` run in the x86_64 regress aggregate; the fix-2-only variant re-arms the stall within one boot until it really kills the tick, and reports INCONCLUSIVE when it never does. With both bit 0 and bit 1 clear (`timer.fixmask=0`) the stall kills the tick, which is the red case the test expects.

### Round up, never truncate, when converting time

**Choice.** Every relative interval becomes a deadline that is at least as far away as asked (`fb398c7`, since superseded by the nanosecond deadlines above).

**Why.** `sys_nanosleep` once computed `ticks = sec × 100 + nsec / 10_000_000` and returned at once on 0, so every sleep under 10 ms was a no-op. That passed every correctness test in the tree for months: a truncating sleep breaks nothing that checks *correctness*, only things that depend on *duration*. Mesa was the first program precise enough about its own timing to notice. Its Venus ring back-off (`vn_relax`) sleeps 160/320/640/1280 µs, all sub-tick, so all became no-ops; its 4096-iteration budget, which Mesa asserts takes 3.48 s, elapsed in 17 ms; and its ring-alive watchdog fired about 200× early and `abort()`ed. The symptom looked entirely host-side — QEMU's per-context render worker "died silently" with `proxy: failed to send message: Broken pipe` — and hours went into virglrenderer before it turned out that the worker's death was just the DRM fd closing behind a guest process that had already aborted. When a remote peer appears to die for no reason, check whether the local side quit first. `clock_nanosleep` was fixed in the same change: it dispatched straight to `nanosleep` and discarded `TIMER_ABSTIME`, turning "wait until this timestamp" into "sleep for that timestamp" — uptime-plus-seconds, or decades for a wall-clock deadline.

### Sub-tick CLOCK_MONOTONIC resolution

**Why.** A `vktest` hang under TCG was a deadlock between the guest and the host Venus ring thread: 96 bytes of a well-formed command sat unconsumed at the ring head because Mesa's notify throttle suppressed the wake-up — `clock_gettime` advanced in 10 ms steps, so the throttle never saw time pass. Giving `CLOCK_MONOTONIC` sub-tick resolution (`75b32e3`) fixed it; `vktest` now completes in 6–10 s on both TCG arches. The same reasoning moved evdev input timestamps and DRM page-flip timestamps off the 100 Hz tick (`05bb0fe`, `b8ff2f6`).

### One wall clock

**Choice.** `CLOCK_REALTIME` is `monotonic + offset`, and every realtime consumer — including absolute `CLOCK_REALTIME` deadlines, which are translated to the monotonic clock once — reads that one value. Stepping the wall clock changes only the offset; nothing that waits on the monotonic clock is disturbed. The one exception is an absolute `CLOCK_REALTIME` timerfd: like a Linux realtime hrtimer it keeps its wall instant, so `clock_settime`/`settimeofday` move its stored monotonic deadline by the step (`vfs::timerfd_clock_was_set`), and one armed with `TFD_TIMER_CANCEL_ON_SET` is cancelled: it polls readable and its next `read` answers `ECANCELED` until the next `timerfd_settime` (lane nowake, `timertest timerfd_cancel_on_set`).

## vDSO fast path

Every exec'd process gets a vDSO (`AT_SYSINFO_EHDR`, [kernel/src/vdso.rs](../../kernel/src/vdso.rs)) mapped at `0x7fff_fe00_1000` with a read-only data page ("vvar") one page below it. It exports `__vdso_clock_gettime`, `__vdso_gettimeofday`, `__vdso_time`, `__vdso_clock_getres` (x86_64; plus `clock_gettime`, `gettimeofday`, `time`, `clock_getres` aliases) and `__kernel_clock_gettime`, `__kernel_gettimeofday`, `__kernel_clock_getres` (aarch64). The image is synthesised at boot (ELF header, PT_LOAD, PT_DYNAMIC, SysV hash, dynsym, dynstr, then position-independent asm), so there is no separate build step. musl finds it through `AT_SYSINFO_EHDR` on its own.

The data page holds a seqlock, the monotonic clock's `(epoch, mult, shift)`, the epoch and `mult` of the raw clock, and the CLOCK_REALTIME offset. The kernel's own `monotonic_ns` is `((counter - epoch) * mult) >> shift` with the very same triple (`sched::clock`; `mult` is rounded up so a deadline rounded up to counter units converts back to at least that deadline), so a vDSO reading and a syscall reading of one counter value are bit-identical. MONOTONIC and MONOTONIC_COARSE are the one monotonic reading, BOOTTIME adds the time asleep, REALTIME the offset, MONOTONIC_RAW uses its own epoch and `mult`; the CPU-time clocks and unknown ids go to the real syscall. A step of the wall clock and a new rate change the page under the seqlock; a rate changes numbers only, so a steered clock costs no more to read.

The counter is read in user mode (`lfence; rdtsc` on x86_64, `isb; mrs cntvct_el0` on aarch64, where `CNTKCTL_EL1.EL0VCTEN` is already set). On x86_64 the fast path is on only for an architecturally invariant TSC (CPUID 80000007H EDX[8]) or with `vdso.tsc=1`; otherwise (and with `vdso.tsc=0`) every call is the syscall, flagged by bit 0 of the page's flags word. `vdso=0` leaves the image out of the auxiliary vector. Measured on a KVM x86_64 guest: 17 ns per `clock_gettime(MONOTONIC)` through the vDSO, against 150 ns for the syscall (the syscall dropped its 128-bit division).

**Cross-CPU coherence.** The kernel clock is the TSC, so it is one timeline across CPUs only when the TSCs agree. `timer::tsc_coherent()` says when they do:

- **KVM with a stable pvclock** (CPUID `0x40000001` EAX bit 3 `KVM_FEATURE_CLOCKSOURCE2` and bit 24 `KVM_FEATURE_CLOCKSOURCE_STABLE_BIT`, record flag `PVCLOCK_TSC_STABLE_BIT`; knob `pvclock=0` turns it off). Under QEMU's default CPU model the TSC is not advertised invariant, and a ping-pong against the BSP (the old `[TSCSYNC]` method) is only as good as the hypervisor's scheduling jitter: vCPUs came out +-1 us apart, up to ~12 us. [arch/x86_64/src/pvclock.rs](../../arch/x86_64/src/pvclock.rs) registers a per-vCPU `pvclock_vcpu_time_info` record (MSR `MSR_KVM_SYSTEM_TIME_NEW`) on every CPU and uses it as the reference: with one host-wide `system_time`, two vCPUs' TSCs differ by exactly `ts_0 - ts_i + scale^-1(st_i - st_0)`; each AP computes that from its record and the BSP's, removes it through `IA32_TSC_ADJUST`, waits for the host to rewrite its record and re-reads it to confirm (`[TSCSYNC] cpu N pvclock-aligned, residual X ns`). The residual is a few cycles. The vDSO then reads the aligned TSC directly (no per-CPU record lookup, no `rdtscp`), which is both faster than Linux's pvclock vDSO path and one timeline by construction. A CPU that cannot be aligned (unstable flag, residual above 2000 cycles) makes `tsc_coherent()` false, and so do records that disagree later on (see the limitations below).
- **An architecturally invariant TSC** (CPUID `80000007H` EDX[8]) without pvclock: the AP ping-pong sync of `smp.rs`, good to ~100 ns on bare metal.
- **Neither**: `monotonic_ns` applies a global last-value clamp (`MONO_LAST`, `fetch_max`; what Linux does for an unstable clocksource), so the syscall path never goes backwards across CPUs, and the vDSO is off (every call is the syscall) unless `vdso.tsc=1` forces user-mode TSC reads, which then carry no such guarantee.

`vdsotest` checks cross-CPU monotonicity with zero tolerance on the default path and with `vdso.tsc=0` (the clamped syscall).

**EC2.** Measured on 25 December 2026 on four instance types, five runs each, ns per `clock_gettime(CLOCK_MONOTONIC)`:

| Instance | vDSO | syscall |
|---|---|---|
| t3a.micro (x86_64) | 40.0 | 288 |
| c6id.large (x86_64) | 23.4 | 144.5 |
| t4g.micro (aarch64) | 32.7 | 285 |
| c7gd.large (aarch64) | 25.0 | 239 |

So the user-mode fast path is on for all four. Which of the first two cases above switched it on for the x86_64 types is not known: the `[TSCSYNC]` lines of those boots were not kept. A next run should keep `dmesg | grep TSCSYNC`.

## Limitations and open work

- **Live migration / host TSC rescale** of a KVM guest: the BSP's tick compares all pvclock records once a second (`pvclock::watch`). When the host drops the stable flag, or the vCPUs' TSCs are more than 10 us apart in three checks in a row, the clock falls back to the clamp and the vDSO to the syscall; 30 good checks in a row undo that, once the plain clock has passed everything the clamped one returned. The TSCs are not aligned again, and a changed TSC rate is only logged: the clock keeps the rate of start-up. S3 is refused with more than one CPU (`nosmp`), so no other CPU's record from before the sleep is compared after it.
  `vdsotest watch [seconds]` reads the clock on one CPU after the other while the VM is moved and fails if a reading is earlier than the one before it. Suite `vmmove` runs it while the state of the VM is saved and started again in a second QEMU on the same host. A move between two hosts needs two KVM machines with the same QEMU version, a `-cpu` model both support (not `host`, unless the processors are equal) and the disk images on shared storage: start the same command line on the target with `-incoming tcp:0:4444`, run `vdsotest watch 120` in the guest, then give the source `migrate tcp:<target>:4444`. QEMU can save neither virtio-sound nor the virgl display device, and does not load the state of a virtio keyboard, mouse or tablet whose driver did not accept `VIRTIO_F_VERSION_1`, which ours does not: boot with `LEANDROS_SND=hda LEANDROS_VIRGL=0 LEANDROS_USB_INPUT=1`, as the suite does. `dmesg | grep TSCSYNC` in the guest says what the kernel noticed.

- No daemon steers the clock by default: the wall clock is the RTC at boot plus the counter until a program calls `adjtimex`.
- Wake latency is bounded by one-shot timer granularity plus `RUN_QUEUE` contention: tens of microseconds on KVM, coarser under TCG; a `[WDOG]`-class IRQ-masked stall still shows up as multi-millisecond lateness.

## Code and tests

| What | Where |
|---|---|
| `monotonic_ns`, `realtime_ns`, offset, `NEXT_POLL_DEADLINE`, `register_poll_deadline`, `timer_deadline_irq`, `service_poll_deadlines` | [sched/src/lib.rs](../../sched/src/lib.rs) |
| Clock state: epoch, rate, raw clock | [sched/src/clock.rs](../../sched/src/clock.rs), host tests in `sched/clock-tests` |
| `adjtimex`: rules; calls, lock and timer | [sched/src/ntp.rs](../../sched/src/ntp.rs), host tests in `sched/clock-tests`; [kernel/src/timex.rs](../../kernel/src/timex.rs) |
| Kernel hrtimers | [sched/src/hrtimer.rs](../../sched/src/hrtimer.rs) |
| Arch timers, grid, one-shot state machines | [arch/aarch64/src/timer.rs](../../arch/aarch64/src/timer.rs), [arch/x86_64/src/timer.rs](../../arch/x86_64/src/timer.rs) |
| RTCs | [arch/aarch64/src/rtc.rs](../../arch/aarch64/src/rtc.rs), [arch/x86_64/src/rtc.rs](../../arch/x86_64/src/rtc.rs) |
| Clock and sleep syscalls, `poll_deadline_service`, timerfd syscalls, `timer_create` | [kernel/src/syscall.rs](../../kernel/src/syscall.rs) |
| POSIX timer table | [servers/tty/src/lib.rs](../../servers/tty/src/lib.rs) |
| timerfd pool | [servers/vfs/src/lib.rs](../../servers/vfs/src/lib.rs) |

Regression suites: `timertest` — POSIX timers, `alarm`/`setitimer`, real `SIGALRM` delivery, timerfd `TFD_TIMER_ABSTIME` on both clocks, sub-tick `clock_gettime` and timerfd intervals, and the never-early cases (`nanosleep_500us_never_early` across 40 tick phases, `futex_wait_relative_3ms`, `poll_1ms_never_early`, `epoll_wait_1ms_never_early` including `epoll_pwait2`, `select_1ms_never_early`, `gettimeofday_matches_realtime`, `realtime_is_not_uptime`, `timerfd_realtime_vs_monotonic`, `clock_nanosleep_realtime_abstime`, `itimer_subtick_arms_never_early`, `timer_create_sigev_value`, `timer_create_sigev_thread_id`, `timer_periodic_overrun`), and `adjtimex_*` (`timertest adjtimex` runs only these: rights and refusals, rates against the raw clock, no clock goes back while the rate changes, sleeps never short, `adjtime`, steps and TAI); `vdsotest` — the vDSO: image symbols, vDSO vs syscall for every clock, `gettimeofday`/`time`/`clock_getres`, CPU-time and bad-id fallback, same-CPU and cross-CPU monotonic stress, per-CPU clock offsets, REALTIME after `settimeofday`/`clock_settime`, fork/exec, data page read-only (run it also with `vdso.tsc=0`); `polltest poll_timeout_wake_latency`; `wakepolltest`; `idletest` (an idle system genuinely idles).

## See also

- [event-loop.md](event-loop.md) — the poll wait-channel that every timed park uses
- [threads-and-futex.md](threads-and-futex.md#futex_wait_bitset-is-an-absolute-deadline) — the futex side of "absolute read as relative"
- [signals.md](signals.md#syscall-restart) — how interrupted sleeps restart
- [scheduler.md](scheduler.md) — the tick, watchdog and idle
- [arch-aarch64.md](arch-aarch64.md), [arch-x86_64.md](arch-x86_64.md) — timer hardware
- [invariants.md](invariants.md) — round-up time conversion as a kernel rule
