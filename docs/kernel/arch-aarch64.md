# AArch64 architecture support

The `arch-aarch64` crate covers the exception vectors and fault decoding, the GIC (v2 or v3, detected at boot, with an ITS for MSI), the EL1 virtual timer, memory attributes and cache maintenance, user page-table roots and TLB maintenance, PSCI for secondary CPUs and power, and the board-specific MMIO (QEMU `virt`, Raspberry Pi 5, QEMU `raspi4b`). It runs on QEMU (TCG, HVF, KVM), the Pi 5 and AWS Graviton. The kernel itself is built **soft-float**; [why](#a-soft-float-kernel) is the most important lesson on this page.

## Overview

| Area | File |
|---|---|
| Init order, device mappings, IRQ hooks | [arch/aarch64/src/lib.rs](../../arch/aarch64/src/lib.rs) |
| Early vectors and UART on the Limine path | [arch/aarch64/src/early.rs](../../arch/aarch64/src/early.rs) |
| Vector table, trap frame, `ret_to_user` | [arch/aarch64/src/exception_asm.s](../../arch/aarch64/src/exception_asm.s) |
| Sync/IRQ handlers, fault → signal | [arch/aarch64/src/exception.rs](../../arch/aarch64/src/exception.rs) |
| GICv2 / GICv3, ITS | [arch/aarch64/src/gic.rs](../../arch/aarch64/src/gic.rs), [arch/aarch64/src/its.rs](../../arch/aarch64/src/its.rs) |
| Generic timer (CNTV), monotonic clock | [arch/aarch64/src/timer.rs](../../arch/aarch64/src/timer.rs) |
| MAIR, SCTLR, FP access | [arch/aarch64/src/mmu.rs](../../arch/aarch64/src/mmu.rs) |
| Page tables, user roots, TLB maintenance | [arch/aarch64/src/paging.rs](../../arch/aarch64/src/paging.rs), [userroot.rs](../../arch/aarch64/src/userroot.rs), [tlbi.rs](../../arch/aarch64/src/tlbi.rs) |
| PSCI, secondary CPUs, MPIDR ↔ index | [arch/aarch64/src/smp.rs](../../arch/aarch64/src/smp.rs) |
| EL2 stub, EL2/VHE host | [el2stub.s](../../arch/aarch64/src/el2stub.s), [hyp.rs](../../arch/aarch64/src/hyp.rs); see [boot.md](boot.md#the-el2-stub-and-kexec-across-kvm-and-non-kvm-kernels) and [kvm.md](kvm.md) |
| PL011 UART, PL031 RTC, PSCI power-off | `uart.rs`, `rtc.rs`, `power.rs` |
| Kernel target | [targets/aarch64-unknown-kernel.json](../../targets/aarch64-unknown-kernel.json) |

Interrupts in use: PPI **27** (EL1 virtual timer, the tick), SGI **1** (reschedule), SGI **2** (KVM vCPU kick), SGI **3** (stop), SPI **33** (PL011 receive), and level-triggered SPIs that drivers register through `drivers::irq` (QEMU `virt` PCI INTx is SPIs 3–6 after swizzling). PPI 30 (physical timer) is dispatched but never enabled. LPIs from INTID 8192 carry MSI through the ITS.

## How it works

### Init order

`arch_aarch64::init` (after `mm::init_with_map`, see [boot.md](boot.md#kernel_main-in-order)):

1. Decide whether this core needs repeated TLB invalidation ([TLB maintenance](#tlb-maintenance)).
2. `mmu::enable_identity`: grant FP/SIMD access (`CPACR_EL1.FPEN`), select `SP_EL1`, install MAIR index 2, set the SCTLR bits (below).
3. Map the PL011 at its HHDM address and switch the UART to it; print `[ARCH] PL011 IBRD/FBRD` and `[ARCH] MAIR_EL1 before=… after=…`.
4. Map the GIC distributor and CPU interface; on the `virt` build also the whole 64 KiB GICv3 distributor frame, one redistributor frame per possible CPU, and the PL031 RTC.
5. Map the framebuffer at `0xFFFF_A000_0000_0000` as **Normal non-cacheable** (MAIR index 2), sized by `BootInfo::framebuffer_bytes()`, the one source for the mapping, the buddy reservation and the cache sweep.
6. `tlbi vmalle1`, install `VBAR_EL1`, `gic::init`, timer init, user-root mode (`userroot::init`).
7. Start secondary CPUs (not on `raspi4b`).

### Exception vectors and the EL1 fault path

The vector table is 2 KiB aligned, 16 slots of 128 bytes each branching out of line. An exception from EL0 saves a 288-byte `UserFrame` (`x0`–`x30`, `sp_el0`, `elr_el1`, `spsr_el1` and the task's page-table root) and **no FP/SIMD state**; the context switch saves that. `svc #0` (EC `0x15`) goes to `syscall_dispatch` with `x8` as the number and the arguments straight from the entry registers ([syscalls.md](syscalls.md)).

**EL0 synchronous exceptions** ([exception.rs](../../arch/aarch64/src/exception.rs)):

- Data/instruction aborts (EC `0x24`/`0x20`) with a translation or permission fault code go to `sched::handle_page_fault` (demand paging, copy-on-write, file pages). A cache-maintenance instruction's abort sets `ISS.CM` and usually `WnR`; it is serviced as a *read*, as Linux does, so a JIT that flushes freshly `mprotect`ed `PROT_READ|PROT_EXEC` code is not refused as a write.
- Anything unresolved becomes the signal and `siginfo` Linux would produce: `SIGBUS`/`BUS_ADRERR` past EOF of a file mapping; alignment (`0x21`, PC `0x22`, SP `0x26`) → `SIGBUS`/`BUS_ADRALN`; synchronous external aborts → `SIGBUS`; translation, access-flag and permission faults → `SIGSEGV` (`SEGV_MAPERR`/`SEGV_ACCERR`); unknown, illegal-state and trapped-instruction classes (`0x00`, `0x01`, `0x07`, `0x0E`, `0x18`) → `SIGILL`. With a handler the signal is queued and delivered on the way out; otherwise the whole thread group dies through `exit_group_signal` (killing only the faulting thread would free page tables under its siblings).

**EL1 synchronous exceptions.** A data abort from the kernel (EC `0x25`) on a **user** address (`FAR[63:48] == 0`) is a kernel access to a lazy, copy-on-write or file-backed user page; it is serviced like a user fault and the handler returns to the faulting instruction. If it cannot be serviced and the PC is inside the `uaccess` copy, the handler rewrites the saved ELR to the copy's landing pad and the system call returns `EFAULT` ([memory.md](memory.md)). Otherwise the task is killed with `SIGSEGV`. A fault on a kernel address ends in `kernel_fatal` ([boot.md](boot.md#panic-and-fatal-kernel-faults)).

Do not use system registers as scratch in the exception path: `PAR_EL1` has RES0/RES1 fields and does not keep a 64-bit value on real hardware or HVF, though TCG keeps it.

**IRQs** go to `handle_irq`, which maintains the per-CPU hard-IRQ depth (`sched::irqctx`) and dispatches through the GIC table, falling back to `drivers::irq::dispatch_line` for lines a driver registered; after 1000 consecutive unclaimed deliveries a line is masked and logged.

**Privileged access never (PAN)** is on: `SCTLR_EL1.SPAN = 0`, so every exception entry sets `PSTATE.PAN`; the boot line is `[MMU] PAN on (strict)`, and `pan=audit|off` relax it ([memory.md](memory.md)). PXN is set on every user page, so the kernel cannot execute user code.

### GICv2 and GICv3

`gic::init` detects the version and drives either. QEMU `virt` can be either (`gic-version=`; HVF supports only GICv3, so both launchers pass `gic-version=3`). The Pi builds (a GIC-400) are GICv2-only by `cfg`. The two versions differ in four places:

| | GICv2 | GICv3 |
|---|---|---|
| Acknowledge / EOI | memory-mapped `GICC_IAR`/`GICC_EOIR` | `ICC_IAR1_EL1`/`ICC_EOIR1_EL1`, after enabling `ICC_SRE_EL1` (and `ICC_SRE_EL2` before the EL2 drop) |
| SGI/PPI configuration | banked distributor words | per-CPU redistributor, found by matching `GICR_TYPER` affinity to `MPIDR_EL1`, woken through `GICR_WAKER` |
| SPI routing | `GICD_ITARGETSR` CPU mask | `GICD_IROUTER[n]` affinity (with `GICD_CTLR.ARE`) |
| SGIs | `GICD_SGIR`, with each CPU's own interface mask | `ICC_SGI1R_EL1`, targeted by MPIDR |

On both, the barrier stands before the write that sends an SGI, so the target sees the flag it is sent for.

**Detection is by behaviour, not by ID register.** `gic::init` writes `GICD_CTLR.ARE` with the group enables clear and reads it back: RAZ/WI on v2, sticky on v3 (`[GIC] … -> GICv3`). The ID registers do not work: `ID_AA64PFR0_EL1.GIC` reads 0 under HVF with `-cpu host`, and `GICD_PIDR2` sits at `0xFFE8` on v3, which on a GICv2 board is a hole that takes an external abort.

**Stop FIQ** (`stop.fiq=1`, off by default). The stop of the other CPUs (panic, reboot, power-off, kexec) is an SGI, which a CPU with interrupts masked does not take. On a GICv3 whose Group 0 belongs to the kernel, SGI 3 is a Group 0 interrupt and arrives as FIQ, which the kernel's interrupt masking leaves open. It goes only to the CPUs that did not answer the first SGI (they have half a second) and never returns. The boot line is `[GIC] stop FIQ on`, or `off:` with the reason.

### MSI / MSI-X through the GICv3 ITS

[arch/aarch64/src/its.rs](../../arch/aarch64/src/its.rs) drives one ITS (frame from the MADT ITS entry, picked by its IORT group id, else the DTB `arm,gic-v3-its` node) once the allocator and the kernel VA window exist. It follows Linux's table set-up: 64 KiB `GITS_BASER` pages are tried first, the Device table is two-level with second-level pages allocated on demand, the collection table is flat, the command queue is 64 KiB (MAPD/MAPC/MAPTI/INV/SYNC/DISCARD, issued synchronously), and the redistributor LPI tables give 256 LPIs from INTID 8192 (`GICD_TYPER.num_LPIs` is honoured).

- An LPI targets the boot CPU unless its driver names another one (`nvme.irqaff=1`).
- DeviceID = PCI RID (`bus<<8|dev<<3|func`) unless an IORT root-complex ID mapping was found.
- `drivers::irq` allocates an LPI per vector (`request_msi`, `MsixTable::request`); the message address is `GITS_TRANSLATER` and the data is the EventID. `/proc/interrupts` lists the sources as `ITS-MSI`.
- A boot-time interrupt self-test gates the ITS: with a dead ITS, drivers fall back to INTx or polling instead of waiting for an interrupt that never comes. `gic.its.force=1` uses it anyway.
- Users: virtio-net RX, NVMe with `nvme.msix=1`.

`gic.its=0` keeps INTx. Without an ITS (GICv2, `rpi5`/`raspi4b` builds, HVF, a failed init) `request_msi` and `MsixTable::enable` return `Unsupported` and drivers stay on INTx. A kernel entered by kexec that finds LPIs still enabled in the redistributor refuses the ITS; `kexec_quiesce` disables the ITS and tries to clear EnableLPIs. Limits: one ITS, no GICv4, DeviceIDs below 65536. Diagnostics: `its.sweep=1`, `its.lab=1`, `its.diag2=1`. Test: `runtests.py aarch64 <tag> a64its` (QEMU TCG `its=on`). The Graviton findings are in [hardware/aws-ec2.md](../hardware/aws-ec2.md).

### The virtual timer

The tick is the **EL1 virtual timer** (`CNTV`, PPI 27) at 100 Hz; a KVM build that stays at EL2 uses CNTHP instead ([boot.md](boot.md#el2--vhe-kvm-builds-only)). The physical timer (`CNTP`) is not used: it traps or is restricted in many EL1 environments.

Each CPU programs **absolute** compare values on a fixed grid (`EPOCH + k × interval`) and skips grid points it missed, reporting how many elapsed, so `sched::ticks()` stays a faithful 10 ms count. (A countdown reloaded from "now" runs slow by the wake-up latency, which is milliseconds under HVF.) `CLOCK_MONOTONIC` reads `CNTVCT_EL0` against the same epoch ([time.md](time.md)). A per-CPU one-shot deadline is armed on the same timer for poll, futex and hrtimer deadlines.

**Self-healing:** if a CPU has had interrupts enabled and has not ticked for 2 s of counter time, the hypervisor lost the timer edge. `check_alive`, called from every `irq_window`, programs the next future grid point and logs `[TIMER] cpuN virtual timer silent … re-armed`; the tick that follows accounts every missed grid point. The scheduler watchdog's reschedule IPI gets a CPU parked in `wfi` with a dead timer to run that check ([scheduler.md](scheduler.md)).

### A soft-float kernel

The AArch64 kernel target is `+v8a,-neon,-fp-armv8` with `"abi": "softfloat"` and `"rustc-abi": "softfloat"`, as rustc's `aarch64-unknown-none-softfloat` and Linux's `-mgeneral-regs-only`. The only kernel code that touches vector registers is the context switch, which saves and restores userspace `q0`–`q31` inside an explicit `.arch armv8-a+fp+simd` … `.arch armv8-a` bracket ([sched/src/context.rs](../../sched/src/context.rs)).

*Why this is load-bearing:* the EL0 trap frame saves no vector state. With a target that allowed NEON, LLVM lowered a bulk copy in the file-backed page-fault path through `q` registers and returned to EL0 with the faulting thread's `q0` overwritten, on one in 16 file-backed page touches. The visible damage was far away (a hash computed differently the first time, so a `HashMap` lost an entry). The system-call, timer-interrupt and anonymous-fault paths were all clean: **a syscall-only test does not prove the trap paths are safe.** A reproducer loads `q0`–`q31`, touches a cold file-backed page and compares the registers; repeat that check after any change to the trap path.

### Memory attributes (MAIR)

`mmu::enable_identity` installs **Normal Inner/Outer Non-cacheable (`0x44`) at MAIR index 2** and leaves the loader's attributes 0 and 1 untouched, because the loader's live mappings use them. Limine writes `MAIR_EL1 = 0xFF | (dev << 8)` and the direct-boot path `0x04FF`, so attributes 2–7 are zero in both, and a zero byte is **Device-nGnRnE**.

| Flag | MAIR index | Memory type | For |
|---|---|---|---|
| `PageFlags::NOCACHE` / `MMIO` | 3 | Device-nGnRnE | device registers |
| `PageFlags::WRITECOMBINE` | 2 | Normal non-cacheable | the framebuffer, GPU blobs, anything userspace `memcpy`s through |

They are separate on purpose. Device memory faults on the first unaligned access and makes every store an individual transaction, so bulk memory must be Normal; a sound card's registers must never become speculatively readable Normal memory. Normal memory is buffered, so the framebuffer flush path issues a `dsb` before ringing the virtio-gpu doorbell. `smp_init` snapshots the finished MAIR for every secondary CPU.

### EL0 cache maintenance (SCTLR)

`SCTLR_EL1` gets **UCT** (EL0 may read `CTR_EL0`), **UCI** (EL0 may run `DC CVAU/CVAC/CIVAC/CVAP` and `IC IVAU`) and **DZE** (EL0 may run `DC ZVA`), as Linux does. Every JIT reads `CTR_EL0` and cleans the caches between writing code and running it; without these bits those instructions trap with EC `0x18` and the process dies. They act by virtual address with the caller's own permissions. `EIS` and `EOS` are set too, so exception entry and return synchronize context. Secondary CPUs copy the boot CPU's SCTLR.

The kernel does its own cache maintenance where it writes code for userspace: the ELF loader cleans each executable page through the HHDM, and every page entering the page cache is cleaned to the point of coherency.

**Order.** The cleans (`dc cvau`), `dsb ish`, `ic ialluis`, `dsb ish`, `isb` are complete before the first executable PTE of the frame is written (Linux does it in `set_pte_at`). Invalidating afterwards leaves a window in which a sibling thread on another CPU executes what its instruction cache still holds. A page-cache frame is synchronized once, by the first executable lookup, under the cache lock (`F_ICLEAN`, Linux's `PG_dcache_clean`), and again only after the kernel or a shared mapping wrote the page. Private copies, anonymous and tmpfs pages of executable mappings are synchronized by the fault that installs them.

### TLB maintenance

Per page: `tlbi vaae1is` + `dsb ish`, broadcast to the inner-shareable domain; above 16 pages, `tlbi vmalle1is`. No IPIs, and the flush is complete on return. An in-place read-only → writable upgrade adds a local `tlbi vaale1`.

Every broadcast invalidation, stage 2 included, goes through [arch/aarch64/src/tlbi.rs](../../arch/aarch64/src/tlbi.rs); a host test refuses one elsewhere. On some cores the `dsb ish` can complete while another CPU still accesses memory through the old translation, and one more TLBI + DSB per flush is needed (Linux `ARM64_WORKAROUND_REPEAT_TLBI_SYNC`). `boot/src/tlbi_errata.rs` lists them by MIDR:

- affected in every revision: Cortex-A76 (Pi 5) and Neoverse N1, V1, V2, V3 (Graviton 2 to 5), most other Arm cores from Cortex-A76 to C1, and Cortex-A55;
- not affected: Cortex-A72 (Pi 4, the QEMU default), QEMU `max`, Apple cores.

The boot CPU decides at the top of `arch_aarch64::init`, and each secondary CPU can still turn it on before it counts as online. Elsewhere it costs one load and an untaken branch. The boot line is `[tlbi] repeat on|off: MIDR 0x…`; `a64.tlbirepeat=1|0` forces it. Test: `runtests.py aarch64 <tag> tlbirepeat` (`ktest=tlbirepeat`).

### User roots between tasks

The kernel runs from `TTBR1_EL1`, but the hardware may walk `TTBR0_EL1` at any time on its own. So whenever a CPU leaves a user task, `userroot::leave` ([arch/aarch64/src/userroot.rs](../../arch/aarch64/src/userroot.rs)) puts a permanent page of zeroes into `TTBR0`, whatever the options:

- at every switch back to the scheduler, before interrupts are let in and before anything that lets another CPU free the space;
- in `execve`, before the task's slot names the new space, inside the same `RUN_QUEUE` hold; and in `exit()`, before the space is given up;
- when a secondary CPU starts, with a full local flush.

So no CPU can walk a table that another CPU frees. Leaving is one `msr` and `isb`, no flush. What the CPUs cached before, table entries included, goes with the `tlbi vmalle1is` at the start of a teardown (`AddressSpace::release_contents`), when the last CPU has left and none can cache it again. The scheduler loads the task's root at dispatch (`userroot::load`, with every interrupt masked and a full local flush). `ret_to_user` never writes `TTBR0` on a return to EL1: the frame may name tables that are gone, and dispatch and `execve` load the right root themselves. Boot, CPU start and kexec write roots of their own. User roots carry no kernel mappings at all (no device identity pages), so a program may map any low address; `execdev` tests it.

`a64.zeroroot` only decides about returns to EL0. With `1` (the default) `ret_to_user` leaves `TTBR0` alone. With `0` it compares the frame's root with `TTBR0` and writes and flushes if they differ. `a64.retflush=1` flushes the local TLB on every return (and, with `a64.zeroroot=0`, writes the root every time).

With `ksync.atomic_sleep=strict` these panic: a user root loaded over another one that nobody left, a kernel access to a user address on the zero root (its page would be brought in and the access fault again, for ever), and with `a64.zeroroot=1` a return to EL0 on another root than the task's. The boot line `[MMU] user root: …` names the mode, and `user_root` in `/proc/leandros_asfree` gives the one in use:

| `user_root` | Mode |
|---|---|
| 0 | `a64.zeroroot=0` |
| 1 | `a64.zeroroot=1` |
| 2 | flush by ASID (`a64.asid=1`) |
| 3 | as 1, because a CPU refused `a64.asid=1` |

An option value other than 0 or 1 is logged and ignored. Tests: `runtests.py aarch64 <tag> userroot` (all modes) and `killmt 5 exec_root`.

### User ASID

`a64.asid=1` (default 0) includes `a64.zeroroot=1`. Every user leaf gets nG, kernel leaves stay global, every user space runs under ASID 1 and the zero root under ASID 0. A dispatch then does `tlbi aside1` for ASID 1 in place of `tlbi vmalle1`, so the kernel's TLB entries survive it.

- **Why the zero root is required.** A CPU that walks a freed table can cache a leaf without nG. It matches under every ASID, and `aside1` does not remove it; the full flush did.
- **Order.** The flush runs on the zero root, before the new root is written. Nothing uses ASID 1 at that time. After the write, a walk could still pass through a cached table entry of the old space.
- **`TCR_EL1`.** The kernel sets A1 = 0 (the ASID comes from `TTBR0`) and AS = 0 (8 bits) before the other CPUs copy the register. CnP stays 0.
- **Other flushes.** The broadcast forms and the local `vaale1` reach every ASID and global entries, so they did not change. A kernel mapping that is removed needs its own broadcast flush: no dispatch cleans up after it any more.
- **Refused** with a boot line, falling back to `a64.zeroroot=1`: Falkor v1 and Kryo 2xx (E1003), ThunderX (27456), and an instruction cache tagged by ASID (`CTR_EL0.L1Ip` = 0b01). If only a secondary CPU is of that kind, all CPUs go back to the full flush.
- **Barrier.** `tlbi aside1` acts on the CPU that executes it and also removes the cached table entries of the ASID, so `dsb nsh` completes it. `membarrier` asks nothing of a dispatch: it interrupts every online CPU.

Every space shares ASID 1 today; `userroot::enter` takes the ASID as an argument, so each space can get its own later. Tests: `runtests.py aarch64 <tag> userroot` and `a64asid`. **Under QEMU's own emulation (TCG) they cannot find a missing or wrong flush by ASID**: TCG empties the whole TLB whenever the ASID in `TTBR0` changes and at every `tlbi aside1`. Run them where a CPU's own TLB is used: under KVM or HVF (`fleet run <sha> --arch aarch64 --machine <host> --suite userroot --suite a64asid`) or on a board.

### PSCI and secondary CPUs

Secondary CPUs are enumerated from the ACPI MADT GICC entries, else the device tree's `/cpus/cpu@*`, else the legacy guess of Aff0 1..7, and started **one at a time** with PSCI `CPU_ON`. PSCI delivers a CPU with the MMU off at the stub's physical address, so the stub drops EL2→EL1 if needed, programs MAIR/TCR/TTBR0/TTBR1/SCTLR from the boot CPU's values (`AP_BOOT_PARAMS`, cleaned to the point of coherency first), enables the MMU through a dedicated identity-mapped root, and jumps to its virtual continuation. Each CPU gets a 64 KiB boot stack, initialises its banked GIC state and local timer, and parks until the scheduler opens. A failed `CPU_ON` gives its index back.

**CPU index.** `arch_cpu_id()` is `mrs mpidr_el1` plus one byte load from a 1024-entry table keyed by `Aff0[3:0] | Aff1[3:0]<<4 | Aff2[1:0]<<8`. `MPIDR.Aff0` alone is not an index: the Pi 5 puts the core number in Aff1, and QEMU `virt` with more than 16 vCPUs gives the 17th MPIDR `0x100` ([scheduler.md](scheduler.md)).

**Conduit.** HVC, unless the kernel was entered at EL2 (QEMU then registers PSCI on SMC) or is an `rpi5` build (TF-A at EL3, reached by SMC). `SYSTEM_OFF` and `SYSTEM_RESET` implement `reboot(2)`; `power::system_reset2_warm(cookie)` issues PSCI 1.1 `SYSTEM_RESET2` when `PSCI_FEATURES` reports it, which the Pi 5 uses for its one-shot boot partition ([boot.md](boot.md#restart-power-off-and-the-pi-5-tryboot)). On `raspi4b` SMP is skipped: that board releases all cores at reset and its SMC dispatch hangs on `CPU_ON` for a running core.

**Console lines are never written byte by byte.** `uart::serial_print_str` and `print_hex` go through the same per-CPU line staging as the kernel console, and the GIC diagnostics assemble one line in memory, so a diagnostic cannot be spliced into another CPU's line. `/proc/sysstat` carries the `uartdrop` counters.

### ACPI-only boot (`acpi=force`)

With `acpi=force` the kernel ignores any DTB and takes the platform from the ACPI tables handed over by Limine (`boot/src/acpi_a64.rs`): MADT (GICD/GICC/GICR bases, GIC version, CPU list, ITS list), GTDT (timer PPIs), SPCR (console UART; interface types 0x03, 0x0D and 0x0E are PL011, 16550 types use the MMIO 16550 backend, which is untested in QEMU), MCFG (one ECAM segment only) and FADT (PSCI conduit). Without the option the DTB path is used. Test: `.claude/skills/run-leandros/a64acpitest.py` (QEMU `virt` + edk2, 7 checks).

## Limitations and open work

- MSI/MSI-X needs the ITS; one ITS, no GICv4, one PCI segment under ACPI.
- All user spaces share one ASID with `a64.asid=1`, so a dispatch still flushes the user entries.
- AArch64 direct boot under HVF hangs (an upstream QEMU fault); Limine is the default under HVF ([boot.md](boot.md#limitations-and-open-work)).
- HVF constraint for drivers: if LLVM compiles an MMIO `read_volatile` into a writeback addressing form (`ldrb w8, [x19, #2]!`), the access traps with `ISV=0`, which HVF cannot emulate, and QEMU aborts with `Assertion isv failed`. virtio-input's config accessors use plain `ldrb`/`strb` asm for this reason; other drivers' MMIO has the same exposure whenever codegen picks a writeback form ([hardware/virtual-machines.md](../hardware/virtual-machines.md)).

## Code and tests

Code: [arch/aarch64/src](../../arch/aarch64/src), the entry in [kernel/src/entry_aarch64.s](../../kernel/src/entry_aarch64.s), and the context switch in [sched/src/context.rs](../../sched/src/context.rs).

| Test | Covers |
|---|---|
| the `regress` suite on HVF (GICv3) and on TCG with `LEANDROS_QEMU_EXTRA="-machine virt,gic-version=2"` | both GIC versions |
| `LEANDROS_SMP=20`; `-machine acpi=off` | MPIDRs above `0xF`; device-tree CPU enumeration |
| `memtest`, `forktest`, `uptrtest` | EL0 and EL1 fault paths |
| `ktest=msi` with QEMU's `edu` device; suite `a64its` | INTx (GIC INTID 37); MSI through the ITS |
| suites `tlbirepeat`, `userroot`, `a64asid`; `killmt 5 exec_root`; `execdev` | TLB maintenance and user roots |
| `a64acpitest.py` | `acpi=force` |
| suites `el2boot`, `kexecel2`, `kvmvhe` | EL2 entry ([boot.md](boot.md#the-el2-stub-and-kexec-across-kvm-and-non-kvm-kernels)) |

Boot lines to look for: `[ARCH] MAIR_EL1 before=… after=…`, `[GIC] … -> GICv3`, `[tlbi] repeat …`, `[MMU] user root: …`, `[MMU] PAN on (strict)`, `[SMP] …`.

## See also

- [arch-x86_64.md](arch-x86_64.md): the other architecture
- [boot.md](boot.md): `entry_aarch64.s`, EL drops, the early page tables
- [scheduler.md](scheduler.md): context switch and FP/SIMD policy
- [hardware/virtual-machines.md](../hardware/virtual-machines.md): QEMU machines, HVF, GICv3
- [hardware/raspberry-pi-5.md](../hardware/raspberry-pi-5.md): the GIC-400 board
- [kvm.md](kvm.md): the EL2/VHE host, `/dev/kvm`, the in-kernel vGIC
