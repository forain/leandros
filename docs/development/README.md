# Development

How LeandrOS is developed, tested and debugged: the practices, the tools, and the lessons that produced them.

## Pages

- [Workflow](workflow.md) — machine roles chosen by accelerator, lanes as sibling worktrees, tests and merges through FleetCI, the scriptable QEMU driver and its environment variables, and keeping build outputs honest.
- [Testing](testing.md) — the regression suites, how to run them, fresh images, and showing a guard failing before trusting it.
- [Remote machines and trial kernels](remote.md) — `remote.py` over SSH to the laptop and PC, trial/good/factory boot entries, the `netwatch=` watchdog, starting the desktop remotely, and measuring on the laptop.
- [perfab](perfab.md) — the local Linux-vs-LeandrOS A/B performance harness: rows, the file-system group, `drop_caches` levels, cold rows that report sectors read, guests pinned inside one L3 domain, `PERFAB_VCPUS` pinning and `STATS=1` snapshots.
- [Performance notes](perf/) — per-lane measurement records behind the December 2026 speed-ups: [fork/exec](perf/forkexec.md), [path walk and serve](perf/servepath.md), [f2fs on fscore](perf/f2fsknob.md), [file-system baseline](perf/fs-baseline-2026-12-08.md), [cross-L3 effects](perf/xl3.md), [per-CPU path frame](perf/pathframe.md), [argument copies](perf/vfsargs.md), [quick fs numbers](perf/fsquick.md), [t4mode](perf/t4mode.md), [quiet baseline](perf/fs-baseline-2026-12-10.md), [f2fs writes](perf/f2fswr.md), [mapped-file faults](perf/mmapfault.md), [stat memo](perf/vfast.md), [typed open](perf/vfastopen.md). Their numbers are records of the day they were taken, not current results.
- [farmvm](farmvm.md) — a large LeandrOS KVM guest that runs tests itself.
- [Profiling](profiling.md) — `pcsample` and `pcprof`.
- [Debugging](debugging.md) — `[WDOG]`/`[TIMER]` stall reports, the Ctrl-T task dump, the HVF monitor hazard, serial capture pitfalls, input injection over QMP, and the workflow for changing entry assembly.
- [Methodology](methodology.md) — proving the instrument, measuring at the destination, controls, the accelerator is not the architecture, what QEMU cannot show, and the premises measurement refuted.
- [Conventions](conventions.md) — release builds only, Limine revision 6, both architectures after every change, Rust-only, commit hygiene.
- [Self-hosting](selfhost.md) — building the kernel inside a LeandrOS guest: the staged toolchain, the host↔guest HTTP hand-off, the host/guest comparison, and the kernel bugs it found.

## See also

- [Getting started](../getting-started/README.md) — building and booting.
- [Design principles](../overview/design-principles.md)
- [Project board](https://github.com/users/forain/projects/1) — open work; see [workflow.md](workflow.md#work-items-and-the-board) for the statuses and severities.
- [known-limits.md](known-limits.md) — by-design limits, upstream-blocked items, decisions.
