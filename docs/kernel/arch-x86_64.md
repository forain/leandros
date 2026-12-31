# x86-64 architecture support

The `arch-x86_64` crate is everything the kernel needs from an x86-64 CPU: per-CPU GDT/TSS and the IDT, the local APIC (xAPIC or x2APIC) and IOAPICs, the SYSCALL entry with per-CPU kernel stacks, the PAT set up identically on every CPU, TSC calibration and the APIC timer, SMP start-up with dense CPU indices, targeted TLB shootdowns, and the dynamic interrupt vectors behind MSI and MSI-X. It runs under QEMU (TCG, KVM), on Intel and AMD PCs and on AWS Nitro.

## Overview

| Area | File |
|---|---|
| Init order | [arch/x86_64/src/lib.rs](../../arch/x86_64/src/lib.rs) |
| GDT, per-CPU TSS, IST stacks | [arch/x86_64/src/gdt.rs](../../arch/x86_64/src/gdt.rs) |
| IDT, exception and IRQ stubs, fault → signal | [arch/x86_64/src/idt.rs](../../arch/x86_64/src/idt.rs) |
| SYSCALL entry, per-CPU block | [arch/x86_64/src/syscall.rs](../../arch/x86_64/src/syscall.rs) |
| Local APIC, x2APIC, IPIs, paravirtual EOI | [arch/x86_64/src/apic.rs](../../arch/x86_64/src/apic.rs), [pveoi.rs](../../arch/x86_64/src/pveoi.rs) |
| CPU enumeration (MADT), APIC ID ↔ index | [arch/x86_64/src/cpus.rs](../../arch/x86_64/src/cpus.rs) |
| Trampoline and start-up of secondary CPUs | [arch/x86_64/src/smp.rs](../../arch/x86_64/src/smp.rs) |
| Page tables, PAT, TLB shootdown | [arch/x86_64/src/paging.rs](../../arch/x86_64/src/paging.rs) |
| APIC timer, TSC frequency, monotonic clock, pvclock | [arch/x86_64/src/timer.rs](../../arch/x86_64/src/timer.rs), [pvclock.rs](../../arch/x86_64/src/pvclock.rs) |
| Idle states | [arch/x86_64/src/cpuidle.rs](../../arch/x86_64/src/cpuidle.rs), `teo.rs`; see [scheduler.md](scheduler.md) |
| IOAPIC, 8259 masking, PS/2 keyboard, RTC, ACPI power, S3, AMD-Vi | `ioapic.rs`, `pic.rs`, `keyboard.rs`, `rtc.rs`, `power.rs`, `s3.rs`, `amdvi.rs` |
| Kernel target | [targets/x86_64-unknown-kernel.json](../../targets/x86_64-unknown-kernel.json) (code model `kernel`, red zone disabled, soft-float) |

Fixed vectors: 0–31 exceptions, **32** the timer, **33** the PS/2 keyboard (IOAPIC IRQ 1), **0x40** the reschedule IPI, **0xFB** the cross-CPU MSR call, **0xFC** the KVM vCPU kick, **0xFD** the TLB-shootdown IPI, **0xFF** spurious. Every other vector 0x21–0xEF is a dynamic device vector.

## How it works

### Init order

`arch_x86_64::init` (called from `kernel_main` after `mm::init_with_map`, see [boot.md](boot.md#kernel_main-in-order)):

1. `paging::init_pat_bsp()`: first, before anything is mapped ([PAT](#pat-identical-on-every-cpu)).
2. `gdt::init`, `idt::init`, the COM1 FIFO.
3. `enable_sse`: clear `CR0.EM`/`CR0.TS`, **set `CR0.WP`**, set `CR4.OSFXSR`, `CR4.OSXMMEXCPT`, `CR4.FSGSBASE`, and SMEP, SMAP and AVX when CPUID reports them.
4. Map the LAPIC page (Limine does not map MMIO in the HHDM) and the framebuffer write-combining.
5. `cpus::discover` (MADT) **before** `apic::init`, because the APIC mode depends on the IDs found and the boot CPU's dense index must exist first.
6. `apic::init`, the IOAPICs (IRQ 1 → the boot CPU's APIC ID, vector 33), `timer::init`, `syscall::init`.
7. Record the boot CR3 as the canonical kernel root. Every CPU reloads it after running a task, so a freed task root is never left loaded.
8. `smp::smp_init`: last, because the other CPUs inherit everything above.

### GDT, TSS and the IDT

Each CPU has its own GDT and its own TSS; a shared TSS would make CPUs overwrite each other's `RSP0`. The selector layout is fixed by SYSCALL/SYSRET: `0x08` kernel code, `0x10` kernel data, `0x18` user data, `0x20` user code, `0x28` the 16-byte TSS descriptor.

Three vectors run on per-CPU IST stacks instead of the interrupted stack, so the handler has a good stack even inside the SYSCALL entry window (ring 0 on the user's RSP) or after a kernel stack overflow:

| Vector | IST | Stack |
|---|---|---|
| `#DF` | 1 | 8 KiB |
| NMI | 2 | 16 KiB (it also carries a kexec started from another CPU) |
| `#MC` | 3 | 8 KiB |

They have no guard pages; the lowest word of each holds a canary that the NMI handler checks on every exit. A fatal kernel-mode exception ends in `kernel_fatal` ([boot.md](boot.md#panic-and-fatal-kernel-faults)).

User-mode CPU exceptions become the signal Linux would send, with a filled-in `siginfo` (`#DE` → `SIGFPE`/`FPE_INTDIV`, `#PF` → `SIGSEGV` with `SEGV_MAPERR`/`SEGV_ACCERR` or `SIGBUS`/`BUS_ADRERR` past EOF, `#UD` → `SIGILL`, …), delivered through `exit_group_signal` when unhandled, so the whole thread group dies and `waitpid` reports `WIFSIGNALED` ([signals.md](signals.md)). A kernel-mode `#PF` on a user address is first serviced as a demand fault; if it cannot be, the `uaccess` fixup table is consulted ([memory.md](memory.md)); otherwise the task is killed with `SIGSEGV`.

### SYSCALL entry and per-CPU stacks

Each CPU has a per-CPU block reached through GS: the kernel stack top at `gs:0`, the saved user RSP at `gs:8`, the dense CPU index at `gs:16`. `syscall_entry` executes `swapgs`, saves the user RSP, loads the kernel stack, builds a `UserFrame` and calls `syscall_dispatch` with the System V ABI and a 16-byte-aligned stack. No shared state is touched between entry and the stack switch. `set_syscall_stack` updates the current CPU's slot on every context switch.

- **GS.** `GS_BASE` is the CPU's block throughout ring 0, so `arch_cpu_id()` is one load from `gs:[16]`. NMI, `#MC` and `#DF` can land in the windows that run with the user's GS and use `arch_cpu_id_paranoid` (`RDTSCP`/`IA32_TSC_AUX`, seeded per CPU in `apic::init`, else the LAPIC ID). `KERNEL_GS_BASE` holds the running task's user GS base meanwhile: entry and exit are one `swapgs` each, and `cpu_switch_to` saves and loads it with the task (`CpuContext::gs_base`), as Linux does. A base set with `wrgsbase` is kept like one set with `arch_prctl`, also over a suspend to RAM. Ask `sched::context::current_gs_base`.
- **FS.** The context switch reads and writes the FS base with `RDFSBASE`/`WRFSBASE` (no serializing MSR write). A non-canonical base faults at the load and is replaced by 0.
- **`FMASK`** clears `IF` (the kernel enters a system call with interrupts masked), `DF` (LLVM lowers struct copies to `rep movsq`, which with `DF=1` copies downward), `TF`, `NT` and `AC`. `EFER.SCE` and `EFER.NXE` are set per CPU.
- **Exit.** The return uses `sysretq` (`x86.sysret=0` falls back to `iretq`). A non-canonical user RIP never reaches `sysretq`/`iretq`: the task takes `SIGSEGV` instead (a forged `sigreturn` context, a bad handler address). The check is the last step of the return, and as on Linux no mapping covers the last page below 2^47 (`mm::vmm::USER_VA_END`). Every other return to ring 3 ends at one `iretq` (`iretq_to_user`); if the CPU refuses the frame there, the fault becomes the program's own `SIGSEGV`. The STAR user selector base carries RPL 3, so `sysret` leaves `SS = 0x1B` on AMD.

The entry assembly uses deliberate shortcuts (it trusts the live `rax` for the return value instead of reloading the saved slot), so **any edit to it must be verified by a real interactive round trip**, not just a boot: a clobbered `rax` can pass boot, `exec` and several `write`s and then hang the first interactive `read()`. The workflow is in [development/debugging.md](../development/debugging.md).

### SMEP, SMAP and `CR0.WP`

`CR4.SMEP` and `CR4.SMAP` are set on every CPU when CPUID leaf 7 reports them. `stac`/`clac` bracket every `sched::uaccess` copy and `UserAccess` window, and `pan=strict|audit|off` (default `strict`) picks panic, log-and-allow, or off ([memory.md](memory.md)). `CR0.WP` is set on every CPU, so kernel stores honour read-only and copy-on-write user pages.

### APIC and x2APIC

`apic::init` masks the 8259 PICs, enables the LAPIC through `IA32_APIC_BASE` and the spurious-vector register, and seeds `IA32_TSC_AUX` with the CPU's dense index. Register access switches to the x2APIC MSRs when the firmware handed over in x2APIC mode, when an enabled CPU has an ID above 254, or when the kernel runs under a hypervisor and CPUID offers x2APIC (`apic.x2apic=0` turns the last off). The boot CPU decides and every other CPU follows; a CPU that the firmware left in x2APIC mode while the boot CPU runs xAPIC is taken back through the disabled state (OVMF does this with more than 255 vCPUs). In x2APIC mode the ICR is the single MSR `0x830`, preceded by `mfence; lfence` because x2APIC ICR writes are not serialising.

`send_ipi` takes a dense index and translates it to the APIC ID; the xAPIC two-register sequence runs with interrupts masked, so an interrupt handler that sends its own IPI in between cannot retarget it.

- **Paravirtual EOI under KVM** ([pveoi.rs](../../arch/x86_64/src/pveoi.rs)). On a host without a virtualised APIC every end-of-interrupt is a VM exit. Each CPU gives KVM a word (`MSR_KVM_PV_EOI_EN`); when the host set its bit, `apic::eoi` clears it and skips the write. `pveoi=0` turns it off; the boot log says `KVM paravirtual EOI on`. The word is taken back on kexec, reboot and panic together with the kvmclock and steal-time records; the boot CPU's clock and steal-time records are registered again after a suspend.
- **IOAPICs.** Every IOAPIC of the MADT is brought up with its GSI base, interrupt source overrides and NMI sources, all pins masked at init. AMD-Vi is detected from the IVRS table (`amdvi.off=1` skips it).

### SMP start-up and x2APIC IDs

CPUs come from the ACPI MADT (Local APIC and Local x2APIC entries with Enabled set, deduplicated; disabled and hot-plug entries are counted, never started). The trampoline is copied to physical page `0x7000` (kept out of the buddy allocator with the rest of the first megabyte); its GDT sits at `+0xE00`, and a size check refuses SMP rather than let code and GDT overlap.

Start-up is **targeted**: INIT to every target, one 10 ms wait, then per CPU publish its stack and APIC ID, SIPI, ~200 µs, SIPI, and wait for it to count itself online. The trampoline computes its own APIC ID from CPUID (leaf 0xB, else leaf 1) and claims the parameter block with `lock cmpxchg` only if the published ID is its own; the boot CPU fences off a non-responder with the same `cmpxchg`, so a late riser parks in `cli; hlt` instead of sharing the next CPU's stack. The trampoline enables `EFER.NXE` together with `LME`, because NX bits in the page tables are reserved until then.

In `sched_ap_entry` each CPU adopts the boot CPU's PAT first, then runs the same `enable_sse` (which sets `CR0.WP`, SMEP and SMAP), then initialises its APIC, GDT/TSS, SYSCALL MSRs and local timer, and parks until the scheduler opens.

SMT topology (`arch_core_of`) is derived from the APIC ID shifted by the SMT width from CPUID, so the idle-CPU picker can prefer a whole idle core. Dense CPU indices and idle states (HLT, or MWAIT C-states on request) are in [scheduler.md](scheduler.md).

### PAT, identical on every CPU

`PageFlags::WRITECOMBINE` must mean write-combining. `IA32_PAT` is per logical processor, and a CPU leaves INIT/SIPI with the reset PAT.

- **Slot PA5**, selected by a leaf PTE with `PAT=1, PCD=0, PWT=1`. Limine 11.4.1 programs `IA32_PAT` itself, to `0x0000_0105_0007_0406` (PA4 = WP, **PA5 = WC**), and its own framebuffer mapping uses PA5; the direct-boot path leaves the reset PAT. The boot CPU's write changes byte 5 only, which is value-identical under Limine (so it cannot reinterpret a live translation) and changes an unused slot on direct boot. Linux's choice, PA1, was rejected: PA1 is selected by `PWT` alone, and the kernel inherits Limine's page tables, so an inherited write-through mapping could silently become WC.
- **Every other CPU adopts the boot CPU's whole 64-bit PAT**, as the first statement of `sched_ap_entry`. Otherwise Limine's framebuffer mapping would be WC on one CPU and WT on the others, the same physical lines under two memory types, which the SDM leaves undefined.
- **Change protocol:** interrupts off, `CR4.PGE` off, `wbinvd`, `wrmsr`, `wbinvd`, `mov cr3, cr3`, restore. The no-fill-cache-mode step (`CR0.CD`) is omitted: no slot that changes has a live user at that instant, and under KVM `CR0.CD` is an MMU-wide event.
- **Fallback:** if the CPU does not confirm WC (`wc=0`), `WRITECOMBINE` maps as PCD (UC-), never WB.
- **The PAT bit is bit 7 in a 4 KiB PTE and bit 12 in a 2 MiB PDE.** `map_4k` only writes leaves at the PT level, and `ensure_table` masks intermediate entries to `PRESENT|WRITABLE|USER`, so the PAT bit cannot leak into a level where bit 7 means "huge page".

The boot line is `[ARCH] IA32_PAT before=… after=… wc=1`. WC is about 100 times faster than UC- for a 1 MiB copy into a host-visible virtio-gpu blob; only buffers the host asks to be uncached take that path. The console's use of WC is in [graphics/console.md](../graphics/console.md).

### TLB shootdown

`LOADED_ROOT[cpu]` is published at every CR3 write, ordered against the PTE store by a fence. `arch_tlb_flush_range(root, va, pages)` does a local `invlpg` and sends vector 0xFD **only to CPUs that have `root` loaded**: none at all for a single-threaded process. In x2APIC mode one ICR write reaches a whole cluster of targets, or all other CPUs at once (`tlb.ipicast=0` sends one per CPU). Acknowledgements are per-CPU flush generations, not a global lock. The initiator's wait is bounded (200 000 spins), and memory is given back only after every CPU has acknowledged the flush. Every interrupt-masked spin loop in the kernel (on an address space's `busy` flag, on a tracked lock, or waiting for an acknowledgement) services pending flushes itself, because a target that spins with interrupts masked would otherwise never take the IPI. What is freed when, and the deferred list, is in [memory.md](memory.md).

### Timer and TSC

The LAPIC timer gives each CPU a 100 Hz tick on an absolute TSC grid, plus one-shot countdowns for the per-CPU deadline timer. Under a hypervisor that offers it, the TSC-deadline timer is used instead (`timer.tscdeadline=0` turns it off).

`timer::init` resolves the TSC frequency once, in this order of preference, and prints it as `[TSC] <MHz> (<source>)`:

1. the hypervisor timing leaf `0x40000010`;
2. CPUID `0x15` with the crystal enumerated;
3. CPUID `0x15` × `0x16` with the implied crystal snapped to a standard part;
4. the KVM pvclock (`kvmclock`), when no leaf states the frequency;
5. a PIT channel-2 measurement (three 10 ms windows, shortest kept, each bounded so a board without an 8254 cannot hang the boot).

A stated value wins when the PIT agrees within 5 %; otherwise the measurement wins. The PIT is optional (QEMU `pit=off`, AWS Nitro; suite `nitrox86`). The LAPIC timer is calibrated against the TSC, with a 625 MHz default only when no TSC source exists. Every kernel clock derives from this frequency ([time.md](time.md)).

**A stalled mode flip must not kill the tick.** `program_periodic` writes the LAPIC initial count, flips the LVT from one-shot to periodic, and writes the count again, because a vCPU stall between the first write and the flip leaves an expired one-shot that KVM does not restart. `check_alive` recovers a periodic or TSC-deadline CPU that has been silent for 4 ticks and ignores a stale one-shot deadline. Per-CPU tick counts and recoveries are in `/proc/leandros_timer`; `timer.dead_delay` and `timer.fixmask` are debug options.

### Serial console

- **COM1 receive trigger level.** `serial` programs the 16550 FIFO control register for a 14-byte RX trigger. With the firmware's 1-byte level QEMU delivers one byte per host main-loop pass, and a long typed line arrives slower than a test harness types it. Received bytes and timer/UART interrupt counts appear under `timerstat` in `/proc/stat`, which tells a stall from a lost interrupt.
- **Lines are staged and written whole** (kernel/src/main.rs, both architectures). The console stages each line per CPU and writes it to the UART and the persistent log under one hold of the console lock. The stage holds 2048 bytes (`STAGE_CAP`); only a longer line is cut. Interrupts stay off across a line while it is staged, with a window after each newline and after every 256 bytes without one. A line whose newline the UART dropped is ended before the next write, so two lines never fuse. The task-context drain uses the patient UART `putc`; only interrupt handlers, boot and the panic path use the non-blocking one.

### Interrupt vectors, MSI and MSI-X

Every vector 0x21–0xEF except 0x40 enters a 16-byte stub, `push v; jmp irq_dyn_common`, which saves caller-saved registers, does `swapgs` for an interrupt from ring 3, and calls `irq_dyn_dispatch(v)`: **EOI first, centrally**, then `irq_enter` → handler → `irq_exit`. Vectors are allocated from 0x41 upward (`drivers::irq::alloc_vector`); an unregistered vector is counted and logged once. MSI messages target the LAPIC window `0xFEE0_0000` with the **boot CPU's** APIC ID, fixed delivery, edge; a boot-CPU APIC ID above 255 is refused because it would need interrupt remapping. `MsixTable` programs per-entry vectors and masks. Driver-facing API: [hardware/drivers.md](../hardware/drivers.md).

### PS/2 keyboard

The i8042 is probed (and ruled out when the FADT says there is none) before IRQ 1 is trusted, and checked again after the xHCI BIOS hand-off ends the firmware's USB legacy emulation, because a real PC's "i8042" may be nothing but that emulation. See [input.md](../input.md) and [hardware/pc.md](../hardware/pc.md).

### FXSAVE plus AVX upper halves

Context switches save the 512-byte `FXSAVE64` area. When CPUID reports XSAVE, AVX and XCR0 support for x87|SSE|AVX, `enable_sse` (every CPU, and S3 resume) sets `CR4.OSXSAVE` and `XCR0 = 7`. The upper 128 bits of YMM0-15 do not go through XSAVE: `cpu_switch_to` stores them in `CpuContext::ymmh` with `vextractf128` and restores them with `vinsertf128` after the `fxrstor64`; signal frames carry them at offset 1480 (after the FXSAVE area). AVX-512 and XSAVE-managed extended state are never enabled. Tests: sigtest `avx_enabled_when_cpu_has_it`, `avx_upper_halves_survive_signal_and_switch`.

`memcpy`/`memset` of up to 128 bytes use plain moves instead of `rep movs`/`stos`, and `memcmp` compares word-wise.

## Design decisions

<a id="arch_cpu_id-through-rdtscp-not-the-lapic"></a>
### The CPU index never comes from the LAPIC

`current_pid()` calls `arch_cpu_id()` on every system-call path. Reading the LAPIC ID over uncacheable MMIO cost about 100 ns per call and an eighth of all guest CPU time on a desktop. The index is one load from the per-CPU block through GS; `RDTSCP` serves the paths that cannot trust GS.

### MADT enumeration, not Limine's MP feature

Limine can start the other CPUs itself. The kernel does not request that: Limine's stacks and info structures live in bootloader-reclaimable memory, and the MADT path also serves the multiboot2/PVH entry. No MADT means uniprocessor, never a broadcast INIT/SIPI.

## Limitations and open work

- No AVX-512 or XSAVE-managed state; ptrace and core dumps expose only the FXSAVE area.
- MSI always targets the boot CPU; no interrupt affinity, no multi-vector MSI (MSI-X has per-entry vectors). Legacy INTx (`IrqSource::Line`) returns `Unsupported`: there is no ACPI `_PRT` parser.
- More than 64 CPUs would need a wider shootdown acknowledgement mask. Firmware-enabled x2APIC on the *boot CPU* is handled by code but has not been exercised.
- The CPUID `0x15`/`0x16` paths on bare metal are unverified on real hardware.

## Code and tests

Code: [arch/x86_64/src](../../arch/x86_64/src).

| Test | Covers |
|---|---|
| `uptrtest` | kernel stores to copy-on-write and read-only pages, `EFAULT` fixups |
| `forktest`, `memtest` | shootdowns, copy-on-write |
| `privtest` (`kernel_smap_traps_raw_access`, `kernel_smep_refuses_user_code`, …) | SMEP/SMAP |
| `timertest` `clock_monotonic_tsc_scale` | raw `rdtsc` over ~300 ms of `CLOCK_MONOTONIC` matches `cpu MHz` within 1 % |
| `ktest=msi` with QEMU's `edu` device and a second `virtio-rng-pci` | MSI; MSI-X deliver, mask and pending, unmask |
| `regress` under a sparse topology (`LEANDROS_SMP=6,sockets=2,cores=3`) | dense CPU indices |
| suite `nitrox86` | no PIT, kvmclock |
| `zen4boot` | a 32-CPU `-cpu host` KVM boot (xAPIC and x2APIC, NVMe, xHCI and HDA probes), see [hardware/pc.md](../hardware/pc.md) |

Boot lines to check: `[ARCH] IA32_PAT … wc=1`, `[TSC] …`, `[SMP] …`.

## See also

- [arch-aarch64.md](arch-aarch64.md): the other architecture
- [scheduler.md](scheduler.md): dense CPU indices, IPIs, idle states, the watchdog
- [memory.md](memory.md): page tables, cache types, shootdowns
- [hardware/pc.md](../hardware/pc.md): real PCs
- [graphics/console.md](../graphics/console.md): the write-combining framebuffer console
