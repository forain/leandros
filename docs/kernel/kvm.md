# KVM

LeandrOS can host virtual machines on AArch64 and, since December 2026, on x86-64 with AMD SVM, through `/dev/kvm`, with the Linux KVM ioctl ABI. The point is compatibility: an unmodified QEMU (`-accel kvm`) boots a Linux guest on a LeandrOS host, on the QEMU `virt` machine under TCG and on a real Raspberry Pi 5. On x86-64 the default kernel is built with it (`x86_64_defconfig`). On AArch64 it is **off by default**: the shipped kernels are not built with it, they drop to EL1 at boot, and there is no `/dev/kvm` in them. The sections below describe AArch64 unless they name x86-64.

## Overview

| Piece | Where |
|---|---|
| Kconfig `KVM` (tristate, default `n`; AArch64 and x86-64), Cargo feature `drv-kvm`; the hidden `KVM_HOST` is set for `y` or `m` and keeps the EL2/VHE substrate built in | [Kconfig](../../Kconfig), [configs/kvm.config](../../configs/kvm.config) |
| `/dev/kvm`, VM and vCPU fds, memslots, stage-2 faults, dirty logging, MTE, irqfd/ioeventfd, the `KVM_RUN` loop | [kernel/src/kvm/](../../kernel/src/kvm) |
| ABI constants and capability answers, stage-2 tables, VMID allocator, ESR decode, PSCI, MMIO, dirty ring logic, Spectre-BHB choice (pure, host-tested) | [kvm/src/](../../kvm/src) |
| In-kernel vGIC: GICv3 distributor/redistributor/CPU interface, ITS, and the GICv2 distributor | [kvm/src/vgic/](../../kvm/src/vgic) |
| World switch, EL2 vectors, vCPU context, physical vGIC (ICH/GICH) access, TLBI | [arch/aarch64/src/kvm/](../../arch/aarch64/src/kvm) |
| EL2 hypervisor stub (kexec hand-over of EL2) | [arch/aarch64/src/el2stub.s](../../arch/aarch64/src/el2stub.s), [arch/aarch64/src/hyp.rs](../../arch/aarch64/src/hyp.rs) |
| Test guest and ioctl exerciser | [userland/kvmtest](../../userland/kvmtest) |

**The host runs at EL2.** With `KVM=y` the BSP and every AP stay at EL2 with `HCR_EL2 = RW|TGE|E2H` (VHE) instead of dropping to EL1; the kernel's own code is unchanged, E2H redirects its EL1 system-register accesses to the EL2 registers. The details of the entry paths (Limine at EL2 with E2H already set, direct boot with the MMU off, a CPU without VHE falling back to the EL1 drop) are in [boot.md](boot.md#el2--vhe-kvm-builds-only). The boot log prints `[el] running at EL2 (VHE)` and then `[KVM] /dev/kvm registered (EL2/VHE host)`. The host tick moves from the virtual timer to the EL2 physical timer (CNTHP, INTID 26).

## How it works

### Objects and fds

`/dev/kvm` answers `KVM_GET_API_VERSION`, `KVM_CHECK_EXTENSION`, `KVM_GET_VCPU_MMAP_SIZE` and `KVM_CREATE_VM`. A VM, a vCPU and an in-kernel device (`KVM_CREATE_DEVICE`) are each an fd whose id is registered in a table (`OBJS` in `kernel/src/kvm/mod.rs`); `dup` and close adjust a reference count through VFS hooks and the last close drops the object. Limits: 8 vCPUs per VM (`KVM_MAX_VCPUS`), 32 memslots (`KVM_NR_MEMSLOTS`), 4096 GSI routes, an IPA space of `min(PARange, 44)` bits (`KVM_CAP_ARM_VM_IPA_SIZE`). `KVM_GET_STATS_FD` answers `ENOTTY`, which QEMU tolerates.

The kernel glue is split behind small traits (`kernel/src/kvm/iface.rs`: `ArchBackend`, `VgicBackend`, the run and kick functions) so the pure logic in the `kvm` crate can be tested on the host: `cd kvm/host-tests && cargo test --target x86_64-unknown-linux-gnu`.

### Guest memory and stage 2

`KVM_SET_USER_MEMORY_REGION` registers a host virtual range as a memslot (`KVM_MEM_READONLY` and `KVM_MEM_LOG_DIRTY_PAGES` are supported). The stage-2 tables are built lazily on faults: a guest access that faults to EL2 is resolved by `AddressSpace::pin_user_page` on the backing host page and mapped as a 4 KiB stage-2 leaf (there are no stage-2 block mappings, so nothing is split later). A range-invalidate hook in `mm` (`memslot::invalidate`) drops the stage-2 entries when the host range is unmapped, protected or zapped; `MADV_DONTFORK` on the guest RAM keeps it out of a `fork` child ([memory.md](memory.md#copy-on-write-fork)). VMIDs are allocated per vCPU entry with Linux-style generations: there is no limit on live VMs, and a running VMID survives any number of rollovers.

**Large pages (x86_64, `kvm.large_pages=on`, default off).** A fault in a slot whose guest and host addresses agree modulo 2 MiB tries to map the whole 2 MiB with one nested-table entry (`Vm::fault_block`). The host side is `AddressSpace::pin_user_block`: private anonymous memory of the VMM, either untouched, which then gets one order-9 block, or already lying in one. The host's own page table keeps 4 KiB entries. Everything else (shared or file memory, a process that forked, spread pages, little free memory) is mapped page by page as without the option. A block is never split: when the host takes back one page of it, or the guest writes to it under a dirty log, the entry is dropped and the guest faults again for what it uses. Slots that are read-only or have a dirty log get no blocks, and a range that already has pages mapped gets none until they are unmapped. The cost is memory: the first touch takes 2 MiB. `kvmtest largepages` tests both settings.

**System management mode (x86_64, `kvm.smm=on`, default off).** With the option `KVM_CAP_X86_SMM` is 1 and `KVM_CAP_MULTI_ADDRESS_SPACE` is 2, so QEMU's `smm=on` machines keep their SMRAM in address space 1. An SMI (`KVM_SMI`, or a LAPIC message) writes the AMD64 save area at `SMBASE + 0xFE00` of that address space and starts the handler at `SMBASE + 0x8000`; `RSM` reads it back (`kvm/src/x86/smm.rs`). The save area is guest memory: a state no CPU can be in is a shutdown. Address space 1 is a second `Vm` object behind the VM (`kernel/src/kvm/x86/smm.rs`) with its own slots, nested tables and dirty log, and a vCPU uses it only while it is in SMM. The kvmclock record always goes to the normal address space. INIT and NMIs wait until `RSM`. The 32-bit save-area layout is not offered, and a VM with SMM has no dirty ring. Without the option SMIs are dropped, as by a Linux kernel without `CONFIG_KVM_SMM`.

**Stage-2 faults.** A permission fault on a mapped leaf either upgrades it in place or, for a read-only leaf whose frame may be CoW-shared, drops it and pins the page again for writing. The faulting IPA of a stage-2 permission fault is taken from `AT S1E1R` in `switch.s`, not from `HPFAR_EL2`: on Cortex-A76 (the Pi 5) `HPFAR_EL2` is stale for a permission fault outside a stage-1 walk, as Linux `__get_fault_info` handles it.

**Faults during the guest's own stage-1 walk (S1PTW).** The hardware walker may update the descriptor (access flag, dirty state), so such a fault counts as a **write** and never as an instruction fetch (`kvm::esr::fault_access`). The rules for a `KVM_MEM_READONLY` slot follow Linux: a translation fault during a walk maps the page read-only, a permission fault (the walker's write-back into a table the guest placed in read-only memory) injects a synchronous external data abort into the guest (`FaultErr::RoS1ptw`, `inject::dabt_esr`, as `kvm_inject_dabt`). `ID_AA64MMFR1.HAFDBS` is shown to guests as the host reports it, so a guest may turn on `TCR.HA/HD`; keep the S1PTW-as-write rule in mind for any new stage-2 fault path.

### The run loop

`KVM_RUN` (`kernel/src/kvm/aarch64/run.rs`) enters the guest with the world switch and handles exits in the calling task: MMIO (`KVM_EXIT_MMIO`, with the `kvm_run` page mapped from the vCPU fd), WFI (the vCPU blocks until an interrupt), PSCI calls (CPU_ON, CPU_OFF, SYSTEM_OFF/RESET reach userspace as `KVM_EXIT_SYSTEM_EVENT`), system-register traps, and stage-2 faults. `KVM_CAP_IMMEDIATE_EXIT` and a signal kick (`kick.rs`) bring a blocked or running vCPU back to userspace with `KVM_EXIT_INTR`; `KVM_SET_SIGNAL_MASK` is accepted and ignored because QEMU kicks with `immediate_exit`. Registers are exposed through `KVM_GET/SET_ONE_REG` and `KVM_GET_REG_LIST`; `KVM_ARM_PREFERRED_TARGET` is the generic ARMv8 target. Exits are counted per vCPU for tests (private `KVM_LEANDROS_VCPU_EXITS`).

**What the guest never reaches.** The PMU, SPE, trace, AMU, RAS error records, LORegions and the PAuth keys belong to the host: `HCR_EL2`, `MDCR_EL2` and `CPTR_EL2` (constants in `kvm/src/hw.rs`, repeated in `switch.s`; a host test compares them) trap the registers, the ID registers hide them, and an access is an UNDEFINED exception in the guest. An exception class the exit code does not know is also UNDEFINED in the guest, not an error of `KVM_RUN`. A stage-2 abort with an external or an unsupported status code never reaches the memslot code. When a different vCPU of the same VM runs on a CPU, the VM's stage-1 TLB entries of that CPU are flushed first, because the vCPUs share the VMID but not their ASIDs.

**The virtual timer.** The guest's CNTV is multiplexed on the host's. While its output is already delivered and the timer interrupt (PPI 27) is masked, `timer::load` arms a 1 ms host one-shot, so a re-expiry that happens mid-run exits within about 1 ms instead of waiting for the next 10 ms host tick. `CNTVOFF` is VM-wide: setting `TIMER_CNT` moves every vCPU. `TIMER_CTL` reports `ISTATUS` computed on read and masks it on write.

**Debug knobs** (boot command line, off by default): `kvm.debug_dump=1` prints a `[KVM] dump` line per vCPU every 20 s with PC, PSTATE and the vtimer/vGIC state, and `kvm.wfi_cap_ms=N` caps a blocking WFI at N ms.

**Spectre-BHB on guest exit** is chosen per CPU, like Linux, from that CPU's own MIDR and ID registers on its first guest entry (`kvm::bhb::select`, `PerCpu`): nothing when `ECBHB` or `CSV2 = 3`, `CLRBHB` when present, a branch-history loop (k = 24, 32, 38 or 132 by core) otherwise, or the SMCCC `WORKAROUND_3` call. The choice is logged once as `[KVM] Spectre-BHB: ...`.

### Interrupts: the in-kernel vGIC

`KVM_CREATE_DEVICE` creates an in-kernel interrupt controller: **GICv3** (distributor, redistributors, CPU interface, optionally an **ITS**) or **GICv2** (on hardware with a GIC-400: the GICH, GICV and maintenance interrupt come from the ACPI MADT or the device tree, with the Pi 5 values as a fallback, and the GICV frame is mapped into stage 2). `KVM_IRQ_LINE`, `KVM_IRQFD` (with `resamplefd`, level-triggered resample) and `KVM_IOEVENTFD` are supported, as are `KVM_SET_GSI_ROUTING` and `KVM_SIGNAL_MSI`/MSI irqfds when the vGIC has an ITS. The SGI registers (`ICC_SGI1R` and friends) trap through `HCR_EL2.IMO`. The vGIC is sized by the highest vCPU id at `KVM_DEV_ARM_VGIC_CTRL_INIT`; creating a vCPU afterwards is `EBUSY`, as on Linux.

**ITS.** The ITS keeps the Linux behaviour for the corner cases: an MSI to an unmapped collection does not latch, `KVM_SIGNAL_MSI` returns `EBUSY` when the ITS is disabled or LPIs are off at the redistributor, translation-frame reads return 0, a CPU write to `GITS_TRANSLATER` is RAZ/WI, `GITS_TYPER.PTA` is 0 and there is no vLPI/GICv4. A write to the ITS tables made by the kernel on behalf of a running vCPU (command processing after a `GITS_CWRITER` write) is recorded in that vCPU's dirty ring, not only in the bitmap.

Guest memory for the vGIC can fault and wait for a disk, so it is never touched with the vGIC spin lock held. The ITS operations work on a `VgicCell` (`kvm::vgic::its`): one `with` call is one critical section, and memory is read or written only between two of them. A sleeping lock (`VmArch::its_lock`, Linux `its_lock` and `cmd_lock`) serializes register writes, queue passes, table save and restore, and the read of the pending tables after `GICR_CTLR.EnableLPIs`; the order is `its_lock`, then the vGIC lock.

The work on the command queue is limited: a pass over the queue ends after `ITS_PASS_WORK` units (an `INVALL` costs one unit per mapped LPI) and the run loop starts the next pass after a signal and reschedule check; at most `MAX_ITES` events can be mapped (further `MAPTI` commands are ignored); a queue that cannot be read stops until the next `GITS_CWRITER` write; `GITS_CREADR` is read-only for the guest; and `RESTORE_TABLES` gives up with `EINVAL` after `RESTORE_MAX_ITES_READ` entries.

**Save and restore (migration).** The vGIC device implements the register-attribute interface QEMU uses, including `KVM_DEV_ARM_ITS_SAVE_TABLES`/`RESTORE_TABLES` (ABI revision 0, flat and two-level tables), `SAVE_PENDING_TABLES`, and the CPU-interface state (`ICC_PMR/BPR/IGRPEN/CTLR/AP*R`, GICv2 `GICC_*`) which is read from and written to the real `ICH_VMCR`/`AP0R`/`AP1R` (`GICH_VMCR`/`APR`) registers, not a shadow. A `GITS_IIDR` write from userspace is ignored (it used to alias `GITS_CTLR` and enabled the ITS during a restore, after which every MSI failed with `ENOENT`). Guard: the `kvmqemumig` suite migrates a nested Alpine guest to a file and back with a fresh QEMU `-incoming`.

### Cache maintenance by set and way

`DC ISW`, `CSW` and `CISW` trap. The first one cleans and invalidates all mapped guest memory; after that, writes of the stage 1 control registers trap (`HCR_EL2.TVM`) until the guest has MMU and caches on, and each change of the cache state cleans once more, as in Linux (`kvm_set_way_flush`, `kvm_toggle_cache`). Guard: `kvmtest setway`.

### Dirty logging and the dirty ring

`KVM_GET_DIRTY_LOG`, `KVM_CLEAR_DIRTY_LOG` and `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` follow the Linux order (snapshot and clear, write-protect, TLBI, copy). A page that dirty logging write-protected is made writable again **in place** on the write fault (stage-2 software bit 55, one TLBI, no unmap and re-pin); a leaf that was mapped read-only is still re-pinned, because its frame may be CoW-shared. GET/CLEAR and ring resets write-protect through one table walk that skips unmapped subtrees, with one TLBI per batch.

The **dirty ring** is `KVM_CAP_DIRTY_LOG_RING` (and `_ACQ_REL`; the answer is the largest ring in bytes, 1 MiB) with `KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP`. It is enabled once with `KVM_ENABLE_CAP` on the VM fd, before any vCPU, with a power-of-two size of at least 4 KiB. Each vCPU's ring is mapped from its fd at `KVM_DIRTY_LOG_PAGE_OFFSET`; a write fault pushes `(slot, page)` with a release store, `KVM_RESET_DIRTY_RINGS` consumes the entries userspace flagged and re-protects those pages, and when only `size - 64` entries are free `KVM_RUN` returns `KVM_EXIT_DIRTY_RING_FULL` until a reset. Writes the kernel makes on the guest's behalf (vGIC and ITS tables) go to the bitmap, which is why `_WITH_BITMAP` exists; a ring that is hard full falls back to the bitmap bit. Next to a ring, `GET/CLEAR_DIRTY_LOG` return `ENXIO` unless `_WITH_BITMAP` was enabled (it must be enabled while no memslot exists). Private counters for tests: `KVM_LEANDROS_DIRTY_STATS` (upgrades, re-pins, ring pushes and resets, write-protected pages and batches).

### Guest MTE

`KVM_CAP_ARM_MTE` reports whether the host has MTE2 or later ([kernel/src/kvm/aarch64/mte.rs](../../kernel/src/kvm/aarch64/mte.rs)). Enabling it on the VM fd before any vCPU exists (`EINVAL` afterwards, and `EINVAL` without host MTE) sets `HCR_EL2.ATA` for the VM, shows `ID_AA64PFR1.MTE` to the guest, switches `GCR_EL1`, `RGSR_EL1`, `TFSR_EL1` and `TFSRE0_EL1` on world switches, with the host's values put back on exit (the guest's are also in `KVM_GET_REG_LIST` of an MTE VM, and valid `ONE_REG` ids only with the capability) and sets `PSTATE.TCO` on every exception the kernel injects.

A host frame must not carry stale tags into a guest, so each frame is stripped once before stage 2 maps it (an `STGM` through a Tagged alias, MAIR index 4, with `SCTLR_EL2.ATA` toggled around the stores). The "already cleared" mark is per physical frame (`mm::mtetag`, Linux `PG_mte_tagged`, dropped when the frame is freed), so a re-pin of the same frame after a write upgrade, `mprotect` or `madvise` keeps the guest's tags. When the host replaces the frame by a copy-on-write break, `mm::mtetag::copy_tags` copies the tags to the new frame and marks it, as Linux `copy_highpage` does. `KVM_ARM_MTE_COPY_TAGS` is implemented with Linux semantics (one tag byte per granule; `TO_GUEST` marks the frame tagged; `EBUSY` for `TO_GUEST` under dirty logging). A file-backed memslot is `EINVAL` for an MTE VM (Linux `VM_MTE_ALLOWED`). The host kernel itself does not use MTE.

## Running on hardware and in QEMU

- **Build.** `./scripts/build-all.sh --arch aarch64 --kconfig kvm` appends `configs/kvm.config` (`CONFIG_KVM=y`) to the kernel config; on the merge farm it is the kernel variant `fleet run --kcfg kvm`. `BUILD_KVM_SIBLING=1` also builds a KVM direct-boot kernel next to the normal one so a test can kexec between them.
- **Under QEMU** the outer machine is `virt,virtualization=on` (TCG), or the Mac/farm equivalents; the launcher switch is `LEANDROS_VIRT=1`, and `LEANDROS_VIRT_MTE=1` adds `mte=on` with `-cpu max`.
- **On the Pi 5** the firmware enters the kernel at EL1 unless an EL2 hand-over is arranged. The kernel installs the EL2 stub described in [boot.md](boot.md#the-el2-stub-and-kexec-across-kvm-and-non-kvm-kernels) at its own EL2 -> EL1 drop, and a kexec into a `KVM=y` kernel gets EL2 back through it. A `KVM=y` kernel logs `[el] running at EL2 (VHE)` and offers `/dev/kvm` with the GICv2 vGIC; Alpine's QEMU runs nested Linux guests (`-accel kvm -cpu host -M virt,gic-version=2`, up to `-smp 4`, virtio-blk and virtio-net over GICv2m MSI) and live migration with the dirty ring completes. The trusted firmware must leave `SCR_EL3.HCE` set; `kexec -l` pings the stub and falls back to an EL1 hand-over otherwise.

## x86-64 backend (AMD SVM)

`kernel/src/kvm` is split into an architecture-neutral core and `aarch64`/`x86` backends (`KVM` depends on `ARCH_ARM64 || ARCH_X86_64`; `CONFIG_KVM=y` in the x86-64 default config). Both share one stage-2 walker over a `PteFormat` (AArch64 stage 2, or 4-level NPT with a 48-bit guest-physical cap) and one flush protocol (a generation plus a kick and wait before unpinning). The x86 side has the VMCB set-up and run loop with the exit set, a CPUID filter (supported-CPUID hide/expose table) and MSR routes (EFER and PAT validation, MTRR/MCE/HWCR/DE_CFG/OSVW/SPEC_CTRL), FP state swap, and three interrupt-controller modes: userspace irqchip, the full **in-kernel irqchip** (next section), and the **split irqchip** (an in-kernel LAPIC with MSI routing, `KVM_SIGNAL_MSI`, `irqfd` with resample, IOAPIC EOI exits, `GET/SET_LAPIC`) with which an **unmodified QEMU** boots a guest (`kvmqemux86`). Guest TSCs are aligned from the pvclock records so the guest's vDSO fast path is on when the host clock is stable. A CPU without next-RIP save (TCG) decodes intercept lengths; only NPT is required. The speculation mitigations are in the next section; `kvm.srso=ibpb_exit|off` (default `ibpb_exit`) is the knob.

### In-kernel irqchip (`KVM_CREATE_IRQCHIP`, `KVM_CREATE_PIT2`)

**Kernel option `kvm.irqchip=on`, default off.** Without it these ioctls are `ENOTTY`, `KVM_CAP_PIT2` and the caps next to it are 0, and QEMU needs `kernel-irqchip=split`, which works without the option.

This is what QEMU uses by default (`kernel-irqchip=on`). The PIC pair with ELCR, the IOAPIC (24 pins, version 0x11, no EOI register, so the LAPIC does not offer directed EOI) and the PIT are pure models in `kvm/src/x86/{pic,ioapic,pit}.rs`; the glue is `kernel/src/kvm/x86/apic.rs`.

- One spin lock per VM guards the three models. They only compute: messages are delivered and vCPUs kicked after the unlock.
- A GSI may go to one pin of each controller, or to one MSI. After `KVM_CREATE_IRQCHIP` GSI n is pin n of the PIC and of the IOAPIC. The level of a pin is the OR of its sources (userspace, PIT, irqfd with resample).
- An EOI goes from the LAPIC to the IOAPIC without an exit. It first lowers the line of a resampling irqfd and signals its resamplefd; a level pin that is still up is then sent once more.
- The PIT has no host timer. The vCPU with the lowest number polls it and its next tick bounds the guest entry and the sleep. The shortest period is 200 us. Lost ticks are made up for, one after each EOI, unless `KVM_REINJECT_CONTROL` turns that off.
- `KVM_INTERRUPT` is refused (`ENXIO`): the PIC is the only source of external interrupts.
- `KVM_SET_IRQCHIP` and `KVM_SET_PIT2` take any bytes and make a valid state of them.
- Not there: the NMI watchdog through LINT0, the RTC's coalesced-interrupt report, `KVM_CAP_SET_BOOT_CPU_ID`.

## x86 (AMD SVM): speculation mitigations and the trust model

The x86 backend (`kernel/src/kvm/x86/`, world switch in `arch/x86_64/src/kvm/{svm.rs,vmrun.s}`) treats the guest as a source of branch predictor poison against the host and against other guests. What the world switch does, from the AMD APM (vol. 2 ch. 15, the Speculation Control white paper and the SRSO guidance) and observed behaviour:

- **RSB fill** on every exit: 32 benign return targets before any host `ret` runs.
- **IBPB when a CPU switches to a different VMCB** (another vCPU or another VM), unless the per-exit IBPB below already ran at the previous exit.
- **AutoIBRS** for the host (`EFER.AIBRSE`) whenever CPUID Fn8000_0021 reports it; the host never writes `SPEC_CTRL` itself.
- **`SPEC_CTRL` for the guest**: intercepted until the guest's first non-zero write, then the MSRPM bits are cleared and the guest owns it. The value is swapped around VMRUN (by `V_SPEC_CTRL` in the VMCB where the CPU has it, else by `rdmsr`/`wrmsr` in `vmrun.s`), and read back after each exit so `KVM_GET_MSRS` stays right. Until then, and while the value is 0, the swap is skipped.
- **`VIRT_SPEC_CTRL` / VIRT_SSBD** (Fn8000_0008 EBX[25], offered when the host has `SPEC_CTRL.SSBD`): bit 2 of MSR `0xC001011F` is ORed into the `SPEC_CTRL` the guest runs with, and is never visible in the guest's own `SPEC_CTRL`. A guest that uses both at once loses its own SSBD bit if it clears VIRT_SSBD later (Linux guests pick one).
- **`kvm.srso=ibpb_exit|off`** (kernel command line, **default `ibpb_exit`**): IBPB on every #VMEXIT, issued in `vmrun.s` right after the host state is back and before any host return can run on guest-trained predictors. Zen 3/4 are SRSO-affected and this kernel has no safe-RET return thunks, so the per-exit IBPB is what protects the host.

### Values the host loads for a guest

The kvmclock record and `KVM_GET_CLOCK` carry the TSC-stable flag only when the host's TSCs are one clock (invariant, or aligned through the host's own pvclock). Otherwise the time comes from the host's monotonic clock and a vCPU gets a new record whenever it moves to another CPU.

`KVM_SET_TSC_KHZ` takes the host's rate within 250 ppm. 0 is the host's rate. With `kvm.tsc_scaling=on` (kernel command line, **default off**) and a CPU with TSC_RATIO `KVM_CAP_TSC_CONTROL` is 1 and it takes any other rate as well: RDTSC, the TSC MSR, the TSC-deadline timer and kvmclock then follow the scaled TSC. While the vCPUs of a VM have different rates their clock records are not marked as one clock.

Values of the guest and the VMM that the host loads into registers are checked first: an FP image (`KVM_SET_XSAVE`, `KVM_SET_FPU`) must have an MXCSR and an XSTATE_BV this CPU can load; the `SPEC_CTRL` and `PRED_CMD` bits are those the host CPU has, whatever `KVM_SET_CPUID2` says; `TSC_AUX` keeps 32 bits. XCR0 (`XSETBV` and `KVM_SET_XCRS`) may hold only components the host itself has enabled, and `XSETBV` works at CPL 0 only.

DR0-3, which VMRUN does not switch, are intercepted: the first access opens them for one entry, and they are loaded for every entry while DR7 has a breakpoint enabled. `RDPMC` is `#GP` (the PMU is the host's) and `INVLPGA` is `#UD`.

A REP string instruction on a device inside the kernel (LAPIC page, ioeventfd) goes back to the run loop after 64 device accesses, reads and writes together (one more if the 64th was the read of a `MOVS` or `OUTS`), and after 1024 iterations on RAM. The registers then stand between two iterations. So the longest work between two checks for a signal does not depend on the guest's count (`emul::KernelBudget`).

A vCPU's state is behind a sleeping lock that KVM_RUN holds (`RunLock`), so the timer tick can take the CPU from a guest that only computes. The switch happens at the top of the run loop only: `svm::run` ends without a reschedule, because until the loop has cleared the vCPU's "in guest" marks an NPT flush waits for it with interrupts off.

- An ioctl of another thread on the same vCPU sleeps until KVM_RUN returns. Only the death of the process ends that wait (`EINTR`); a second KVM_RUN returns `EINTR` for any signal. A waiter that gets another signal (`SIGSTOP`, say) makes the running KVM_RUN return `EINTR`, takes its turn and then handles the signal. The lock is not fair: a thread that calls KVM_RUN in a loop can keep the others waiting, so kick it out first.
- Every ioctl on a VM, vCPU or device is a `must_finish` section: a kill of the process waits until the thread has let go of its references. A group stop waits as well, so the run loop returns `EINTR` for both, and a halted vCPU wakes at least every 100 ms to look.

Guest tests: `kvmtest pinslot` (a memslot is replaced while the vCPU waits for one of its pages: both architectures), `hostregs`, `hostinsn`, `drswitch`, `xsetbvcpl`, `repdev`, `vcpushare`, `flushshare` (memory changes from a thread on the CPU of a spinning guest), `vmkill` (kill -9 and exit_group leave no VM, no KVM object and no pinned page behind, counted by `/proc/kobjcount`), `vmstop` (SIGSTOP and SIGCONT with a spinning and a halted guest, and with a thread that waits for the vCPU).

### Trust model

- **Default (`ibpb_exit`)**: guests are treated as untrusted. A guest cannot steer the host's or another guest's indirect branches or returns through predictor state it trained. Use this for anything that runs code you do not control.
- **`kvm.srso=off`**: the per-exit IBPB is dropped. Do this **only when every guest is trusted** (a build farm running images you made, benchmarking): a hostile guest can then attempt SRSO-style host attacks. The other mitigations above (RSB fill, IBPB on VMCB switch, AutoIBRS) stay on.
- The knob is boot-time only. There is no runtime switch, so a user with `/dev/kvm` cannot turn the protection off.
- LeandrOS private, read-only `KVM_CHECK_EXTENSION` answers for tests: `0x7ff00001` = 1 with `ibpb_exit`, 0 with `off`; `0x7ff00002` = exit IBPBs issued since boot (low 31 bits); `0x7ff00003` = VMs that exist now, 0 for everybody but root.

### Cost of the default

Measured with `kvmtest specctrl` (a guest loop of 4000 CPUID exits handled in the kernel, TSC at 4000 loop iterations; `KVMTEST specctrl INFO` line), 10 runs per mode, median, AMD Ryzen 9 7950X desktop, LeandrOS x86_64 **nested** under Linux KVM (`-cpu host,+svm`), boot with `kvm.srso=off` and with the default:

| `kvm.srso` | CPUID exit round trip (median of 10) | range |
|---|---|---|
| `off` | 60.1k cycles (13.4 us) | 57.9k - 68.7k |
| `ibpb_exit` (default) | 77.5k cycles (17.3 us) | 75.9k - 79.8k |

So the per-exit IBPB adds about 17k cycles (3.9 us, +29 %) to an exit that costs 60k cycles nested. The nested figure is inflated by the outer hypervisor (an L1 exit is an L0 exit plus emulation and L0 does its own barrier work on the `PRED_CMD` write), so treat it as an upper bound; the bare-metal number (an IBPB is a few thousand cycles on Zen 4) is measured by the svmperf lane (L14) in an AMD window with `kvmtest specctrl` and the `[KVM] kvm.srso=...` boot line. Under TCG `-cpu max` the host has no IBPB and the knob is a no-op.

## Tests

| Suite | What it covers |
|---|---|
| `kvm` / `kvmv2` | `/bin/kvmtest all` in a `virtualization=on` TCG guest, GICv3 / GICv2 machine: ioctls, memslots, MMIO/WFI/PSCI exits, vtimer, SGI, signal kick, dirty logging and ring, ITS, S1PTW (read-only tables and hardware dirty state), VMIDs, two vCPUs with one ASID on one CPU, host-owned registers, vCPU ids against the vGIC size, `fork` with `MADV_DONTFORK` guest RAM |
| `kvmmte` | `kvmtest excmte`: guest tags, tag-check fault, `TCO`, `COPY_TAGS`, CoW tag follow; `kvmtest mteslots`: enabling MTE while slot memory is unmapped (`-cpu max`, `mte=on`) |
| `kvmvhe` | boots a `KVM=y` kernel on the Limine and direct paths and checks `[el] running at EL2 (VHE)` |
| `kvmgen` | `KVM=m` only (`--kcfg kvmmod`), both architectures: the module's hooks called from inside another module, as in write-back of a file system that is a module, while a guest loses its RAM and closes its VM; no call of the module may be refused |
| `kvmgate` | meta-suite: `kvm`, `kvmv2`, `kvmmte`, `kvmvhe`, each in its own `runtests` process; it fails fast when the kernel was built without `CONFIG_KVM` |
| `kvmqemu`, `kvmqemuv2`, `kvmqemumig` | Alpine's QEMU `-accel kvm` boots a nested guest (GICv3 / GICv2), and the migration case saves it to a file and restores it; these need network for `apk` and are opt-in, not in `regress` |
| `kexecel2` | EL2 hand-over across kexec chains (see boot.md) |

The merge-queue runs `kvmgate` when `arch/aarch64`, `kvm/` or `kernel/src/kvm` change (`KVM_KERNEL_SUITES` and `KVMGATE` in the `run-leandros` skill's `runtests.py`). x86-64 skips all of these but `kvmgen`.

## Kernel seam and steal time (December 2026)

The architecture-independent core and the x86 backend reach the rest of the kernel only through inline forwards in `kernel/src/kvm/kenv.rs`, and the aarch64 body does so through `kenv::a64`; a seam check in the build enforces it, so the same code also builds as a module (`KVM=m`, [modules.md](modules.md#6-which-drivers-are-modules)) without changing the hot paths. A module publishes its ops table only after its init succeeds. On x86 a guest's steal time is reported to the guest and excluded from task run time (`/proc/stat` steal). The `kvmtest` suite gained an `exitbench` phase.

## Limitations and open work

- **x86-64 hosts need AMD SVM with NPT** (no Intel VMX). The x86 backend is newer than the AArch64 one: see the section above; the suites are `kvmx86` (`kvmtest` x86 phases) and `kvmx86opt` (the same with `kvm.irqchip`, `kvm.tsc_scaling`, `kvm.smm` and `kvm.large_pages` on; there a phase that cannot be tested fails).
- **Host MTE is not used by the kernel**, and there is no real MTE hardware in the test set (the Pi 5's Cortex-A76 has none), so guest MTE is proven on TCG only.
- **No GICv4/vLPI, one ITS, 8 vCPUs, 32 memslots.**
- **Spectre-BHB:** only the loop path ran on real hardware (A76, k = 24); `CLRBHB`, the SMC variant and the k = 132 loop are unexercised, and no big.LITTLE machine has run the per-CPU choice.
- **A rare migration hang** after a restore (vCPUs idle in WFI with the timer never waking them, or looping at one address) was seen in a few soak runs of `kvmqemumig` and is not root-caused; ten runs with `kvm.debug_dump=1` and a farm KVM run did not reproduce it, and the real Pi ran 16 of 16 clean. The two debug knobs above exist for the next occurrence.
- A farm KVM run needs a kernel built with `CONFIG_KVM`; a missing `/dev/kvm` in a guest means the kernel was not built that way.

## See also

- [boot.md](boot.md) — EL2/VHE entry, the EL2 stub, kexec
- [arch-aarch64.md](arch-aarch64.md) — GIC, timers, PSCI on the host side
- [memory.md](memory.md) — `pin_user_page`, `MADV_DONTFORK`, copy-on-write
- [hardware/virtual-machines.md](../hardware/virtual-machines.md) — running LeandrOS itself under QEMU
