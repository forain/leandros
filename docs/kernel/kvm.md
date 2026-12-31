# KVM

LeandrOS hosts virtual machines through `/dev/kvm` with the Linux KVM ioctl ABI, so that an unmodified QEMU (`-accel kvm`) boots a Linux guest on a LeandrOS host. There are two backends: AArch64 (the host runs at EL2 with VHE; tested on the QEMU `virt` machine under TCG and on a Raspberry Pi 5) and x86-64 with AMD SVM and nested paging (no Intel VMX).

**State.** The default x86-64 kernel is built with it (`CONFIG_KVM=y` in `x86_64_defconfig`). On AArch64 it is off by default: the shipped kernels drop to EL1 at boot and have no `/dev/kvm`.

| Piece | Where |
|---|---|
| Kconfig `KVM` (tristate, default `n`), Cargo feature `drv-kvm`; the hidden `KVM_HOST` is set for `y` and `m` | [Kconfig](../../Kconfig), [configs/kvm.config](../../configs/kvm.config), [configs/kvmmod.config](../../configs/kvmmod.config) |
| `/dev/kvm`, VM and vCPU descriptors, memslots, dirty logging, irqfd and ioeventfd | [kernel/src/kvm/](../../kernel/src/kvm) |
| AArch64 run loop, timer, vGIC device, MTE | [kernel/src/kvm/aarch64/](../../kernel/src/kvm/aarch64) |
| x86-64 run loop, ioctls, in-kernel interrupt controllers, clock, SMM | [kernel/src/kvm/x86/](../../kernel/src/kvm/x86) |
| Pure logic with host tests: ABI constants, capability answers, stage-2 tables, VMIDs, ESR decode, PSCI, MMIO, dirty ring, vGIC and ITS, the x86 models (CPUID, MSRs, LAPIC, PIC, IOAPIC, PIT, emulator, SMM) | [kvm/src/](../../kvm/src) |
| World switch: AArch64 EL2 vectors, vCPU context, physical vGIC access, TLB; x86 VMRUN | [arch/aarch64/src/kvm/](../../arch/aarch64/src/kvm), [arch/x86_64/src/kvm/](../../arch/x86_64/src/kvm) |
| EL2 stub for kexec | [arch/aarch64/src/el2stub.s](../../arch/aarch64/src/el2stub.s), [arch/aarch64/src/hyp.rs](../../arch/aarch64/src/hyp.rs) |
| Test guest and ioctl exerciser | [userland/kvmtest](../../userland/kvmtest) |

## Using it

**Build.** x86-64: nothing to do. AArch64: `./scripts/build-all.sh --arch aarch64 --kconfig kvm` (on the farm `fleet run --kcfg kvm`). `BUILD_KVM_SIBLING=1` also builds a KVM direct-boot kernel next to the normal one, so that a test can kexec between them. `--kconfig kvmmod` builds KVM as a module ([modules.md](modules.md#6-which-drivers-are-modules)).

**Under QEMU (AArch64)** the outer machine is `virt,virtualization=on`; the launcher switch is `LEANDROS_VIRT=1`, and `LEANDROS_VIRT_MTE=1` adds `mte=on` with `-cpu max`.

**On the Pi 5** the firmware enters the kernel at EL2. A kernel without KVM drops to EL1 and installs an EL2 stub at that drop ([boot.md](boot.md#the-el2-stub-and-kexec-across-kvm-and-non-kvm-kernels)), and a kexec into a `KVM=y` kernel gets EL2 back through it. The trusted firmware must leave `SCR_EL3.HCE` set; `kexec -l` asks the stub and falls back to an EL1 hand-over otherwise. Alpine's QEMU then runs Linux guests with `-accel kvm -cpu host -M virt,gic-version=2`, up to `-smp 4`.

**On x86-64** QEMU's default `kernel-irqchip=on` needs the boot option `kvm.irqchip=on`; `kernel-irqchip=split` works without it.

An AArch64 kernel with KVM logs `[el] running at EL2 (VHE)` and `[KVM] /dev/kvm registered (EL2/VHE host)`. A missing `/dev/kvm` means that the kernel was built without `CONFIG_KVM`, or on x86-64 that the CPU has no SVM with nested paging.

### Kernel command line

| Option | Default | Effect |
|---|---|---|
| `kvm.srso=ibpb_exit\|off` | `ibpb_exit` | x86-64: an IBPB on every exit from a guest. `off` is for trusted guests only (see [Trust model](#trust-model)). |
| `kvm.irqchip=on` | off | x86-64: PIC, IOAPIC and PIT in the kernel (`KVM_CREATE_IRQCHIP`, `KVM_CREATE_PIT2`). |
| `kvm.tsc_scaling=on` | off | x86-64: a guest TSC at another rate than the host's. |
| `kvm.smm=on` | off | x86-64: system management mode. |
| `kvm.large_pages=on` | off | x86-64: guest memory in 2 MiB entries. |
| `kvm.debug_dump=1` | off | AArch64: a `[KVM] dump` line per vCPU every 20 s with PC, PSTATE, timer and vGIC state. |
| `kvm.wfi_cap_ms=N` | none | AArch64: a blocking WFI ends after N ms at the latest. |

### Limits

8 vCPUs in a VM, 32 memslots, 4096 GSI routes. AArch64: a guest address space of `min(PARange, 44)` bits, one ITS, no GICv4. x86-64: 48 bits of guest-physical address.

## How it works: common parts

### Objects and descriptors

`/dev/kvm` answers `KVM_GET_API_VERSION`, `KVM_CHECK_EXTENSION`, `KVM_GET_VCPU_MMAP_SIZE` and `KVM_CREATE_VM`. A VM, a vCPU and an in-kernel device are each a descriptor whose object is in a table (`OBJS` in `kernel/src/kvm/mod.rs`); the last close drops the object. `KVM_GET_STATS_FD` answers `ENOTTY`, which QEMU accepts.

Every ioctl on a VM, vCPU or device is a `must_finish` section: a kill of the process waits until the thread has let go of its references. A group stop waits as well, so the run loop returns `EINTR` for both.

### The seam to the kernel

The architecture-independent core and the x86 backend reach the rest of the kernel only through the forwards in `kernel/src/kvm/kenv.rs`, and the AArch64 body through `kenv::a64`. A check in the build enforces this. The same source therefore builds as a module, where the forwards are `kapi_kvm_*` calls. The glue is also split behind small traits (`kernel/src/kvm/iface.rs`), so that the logic in the `kvm` crate is tested on the host: `cd kvm/host-tests && cargo test --target x86_64-unknown-linux-gnu`.

### Guest memory

`KVM_SET_USER_MEMORY_REGION` registers a range of the VMM's memory as a memslot (`KVM_MEM_READONLY` and `KVM_MEM_LOG_DIRTY_PAGES` are supported). Both backends share one table walker over a `PteFormat` (AArch64 stage 2, or 4-level nested page tables). The tables are filled on faults: `AddressSpace::pin_user_page` pins the host page and it is mapped as a 4 KiB entry. `mm` tells KVM about every change of a host mapping (`memslot::invalidate`), which drops the guest entries; the flush is a generation plus a kick of the vCPUs and a wait, before the pages are unpinned. `MADV_DONTFORK` on the guest memory keeps it out of a `fork` child ([memory.md](memory.md#copy-on-write-fork)).

### Dirty logging and the dirty ring

`KVM_GET_DIRTY_LOG`, `KVM_CLEAR_DIRTY_LOG` and `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` follow Linux's order (snapshot and clear, write-protect, flush, copy). A page that dirty logging write-protected becomes writable again in place on the write fault. A page that was mapped read-only is pinned again instead, because its frame may be shared copy-on-write.

The dirty ring is `KVM_CAP_DIRTY_LOG_RING` (and `_ACQ_REL`; the largest ring is 1 MiB) with `KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP`. It is enabled once on the VM descriptor, before any vCPU, with a power-of-two size of at least 4 KiB. Each vCPU's ring is mapped from its descriptor at `KVM_DIRTY_LOG_PAGE_OFFSET`. `KVM_RESET_DIRTY_RINGS` takes the entries that userspace has marked and protects those pages again. When only 64 entries are free, `KVM_RUN` returns `KVM_EXIT_DIRTY_RING_FULL` until a reset. Writes that the kernel makes for the guest without a running vCPU go to the bitmap, which is what `_WITH_BITMAP` is for; it must be enabled while no memslot exists. Next to a ring without it, `GET/CLEAR_DIRTY_LOG` answer `ENXIO`.

### Private interfaces for tests

`KVM_LEANDROS_VCPU_EXITS` (exit counts of a vCPU) and `KVM_LEANDROS_DIRTY_STATS` (dirty-logging counters) are private ioctls. On x86-64 `KVM_CHECK_EXTENSION` also answers `0x7ff00001` (1 with `ibpb_exit`, 0 with `off`), `0x7ff00002` (exit IBPBs since boot) and `0x7ff00003` (VMs that exist now; 0 for everybody but root).

## AArch64

### The host at EL2

With KVM the boot CPU and every other CPU stay at EL2 with `HCR_EL2 = RW|TGE|E2H` (VHE) instead of dropping to EL1. The kernel's code is unchanged: E2H redirects its EL1 system-register accesses to the EL2 registers. The host tick moves from the virtual timer to the EL2 physical timer (INTID 26). The entry paths, and the fallback for a CPU without VHE, are in [boot.md](boot.md#el2--vhe-kvm-builds-only).

### Stage-2 faults

- VMIDs are given out at guest entry with generations, as on Linux: any number of VMs can exist.
- A permission fault on a mapped page upgrades it in place, or pins the page again for writing when its frame may be shared.
- The address of a permission fault is taken with `AT S1E1R`, not from `HPFAR_EL2`, which is stale on Cortex-A76 for a permission fault outside a stage-1 walk.
- **A fault during the guest's own page-table walk counts as a write**, never as an instruction fetch, because the hardware walker may update the entry (`kvm::esr::fault_access`). In a read-only slot a translation fault during a walk maps the page read-only, and a permission fault injects a synchronous external abort into the guest, as Linux does. `ID_AA64MMFR1.HAFDBS` is shown to guests as the host has it. Keep this rule in mind for any new fault path.
- A guest page is synchronized for instruction fetch before the guest may execute it.

### The run loop

`KVM_RUN` (`kernel/src/kvm/aarch64/run.rs`) enters the guest and handles its exits in the calling task: MMIO (`KVM_EXIT_MMIO`), WFI (the vCPU blocks until an interrupt), PSCI calls (`SYSTEM_OFF` and `SYSTEM_RESET` reach userspace as `KVM_EXIT_SYSTEM_EVENT`), trapped system registers and stage-2 faults. `KVM_CAP_IMMEDIATE_EXIT` and a signal bring a vCPU back with `KVM_EXIT_INTR`; `KVM_SET_SIGNAL_MASK` is accepted and ignored. Registers are read and written with `KVM_GET/SET_ONE_REG` and listed by `KVM_GET_REG_LIST`; `KVM_ARM_PREFERRED_TARGET` is the generic ARMv8 target.

**What the guest never reaches.** The PMU, SPE, trace, activity monitors, RAS error records, LORegions and the pointer-authentication keys belong to the host. `HCR_EL2`, `MDCR_EL2` and `CPTR_EL2` (constants in `kvm/src/hw.rs`, repeated in `switch.s`; a host test compares them) trap the registers, the ID registers hide the features, and an access is an undefined-instruction exception in the guest. So is an exception class that the exit code does not know. When another vCPU of the same VM runs on a CPU, the VM's stage-1 TLB entries of that CPU are flushed first: the vCPUs share the VMID but not their ASIDs.

**The virtual timer.** The guest's timer is multiplexed on the host's. While its interrupt (PPI 27) is delivered and masked, a 1 ms host one-shot is armed, so that a new expiry exits within about 1 ms. `CNTVOFF` is one for the VM.

**Spectre-BHB** on guest exit is chosen per CPU from its own ID registers at its first guest entry, as on Linux (`kvm::bhb::select`): nothing, `CLRBHB`, a loop of 24, 32, 38 or 132 branches by core, or the firmware call. The choice is logged once as `[KVM] Spectre-BHB: ...`.

**Cache maintenance by set and way** (`DC ISW`, `CSW`, `CISW`) traps. The first one cleans all mapped guest memory; after that the stage-1 control registers trap until the guest has its MMU and caches on, and each change of the cache state cleans once more, as in Linux.

### The in-kernel vGIC

`KVM_CREATE_DEVICE` makes a **GICv3** (distributor, redistributors, CPU interface, optionally an **ITS**) or a **GICv2** (on hardware with a GIC-400; its frames come from the ACPI MADT or the device tree, with the Pi 5's values as a fallback). `KVM_IRQ_LINE`, `KVM_IRQFD` (also with a `resamplefd`) and `KVM_IOEVENTFD` are supported, and with an ITS also `KVM_SET_GSI_ROUTING`, `KVM_SIGNAL_MSI` and MSI irqfds. The vGIC is sized at `KVM_DEV_ARM_VGIC_CTRL_INIT`; a vCPU created afterwards is `EBUSY`.

**ITS.** Corner cases follow Linux: an MSI to an unmapped collection is not kept, `KVM_SIGNAL_MSI` answers `EBUSY` while the ITS or LPIs are off, and there are no virtual LPIs. Guest memory can fault and wait for a disk, so it is never touched under the vGIC spin lock: the ITS works in short critical sections (`VgicCell`) and reads or writes guest memory between them, serialized by a sleeping lock (`VmArch::its_lock`; order: `its_lock`, then the vGIC lock). The work is bounded: a pass over the command queue ends after `ITS_PASS_WORK` units and the run loop checks for signals before the next one; at most `MAX_ITES` events can be mapped.

**Save and restore.** The vGIC device has the register interface that QEMU uses for migration, including `KVM_DEV_ARM_ITS_SAVE_TABLES` and `RESTORE_TABLES`, `SAVE_PENDING_TABLES` and the CPU-interface state, which is read from and written to the real hardware registers. Suite `kvmqemumig` migrates a nested guest to a file and back.

### Guest MTE

`KVM_CAP_ARM_MTE` says whether the host has MTE2 or later ([mte.rs](../../kernel/src/kvm/aarch64/mte.rs)). It is enabled on the VM before any vCPU exists. The guest then sees `ID_AA64PFR1.MTE`, and its tag registers are switched with it.

- A host frame is stripped of old tags once before the guest gets it. The mark is per physical frame (`mm::mtetag`), so pinning the same frame again keeps the guest's tags, and a copy-on-write break copies them.
- `KVM_ARM_MTE_COPY_TAGS` works as on Linux (`EBUSY` towards the guest under dirty logging).
- A file-backed memslot is `EINVAL` for an MTE VM.
- The host kernel itself does not use MTE, and no test machine has MTE hardware: guest MTE is proven under TCG only.

## x86-64 (AMD SVM)

The x86 side has the VMCB set-up and run loop, a CPUID filter, MSR handling (EFER and PAT are validated), floating-point state swap, and an instruction emulator for accesses to devices. Only nested paging is required: a CPU without next-RIP save (TCG) has its instruction lengths decoded.

### Interrupt controllers

| Mode | QEMU | Needs |
|---|---|---|
| All in userspace | `kernel-irqchip=off` | |
| Split: LAPIC in the kernel, with MSI routing, `KVM_SIGNAL_MSI`, irqfd with resample, IOAPIC EOI exits, `GET/SET_LAPIC` | `kernel-irqchip=split` | |
| Full: also PIC, IOAPIC and PIT in the kernel | `kernel-irqchip=on` (QEMU's default) | `kvm.irqchip=on` |

Without `kvm.irqchip=on`, `KVM_CREATE_IRQCHIP` and `KVM_CREATE_PIT2` are `ENOTTY` and their capabilities are 0. The PIC pair, the IOAPIC (24 pins, version 0x11) and the PIT are pure models in `kvm/src/x86/{pic,ioapic,pit}.rs`; the glue is `kernel/src/kvm/x86/apic.rs`.

- One spin lock per VM guards the three models. They only compute: messages are delivered and vCPUs kicked after the unlock.
- A GSI goes to one pin of each controller, or to one MSI. The level of a pin is the OR of its sources (userspace, PIT, irqfd with resample).
- An EOI goes from the LAPIC to the IOAPIC without an exit. It lowers the line of a resampling irqfd and signals its `resamplefd`; a level pin that is still up is sent once more.
- The PIT has no host timer. The vCPU with the lowest number polls it. The shortest period is 200 µs. Lost ticks are made up for, one after each EOI, unless `KVM_REINJECT_CONTROL` turns that off.
- `KVM_INTERRUPT` is `ENXIO` in this mode.
- Not there: the NMI watchdog through LINT0, the RTC's coalesced-interrupt report, `KVM_CAP_SET_BOOT_CPU_ID`.

### Clock and TSC

The kvmclock record and `KVM_GET_CLOCK` carry the stable flag only when the host's TSCs are one clock and all vCPUs of the VM have the same TSC rate and offset. Otherwise the time comes from the host's monotonic clock and a vCPU gets a new record whenever it moves to another CPU. With a stable clock the guest's vDSO answers without a system call.

`KVM_SET_TSC_KHZ` takes the host's rate within 250 ppm (0 is the host's rate). With `kvm.tsc_scaling=on` and a CPU that has TSC ratio support, `KVM_CAP_TSC_CONTROL` is 1 and any rate is taken: RDTSC, the TSC MSR, the TSC-deadline timer and kvmclock then follow the scaled TSC.

A guest's steal time is reported to the guest and is not counted as run time of the vCPU's task (`steal` in `/proc/stat`).

### Large pages (`kvm.large_pages=on`)

A fault in a slot whose guest and host addresses agree modulo 2 MiB tries to map 2 MiB with one nested-table entry (`Vm::fault_block`). The host side must be private anonymous memory of the VMM that is untouched (it then gets one 2 MiB block) or already lies in one. Everything else is mapped page by page. A block is never split: when the host takes back one page of it, the entry is dropped and the guest faults again. Read-only slots and slots with a dirty log get no blocks. The cost is memory: the first touch takes 2 MiB.

### System management mode (`kvm.smm=on`)

With the option `KVM_CAP_X86_SMM` is 1 and `KVM_CAP_MULTI_ADDRESS_SPACE` is 2, so QEMU's `smm=on` machines keep their SMRAM in address space 1. An SMI (`KVM_SMI`, or a LAPIC message) writes the AMD64 save area at `SMBASE + 0xFE00` and starts the handler at `SMBASE + 0x8000`; `RSM` reads it back (`kvm/src/x86/smm.rs`). Address space 1 is a second `Vm` object with its own slots, tables and dirty log, and a vCPU uses it only while it is in SMM. INIT and NMIs wait until `RSM`. The 32-bit save-area layout is not offered, and a VM with SMM has no dirty ring. Without the option SMIs are dropped.

### What the host checks

Values of the guest and the VMM that the host loads into registers are checked first: a floating-point image must have an MXCSR and an XSTATE_BV that this CPU can load; the `SPEC_CTRL` and `PRED_CMD` bits are those the host CPU has; XCR0 may hold only components the host has enabled, and `XSETBV` works at CPL 0 only. DR0 to DR3 are switched with the vCPU while DR7 has a breakpoint enabled. `RDPMC` is `#GP` and `INVLPGA` is `#UD`.

A REP string instruction on a device in the kernel goes back to the run loop after 64 device accesses, and after 1024 iterations on RAM, so the work between two checks for a signal does not depend on the guest's count.

A vCPU's state is behind a sleeping lock that `KVM_RUN` holds (`RunLock`), so the tick can take the CPU from a guest that only computes. An ioctl of another thread on the same vCPU sleeps until `KVM_RUN` returns; a signal to the waiter makes the running `KVM_RUN` return `EINTR`. The lock is not fair: kick a thread that calls `KVM_RUN` in a loop before you ask something of its vCPU. A halted vCPU wakes at least every 100 ms to look for a stop or a kill.

### Speculation mitigations

The guest is treated as a source of branch-predictor poison against the host and other guests. The world switch (`arch/x86_64/src/kvm/{svm.rs,vmrun.s}`) does this:

- **RSB fill** on every exit, before any host `ret` runs.
- **IBPB when a CPU switches to another VMCB**, unless the per-exit IBPB already ran.
- **AutoIBRS** for the host where the CPU has it.
- **`SPEC_CTRL` of the guest** is intercepted until the guest's first non-zero write; then the guest owns it, and the value is swapped around VMRUN.
- **`VIRT_SPEC_CTRL`** (virtual SSBD) is offered when the host has `SPEC_CTRL.SSBD`.
- **An IBPB on every exit** (`kvm.srso=ibpb_exit`, the default), right after the host state is back. Zen 3 and Zen 4 are affected by SRSO and this kernel has no safe return thunks, so this is what protects the host.

### Trust model

- **Default:** guests are untrusted. A guest cannot steer the host's or another guest's indirect branches or returns through predictor state it trained.
- **`kvm.srso=off`** drops the per-exit IBPB; the other mitigations stay. Use it only when every guest is trusted (a build farm that runs your own images, a benchmark).
- The option is boot-time only, so a user with `/dev/kvm` cannot turn the protection off.
- Cost: the per-exit IBPB added about 29 % to a CPUID exit, measured nested under Linux KVM on a Ryzen 9 7950X with `kvmtest specctrl` (an upper bound: the outer hypervisor makes it dearer).

## Tests

| Suite | What it covers |
|---|---|
| `kvm`, `kvmv2` | AArch64, `/bin/kvmtest all` under TCG with a GICv3 or GICv2 machine: ioctls, memslots, exits, timer, interrupts, dirty logging and ring, ITS, faults during page-table walks, VMIDs, host-owned registers, `fork` with `MADV_DONTFORK` |
| `kvmmte` | AArch64 guest MTE (`-cpu max`, `mte=on`) |
| `kvmvhe` | boots a KVM kernel on the Limine and direct paths and checks for EL2 |
| `kvmgate` | `kvm`, `kvmv2`, `kvmmte`, `kvmvhe`, each in its own run; AArch64 with `KVM=y` only |
| `kvmx86` | x86-64, `/bin/kvmtest all` |
| `kvmx86opt` | x86-64 with `kvm.irqchip`, `kvm.tsc_scaling`, `kvm.smm` and `kvm.large_pages` on; a phase that cannot be tested fails |
| `kvmqemu`, `kvmqemuv2`, `kvmqemumig`, `kvmqemux86` | Alpine's QEMU with `-accel kvm` boots a nested guest; `kvmqemumig` saves and restores it. They need the network and are not in `regress` |
| `kvmgen` | `KVM=m` (`--kcfg kvmmod`), both architectures: the module's hooks called from inside another module while a guest loses its memory and closes its VM |
| `kexecel2` | EL2 hand-over across kexec ([boot.md](boot.md)) |

The merge queue runs `kvmgate` when `arch/aarch64`, `kvm/` or `kernel/src/kvm` change. `kvmtest` phases worth knowing: `pinslot` (a memslot is replaced while a vCPU waits for one of its pages), `vmkill` (a kill leaves no VM and no pinned page, counted by `/proc/kobjcount`), `vmstop` (stop and continue), `largepages`, `specctrl`, `exitbench`.

## Limitations

- x86-64 hosts need AMD SVM with nested paging. There is no Intel VMX.
- No GICv4, one ITS, 8 vCPUs, 32 memslots.
- Guest MTE is tested under TCG only.
- Spectre-BHB: only the loop of 24 has run on real hardware (Cortex-A76). The other choices, and machines with different cores, are untested.
- A migration restore under `kvmqemumig` has hung a few times in long runs (vCPUs idle in WFI, or looping at one address) and the cause is not known. The debug options `kvm.debug_dump=1` and `kvm.wfi_cap_ms=N` are there to investigate it.

## See also

- [boot.md](boot.md): EL2 entry, the EL2 stub, kexec
- [arch-aarch64.md](arch-aarch64.md): GIC, timers and PSCI on the host
- [memory.md](memory.md): `pin_user_page`, `MADV_DONTFORK`, copy-on-write
- [../hardware/virtual-machines.md](../hardware/virtual-machines.md): LeandrOS itself as a guest
