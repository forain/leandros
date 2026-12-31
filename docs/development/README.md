# Development

How LeandrOS is developed, tested, measured and debugged. Start with [workflow](workflow.md) and [conventions](conventions.md); the other pages are reference for one tool or practice each.

## Pages

| Page | Content |
|---|---|
| [Workflow](workflow.md) | Machine roles, lanes and worktrees, FleetCI test runs and the merge queue, the project board, the scriptable QEMU driver, build outputs |
| [Conventions](conventions.md) | The standing rules: release builds, both architectures, Rust only, Linux semantics, commit hygiene |
| [Testing](testing.md) | `runtests.py`, which run has which suite, the KVM gate, the lock checker, failure injection, the suites by area, and the rules that keep a pass meaningful |
| [Releases](releases.md) | What the GitHub workflows check, how to cut a release, the four images, and how to verify a download |
| [Debugging](debugging.md) | Stall reports, the lock checker, storage stall lines, the Ctrl-T dump, serial and monitor hazards, input injection, the `/proc` counters |
| [Methodology](methodology.md) | How a claim is established: prove the instrument, measure at the destination, vary one thing, name the accelerator, what QEMU cannot show |
| [Remote machines and trial kernels](remote.md) | `remote.py`, trial, good and factory boot entries, the `netwatch=` watchdog, `device-update.sh`, the Raspberry Pi 5 flow, starting the desktop remotely |
| [perfab](perfab.md) | The harness that runs one benchmark in a Linux guest and a LeandrOS guest of the same shape |
| [Performance notes](perf/README.md) | How to measure, the switches for a comparison, and the latest numbers: [file systems](perf/fs-baseline.md), [fast stat and open](perf/vfast.md), [process start](perf/forkexec.md), [mapped-file faults](perf/mmapfault.md), [cross-L3 effects](perf/xl3.md) |
| [Profiling](profiling.md) | `pcsample` and `pcprof`, the canvas benchmark, and the control build that separates slower code from moved code |
| [farmvm](farmvm.md) | A large LeandrOS KVM guest with a data disk, for tests that need many CPUs and for running the test harness inside LeandrOS |
| [Self-hosting](selfhost.md) | Building the kernel inside a LeandrOS guest |
| [Known limits and decisions](known-limits.md) | What is by design, blocked upstream, out of scope or deferred, so that it is not filed as work |

## See also

- [Getting started](../getting-started/README.md): building and booting.
- [Design principles](../overview/design-principles.md)
- [Project board](https://github.com/users/forain/projects/1): open work ([statuses and severities](workflow.md#work-items-and-the-board)).
