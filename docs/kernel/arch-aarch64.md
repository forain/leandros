# AArch64 architecture support

The `arch-aarch64` crate covers the exception vectors and fault decoding, the GIC (v2 or v3, detected at boot), the EL1 virtual timer, memory attributes and the EL0 cache-maintenance policy, PSCI for secondary CPUs and power, broadcast TLB maintenance, and the board-specific MMIO (QEMU `virt`, Raspberry Pi 5, QEMU `raspi4b`). The kernel itself is built **soft-float**; why that matters is the most important lesson on this page.

## Overview

| Area | File |
|---|---|
| Init order, device mappings, IRQ hooks | [arch/aarch64/src/lib.rs](../../arch/aarch64/src/lib.rs) |
| Vector table, trap frame, `ret_to_user` | [arch/aarch64/src/exception_asm.s](../../arch/aarch64/src/exception_asm.s) |
| Sync/IRQ handlers, fault → signal | [arch/aarch64/src/exception.rs](../../arch/aarch64/src/exception.rs) |
| GICv2 / GICv3 | [arch/aarch64/src/gic.rs](../../arch/aarch64/src/gic.rs) |
| Generic timer (CNTV), monotonic clock | [arch/aarch64/src/timer.rs](../../arch/aarch64/src/timer.rs) |
| MAIR, SCTLR, FP access | [arch/aarch64/src/mmu.rs](../../arch/aarch64/src/mmu.rs) |
| Page tables, TLB maintenance | [arch/aarch64/src/paging.rs](../../arch/aarch64/src/paging.rs) |
| PSCI, secondary CPUs, MPIDR ↔ index | [arch/aarch64/src/smp.rs](../../arch/aarch64/src/smp.rs) |
| PL011 UART, PL031 RTC, PSCI power-off | `uart.rs`, `rtc.rs`, `power.rs` |
| Kernel target | [targets/aarch64-unknown-kernel.json](../../targets/aarch64-unknown-kernel.json) |

Interrupts in use: PPI **27** (EL1 virtual timer, the tick), SGI **1** (reschedule IPI), SPI **33** (PL011 receive), and level-triggered SPIs that drivers register through `drivers::irq` (QEMU `virt` PCI INTx is SPIs 3–6 after swizzling). PPI 30 (physical timer) is dispatched but never enabled; firmware can leave it armed. MSI needs a GICv3 ITS; the kernel drives one (see [MSI / MSI-X through the GICv3 ITS](#msi--msi-x-through-the-gicv3-its)), and without it PCI devices keep INTx.

## How it works

### Init order

`arch_aarch64::init` (after `mm::init_with_map` — [boot.md](boot.md#kernel_main-in-order)):

1. `mmu::enable_identity`: grant FP/SIMD access (`CPACR_EL1.FPEN`), select `SP_EL1`, install MAIR index 2, set the SCTLR EL0 bits (below).
2. Map the PL011 at its HHDM address and switch the UART to it immediately; print `[ARCH] PL011 IBRD/FBRD` (on the Pi this is the only measurement of BCM2712's UART clock) and `[ARCH] MAIR_EL1 before=… after=…`.
3. Map the GIC distributor and CPU interface; on the `virt` build also the whole 64 KiB GICv3 distributor frame, `GICR_MAX_FRAMES` (= `MAX_CPUS`) redistributor frames, and the PL031 RTC. Nothing is touched unless the GIC is detected as v3.
4. Map the framebuffer at `0xFFFF_A000_0000_0000` as **Normal non-cacheable** (MAIR index 2), sized by `BootInfo::framebuffer_bytes()` — one shared source for the mapping, the buddy reservation and the cache sweep, because deriving the size independently once produced a translation fault at `fb_virt + size - 4`.
5. `tlbi vmalle1`, install `VBAR_EL1`, `gic::init`, timer init.
6. Start secondary CPUs (not on `raspi4b`).

### Exception vectors and the EL1 fault path

The vector table is 2 KiB aligned, 16 slots of 128 bytes each branching out of line. An exception from EL0 saves a 288-byte `UserFrame` — `x0`–`x30`, `sp_el0`, `elr_el1`, `spsr_el1` and the task's page-table root — and **no FP/SIMD state** (the context switch saves that; see [a soft-float kernel](#a-soft-float-kernel)). `svc #0` (EC `0x15`) goes to `syscall_dispatch` with `x8` as the number ([syscalls.md](syscalls.md)).

**EL0 synchronous exceptions** ([exception.rs](../../arch/aarch64/src/exception.rs)):

- Data/instruction aborts (EC `0x24`/`0x20`) with a translation or permission fault code go to `sched::handle_page_fault` (demand paging, CoW, file pages). A cache-maintenance instruction's abort sets `ISS.CM` and usually `WnR`; it is serviced as a *read*, as Linux does, so a JIT flushing freshly `mprotect`ed `PROT_READ|PROT_EXEC` code is not refused as a write.
- Anything unresolved is decoded into the signal and `siginfo` Linux would produce: `SIGBUS`/`BUS_ADRERR` past EOF of a file mapping; alignment (`0x21`, PC `0x22`, SP `0x26`) → `SIGBUS`/`BUS_ADRALN`; synchronous external aborts → `SIGBUS`; translation/access-flag/permission faults → `SIGSEGV` (`SEGV_MAPERR`/`SEGV_ACCERR`); unknown, illegal-state and trapped-instruction classes (`0x00`, `0x01`, `0x07`, `0x0E`, `0x18`) → `SIGILL`. If the task has a handler the signal is queued and delivered on the way out; otherwise the whole group dies through `exit_group_signal`. (Fault handlers that killed only the faulting thread used to free shared page tables under running siblings, producing a storm of external-abort-on-table-walk faults.) A gated EL0 frame-pointer backtrace (`EL0_BACKTRACE`) exists for symbolising user faults.

**EL1 synchronous exceptions:** a data abort from the kernel (EC `0x25`) on a **user** address (`FAR[63:48] == 0`) is a kernel or server access to a lazy, CoW or file-backed user page; it is serviced like a user fault and the stub `eret`s back to the faulting kernel instruction. If it cannot be serviced and the PC is inside the `uaccess` copy, the handler rewrites the saved ELR to the copy's landing pad and the syscall returns `EFAULT` ([memory.md](memory.md#how-the-kernel-touches-user-memory)). Otherwise the task is killed with `SIGSEGV`. A fault on a kernel address halts for triage.

Kernel-mode sync exceptions now go straight to `exc_el1_sync`. Until 2026-09-25 they first went through a diagnostic capture stub that used `PAR_EL1` as scratch for `x1`. `PAR_EL1` is not a full 64-bit scratch register on real hardware (RES0/RES1 fields with `F=0`), so under HVF every *recoverable* EL1 fault resumed the kernel with a corrupted `x1`; TCG round-trips the value exactly, which hid it. It surfaced when lazy CoW fork made EL1 write faults on present pages common: a unix-socket `recv` reported 64 bytes and stored them nowhere, and the COSMIC panel's applets respawned in a loop.

**IRQs** go to `handle_irq`, which maintains the per-CPU hard-IRQ depth (`sched::irqctx`) and dispatches through the GIC table, falling back to `drivers::irq::dispatch_line` for lines a driver registered; after 1000 consecutive unclaimed deliveries a line is masked and logged (storm guard).

### GICv2 and GICv3

QEMU `virt` can be either, chosen with `gic-version=`; **QEMU 11.1's HVF refuses to launch a GICv2 machine at all** (`HVF does not support GICv2 emulation`), which silently killed every AArch64 boot on Apple Silicon for nine days with an empty serial log. Since `9063303` (2026-09-14) `gic::init` detects the version and drives either; both launchers pass `gic-version=3`. The Pi builds (a GIC-400) are GICv2-only by `cfg`.

The two versions differ in exactly four places, and [gic.rs](../../arch/aarch64/src/gic.rs) branches only there:

| | GICv2 | GICv3 |
|---|---|---|
| Acknowledge / EOI | memory-mapped `GICC_IAR`/`GICC_EOIR` | `ICC_IAR1_EL1`/`ICC_EOIR1_EL1`, after enabling `ICC_SRE_EL1` (and `ICC_SRE_EL2` before the EL2 drop) |
| SGI/PPI configuration | banked distributor words | per-CPU redistributor, found by matching `GICR_TYPER` affinity to `MPIDR_EL1`, woken through `GICR_WAKER` |
| SPI routing | `GICD_ITARGETSR` CPU mask | `GICD_IROUTER[n]` affinity (with `GICD_CTLR.ARE`) |
| SGIs | `GICD_SGIR` | `ICC_SGI1R_EL1`, targeted by affinity |

**Detection** writes `GICD_CTLR.ARE` with the group enables clear and reads it back — RAZ/WI on v2, sticky on v3 — and prints `[GIC] ID_AA64PFR0.GIC=… PIDR2@0xFE8=… GICD_CTLR after ARE write=… -> GICv3`. Two obvious methods were measured and rejected: `ID_AA64PFR0_EL1.GIC` reads **0 under HVF with `-cpu host`** (QEMU masks it when Apple's in-kernel GIC bypasses the CPU-interface model, so the first build detected v2 on the very machine the port was for), and `GICD_PIDR2` sits at `0xFFE8` on v3, which on a GICv2 board is an unassigned hole above the 4 KiB frame and takes an external abort under TCG.

GICv2 SGIs use each CPU's own interface mask (read from the banked `GICD_ITARGETSR0`) rather than `1 << index`, and SPIs target the BSP's recorded mask; GICv3 addresses CPUs by MPIDR.

### The virtual timer

The tick is the **EL1 virtual timer** (`CNTV`, PPI 27) at 100 Hz. The physical timer (`CNTP`) traps or is restricted in many EL1 environments, and using it produced unknown-class exceptions immediately after the Limine hand-off during the original bring-up ([design/aarch64-boot-investigation.md](../design/aarch64-boot-investigation.md)). Each CPU programs **absolute** compare values on a fixed grid (`EPOCH + k × interval`) and skips — not replays — grid points it missed, reporting how many elapsed, so `sched::ticks()` stays a faithful 10 ms count. Reloading a countdown from "now", as it once did, made the "100 Hz" tick run at 71 Hz idle and 85 Hz under load under HVF, because a `wfi` wake there costs ~4 ms. `CLOCK_MONOTONIC` reads `CNTVCT_EL0` directly against the same epoch ([time.md](time.md)). A per-CPU one-shot deadline is armed on the same timer for poll/futex/hrtimer deadlines.

**Self-healing:** if a CPU has had interrupts enabled and has not ticked for 2 s of counter time, the hypervisor lost the timer edge (the compare value is in the past with nothing re-asserting it). `check_alive`, called from every `irq_window`, programs the next future grid point and logs `[TIMER] cpuN virtual timer silent … re-armed`; the tick that follows accounts every missed grid point. The watchdog's reschedule IPI is what gets a CPU parked in `wfi` with a dead timer to run that check ([scheduler.md](scheduler.md#per-cpu-tick-watchdog)).

### A soft-float kernel

The AArch64 kernel target is `+v8a,-neon,-fp-armv8` with `"abi": "softfloat"` and `"rustc-abi": "softfloat"` — what rustc's own `aarch64-unknown-none-softfloat` does, and what Linux does with `-mgeneral-regs-only`. The x86-64 kernel was already soft-float. The only kernel code that touches vector registers is the context switch, which saves and restores userspace `q0`–`q31` inside an explicit `.arch armv8-a+fp+simd` … `.arch armv8-a` bracket ([sched/src/context.rs](../../sched/src/context.rs)).

*Why this is load-bearing (2026-08-05):* the kernel target used to say `+neon,+fp-armv8`, while the EL0 trap frame saves no vector state. LLVM lowered the file-backed demand-paging path's bulk copy (a 64 KiB fault-around read plus `copy_nonoverlapping`) through `q` registers and returned to EL0 with the faulting thread's `q0` overwritten by a kernel HHDM pointer — on **exactly 1 in 16** file-backed page touches (960/15360), one per gathered read. Because the first execution of a function is itself a demand fault, the *first* SipHash in a process computed a different value from every later one; a `HashMap` stored an entry under an unreachable hash, so `iter()` showed `("path", "/run/user/0/bus")` while `get("path")` returned `None`, and zbus rejected a perfectly valid D-Bus address — only on AArch64, only in a 52 MB binary with many cold pages. After the fix: 0/15360, and every regression suite byte-identical to the pre-change baseline. The SVC, timer-IRQ and anonymous-fault paths had all measured clean; **a syscall-only test does not prove the trap paths are safe — test the fault path explicitly.**

### Memory attributes (MAIR)

`mmu::enable_identity` read-modify-writes `MAIR_EL1`, installing **Normal Inner/Outer Non-cacheable (`0x44`) at index 2** and leaving the loader's attributes 0 and 1 untouched, because the loader's live mappings use them. Limine 11.4.1 writes `MAIR_EL1 = 0xFF | (dev << 8)` and the direct-boot path `0x04FF`, so attributes 2–7 are zero in both — and a zero byte is **Device-nGnRnE**. Index 3, the `ATTR_NOCACHE` that `PageFlags::NOCACHE` selects, therefore *is* Device-nGnRnE on every boot path: right for MMIO, wrong for anything userspace `memcpy`s through (Device memory faults on the first unaligned access), and painfully slow for the framebuffer, where every 4-byte store becomes an individual non-posted transaction. `PageFlags::WRITECOMBINE` selects index 2: still uncached and coherent with the host and scanout, but gathering and reordering are allowed. Normal memory is buffered, so the framebuffer flush path issues a `dsb` before ringing the virtio-gpu doorbell. `smp_init` snapshots the finished MAIR for every AP. See [memory.md](memory.md#kernel-mappings-device-memory-and-the-kva-window).

### EL0 cache maintenance (SCTLR)

`SCTLR_EL1` gets **UCT** (bit 15: EL0 may read `CTR_EL0`), **UCI** (bit 26: EL0 may run `DC CVAU/CVAC/CIVAC/CVAP` and `IC IVAU`) and **DZE** (bit 14: EL0 may run `DC ZVA`), as Linux's `INIT_SCTLR_EL1_MMU_ON` does. Every JIT reads `CTR_EL0` and cleans the caches between writing code and running it (libgcc's `__clear_cache`, LLVM, SpiderMonkey, V8); without UCT/UCI those instructions trap with EC `0x18` and the process dies. They act by virtual address with the caller's own permissions, so they reach nothing the process could not already read or write. The BSP sets them; APs copy the BSP's SCTLR.

The kernel does its own cache maintenance where it writes code for userspace: the ELF loader cleans each executable page by VA through the HHDM and invalidates the instruction cache once; every page entering the page cache is cleaned to the point of coherency, and the first executable mapping of a cached page synchronizes it for all CPUs; the eager file-mapping path cleans the I-cache for exec mappings.

**Order.** The cleans (`dc cvau`), `dsb ish`, `ic ialluis`, `dsb ish`, `isb` are complete before the first executable PTE of the frame is written (Arm ARM, "Synchronization and coherency issues between data and instruction accesses"; Linux does it in `set_pte_at`). Invalidating afterwards leaves a window in which a sibling thread on another CPU executes what its instruction cache still holds of the frame. A page-cache frame is synchronized once, by the first executable lookup, under the cache lock (`F_ICLEAN`, Linux's `PG_dcache_clean`); a later executable mapping needs no maintenance until the kernel or a shared mapping writes the page again. Private copies, anonymous and tmpfs pages of executable mappings are synchronized by the fault that installs them.

### TLB maintenance

Per page: `tlbi vaae1is` + `dsb ish`, broadcast to the inner-shareable domain; above 16 pages, `tlbi vmalle1is`. No IPIs. An in-place read-only → writable upgrade adds a local `tlbi vaale1`. See [memory.md](memory.md#tlb-shootdown).

Every broadcast invalidation, stage 2 included, goes through `arch/aarch64/src/tlbi.rs`; a host test refuses one elsewhere. On some cores the `dsb ish` can complete while another CPU still accesses memory through the old translation, and one more TLBI + DSB per flush is needed (Linux `ARM64_WORKAROUND_REPEAT_TLBI_SYNC`). `boot/src/tlbi_errata.rs` lists them by MIDR:

- affected in every revision: Cortex-A76 (Pi 5, r4p1) and Neoverse N1, V1, V2, V3 (Graviton 2 to 5), most other Arm cores from Cortex-A76 to C1, and Cortex-A55;
- not affected: Cortex-A72 (Pi 4, the QEMU default), QEMU `max`, Apple cores.

The boot CPU decides at the top of `arch_aarch64::init`, and each secondary CPU can still turn it on before it counts as online. Elsewhere it costs one load and an untaken branch. The boot line is `[tlbi] repeat on|off: MIDR 0x…`; `a64.tlbirepeat=1|0` forces it. Test: `runtests.py aarch64 <tag> tlbirepeat` (`ktest=tlbirepeat`).

### User roots between tasks

The kernel runs from `TTBR1_EL1`, but the hardware may walk `TTBR0_EL1` at any time on its own. So whenever a CPU leaves a user task, `userroot::leave` (`arch/aarch64/src/userroot.rs`) puts a permanent page of zeroes into `TTBR0`, whatever the options:

- at every switch back to the scheduler, always, before interrupts are let in and before anything that lets another CPU free the space;
- in `execve`, before the task's slot names the new space, inside the same `RUN_QUEUE` hold; and in `exit()`, before the space is given up;
- when a secondary CPU starts, with a full local flush.

So no CPU can walk a table that another CPU frees. Leaving is one `msr` and `isb`, no flush. What the CPUs cached before, table entries included, goes with the `tlbi vmalle1is` at the start of a teardown (`AddressSpace::release_contents`), when the last CPU has left and none can cache it again. The scheduler loads the task's root at dispatch (`userroot::load`, with every interrupt masked and a full local flush). `ret_to_user` never writes `TTBR0` on a return to EL1: the frame may name tables that are gone, and dispatch and `execve` load the right root themselves. Boot, CPU start and kexec write roots of their own.

`a64.zeroroot` only decides about returns to EL0. With `0`, `ret_to_user` compares the frame's root with `TTBR0` and writes and flushes if they differ. With `1` it leaves `TTBR0` alone.

With `ksync.atomic_sleep=strict` these panic: a user root loaded over another one that nobody left, a kernel access to a user address on the zero root (its page would be brought in and the access fault again, for ever), and with `a64.zeroroot=1` a return to EL0 on another root than the task's. The boot line `[MMU] user root: …` names the mode, and `user_root` in `/proc/leandros_asfree` gives the one in use: 0 and 1 for the values of `a64.zeroroot`, 2 flush by ASID, 3 the same as 1 because a CPU refused `a64.asid=1`. An option value other than 0 or 1 is logged and ignored. Test: `runtests.py aarch64 <tag> userroot` (all modes) and `killmt 5 exec_root`.

### User ASID

`a64.asid=1` (default 0) includes `a64.zeroroot=1`. Every user leaf gets nG (all three map entry points, `translate_flags`), kernel leaves stay global, every user space runs under ASID 1 and the zero root under ASID 0. A dispatch then does `tlbi aside1` for ASID 1 in place of `tlbi vmalle1`, so the kernel's TLB entries survive it.

- **Why the zero root is required.** A CPU that walks a freed table can cache a leaf without nG. It matches under every ASID, and `aside1` does not remove it; the full flush did.
- **Order.** The flush runs on the zero root, before the new root is written. Nothing uses ASID 1 at that time. After the write, a walk could still pass through a cached table entry of the old space.
- **`TCR_EL1`.** The kernel sets A1 = 0 (the ASID comes from `TTBR0`) and AS = 0 (8 bits) before the other CPUs copy the register. CnP stays 0.
- **Other flushes.** The broadcast forms and the local `vaale1` reach every ASID and global entries, so they did not change. A kernel mapping that is removed needs its own broadcast flush: no dispatch cleans up after it any more (`paging::tlb_flush_probe` for the probes at boot).
- **Refused** with a boot line, falling back to `a64.zeroroot=1`: Falkor v1 and Kryo 2xx (E1003), ThunderX (27456), and an instruction cache tagged by ASID (`CTR_EL0.L1Ip` = 0b01). If only a secondary CPU is of that kind, all CPUs go back to the full flush. The tests then check the zero root and print SKIP for the rest.
- **Barrier.** `tlbi aside1` acts on the CPU that executes it and also removes the cached table entries of the ASID (Arm ARM, TLBI ASIDE1), so `dsb nsh` completes it. `membarrier` asks nothing of a dispatch: it interrupts every online CPU. Linux skips CPUs by what they run, and so needs a full barrier in its switch.

A later step can give each space an ASID of its own: `userroot::enter` takes it as an argument. Tests: `runtests.py aarch64 <tag> userroot` and `a64asid`. **Under QEMU's own emulation (TCG) they cannot find a missing or wrong flush by ASID**: it empties the whole TLB whenever the ASID in `TTBR0` changes, and at every `tlbi aside1`. Run them where a CPU's own TLB is used as well: under KVM or HVF (`fleet run <sha> --arch aarch64 --machine <host> --suite userroot --suite a64asid`) or on a board.

### PSCI and secondary CPUs

Secondary CPUs are enumerated from the ACPI MADT GICC entries, else the device tree's `/cpus/cpu@*` (`device_type = "cpu"`, status okay), else the legacy guess of Aff0 1..7, and started **one at a time** with PSCI `CPU_ON` (`0xC400_0003`). PSCI delivers an AP with the MMU off at the stub's physical address, so the stub drops EL2→EL1 if needed, programs MAIR/TCR/TTBR0/TTBR1/SCTLR from the BSP's values (`AP_BOOT_PARAMS`, cleaned to the point of coherency first — QEMU does not care, real cores do), enables the MMU through a dedicated identity-mapped TTBR0 root, and jumps to its virtual continuation. Each AP gets a 64 KiB boot stack, initialises its banked GIC state and local timer, and parks until the scheduler opens. A failed `CPU_ON` (including `ALREADY_ON`, since that CPU never ran our stub) gives its index back.

`arch_cpu_id()` is `mrs mpidr_el1` plus one byte load from a 1024-entry table keyed by `Aff0[3:0] | Aff1[3:0]<<4 | Aff2[1:0]<<8`, zero-initialised so everything maps to 0 before `smp_init`, when only the BSP runs. The old code used `MPIDR.Aff0` directly as the index — wrong on the Pi 5, whose Cortex-A76 puts the core number in Aff1 (every core was index 0), and on QEMU `virt` with more than 16 vCPUs (the 17th has MPIDR `0x100`). The old hard-coded 1..7 list also made `CPU_ON` fail with `INVALID_PARAMS` on the Pi, so it ran single-core by accident ([scheduler.md](scheduler.md#dense-cpu-indices-decided-at-bring-up)).

The **conduit** is HVC unless the kernel was entered at EL2 (QEMU then registers PSCI on SMC) or is an `rpi5` build (TF-A at EL3, reached by SMC; HVC would fault with no hypervisor). `SYSTEM_OFF` (`0x8400_0008`) and `SYSTEM_RESET` (`0x8400_0009`) implement `reboot(2)`. On `raspi4b` SMP is skipped: that board releases all cores at reset and its SMC dispatch hangs on `CPU_ON` for an already-running core.

`arch_aarch64::power::system_reset2_warm(cookie)` issues PSCI 1.1 `SYSTEM_RESET2` (SMC64, `reset_type` 0 = warm) when `PSCI_FEATURES` reports it; the Pi 5 uses it to hand a one-shot boot partition to the firmware (BL31 is its armstub, so the reset goes through PSCI; see [boot.md](boot.md#restart-power-off-and-the-pi-5-tryboot)). Before the final `SYSTEM_OFF`/`SYSTEM_RESET`, the shutdown path parks every other CPU with an SGI and `IRQ_DIVERT`, bounded at 500 ms.

**Console lines are never written byte by byte.** `uart::serial_print_str` and `print_hex` go through the same per-CPU line staging as the kernel console (`serial_print`), and the GIC diagnostics (`[uartirq] …`) assemble one line in memory and hand it over in a single call. The byte-at-a-time path wrote straight to the PL011 from any CPU, so a diagnostic printed while a user `write(2)` held the console was spliced into it; this was the aarch64 "lost console line", which looked like a lost byte but was a splice (no byte was lost, QEMU logged the mix; lane conloss: `[uartirq] rx-pending` damaged 2-5 lines of a 20000-line burst on TCG). `/proc/sysstat` carries the `uartdrop` counters.

### ACPI-only boot (`acpi=force`)

With `acpi=force` on the kernel command line the kernel ignores any DTB and takes the platform from the ACPI tables handed over by Limine (`boot/src/acpi_a64.rs`): MADT (GICD/GICC/GICR bases, GIC version, CPU list, ITS list feeds `its::set_acpi_bases`), GTDT (timer PPIs), SPCR (console UART; interface types 0x03, 0x0D and 0x0E are PL011, 16550 types use the MMIO 16550 backend, which is untested in QEMU), MCFG (single ECAM segment only) and FADT (PSCI conduit HVC/SMC). The runtime values reach `gic::set_platform`, `uart::set_platform` and `smp`. Without the flag the DTB path is unchanged. Test: `.claude/skills/run-leandros/a64acpitest.py` (QEMU virt + edk2, 7 checks). Open: multi-segment PCI.

### MSI / MSI-X through the GICv3 ITS

`arch/aarch64/src/its.rs` drives one ITS (frame from the MADT ITS entry, else the DTB `arm,gic-v3-its` node) after the allocator and KVA window exist (`a64_its_init` in `kernel/src/main.rs`). It programs the device and collection `GITS_BASER` tables, a command queue (MAPD/MAPC/MAPTI/INV/SYNC/DISCARD, issued synchronously), and the boot CPU's redistributor LPI tables (`GICR_PROPBASER`/`PENDBASER`, IDbits 13, 256 LPIs from INTID 8192). An LPI targets collection 0 = the boot CPU unless its driver names another one (`nvme.irqaff=1`). DeviceID = PCI RID (`bus<<8|dev<<3|func`) unless an IORT PCI root-complex ID mapping to an ITS group was found (`boot::acpi_a64::parse_iort`, `its::set_rid_map`). `drivers::irq` then allocates an LPI per vector (`request_msi`, `MsixTable::request`); the message address is `GITS_TRANSLATER` (ITS base + 0x10040) and the data is the EventID. `dispatch_line` routes INTIDs >= 8192 to the LPI table. `/proc/interrupts` lists registered sources (`ITS-MSI` for LPIs). Users: virtio-net RX (MSI-X, else INTx), NVMe I/O CQ with `nvme.msix=1` (completion stays polled; the vector only counts).

`gic.its=0` keeps INTx. Without an ITS (GICv2, rpi5/raspi4b builds, ITS init failure) nothing changes. A kernel entered by kexec that finds LPIs still enabled in the redistributor refuses the ITS and keeps INTx; `kexec_quiesce` disables the ITS and tries to clear EnableLPIs. Limits: one ITS, no GICv4. Test: `runtests.py aarch64 <tag> a64its` (`a64itstest.py`, QEMU TCG `its=on`). Real Graviton is unverified.

### GICv3 ITS and the return to user (December 2026)

- **ITS.** The ITS driver follows Linux's table setup: 64 KiB BASER pages are tried first, the Device table is two-level (indirect) with L2 pages allocated on demand, the command queue is 64 KiB and the collection table flat; `GICD_TYPER.num_LPIs` is honoured and the ITS is picked by its IORT group id. A boot-time interrupt self-test gates the ITS: a dead ITS makes drivers fall back to polling instead of waiting for an interrupt that never comes. Diagnostics are on request only: `its.sweep=1` (DeviceID sweep), `its.lab=1`, `its.diag2=1` (staged experiment), `gic.its.force=1` (use the ITS despite a failed self-test). The Graviton findings are in [../hardware/aws-ec2.md](../hardware/aws-ec2.md).
- **Stop FIQ** (`stop.fiq=1`, off by default): the stop of the other CPUs is SGI 1, which a CPU with interrupts masked does not take. On a GICv3 whose Group 0 belongs to the kernel, SGI 3 is a Group 0 interrupt and arrives as FIQ, which `daifset #2` does not mask. It goes only to the CPUs that did not answer SGI 1 (half a second is the longest wait for them, and a kexec stops CPU 0 the same way when another CPU makes the call) and it never returns, so it may land anywhere. The boot line is `[GIC] stop FIQ on`, or `off:` with the reason.
- **`ret_to_user`** skips the `TTBR0` write and local TLB flush when `TTBR0` already holds the target root, and on every return to EL1; `a64.retflush=1` restores the always-flush path (EL1: flush only). With `a64.zeroroot=1` it never writes `TTBR0`; `a64.retflush=1` then only flushes.

## Design decisions

### Detect the GIC version by behaviour, not by ID register

Covered above: both ID-register methods were measured to give the wrong answer or fault on one of the two configurations the code must run on. The `ARE` write-and-read-back is defined on both and harmless on both. The port was small because the kernel consumes only four interrupt sources and allocated no MSI at the time; the ITS came later ([see above](#msi--msi-x-through-the-gicv3-its)).

### Normal-NC for anything bulk, Device for registers

`WRITECOMBINE` and `NOCACHE` stay separate flags so a GPU blob can be uncached without turning a sound card's registers into speculatively readable Normal memory, and so the framebuffer gets combined bursts instead of millions of non-posted single stores per scroll.

## Limitations and open work

- **PAN is on** (`SCTLR_EL1.SPAN = 0`, so every exception entry sets `PSTATE.PAN`; `[MMU] PAN on (strict)`; `pan=audit|off` relax it, see [memory.md](memory.md#smepsmap-and-pan-are-on-uaccess-is-the-only-way-in)). PXN is set on every user page, so the kernel cannot execute user code.
- **MSI/MSI-X needs the ITS**: on GICv2, rpi5/raspi4b builds, or after an ITS init failure, `request_msi` and `MsixTable::enable` still return `Unsupported` and drivers stay on INTx (see the ITS section above).
- **No device identity pages in user roots** (2026-11-16): every TTBR0 root used to carry kernel-only identity mappings at the QEMU virt UART, GICD and GICC addresses, which silently shadowed a user mapping at the same address (a static ET_EXEC above 128 MiB, such as MAME, faulted for ever at `0x8010000`). The kernel reaches those devices through the HHDM alias, so the pages and the matching `mmap` reserved-range special case are gone; `execdev` pins it.
- AArch64 direct boot under HVF hangs (an upstream QEMU class); UEFI/Limine is the default under HVF ([boot.md](boot.md#limitations-and-open-work)).
- HVF constraint for drivers: if LLVM compiles an MMIO `read_volatile` into a writeback addressing form (`ldrb w8, [x19, #2]!`), the access traps with `ISV=0`, which HVF cannot emulate, and QEMU aborts with `Assertion isv failed`. virtio-input's config accessors use plain `ldrb`/`strb` asm for this reason; other drivers' `read_volatile` MMIO has the same latent exposure whenever codegen picks a writeback form ([hardware/virtual-machines.md](../hardware/virtual-machines.md)).

## Code and tests

Code: [arch/aarch64/src](../../arch/aarch64/src), the entry in [kernel/src/entry_aarch64.s](../../kernel/src/entry_aarch64.s), and the context switch in [sched/src/context.rs](../../sched/src/context.rs).

Tests: the whole `regress` suite on HVF (GICv3) and on TCG with `LEANDROS_QEMU_EXTRA="-machine virt,gic-version=2"` (the GICv2 control; QEMU merges duplicate `-machine` options, last wins); `LEANDROS_SMP=20` exercises MPIDRs above `0xF`, and `-machine acpi=off` the device-tree enumeration path; `memtest`, `forktest` and `uptrtest` exercise EL0 and EL1 fault paths; `ktest=msi` with QEMU's `edu` device covers the INTx path (GIC INTID 37). The FP/SIMD clobber had a dedicated reproducer that loads `q0`–`q31`, touches a cold file-backed page and diffs the registers; any change to the trap path should repeat that check. Boot lines to look for: `[ARCH] MAIR_EL1 before=… after=…`, `[GIC] … -> GICv3`, `[SMP] …`.

## See also

- [arch-x86_64.md](arch-x86_64.md) — the other architecture
- [boot.md](boot.md) — `entry_aarch64.s`, EL drops, the early page tables
- [scheduler.md](scheduler.md) — context switch and FP/SIMD policy
- [hardware/virtual-machines.md](../hardware/virtual-machines.md) — QEMU machines, HVF, GICv3
- [hardware/raspberry-pi-5.md](../hardware/raspberry-pi-5.md) — the GIC-400 board
- [kvm.md](kvm.md) — the EL2/VHE host, `/dev/kvm`, the in-kernel vGIC
