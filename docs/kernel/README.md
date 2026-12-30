# The kernel

The LeandrOS kernel is a `no_std` Rust kernel for x86-64 and AArch64. Its core is small: physical and virtual memory, an SMP scheduler and port-based IPC. In front of it is a Linux-compatible system-call interface, so that stock musl programs run unchanged. File systems, graphics, audio, input, terminals and networking are *servers*: crates that are reached through IPC ports, linked into the kernel image and run in the calling task's kernel context. This section describes the core; the servers have [their own section](../servers/README.md).

## Overview

```
              user space (EL0 / ring 3)
   musl programs ── Linux system-call numbers ── svc #0 / syscall
 ─────────────────────────────────────────────────────────────────────────
              kernel (EL1 or EL2 / ring 0), interrupts masked during a call
   kernel/src/syscall.rs   dispatcher: Linux calls + private 510..591
        │                      │                         │
   sched (tasks, EEVDF,   ipc (ports, messages,     mm (buddy, slab, address
   SMP, signals, futex,   reply ports)              spaces, demand paging,
   watchdog, kthreads)          │                   CoW, page cache)
                                ▼
   servers/* (vfs, fscore and its file systems, f2fs, net, tty, drm, evdev,
   pipewire, xattr): port handlers called in the caller's context
        │
   drivers/* (virtio, PCI, xHCI/USB, SDHCI, NVMe, GPUs, …), some as modules
        │
   arch/x86_64 | arch/aarch64  (paging, interrupts, timers, SMP bring-up)
   boot        (Limine / device tree / multiboot2 / ACPI)
```

The servers are separate by design: each owns its state and is reached only through a port. They are not separate processes. They are dependencies of the `kernel` crate ([kernel/Cargo.toml](../../kernel/Cargo.toml)), started by the kernel's init task ([kernel/src/init.rs](../../kernel/src/init.rs)), and a message to a port with a handler runs that handler at once on the sender's kernel stack ([ipc.md](ipc.md#direct-handlers-servers-run-in-the-callers-context)). The reasons are in [../servers/README.md](../servers/README.md#synchronous-in-caller-dispatch-rather-than-server-threads).

## How the kernel runs

Every CPU runs the scheduler loop on its own context and picks from its own run queue; an idle CPU steals from the others ([scheduler.md](scheduler.md)). A task enters the kernel through `svc #0` or `syscall` and stays there with interrupts masked until it returns to user mode. Kernel code is preempted only at explicit points: a yield, the sleep of a blocking primitive, or a short window that lets a pending tick in. Every kernel `spin::Mutex` is therefore a lock with interrupts off, and a deadlock is silent. That is why there are a tick watchdog per CPU ([scheduler.md](scheduler.md#per-cpu-tick-watchdog)) and a lock-order checker (below). Server handlers, page faults and file-system reads all run on the calling task's kernel stack of 128 KiB, whose depth is policed at build time and checked at every return from a system call ([invariants.md](invariants.md#kernel-stacks-are-128-kib-guarded-and-policed)).

## Crate map

| Crate | Path | Role |
|---|---|---|
| `kernel` | [kernel/src](../../kernel/src) | entry points, `kernel_main`, the init task, the system-call dispatcher, console, kernel log, power-off and reboot, kexec, firmware loading, the module loader, `/dev/kvm`, boot self-tests |
| `mm` | [mm/src](../../mm/src) | buddy and slab allocators, address spaces and VMAs, demand paging, copy-on-write fork, page cache, kernel mappings |
| `sched` | [sched/src](../../sched/src) | task table, per-CPU run queues (EEVDF), context switch, signals, futexes, clone, credentials, namespaces, cgroups, seccomp, random numbers, watchdog, lock checker, user copies, kernel threads, sleeping locks, work queues, timers |
| `ipc` | [ipc/src](../../ipc/src) | ports and messages |
| `boot` | [boot/src](../../boot/src) | Limine responses, device tree, multiboot2, ACPI tables |
| `elf` | [elf/src](../../elf/src) | ELF64 loader: `ET_EXEC` and `ET_DYN` at a load bias, `PT_INTERP` |
| `arch-x86_64` | [arch/x86_64/src](../../arch/x86_64/src) | GDT, IDT, APIC, SYSCALL entry, TSC, SMP start, TLB shootdown, SVM world switch |
| `arch-aarch64` | [arch/aarch64/src](../../arch/aarch64/src) | exception vectors, GICv2 and GICv3, generic timer, MMU, PSCI, EL2 world switch |
| `kvm` | [kvm/src](../../kvm/src) | the logic of KVM without kernel dependencies, tested on the host ([kvm.md](kvm.md)) |
| `capability` | [capability/src](../../capability/src) | a table of capability tokens per process. **Not linked into the kernel**: nothing depends on it. |

The layout of the whole workspace is in [../overview/workspace-layout.md](../overview/workspace-layout.md).

## Pages in this section

Core:

- [Boot](boot.md): Limine, direct boot, the order of `kernel_main`, the hand-off to `init`, the kernel command line, kexec.
- [Memory management](memory.md): allocators, address spaces, demand paging, copy-on-write, the page cache, user copies.
- [Scheduler and SMP](scheduler.md): run queues, preemption, CPU bring-up, the watchdog, kernel threads and sleeping locks.
- [IPC](ipc.md): ports, messages, `call`, direct handlers, how programs find the servers.
- [System calls](syscalls.md): the Linux numbers, the private calls, the path resolver, error conventions, Linux AIO and io_uring.
- [x86-64](arch-x86_64.md) and [AArch64](arch-aarch64.md): the architecture code.
- [Kernel invariants](invariants.md): the hard rules and the faults that taught each one.

Processes:

- [Processes](processes.md): thread groups, `fork`, `execve`, exit, credentials.
- [Threads and futexes](threads-and-futex.md)
- [Signals](signals.md)
- [Time and timers](time.md)
- [The event loop](event-loop.md): `poll`, `select`, `epoll`, eventfd, timerfd, signalfd.
- [System V IPC](sysvipc.md): shared memory, semaphores, message queues.
- [Namespaces, capabilities and sandboxing](namespaces.md): namespaces, id maps, mount namespaces, cgroup v2, seccomp, Landlock.

Drivers and virtualization:

- [Loadable kernel modules](modules.md): Kconfig, how modules are built, loaded and unloaded, which drivers are modules.
- [KVM](kvm.md): `/dev/kvm` on AArch64 and on x86-64 with AMD SVM.
- [I2C and SMBus](i2c.md): adapters, `/dev/i2c-N`, the Intel SMBus host.

## Other kernel services

These have no page of their own:

- **Random numbers** ([sched/src/random.rs](../../sched/src/random.rs)): ChaCha20 with fast key erasure behind `getrandom(2)`, `/dev/urandom` and `/dev/random`. It is seeded in `kernel_main`, before any user process exists, from virtio-rng, the device tree's seed, the CPU's generator and timing jitter.
- **Kernel log on disk** ([kernel/src/klog.rs](../../kernel/src/klog.rs)): everything that reaches the console is also copied into a 2 MiB ring in memory and appended to a raw log partition of the boot disk (4 slots, header `LEANLOG1` with checksums). It is flushed every 2 s, on `sync`, at power-off and on a panic. It is for real hardware without a reachable serial port; `scripts/read-usb-log.sh` reads it back ([../hardware/pc.md](../hardware/pc.md)).
- **Boot self-tests** ([kernel/src/ktest.rs](../../kernel/src/ktest.rs)): `ktest=all` (or a list) on the command line runs tests of kernel facilities in a `[ktest]` thread and prints `[KTEST] summary`.
- **Lock checker** ([sched/src/lockdep.rs](../../sched/src/lockdep.rs)): `lockdep=1` logs each wrong lock order and each lock that is taken both with and without interrupts, once, with the lock class and the two code sites; `lockdep=strict` panics at the first. It is off by default and then costs one load per lock. `/proc/lockdep` shows the classes. Test runs fail on any report; suite `lockdep` tests the checker itself.
- **Power** ([kernel/src/power.rs](../../kernel/src/power.rs)): `reboot(2)` through ACPI on x86-64 and PSCI on AArch64, in bounded phases that stop the other CPUs before the last step; on the Pi 5 also a one-shot boot partition ([boot.md](boot.md#restart-power-off-and-the-pi-5-tryboot)).

## See also

- [../overview/README.md](../overview/README.md): what LeandrOS is and where it stands
- [../overview/design-principles.md](../overview/design-principles.md): the rules that cut across the system
- [../development/debugging.md](../development/debugging.md): watchdog reports, Ctrl-T, serial capture
- [../design/README.md](../design/README.md): design records
