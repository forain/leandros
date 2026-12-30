# Boot

How a LeandrOS kernel gets from firmware to the first user process, and how it leaves again: the Limine path (the default everywhere), the direct paths (QEMU `-kernel`/PVH, the Raspberry Pi firmware, kexec), the order of `kernel_main`, the hand-off to `init`, panic, restart and kexec. All of it works on both architectures. The one hard rule: **the Limine base revision is 6 and is never lowered.**

The kernel command-line options are listed in [Kernel command-line options](#kernel-command-line-options).

## Boot paths

| Path | Used by | Entry state | Boot information |
|---|---|---|---|
| **Limine (UEFI)** | x86-64 and AArch64 under QEMU (default `run-qemu.sh` mode), USB sticks on a real PC, the Pi 5 through the vendored `RPI_EFI.fd` | Long mode / EL1 or EL2, paging on, kernel linked at `0xffff_ffff_8000_0000`, HHDM supplied | Static Limine request structs in the image |
| **Direct, AArch64** | `run-qemu.sh --direct` (QEMU `-kernel`), Pi 5 firmware loading `kernel.elf`, QEMU `raspi4b`, kexec | MMU off, EL3, EL2 or EL1, `x0` = DTB (or 0) | Flattened device tree, or fixed QEMU `virt` fallbacks |
| **Direct, x86-64** | `run-qemu.sh --direct` (PVH entry), kexec (multiboot2) | 32-bit protected mode | multiboot2 if present, else a fixed QEMU memory map |

The kernel ELF carries headers for all of them at once: Limine requests, a multiboot2 header, a multiboot1 header and a Xen PVH note on x86-64 ([kernel/src/entry_x86_64.s](../../kernel/src/entry_x86_64.s)); an arm64 Linux `Image` header on AArch64 ([kernel/src/entry_aarch64.s](../../kernel/src/entry_aarch64.s)). The linker scripts are in [linkers/](../../linkers): `x86_64.ld` and `aarch64.ld` link at `0xffff_ffff_8000_0000` for Limine; the `-direct` variants link at `0xffff_ffff_8000_0000` (x86-64, loaded at 1 MiB) and `0xffff_8000_0000_0000 + 0x4008_0000` (AArch64 QEMU `virt`; `0x0020_0000` on `--rpi5`). `linkers/hot-order.txt` fixes the place and order of the kernel's hot functions, so that an unrelated change does not move them and change measured speeds.

## How it works

### The Limine protocol and the revision-6 invariant

`kernel_main` lives in [kernel/src/main.rs](../../kernel/src/main.rs). The image declares `limine::BaseRevision::with_revision(6)` and requests the HHDM, the memory map, a framebuffer, modules (the initrd), the RSDP, the executable address, the DTB, the executable command line and the executable file (used to identify the boot disk). Responses are parsed by [boot/src/limine.rs](../../boot/src/limine.rs) into a `boot::BootInfo` ([boot/src/lib.rs](../../boot/src/lib.rs)). The configuration is [limine/limine.conf](../../limine/limine.conf) (protocol `limine`, `KASLR: no`, 1920x1080x32); `build-all.sh` pins Limine 11.4.1.

**Minimum Limine base revision is 6. Do not lower it.** Lowering it does not fail loudly; it changes what the loader maps:

- Revision ≥ 1 does **not** map MMIO into the HHDM. The kernel maps every device it touches itself: the LAPIC and framebuffer on x86-64, the PL011, GIC and PL031 on AArch64, PCI ECAM, and everything `ioremap` hands out ([memory.md](memory.md)).
- The x86-64 PAT set-up rests on what Limine 11.4.1 writes to `IA32_PAT` (WC at PA5) and on the shape of the HHDM it builds ([arch-x86_64.md](arch-x86_64.md#pat-identical-on-every-cpu)).
- Limine maps every memory-map entry except RESERVED and BAD_MEMORY into the HHDM. The kernel checks this and fills gaps itself (`mm.hhdmfill`, on by default, on both architectures).
- The boot-disk identity is read from Limine's `struct limine_file` at the protocol's own offsets, because the struct of the `limine` crate 0.6.3 is wrong for this revision.

The initrd is an uncompressed newc CPIO archive. It is shipped in the FAT image as `initrd.gz` (a historical name) and loaded as a Limine module; the kernel looks for `bin/init` in it ([kernel/src/init.rs](../../kernel/src/init.rs)).

### AArch64 entry

`_start` in [kernel/src/entry_aarch64.s](../../kernel/src/entry_aarch64.s):

1. **Park secondary cores** by `MPIDR_EL1.Aff0` (QEMU `raspi4b` releases all four cores at once). The gate is a local register read, not an exclusive-store election, which livelocks under TCG.
2. **Drop EL3 → EL2** if needed (QEMU `raspi4b` resets into EL3).
3. **Drop EL2 → EL1** if needed (QEMU `-kernel` with `-cpu max` and the Pi 5 firmware enter at EL2), unless this is a KVM build that stays at EL2 ([below](#el2--vhe-kvm-builds-only)). Before the drop it records `boot_entered_el2` (QEMU then exposes PSCI on the SMC conduit instead of HVC), opens `CNTHCTL_EL2` so EL1 can read the counters, sets `ICC_SRE_EL2.Enable` when the CPU has a GICv3 system-register interface, and installs the [EL2 stub](#the-el2-stub-and-kexec-across-kvm-and-non-kvm-kernels).
4. **Limine path (MMU on):** translate addresses through the executable-address response and continue with the loader's tables.
5. **Direct path (MMU off):** zero BSS first (the early page tables live in BSS), build `early_pgtables` (identity + HHDM 1 GiB blocks for 0–4 GiB, Normal memory above 4 GiB up to 16 GiB, Device blocks for the BCM2712 UART/GIC window), program MAIR and TCR, then enable the MMU **and** the caches together.
6. Install `VBAR_EL1`, call `kernel_main(dtb_ptr)`.

Two rules of step 5 come from real Cortex-A76 hardware and do not show under QEMU:

- **The table walker must be cacheable** (TCR IRGN/ORGN write-back, SH inner-shareable). With a non-cacheable walker and `SCTLR_EL1.C` set, mappings created after the caches come on are invisible to translation, and EL0 faults on the same instruction for ever.
- **Caches must be on before the first lock.** With `SCTLR_EL1.C` clear every access is non-cacheable, and the exclusive monitor can fail `STXR` on such memory for ever, so the first spin lock never completes.

**Early on the Limine path** ([arch/aarch64/src/early.rs](../../arch/aarch64/src/early.rs)): `setup` runs first in `kernel_main`. It installs the vector table, so that a fault before `arch_aarch64::init` is reported, and makes the physical PL011 reachable: after a local `tlbi vmalle1`, an `AT S1E1W` probe decides whether the firmware's tables map it; if not, and TTBR0 is 4 KiB/48-bit with an empty `L0[0]`, a static table with one 1 GiB Device block is hooked in for EL1 only; failing both, early output is dropped. `teardown()` removes the hook when the UART moves to its HHDM alias, so no process inherits a device mapping in the lower half.

**Device-tree reservations.** `boot::device_tree::for_each_reserved_at` walks the header's `/memreserve/` block and every enabled `/reserved-memory` child (dynamic `size`-only children are skipped). `early_dtb_reserve()` reserves each range in the buddy allocator before `mm::init_with_map` and logs `[early] dtb reserved: <start>-<end> …`. A DTB found only by the RAM search (the first 32 MiB of RAM in 4 KiB steps, each page probed with `AT S1E1R` first) is parsed before the allocator too. `no-map` ranges are also kept out of the HHDM on the Pi. The allocator's reserved-range table holds 64 entries.

### x86-64 entry

Under Limine the CPU arrives in long mode with paging on at `_start` (`cli`, then `kernel_main(0)`; the boot data comes from the static request structs). The PVH entry `_start_pvh` brings up the serial port, builds a GDT and identity/HHDM page tables for the low 2 GiB, enables long mode (`EFER.LME` only; `NXE` is set later) and joins the same path with the multiboot2 information pointer. [kernel/src/direct_hhdm.rs](../../kernel/src/direct_hhdm.rs) then maps every Available/ACPI run above 2 GiB (1 GiB pages where the CPU has them), so a direct or kexec boot sees all of RAM. The multiboot2 map degrades ACPI tables that Limine had retyped to Reserved, so `direct_hhdm::map_acpi` walks RSDP → XSDT/RSDT → tables and maps just those pages (`direct.acpimap=0` disables it; suite `kexecacpi`).

### `kernel_main`, in order

**The memory manager comes up before arch init on both architectures**, because arch init needs the buddy allocator for the page tables it builds when it maps devices.

1. **Parse boot information.** Limine: `boot::limine::parse_with_requests`. Direct AArch64: validate `x0` as a DTB, otherwise search RAM for the FDT magic, then `boot::device_tree::parse` ([boot/src/device_tree.rs](../../boot/src/device_tree.rs)); failing that, a fixed 1 GiB map at `0x4000_0000`. Direct x86-64: `boot::multiboot2::parse`, else a fixed map below 2 GiB.
2. **Direct paths only: reserve what the map does not.** A DTB calls *all* RAM available, unlike Limine, which marks the kernel and modules reserved. The kernel image, the initrd (at a fixed physical address placed by `run-qemu.sh`'s `-device loader`, or `0x1000_0000` on the Pi) and, on the Pi, the VideoCore framebuffer are passed to `mm::buddy::reserve_range`. On `rpi5` the PCIe ECAM base is zeroed: scanning the BCM2712 ECAM without link training produces asynchronous external aborts that arrive when the scheduler first unmasks them, in `init`.
3. **`mm::init_with_map`**: HHDM offset, buddy (minus the low 1 MiB), slab, atomic pool ([memory.md](memory.md)).
4. **Arch init**: `arch_x86_64::init` or `arch_aarch64::init`. Secondary CPUs come up last and park in `sched::ap_entry` until the boot CPU opens the scheduler. See [arch-x86_64.md](arch-x86_64.md#init-order) and [arch-aarch64.md](arch-aarch64.md#init-order).
5. On x86-64, ACPI FADT power registers and the PS/2 controller probe.
6. **`time_init`** (wall-clock epoch from the RTC) and **`kfacil_init`** (the kernel VA window's top-level entry must exist before the first user page table copies the kernel half; ACPI MCFG ECAM on x86-64).
7. AArch64 only: if Limine supplied no DTB-derived UART/ECAM, search RAM for a DTB, then fall back to ACPI MCFG.
8. **PCI**: map bus 0 of ECAM (AArch64: as Device memory; it is not in the HHDM) and scan.
9. **Framebuffer console**: the bootloader framebuffer if there is one; otherwise (the normal AArch64 `virtio-gpu-pci` case, which has no GOP) bring up virtio-gpu and create a scanout-backed surface. Then `tty_server::vt::init`. See [graphics/console.md](../graphics/console.md).
10. **Seed the CSPRNG** (virtio-rng, `/chosen/rng-seed`, CPU generator, jitter) before any user process exists.
11. **`init::init_task_main`**, next section.

The boot CPU runs this on a 256 KiB early stack whose high-water mark is checked at boot.

### `init_task_main` and the hand-off

[kernel/src/init.rs](../../kernel/src/init.rs), still on the boot stack, single-threaded:

1. `ipc::init`, the file-backing hooks for demand-paged exec, and the exit-teardown hook that frees descriptors, pipes, sockets and TTY state on every path out of a task.
2. **In-kernel servers:** VFS, evdev (+ virtio keyboard), DRM, PipeWire. Their port numbers are recorded for auxv ([ipc.md](ipc.md#auxv-service-discovery)).
3. Tick hook and per-CPU deadline hook for poll/epoll/timerfd deadlines; the monotonic clock source for `sched` ([time.md](time.md)).
4. **Block devices** and their VFS backend, the boot-disk identity, **USB** (xHCI; USB mass storage is registered as `sdX` before userspace looks for its root), the read-only NVIDIA probe, the **persistent log**, then **networking**.
5. **Load `/bin/init` from the initrd** into a fresh address space (static ET_EXEC, bias 0), map a 1 MiB demand-paged stack ending at `0x1000_0000`, spawn it as PID 1 and record it as the reaper of orphans.
6. Start the system work queue (`[kworker]`), the `request_firmware` backend, the `ktest` thread if requested; enable per-CPU console staging; **`sched::run()`**, which opens `SCHED_ONLINE` and releases the parked CPUs.

The file systems are **not** mounted by the kernel. Userspace `init` starts the servers it owns, waits for and mounts `/dev/root` (and `/data`, `nofail`), `pivot_root`s, and starts the graphical login and the serial getty, each supervised and respawned on its own:

```
init (PID 1) → mount / (f2fs on /dev/root) and /data
             → graphical login (default; skipped if /etc/leandros/text-login exists):
                 greetd → cosmic-comp (kiosk) → greeter-launch
                        → cosmic-greeter → authenticates → cosmic-session → COSMIC desktop
             → serial getty loop (always): /bin/login → authenticate against /etc/shadow
                        → setresuid/setresgid → brush → (optionally) start-cosmic manually
```

The userspace half is in [desktop/login.md](../desktop/login.md), [getting-started/logging-in.md](../getting-started/logging-in.md) and [userland/programs.md](../userland/programs.md).

### The kernel command line is 2048 bytes

One constant, `boot::COMMAND_LINE_SIZE` = 2048 (NUL included, as Linux on x86-64 and arm64), sizes the direct-boot buffer, the kernel's copy behind `/proc/cmdline`, the per-driver copies and the kexec hand-over. A longer line is cut at a token boundary and the cut is logged once the console is up (`[KERN] WARNING: cmdline truncated at N of M bytes`). An option given twice counts with its last value. On a Limine boot the line is handed to the early architecture code too, so options such as `stop.fiq=` and `amdvi.off=` work there as on a direct boot. Tests: `cmdlinetest.py` on both architectures and a long `--append` in `kexecfdttest.py`.

### Choosing the root: `root=` is strict

The kernel never mounts the root; it only decides which block device `/dev/root` is (`drivers::blkdev::resolve_root`). With `root=` on the command line the answer is exactly that device or an error, never a guess, so a machine cannot boot another disk than the one it was told to:

- the accepted forms are `/dev/<name>`, `PARTUUID=<id>` and `LABEL=<f2fs label>`; anything else (`UUID=`, a typo) is logged as `root=… is not understood` and refused;
- a `PARTUUID=` carried by two partitions is `Ambiguous` and logged, not resolved by enumeration order;
- a value that matches nothing yet is `NotFound`, because the disk may still be enumerating; `init` retries every 100 ms for `rootwait=<seconds>` (default 30), saying so once a second, and with a named root it never falls back to another disk;
- `root.fail=reboot` makes `init` wait 10 s (time to read the console), sync and restart after a root or `pivot_root` failure; the default is to park.

Without `root=`, resolution is a chain: QEMU's `vdb`, else the unique removable or `sd*` f2fs volume that is not the home volume, ties broken by boot disk and partition type. On the Pi 5 the SD root is the partition with the F2FS superblock magic, not the first 0x83 partition, because dual-boot cards carry an ext4 0x83 as well. Tests: `rootstricttest.py` (host test) and unit tests of the `rootspec` parser.

### Panic and fatal kernel faults

A panic and a CPU exception in the kernel that nothing can resolve end the same way ([kernel/src/main.rs](../../kernel/src/main.rs), `panic` and `kernel_fatal`):

1. The first CPU claims the report (`fatal_claim`); any other CPU that gets here parks. Every part of what follows is begun once: when one of them faults, the nested run prints where, goes on with the parts that are left (so the other CPUs are stopped and the log is saved in any case), and ends with the reset policy.
2. The hardware watchdog is no longer fed, the screen is taken back, and the other CPUs are stopped. On x86-64 that is an NMI and always arrives. On AArch64 it is an SGI: a CPU that waits for a lock with interrupts masked polls a hook in the wait loop, and one that spins masked on anything else is given up on after 50 ms and named in the report (or stopped by an FIQ with `stop.fiq=1`, see [arch-aarch64.md](arch-aarch64.md#gicv2-and-gicv3)).
3. The report goes to the console, so to the serial line, the kernel log and the screen: `--- KERNEL PANIC ---`, then the panic message and location or the exception with its registers, then `bt:` with raw return addresses. The report of a fault runs on a 64 KiB stack of its own.
4. The log is written to the log partition (`klog::flush_panic`), then the machine restarts or stays (`power::panic_restart`). `panic=<s>` restarts after that many seconds (negative: at once), `panic=0` stays and also stops a running hardware watchdog; `panic.reset=` is an older name, and the sysctl `kernel.panic` changes the value at run time. Without the option the machine stays, as Linux does, unless a hardware watchdog runs; only the Pi 5 restarts by default, after 5 s. The restart uses the reset steps of a normal reboot (x86-64: ACPI reset register, 8042, 0xCF9, triple fault, in the order `reboot.method=` gives; AArch64: PSCI) and nothing of the shutdown before them. A fault in these steps goes straight to the triple fault on x86-64; on AArch64 only a hardware watchdog helps then. Before a restart the report is not sent to a virtio-gpu host (that needs the allocator, which a stopped CPU may hold): it is on the serial line and in the log.

Test options: `panic.test=<ms>`, `fault.test=<ms>`, `stop.test_hold=`, `stop.test_fault=<begin|report|restart>`; test: `stoplocktest.py` (suite `stoplock`).

### Restart, power-off and the Pi 5 tryboot

`reboot(2)` ([kernel/src/power.rs](../../kernel/src/power.rs)) runs `shutdown_prepare` (one caller wins, a second parks), then announces each phase on the console as `[POWER] phase N <name> at +X ms`, so a hang names its phase:

| Phase | What |
|---|---|
| 1 prepare | sync, f2fs clean-unmount checkpoint, NVMe queue delete and `CC.SHN` |
| 2 device quiesce | drivers stop their devices; the DMA engines' device-shutdown hooks run (`drivers::dma_shutdown`, `Stage::Device`), reported as `[POWER] device-shutdown: quiesced N hook(s): ...` |
| 3 machine prepare | console, persistent log, disks |
| 4 second quiesce | xHCI, bus mastering |
| 5 stop-other-cpus | an NMI diverted to a park loop on x86-64, an SGI on AArch64; bounded at 500 ms, reported as `[POWER] other CPUs stopped: N of M in X us` |
| 6 final step | PSCI, ACPI or the reset method |

A stopped CPU may hold any lock for ever, so nothing after the stop waits for one: the console switches to no-wait mode first (UART and persistent-log ring always, the linear framebuffer when its lock is free, no virtio-gpu flush) and the last lines are formatted without the heap. A panic uses the same mode. The `reboot.*` options (`reboot.quiesce`, `reboot.method`, `reboot.type`, `reboot.hda_crst`, `reboot.xhci_hcrst`, `reboot.usb_vbus`, `reboot.busmaster`) are described at the top of the reboot-config block in `power.rs`. Mount, unmount, kexec load, suspend and reboot run to their end when the calling process is killed. Ctrl+Alt+Del on a text console restarts the machine (through `init`, or by the kernel itself with the `reboot(2)` CAD policy on; `/proc/sys/kernel/ctrl-alt-del`). Test: suite `stoplock`, where `stop.test_hold=gpu,fb,console,heap` ([kernel/src/stoptest.rs](../../kernel/src/stoptest.rs)) makes another CPU take those locks right before the stop.

**One-shot boot partition and tryboot (Pi 5 only, [kernel/src/tryboot.rs](../../kernel/src/tryboot.rs)).** `reboot(LINUX_REBOOT_CMD_RESTART2, "[N] [tryboot]")` follows raspberrypi/linux: `N` goes into `PM_RSTS` and, when non-zero, into the PSCI `SYSTEM_RESET2` warm-reset cookie; a plain restart writes partition 0, the firmware default. `tryboot` sets the firmware `SET_REBOOT_FLAGS` bit and reads it back (`EIO` if it did not stick, and then no reboot happens); a `tryboot` without `N` targets partition 1, where LeandrOS's `tryboot.txt` lives. The boot logs and clears a pending `PM_RSTS` request, so a later watchdog or panic reset boots the firmware default.

A trial boot (`leandros.tryboot=1` in the `cmdline_try.txt` the firmware read) starts a kernel thread that restarts plainly after `tryboot.deadline=<seconds>` (default 900) unless the trial is confirmed with the private reboot command `TBOK` (`reboot tryboot-commit`). `TBHD` holds the deadline for up to 300 s while a commit writes the boot FAT. A kernel started by **kexec** ignores an inherited `leandros.tryboot=1`: no firmware trial is pending for it, and the deadline would reset the Pi into the other slot 15 minutes after a deploy. `/bin/kexec --reuse-cmdline` and `remote.py pi-deploy` also drop `leandros.tryboot=` and `tryboot.deadline=` from the reused line, and a kexec from a trial kernel clears the firmware's tryboot flag (suite `kexectryboot`). More in [hardware/raspberry-pi-5.md](../hardware/raspberry-pi-5.md).

### kexec: LeandrOS to LeandrOS

`kexec_file_load` and `reboot(LINUX_REBOOT_CMD_KEXEC)` replace the running kernel with another `kernel-direct` image without going through firmware. It is how kernels are updated on the laptop and the Pi 5 without a stick or card swap ([remote.md](../development/remote.md#the-raspberry-pi-5-flow)). Linux to LeandrOS and LeandrOS to Linux are not supported.

**Use.** `/bin/kexec` ([userland/kexec/kexec.c](../../userland/kexec/kexec.c)) is a kexec-tools-compatible subset: `-l KERNEL [--initrd=F] [--append=S] [--reuse-cmdline]`, `-u`, `-e`, or `kexec KERNEL ...` for load plus exec, and `-c CPU` to start the jump from a chosen CPU (a test aid). The image builder puts a kernel under `/boot/kexec`.

**Protocol.** The target is entered through the protocols it already speaks: x86-64 multiboot2 (`EAX = 0x36d76289`, `EBX` = a built multiboot info, 32-bit, paging off) and the arm64 Image protocol (`x0` = a freshly written FDT, MMU off). There is no private hand-off struct, only a few optional tags and properties named below.

**Load** (`kernel/src/kexec/`). `kexec_file_load` reads the kernel and initrd into buddy pages described by a Linux-style indirection list (`stage.rs`); nothing is copied to its destination until the jump. Every destination page must be RAM in the running kernel's map, and staging pages are never inside a destination nor below 1 MiB. Extents and offsets of the image are checked before use. `elf.rs` takes the ELF `p_paddr` segments; `info.rs` builds the multiboot info or the FDT. The initrd goes to a fixed address (`0x4800_0000` on QEMU `virt`, `0x1000_0000` on x86-64 and on the Pi 5).

**Quiesce, then jump** (`power.rs::kernel_kexec`):

1. File systems are synced, drivers' shutdown hooks and the xHCI halt run. `Stage::Before` hooks may refuse the kexec with `EBUSY` while the system still runs (`[kexec] refused: ...`: a device job that nothing can stop). The NVIDIA GSP can be unloaded first (`nvidia.kexec_unload`).
2. `drivers::dma_shutdown` hooks stop every bus master at its own registers (`Stage::Device`), then `quiesce_all_pci`, then `Stage::Bus` hooks cut the bus (Pi 5 `PERST#` and bridge reset). These run even with `reboot.quiesce=0`. *Why:* a device that still masters the bus writes into the next kernel's memory; clearing bus-master enable in config space does not stop every engine, stopping the engine does.
3. `kexec/devreset.rs` resets every PCI function once the other CPUs are stopped and the interrupt controllers masked: FLR, then AF-FLR, then D3hot to D0, then a secondary bus reset only when every function behind that bridge is a reset-class endpoint and none is the boot framebuffer (`kexec.sbr=0` disables). Each function's header, and its LTR, L1SS and AER state, is saved and restored with memory decode on and bus mastering off (`/proc/pcipm` shows the registers). `kexec.devreset=0` skips the resets; `kexec.fbreset=1` also resets the framebuffer device and stops the framebuffer hand-over.
4. The secondary CPUs are stopped. x86-64: the boot CPU sends INIT to every other started CPU, leaving each in wait-for-SIPI; a caller on another CPU first NMIs the boot CPU, because INIT to it would restart the firmware. AArch64: a park loop on a mailbox. The Pi 5 cannot use PSCI `CPU_OFF` (its firmware never restarts a core it switched off), so its secondaries flush their caches, post an arrival word and spin in the park page; the next kernel's `CPU_ON` answers `ALREADY_ON`, which counts as started when a mailbox write is posted (`kexec.cpuoff=1|0` overrides). On the Pi the firmware mailbox is drained of stale words first.
5. Purgatory (`purgatory_x86_64.s`, `purgatory_aarch64.s`) copies the segments and jumps. x86-64 clears PCIDE/LA57, sets `CR4 = PAE`, loads a null IDT and drops to 32-bit; AArch64 uses no SIMD, cleans the whole footprint including BSS, `ic iallu`, sets `SCTLR_EL1` and clears PAN.

**What survives the jump or a reset.**

| What | How |
|---|---|
| The old kernel's last console lines over a kexec | From the start of `kernel_kexec` every console line is also copied into a 16 KiB buffer (`prevlog.rs`). Its address rides in a private multiboot2 tag or `/chosen/leandros,kexec-prevlog`, never the command line. The next kernel prints it as `[prevkexec] ...` and frees it. This is how a machine without a serial port shows what the previous kernel did. |
| The last console lines over a restart | The same capture for a restart, power-off or halt, into 16 KiB at a fixed address (Pi 5: `0x0b000000`; elsewhere only with `ramlog=<phys>`; `ramlog=0` = off). The next boot prints it as `[prevreset] ...`. A power cut or another system booted in between loses it. |
| The end of the kernel log over a reset (`klog.keep=1`, off by default) | Instead of those console lines, the last 32 KiB of the kernel log go into a 64 KiB area ([keptlog.rs](../../kernel/src/keptlog.rs)): at `ramlog=<phys>`, else `0x0b000000` on the Pi 5, else the first free one of `0x0b000000`, `0x30000000` (x86-64) or `0x60000000`, `0x58000000`, `0x47000000` (AArch64). It is written after a panic or fatal-fault report, before every restart and after every line of a shutdown, without a lock or an allocation. Two slots take turns, each with magic, sequence, length and checksum, so a reset in the middle of a write leaves the record before it. The next boot reserves every free address of the list before the allocator starts (`[early] klog.keep: area at <address>`, or `no area, off`), takes the younger valid record, wipes the areas and prints `[prevreset] [klog.keep] …` with the last 4 KiB. The whole text is in `/proc/klog_prev` (0400), and `klogpersist` makes `/var/log/klog.persist.reset` (0600) of it. Not kept: a hang that the hardware watchdog ends, a panic before memory is up, a power cut. Suite `keptlog`. |
| The firmware's RAM list | Carried in the FDT as `/chosen/leandros,fw-ram` (for `/dev/mem`). |
| The boot FDT block (AArch64) | Each generation's 16 KiB (FDT plus park page) is left out of `/memory`; `kexec::return_boot_fdt()` gives it back to the allocator after arch init, so a chain does not gain a hole per generation. `kexec.fdt_low=1` and `kexec.keep_fdt_hole=1` are debug options. The FDT also carries the non-coherent DMA mode. |

Console and log lines carry an uptime prefix; `printk.time=0` turns it off.

**Tests.** Suites `kexectest`, `kexecfdt`, `kexecblk`, `kexecacpi`, `kexectryboot` (QEMU with TCG, HVF and KVM), with SMEP/SMAP on. It also runs on the laptop and the Pi 5; on a real Pi a kexec still deserves a look at the serial log.

### The EL2 stub and kexec across KVM and non-KVM kernels

A non-KVM AArch64 kernel drops from EL2 to EL1 at boot. It does not throw EL2 away: the drop path (`entry_aarch64.s` for the boot CPU, the stub in `arch/aarch64/src/smp.rs` for the others) first installs a small **EL2 stub** ([arch/aarch64/src/el2stub.s](../../arch/aarch64/src/el2stub.s)) that speaks the Linux `hyp-stub` HVC ABI: `HVC_SET_VECTORS` (0), `HVC_SOFT_RESTART` (1), `HVC_RESET_VECTORS` (2), `HVC_FINALISE_EL2` (3, not implemented) and a private ping (`0x4c450001`, answer `0x4c454c32`). The boot line reads `[el] running at EL1 (EL2 stub)`.

*Why:* the firmware enters at EL2 only once. With the stub, a KVM kernel entered by kexec gets EL2 back and runs VHE, and a KVM kernel that kexecs into a non-KVM kernel resets its EL2 state and drops to EL1, leaving the stub for the next hop. Without it a kernel kexec'd from an EL1 kernel could never provide `/dev/kvm`.

- **Decision at `kexec -l`.** The hand-over is by stub only when CPU 0 proved at boot that it installed the stub and, if the secondaries are parked, every secondary did. The stub is pinged then, because `HVC` is UNDEFINED when the firmware left `SCR_EL3.HCE` clear; a failed ping logs `[KEXEC] EL2 stub ping failed; EL1 handover`. The stub's 2 KiB vector table is copied into the park page. The jump logs `[KEXEC] EL2 handover: stub`, `vhe` or `none`. `kexec.el2=0` turns the EL2 hand-over off.
- **A VHE host** tears down what a guest may have left at EL2 before it kexecs (`hyp::kexec_reset_el2`, on every CPU): `VTTBR`, `CNTVOFF`, `HSTR`, `VPIDR`/`VMPIDR` back to reset values, `ICH_HCR` (or the GICv2 GICH registers) off, the EL2 and EL1 timers disabled, the PMU reset, `tlbi alle1`, and `VBAR_EL2` pointed at the park-page stub copy. `kexec.el2dump=1` prints each CPU's EL2 state around the reset.

Three boot paths reach the drop with different hardware state:

- **MMU off** (the Pi firmware, QEMU direct boot): `HCR_EL2` is written `RW`, and the CNTHCTL/CPTR_EL2 layout used afterwards depends on whether `E2H` stuck. CPUs without `FEAT_E2H0` hold `E2H` RES1: both stubs read it back and use the E2H layouts when it stays set. This case has not been run on real hardware.
- **Limine with E2H set and the MMU on** (QEMU `virtualization=on`, `el2_drop_mmu_on`): clearing `E2H` under a live EL2 translation regime would fault on the next fetch. The drop gives `TTBR0_EL2` a 1 GiB identity map, checks with `AT S1E2R` that every page of the drop code is identity-mapped, copies Limine's EL1 translation state to the `_EL12` aliases, converts to nVHE and installs the stub.
- **Fallback, the E2H-kept drop** (a page not identity-mapped, or an LPA2 CPU): keep `E2H`, clear only `TGE`, copy `MAIR`, `TCR`, `TTBR0/1` and `SCTLR` through the `_EL12` aliases and `eret` to EL1. That kernel has no stub, so a later kexec falls back to the EL1 jump.

Tests: suites `el2boot` and `kexecel2` (cases A, P, F1-F3, L, G). On the Pi 5 all three chains (non-KVM to KVM through the stub, KVM to KVM in VHE, KVM to non-KVM) pass with four CPUs.

### EL2 / VHE (KVM builds only)

With Kconfig `KVM` off, every entry path drops from EL2 to EL1: `check_el2` in `entry_aarch64.s` and the stub in `arch/aarch64/src/smp.rs` assemble with `KVM_VHE=0`.

With `KVM` set to `y` or `m` (hidden symbol `KVM_HOST`, cargo feature `drv-kvm-host`; with `m`, `/dev/kvm` itself is the loadable module and the EL2 substrate stays built in) and a CPU with VHE (`ID_AA64MMFR1_EL1.VH`), all CPUs stay at EL2 with `HCR_EL2 = RW|TGE|E2H` (+`API|APK` with PAuth), on the Limine path (which enters at EL2 with E2H=1 and the MMU on) and on the direct path. `CNTHCTL_EL2` is written in the E2H layout, `CPTR_EL2` opens FP/SVE/SME, and `ICC_SRE_EL2` gets SRE|Enable. A CPU without VHE, or an MMU-on entry with E2H=0, still takes the EL1 drop. The host tick moves from CNTV (PPI 27) to CNTHP (INTID 26, the GTDT "EL2 timer GSIV" when ACPI provides it). The boot log prints `[el] running at EL2 (VHE)`. Tests: `runtests kvmvhe` (QEMU `virt,virtualization=on`, `LEANDROS_VIRT=1`) and `ktest=elcheck`.

The rest of KVM is in [kvm.md](kvm.md).

## Kernel command-line options

<a id="kernel-command-line-knobs-added-in-december-2026"></a>
Read once at boot (`/proc/cmdline` shows the line); an unknown or malformed value keeps the default. The owning page has the detail. Options of one driver or file system that are not listed here are on that page.

**Boot, panic, restart, kexec**

| Option | Default | Effect | Page |
|---|---|---|---|
| `root=`, `rootwait=SECS`, `root.fail=reboot` | auto, `30`, park | which device is `/dev/root`, how long `init` waits for it, what it does without it | [above](#choosing-the-root-root-is-strict) |
| `panic=SECS` | `0` (Pi 5: `5`) | restart after a panic; `0` stays, negative restarts at once | [above](#panic-and-fatal-kernel-faults) |
| `ramlog=PHYS` | `0x0b000000` on the Pi 5, else off | 16 KiB of RAM that keep the last console lines over a restart; `0` = off | [above](#kexec-leandros-to-leandros) |
| `klog.keep=1` | off | the end of the kernel log survives a reset in RAM | [above](#kexec-leandros-to-leandros) |
| `printk.time=` | `1` | `0`: no uptime prefix on console and log lines | |
| `reboot.quiesce=`, `reboot.method=`, `reboot.type=`, `reboot.hda_crst=`, `reboot.xhci_hcrst=`, `reboot.usb_vbus=`, `reboot.busmaster=` | see `power.rs` | device quiesce and reset method of a restart | [above](#restart-power-off-and-the-pi-5-tryboot) |
| `kexec.devreset=`, `kexec.sbr=`, `kexec.fbreset=`, `kexec.cpuoff=`, `kexec.el2=`, `kexec.el2dump=`, `kexec.fdt_low=`, `kexec.keep_fdt_hole=` | `1`, `1`, `0`, auto, `1`, `0`, `0`, `0` | PCI resets, CPU parking and EL2 hand-over of a kexec | [above](#kexec-leandros-to-leandros) |
| `leandros.tryboot=1`, `tryboot.deadline=SECS`, `tryboot.arm=SECS` | off, `900`, off | Pi 5 trial boot and its deadline; arm a kexec trial deadline | [above](#restart-power-off-and-the-pi-5-tryboot), [raspberry-pi-5](../hardware/raspberry-pi-5.md) |
| `wdt.user=`, `wdt.fch=SECS`, `trial.deadline=MIN` | on, off, off | `/dev/watchdog`; AMD FCH hardware watchdog (a deadline trial turns it on) | [raspberry-pi-5](../hardware/raspberry-pi-5.md), [pc](../hardware/pc.md) |
| `hb=`, `hb.secs=` | on for the Pi 5, `300` | periodic heartbeat line on the console | [raspberry-pi-5](../hardware/raspberry-pi-5.md) |
| `mm.hhdmfill=`, `direct.acpimap=` | on | `0`: do not fill HHDM gaps; do not map ACPI tables on a direct x86-64 boot | above |
| `acpi=force` | off | AArch64: take the platform from ACPI, ignore the DTB | [arch-aarch64](arch-aarch64.md#acpi-only-boot-acpiforce) |
| `ktest=NAME` | off | run a kernel self-test thread after boot | [testing](../development/testing.md) |
| `panic.test=MS`, `fault.test=MS`, `stop.test_hold=`, `stop.test_fault=`, `stop.test_hang=sync` | off | tests of panic, fatal fault and CPU stop (suites `stoplock`, `wdt`) | [above](#panic-and-fatal-kernel-faults) |

**Architecture and scheduler**

| Option | Default | Effect | Page |
|---|---|---|---|
| `pan=strict\|audit\|off` | `strict` | SMEP/SMAP (x86-64) and PAN (AArch64) | [memory](memory.md) |
| `ksync.atomic_sleep=strict` | off | panic on a sleep in atomic context and on user-root faults (AArch64) | [invariants](invariants.md) |
| `a64.zeroroot=` | `1` | `1`: no return to user space writes `TTBR0`, only dispatch and `execve` do; `0`: a return does if its frame names another root | [arch-aarch64](arch-aarch64.md#user-roots-between-tasks) |
| `a64.asid=` | `0` | `1` marks user pages non-global and flushes one ASID per dispatch instead of the TLB; includes `a64.zeroroot=1` | [arch-aarch64](arch-aarch64.md#user-asid) |
| `a64.tlbirepeat=` | auto | `1`/`0` forces the second TLBI + DSB of some cores' errata on/off | [arch-aarch64](arch-aarch64.md#tlb-maintenance) |
| `a64.retflush=` | `0` | `1` flushes the TLB on every return to user | [arch-aarch64](arch-aarch64.md#user-roots-between-tasks) |
| `stop.fiq=` | `0` | `1` also stops CPUs that keep interrupts masked (panic, reboot, power-off, kexec), with an FIQ; GICv3, kernel at EL1 | [arch-aarch64](arch-aarch64.md#gicv2-and-gicv3) |
| `gic.its=`, `gic.its.force=`, `its.sweep=`, `its.lab=`, `its.diag2=` | `1`, off | `gic.its=0` keeps INTx; the rest are GICv3 ITS diagnostics | [arch-aarch64](arch-aarch64.md#msi--msi-x-through-the-gicv3-its) |
| `x86.sysret=` | `1` | `0` exits system calls with `iretq` | [arch-x86_64](arch-x86_64.md#syscall-entry-and-per-cpu-stacks) |
| `apic.x2apic=`, `timer.tscdeadline=` | on | `0` disables x2APIC / TSC-deadline under a hypervisor | [arch-x86_64](arch-x86_64.md#apic-and-x2apic) |
| `pveoi=` | on | `0` sends every EOI to the APIC under KVM (no paravirtual EOI) | [arch-x86_64](arch-x86_64.md#apic-and-x2apic) |
| `tlb.ipicast=` | `1` | `0` sends one shootdown IPI per CPU instead of one per x2APIC cluster | [arch-x86_64](arch-x86_64.md#tlb-shootdown) |
| `tlb.off=N` | `0` | TLB-shootdown experiment selector (test aid) | [memory](memory.md) |
| `amdvi.off=` | `0` | `1` skips AMD-Vi detection | [arch-x86_64](arch-x86_64.md) |
| `idle=hlt\|mwait\|poll`, `cpuidle.off=`, `cpuidle.max=N\|NAME`, `intel_idle.max_cstate=`, `idle.max_latency_us=N`, `cpuidle.governor=ladder\|teo` | `hlt`, all states, no limit, `ladder` | x86-64 idle states (MWAIT: Skylake and Kaby Lake on bare metal); `/proc/cpuidle` shows use and package residency | [scheduler](scheduler.md) |
| `stealtime=` | `1` | `0` ignores the hypervisor's steal-time record | [scheduler](scheduler.md) |
| `vdso.tsc=` | auto | `0`/`1` force the vDSO user-mode clock off/on | [time](time.md) |
| `sched.rt=` | `0` | `1`: SCHED_FIFO, SCHED_RR and SCHED_IDLE have an effect; they are kept and reported either way | [scheduler](scheduler.md) |
| `sched.killunwind=` | `1` | a thread killed inside a system call leaves it by itself and gives back what the call held; `0`: it is freed where it sleeps | [processes](processes.md) |
| `sched.fsctx=` | on | `0` disables the lock-free fs/credential snapshot | [processes](processes.md) |
| `sched.kwakelocal=` | `0` | `1` keeps a task woken by an interrupt on that CPU, without a kick to another one | [scheduler](scheduler.md) |
| `sched.prof=` | `0` | `1` enables per-path profiling counters | [scheduler](scheduler.md) |
| `sched.tickcyc=` | `0` | `1` (AArch64): the record of a late timer tick (`# late_tick` in `/proc/rqhold`) also says how long the CPU executed meanwhile (`ran_ms`) and how long the due interrupt waited with interrupts open (`open_ms`); `host 0` or `1` is the verdict whether the host paused the CPU | [scheduler](scheduler.md) |
| `kstack.trace=` | `0` | `1` records the deepest kernel stacks per syscall in `/proc/kstackstat` | [invariants](invariants.md) |

**Memory**

| Option | Default | Effect | Page |
|---|---|---|---|
| `pcache=`, `pcache.max_mb=N` | `1`, half of RAM | `pcache=0`: no page cache for `read(2)`; the cache's cap | [memory](memory.md) |
| `mm.pcp=`, `mm.mag=` | on | `0` disables per-CPU page lists / slab magazines | [memory](memory.md) |
| `mm.prefarr=` | `1` | `0` returns page reference counts to the map-based path | [memory](memory.md) |
| `mm.fawin=`, `mm.faalign=`, `mm.faadapt=`, `mm.farun=` | `16`, `0`, `0`, `0` | fault-around window in pages, its alignment, adaptive growth, neighbours mapped as one run | [memory](memory.md) |
| `mm.forkskip=` | `1` | `0`: fork also shares the clean pages of private file mappings | [memory](memory.md) |
| `mm.tmplazy=1` | off | private maps of tmpfs files are copy-on-write aliases faulted in on demand instead of a copy made at mmap time | [memory](memory.md) |
| `mm.copytrack=` | on | `0`: writes to a private copy of a tmpfs file are not noted, so `smaps` shows them as file pages; saves the fault of each page's first write | [memory](memory.md#shared-tmpfs-and-memfd-mappings-vmos) |
| `mm.kshrink=` | `0` | `1`: when memory stays short after page-cache reclaim, the file systems give back names, inodes and metadata as well | [memory](memory.md) |
| `mm.reserve=A-B` | none | keeps physical ranges out of the allocator | [memory](memory.md) |
| `memcg=` | `0` | `1` counts the memory of each cgroup and enforces `memory.max` | [memory](memory.md) |
| `mm.shmmax_mb=` | `0` (no limit) | the most shared anonymous memory, System V segments, memfds and built-in tmpfs together, in MiB; over it an access gets SIGBUS and a write `ENOSPC` | [memory](memory.md) |
| `kalloc.kill=` | `0` | `1`: a kernel allocation that must not fail and finds no memory ends the program that asked instead of stopping the machine; injected failures under a lock are only listed | [memory](memory.md) |
| `mm.failinj=`, `kmem.failinj=`, `tasktab.failgrow=` | off | allocation-failure injection (tests) | [memory](memory.md) |

**System calls, processes, namespaces**

| Option | Default | Effect | Page |
|---|---|---|---|
| `abi.lax=` | `1` | `0` refuses an option number of `setsockopt`, `prctl`, `madvise` or `fcntl` that no table knows | [syscalls](syscalls.md) |
| `aio=1` | off | Linux AIO: `io_setup`, `io_submit` and the others | [syscalls](syscalls.md) |
| `io_uring=1` | off | io_uring: `io_uring_setup`, `io_uring_enter`, `io_uring_register` | [syscalls](syscalls.md#io_uring-io_uring1) |
| `epoll.ready=`, `epoll.kids=`, `poll.ready=` | `1` | `0` returns to re-probing every descriptor after a wake | [event-loop](event-loop.md) |
| `landlock=` | `off` | `on` switches Landlock on | [namespaces](namespaces.md#landlock) |
| `yama.ptrace_scope=` | no `ptrace` | `0`-`3` switch `ptrace(2)`, `process_vm_readv`/`writev` and other processes' `/proc/<pid>/mem` on with that scope | [processes](processes.md) |
| `console.sharedflags=1` | off | the status flags of the console belong to its open file, as on Linux | [processes](processes.md) |
| `vfs.mnttree=` | `0` | `1` gives init a mount namespace with a tree of its own; the state is in `/proc/leandros_mnttree` | [namespaces](namespaces.md#mount-namespaces) |
| `vfs.bindid=1`, `vfs.cwdref=1` | off | a bind mount goes by the volume, not the path; `chdir` and `chroot` hold their directory open | [namespaces](namespaces.md) |
| `kmod.helper=1` | off | the kernel's own module loading obeys `/etc/modprobe.d` | [modules](modules.md) |

**File systems**

| Option | Default | Effect | Page |
|---|---|---|---|
| `fscore.fs=` | | no effect any more: every file system runs on fscore (xfs parses the word, f2fs logs it) | [fscore](../servers/fscore.md#kernel-command-line-knobs) |
| `fscore.pcache=` | `1` | per-CPU path cache: `0` off, `verify` compare | [fscore](../servers/fscore.md) |
| `fscore.fillg=`, `fscore.pattr=`, `vfs.fastopen=`, `vfs.fast=` | `1`, `1`, `1`, `0` | fscore and VFS fast paths | [fscore](../servers/fscore.md#kernel-command-line-knobs) |
| `fscore.onecopy=`, `fscore.readpin=` | off | overwrites of cached pages with one copy; cached reads over 8 KiB with one lock hold | [fscore](../servers/fscore.md) |
| `fs.sharedmnt=1` | off | further mounts of one xfs, vfat, exfat or ext4/3/2 volume are handled as those of f2fs | [fscore mounts](../design/fscore-mount.md) |
| `memfd.memfs=`, `tmpfs.builtin=` | off | `memfd.memfs=1`: memfds on memfs. `tmpfs.builtin=` `all` or a comma list of `tmp`, `shm`, `run`: these trees are memfs instances from boot | [memfs](../design/fscore-memfs.md) |
| `tmpfs.memfs=` | `1` | `0` restores the previous VFS-served tmpfs | [fscore](../servers/fscore.md) |
| `ovl.layer_read=` | `0` | `1`: `read(2)` on an overlay uses the page cache of the layer's file | [overlay](../design/overlay.md) |
| `xfs.mountro=`, `xfs.dirty=`, `xfs.cache_mb=` | `0`, `recover`, `8` | xfs mount policy and cache | [filesystems](../servers/filesystems.md#xfs) |
| `xfs.rw=`, `xfs.rw_uuid=`, `xfs.rw_data=`, `xfs.rw_recover=`, `xfs.rw_parent=`, `xfs.rw_reflink=` | `0`, none, `0`, `0`, `0`, `0` | read-write xfs mounts of the listed volumes, and what they may do | [filesystems](../servers/filesystems.md#xfs) |
| `f2fs.ownerfix=`, `f2fs.ssafix=1` | off | check or repair block ownership at mount | [f2fs](../servers/f2fs.md#nat-owner-repair) |
| `f2fs.wbatch=`, `serve.fastw=`, `f2fs.jguard=` | `1`, `1`, `1` | `0` turns off batched f2fs writes, the direct write path of served file systems, the journal guard of fsync | [f2fs](../servers/f2fs.md#kernel-command-line-knobs) |
| `f2fs.mra=` | `8` | f2fs metadata readahead batch | [f2fs](../servers/f2fs.md#kernel-command-line-knobs) |
| `f2fs.lxcp=1`, `f2fs.diozc=1` | off | checkpoints that Linux can read after a power cut; `O_DIRECT` overwrites without a copy | [f2fs](../servers/f2fs.md#kernel-command-line-knobs) |
| `fsync.console=1` | off | f2fs `[fsync]` and `[ckpt]` summaries on the console too | [f2fs](../servers/f2fs.md#kernel-command-line-knobs) |

**Devices, network, KVM**

| Option | Default | Effect | Page |
|---|---|---|---|
| `pci.scan=` | auto | `flat` probes all 256 PCI buses also in a virtual machine with one root bus | [drivers](../hardware/drivers.md) |
| `nvme.queues=N`, `nvme.spin=NS`, `nvme.lat=1`, `nvme.msix=1`, `nvme.irqaff=1`, `nvme.park=untimed` | auto, `0`, off, off, off, `timed` | I/O queue pairs; nanoseconds an MSI-X waiter spins before parking; latency histograms in `/proc/nvme`; interrupts per queue and their CPU; park without the 2 ms slice, with a watchdog thread for lost interrupts | [drivers](../hardware/drivers.md) |
| `usb-storage.fua=`, `usb-storage.discard=` | `1`, `0` | SCSI FUA writes; UNMAP for discard | [drivers](../hardware/drivers.md), [block devices](../servers/block-devices.md#discard) |
| `sdhci.discard=`, `sdhci.cmd23=`, `sdhci.verify=` | `0`, `1` (Pi 4: `0`), `0` | SD card: erase free blocks, announce multi-block requests, read back and compare | [raspberry-pi-5](../hardware/raspberry-pi-5.md) |
| `thermal.crit_action=` | `poweroff` | `log`: only log a critical temperature | [drivers](../hardware/drivers.md) |
| `i2c.dev_write=1`, `i2c.stub=1` | off | root may write through `/dev/i2c-N`; fake SMBus host | [i2c](i2c.md) |
| `hevc.main10=1`, `hevc.zerocopy=1`, `hevc.reset=1` | off | Pi 5 HEVC decoder: 10-bit streams, decode into the client's buffers, reset after a timeout | [v4l2-hevc](../graphics/v4l2-hevc.md) |
| `pi.kms.yuv=1`, `pi.kms.scale=1` | off | Pi 5 display: YUV overlays, scaled and mirrored overlays | [pi-kms](../graphics/pi-kms.md) |
| `brcmf.pm=` | `2` | Pi Wi-Fi power save (`auto`: the firmware's setting) | [raspberry-pi-5](../hardware/raspberry-pi-5.md) |
| `mbox.dead=` | off | test: the Pi firmware mailbox seems to stop | [raspberry-pi-5](../hardware/raspberry-pi-5.md) |
| `mt7921=1` with `mt7921.test=bm1` (`bm2`, `bm3`) or `mt7921.net=1` | off | one bring-up trial of the MediaTek Wi-Fi card, or use it as a network interface | [drivers](../hardware/drivers.md) |
| `amdgpu.fake=1`, `drm.testfmts=1`, `mt7921.sim=1` | off | test backends | [drivers](../hardware/drivers.md) |
| `ena.keepalive=` | on | `0` ignores ENA keep-alive loss | [aws-ec2](../hardware/aws-ec2.md) |
| `net.maxmem_mb=` | `0` (no limit) | the most memory the buffers of all sockets take, in MiB; at the limit new sockets get smaller buffers, then `ENOMEM` | [networking](../servers/networking.md) |
| `net.lopoll=`, `net.loshard=`, `net.txresv=`, `net.rxresv=`, `tcp.sack=` | `1`, `0`, `4096`, `4096`, `2` | loopback and socket-path tuning | [networking](../servers/networking.md) |
| `net.rxall=` | off | lets `e1000e`, `r8169` and `macb` hand over frames for other addresses (macvlan) | [networking](../servers/networking.md) |
| `net.syndiag=` | `0` | `1` traces SYN handling | [networking](../servers/networking.md) |
| `net.bcastnet=` | `0` | `1` brings back a wake of every socket waiter at most every 100 ms while the stack is active; for comparisons | [networking](../servers/networking.md#boot-options) |
| `kvm.srso=` | `ibpb_exit` | `off`: no IBPB per VM exit (trusted guests only) | [kvm](kvm.md) |
| `kvm.irqchip=`, `kvm.tsc_scaling=`, `kvm.large_pages=`, `kvm.smm=` | `off` | x86-64 guests: PIC, IOAPIC and PIT in the kernel; a guest TSC at another rate; 2 MiB nested-table entries; system management mode | [kvm](kvm.md) |

## Design decisions

### Limine everywhere, with the direct paths kept alive

*Choice:* boot through Limine on every supported target, including the Pi 5 (through a vendored UEFI firmware), and keep a direct path per architecture.
*Why:* one boot protocol means one memory-map shape, one HHDM, one framebuffer hand-off and one module loader across QEMU, real PCs and the Pi. The direct paths are kept because kexec uses them and because they are the only way to boot when firmware or the boot loader is the thing under test.
*Cost:* every direct path must do again what Limine does for free: reserve the image and initrd, supply fallback MMIO addresses, and zero BSS before building page tables in it.

### Fixed QEMU fallbacks are gated by board

When neither a DTB nor ACPI is available the kernel assumes QEMU `virt`: PL011 at `0x0900_0000`, PCIe ECAM at `0x40_1000_0000`. Those fallbacks are compiled out of `rpi5`/`raspi4b` builds, where the UART base is a compile-time constant and `raspi4b` has no PCIe window at all: probing a phantom ECAM there reads unbacked memory.

### Reserve the first megabyte, always

`mm::buddy` never hands out memory below 1 MiB, whatever the map says. Physical address 0 is the free lists' null-link sentinel, and the same megabyte holds the secondary-CPU start-up trampoline at `0x7000` and real-mode firmware structures. Linux reserves it for the same reasons.

## Limitations and open work

- **AArch64 direct boot under HVF hangs** (vCPU spinning at PC `0x200`, no serial output), an upstream QEMU fault. Limine under HVF works and is the default; the launchers force TCG for direct boot.
- The direct-boot park loop of `entry_aarch64.s` elects the boot CPU on `MPIDR.Aff0` (the `raspi4b` path only); dense CPU indices are assigned later, at SMP start-up ([scheduler.md](scheduler.md)).
- `KASLR` is off.
- kexec to or from Linux is not supported.

## Code and tests

| What | Where |
|---|---|
| Entry assembly | [kernel/src/entry_x86_64.s](../../kernel/src/entry_x86_64.s), [kernel/src/entry_aarch64.s](../../kernel/src/entry_aarch64.s) |
| `kernel_main`, Limine requests, console staging, panic | [kernel/src/main.rs](../../kernel/src/main.rs) |
| Kernel init task | [kernel/src/init.rs](../../kernel/src/init.rs) |
| Boot-information parsers | [boot/src/limine.rs](../../boot/src/limine.rs), [boot/src/device_tree.rs](../../boot/src/device_tree.rs), [boot/src/multiboot2.rs](../../boot/src/multiboot2.rs), [boot/src/acpi.rs](../../boot/src/acpi.rs) |
| Restart, power-off, kexec, tryboot | [kernel/src/power.rs](../../kernel/src/power.rs), [kernel/src/kexec/](../../kernel/src/kexec), [kernel/src/tryboot.rs](../../kernel/src/tryboot.rs) |
| Linker scripts, Limine configuration | [linkers/](../../linkers), [limine/limine.conf](../../limine/limine.conf) |

Every change to boot is verified by booting **both** architectures to a login prompt (`./scripts/run-qemu.sh aarch64`, `./scripts/run-qemu.sh x86_64`); the regression suites then run on that boot ([development/testing.md](../development/testing.md)). Boot lines worth knowing: `[MEMMAP]` prints the whole map once, `[ARCH] MAIR_EL1 before=… after=…` and `[ARCH] IA32_PAT before=… after=… wc=1` show the attribute set-up, and `[SMP]`/`[GIC]` lines report CPU enumeration and the GIC version.

## See also

- [arch-x86_64.md](arch-x86_64.md), [arch-aarch64.md](arch-aarch64.md): what arch init sets up
- [memory.md](memory.md): what `mm::init_with_map` builds
- [hardware/raspberry-pi-5.md](../hardware/raspberry-pi-5.md) and [hardware/pc.md](../hardware/pc.md): boot on real hardware
- [getting-started/running.md](../getting-started/running.md): boot modes and accelerators
- [development/conventions.md](../development/conventions.md): the Limine revision rule as project policy
