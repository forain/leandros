# Methodology

How claims about LeandrOS are established. The rules below come from causes that were recorded wrongly at first; what separated the recorded cause from the truth was never more reasoning. It was an instrument at the destination, a control that varied exactly one thing, and a test shown to fail before it was trusted.

## Prove the instrument first

Before trusting a number, ask what the instrument does to the system and what it cannot see. Before trusting a test, watch it fail. Cases where the instrument or the harness was the defect:

| Recorded premise | What it was |
|---|---|
| "The audio validation wedges the whole guest" | The HMP monitor probe hanging QEMU's main loop under HVF, about once in 300 calls ([debugging](debugging.md#never-poll-the-hmp-monitor-under-hvf)) |
| "Root serial login loses input one boot in ten" | Kernel log lines spliced character by character into `Password:`; no byte was lost |
| "The compositor never polls its input" | The driver records serial only while a reader is attached; the compositor registered its input queues 2 to 3 s after boot, unseen |
| "Coreutils: 51 pass, 54 fail" | The harness returned before the command ran and deleted the output line glued to a bracketed-paste escape; the true score was 104 of 105 |
| "Pointer injection reaches no client" | HMP `mouse_move` is relative and the tablet is absolute; QEMU dropped all events silently |
| "`drmsmoke` framebuffer sweep is racy" | The test compared a device-wide count that the greeter's compositor also changes |
| "A 1 s dialog takes 11 s to open" | A prompt regex anchored at the end of the buffer, defeated by kernel lines printed after the prompt |
| "Every later row times out" | A completion marker matched from the tty's own echo of the command |
| "No matches" | A probe built on `grep` in a guest that had none |

## Measure at the destination

Instrument where the effect is supposed to land, not where its cause is assumed to be:

- **"Keybindings never fire" was not input loss.** Input, XKB and configuration were fine; the bound action forked, and the fork deadlocked the compositor because the kernel ignored `CLONE_PARENT_SETTID`.
- **"Zink runs at 0.65 fps" was zero frames.** There was no scanout path for host-memory buffers. An earlier "pixels proven" record had run on the broken path.
- **Acceleration can move a bottleneck instead of removing it.** With virgl, guest userspace CPU fell from 38.5 % to 3.5 %, but total busy time rose, because the cost moved into the kernel. Measure the whole system, not the component that changed.
- **"A 140 MB kernel leak per compositor death"** was mostly an orphaned greeter-login process; the real remainder was found by attributing memory per death (`scripts/greeterstorm.py`).

## Controls that vary one thing

- **An A/B must differ in one variable.** A Zink regression was attributed to image staging because the comparison spanned two kernels and a staging sync. The staging change only altered process start-up timing: the trigger, not the bug.
- **Run the baseline.** Before blaming a change for a failure, run the same test on the unmodified kernel (`fleet compare` does this). `waittest`'s "kernel flake" failed identically on untouched `main`; it was a race in the test.
- **Check what else a constant sizes.** A boot failure after `MAX_OPEN_FILES` went from 32 to 256 was bisected correctly to the wrong quantity: the change moved `.data` by 386 KB and grew a structure built on the stack from 24 KB to 72 KB. Only the second mattered (a kernel stack overflow).
- **Check the "unaffected" machine's log.** The host that "worked" printed the same page-fault line the whole time and reached a login prompt anyway.
- **Code that moved is not code that got slower.** A change moves every function behind it; `scripts/speed-control.py` builds the control ([profiling](profiling.md#slower-code-or-only-code-that-lies-elsewhere)).

## The accelerator is not the architecture

A Mac runs AArch64 under HVF (fast) and x86-64 under TCG (slow); a Linux PC is the mirror image. Symptoms measured as "AArch64-only" on the Linux machine were slow-target-only and reproduced on x86-64 on the Mac: a terminal cursor-position-report desync, a DRM in-flight-present race, and COSMIC's bring-up latency.

The converse holds too. An interrupt-context self-deadlock in the virtio-keyboard probe always existed; under HVF the probe fits between ticks, under cross-architecture TCG it spans many. The fast host was lucky, not correct. **Always name the accelerator, and treat a slow accelerator as a race amplifier worth running on purpose.**

A loaded host is a third variable: it stops a vCPU for seconds, and a test with a wall-time limit then fails without a fault ([testing](testing.md#a-pause-of-the-host-is-not-a-fault-of-the-kernel)). A timing run on a busy host is not a measurement ([perfab](perfab.md#quiet-host)).

## QEMU cannot catch ARM hardware bugs

"Test both architectures in QEMU" is necessary and not sufficient. The Raspberry Pi 5 bring-up hit six bugs that emulation cannot show:

- **TCG implements `LDXR`/`STXR` regardless of cacheability.** With the data cache off, every spinlock works in QEMU and deadlocks on silicon.
- **TCG has no caches.** A page-table walker declared non-cacheable works in QEMU and reads stale entries on silicon once the caches are on.
- **`-kernel` loads an ELF and honours `e_entry`.** Real firmware loads a flat binary and branches to byte 0, so section order inside `.text` matters.
- **QEMU's memory map is the model's, not the board's.** Addresses inherited from `virt` are wrong on a Pi, and the firmware silently refuses to load a kernel linked there.
- **Peripheral clocks are whatever the model says.** A UART divisor right in QEMU was five times off on hardware.
- **Memory size.** Early page tables covering 4 GiB were enough for QEMU and not for a 16 GiB board.

When touching early boot, MMU or cache setup, linker scripts, load addresses or any lock reachable before userspace, ask what QEMU emulates away, and get serial output from real silicon before believing a bring-up path works. When a board is silent, try a known-good vendor kernel early: it validates the cable, connector, baud rate, card and firmware in one boot. See [Raspberry Pi 5](../hardware/raspberry-pi-5.md).

## Measure before building

Plans are hypotheses. Several were refuted by measurement before the work was done:

- **Per-epoll-instance wait channels** were planned against a thundering herd. After the rescans were bounded, the wake path measured 0.7 %; the refactor was not built ([event loop](../kernel/event-loop.md)).
- **"`RUN_QUEUE` is held more than half the time"** measured 8.2 %, with holds below a microsecond.
- **COSMIC's sluggishness was the kernel, not the software renderer**: an uncached LAPIC read on every `current_pid()`, a 512-slot epoll walk, a 256-slot scan under the scheduler lock.

Write the prediction down before running the experiment, and state a refuted premise plainly, with the numbers: refuted is a valid outcome of a piece of work.

## Absolute versus relative

A recurring class of bug is a value that is absolute read as relative, or the reverse: `FUTEX_WAIT_BITSET`'s timespec is an absolute deadline (read as an interval, every timed wait lasted uptime plus timeout); `timerfd_settime` ignored `TFD_TIMER_ABSTIME`; a tick handler that reloads the timer from "now" stretches every period. When a timing symptom grows with uptime, check this class first.

## Stale baselines

A fix to a measurement substrate invalidates every number taken on it. Quote a number with its commit, architecture, accelerator and date, and measure again before quoting an old one: the guest clock ran 5 to 36 % slow until September 2026, and every wall-time figure from before is void.

## See also

- [Debugging](debugging.md): the instruments themselves.
- [Testing](testing.md): showing a guard failing first.
- [Design principles](../overview/design-principles.md): the rules these lessons produced.
- [History](../overview/history.md)
