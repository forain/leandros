# Boot

How a LeandrOS kernel gets from firmware to the first user process on both architectures: the Limine path (the default everywhere), the direct paths (QEMU `-kernel`/PVH and the Raspberry Pi firmware), the exact order of `kernel_main`, and the hand-off to userspace `init`. The one hard rule: **the Limine base revision is 6 and is never lowered.**

## Overview

| Path | Used by | Entry state | Boot information |
|---|---|---|---|
| **Limine (UEFI)** | x86-64 and AArch64 under QEMU (default `run-qemu.sh` mode), USB sticks on a real PC, the RPi 5 via the vendored `RPI_EFI.fd` | Long mode / EL1, paging on, kernel linked at `0xffff_ffff_8000_0000`, HHDM supplied | Static Limine request structs in the image |
| **Direct, AArch64** | `run-qemu.sh --direct` (QEMU `-kernel`), RPi 5 firmware loading `kernel.elf`, QEMU `raspi4b` | MMU off, maybe EL3 or EL2, `x0` = DTB (or 0) | Flattened device tree, or fixed QEMU `virt` fallbacks |
| **Direct, x86-64** | `run-qemu.sh --direct` (PVH entry) | 32-bit protected mode | multiboot2 if present, else a fixed QEMU memory map |

The kernel ELF carries headers for all of them at once: Limine requests, a multiboot2 header, a multiboot1 header and a Xen PVH note on x86-64 ([kernel/src/entry_x86_64.s](../../kernel/src/entry_x86_64.s)); an arm64 Linux `Image` header on AArch64 ([kernel/src/entry_aarch64.s](../../kernel/src/entry_aarch64.s)). The linker scripts are in [linkers/](../../linkers): `x86_64.ld` and `aarch64.ld` link at `0xffff_ffff_8000_0000` for Limine; the `-direct` variants link at `0xffff_ffff_8000_0000` (x86-64, loaded at 1 MiB) and `0xffff_8000_0000_0000 + 0x4008_0000` (AArch64 QEMU `virt`; `0x0020_0000` on `--rpi5`).

## How it works

### The Limine protocol and the revision-6 invariant

`kernel_main` lives in [kernel/src/main.rs](../../kernel/src/main.rs). The image declares `limine::BaseRevision::with_revision(6)` and requests the HHDM, the memory map, a framebuffer, modules (the initrd), the RSDP, the executable address, the DTB, the executable command line and the executable file (used to identify the boot disk). Responses are parsed by [boot/src/limine.rs](../../boot/src/limine.rs) into a `boot::BootInfo` ([boot/src/lib.rs](../../boot/src/lib.rs)). The configuration is [limine/limine.conf](../../limine/limine.conf) (protocol `limine`, `KASLR: no`, 1920x1080x32); `build-all.sh` pins Limine 11.4.1.

**Minimum Limine base revision is 6. Do not lower it.** Several things in the kernel depend on revision-6 semantics, and lowering the revision does not fail loudly — it changes what the loader maps:

- Revision ≥ 1 does **not** map MMIO into the HHDM. The kernel therefore maps every device it touches explicitly: the LAPIC and framebuffer on x86-64 ([arch/x86_64/src/lib.rs](../../arch/x86_64/src/lib.rs)), the PL011, GIC distributor/CPU interface/redistributors and PL031 on AArch64 ([arch/aarch64/src/lib.rs](../../arch/aarch64/src/lib.rs)), PCI ECAM, and everything `ioremap` hands out ([memory.md](memory.md#kernel-mappings-device-memory-and-the-kva-window)).
- The x86-64 PAT analysis rests on what Limine 11.4.1 writes to `IA32_PAT` (WC at PA5) and on the shape of the HHDM it builds ([arch-x86_64.md](arch-x86_64.md#pat-identical-on-every-cpu)).
- The boot-disk identity is read from Limine's `struct limine_file` at the protocol's own offsets, because the `limine` crate 0.6.3's struct is wrong for this revision (it omits two words and its GUID type is not `repr(C)`); verified against a raw dump on a USB stick, 2026-10-05 (`d39f97c`).

The initrd is an uncompressed newc CPIO archive. It is shipped in the FAT image as `initrd.gz` (a historical name) and loaded as a Limine module; the kernel looks for `bin/init` in it ([kernel/src/init.rs](../../kernel/src/init.rs)).

### AArch64 entry

`_start` in [kernel/src/entry_aarch64.s](../../kernel/src/entry_aarch64.s):

1. **Park secondary cores** by `MPIDR_EL1.Aff0` (QEMU `raspi4b` releases all four cores at once; an earlier `LDAXR/STLXR` first-core-wins election livelocked under TCG's exclusive monitor with four contending vCPUs, so the gate is a purely local MPIDR read).
2. **Drop EL3 → EL2** if needed (QEMU `raspi4b` resets into EL3).
3. **Drop EL2 → EL1** if needed (QEMU `-kernel` with `-cpu max`, and the RPi 5 firmware, enter at EL2; Limine enters at EL1). Before the drop it records `boot_entered_el2` (QEMU then exposes PSCI on the SMC conduit instead of HVC), opens `CNTHCTL_EL2` so EL1 can read the counters, and sets `ICC_SRE_EL2.Enable` when the CPU has a GICv3 system-register interface so EL1's `ICC_SRE_EL1` access does not trap into EL2 vectors that are never installed. `0x9` (SRE|Enable) is not an AArch64 logical immediate: it is built with `mov` + `orr`.
4. **Limine path (MMU on):** translate addresses through the executable-address response and continue at EL1 with the loader's tables.
5. **Direct path (MMU off):** zero BSS first (the early page tables live in BSS), build `early_pgtables` (identity + HHDM 1 GiB blocks for 0–4 GiB, Normal memory above 4 GiB up to 16 GiB, Device blocks for the BCM2712 UART/GIC window), program MAIR and TCR, then enable the MMU **and** the caches together.
6. Install `VBAR_EL1`, call `kernel_main(dtb_ptr)`.

Two lessons from the first real Pi 5 boots are encoded in step 5 and documented in place:

- **The table walker must be cacheable.** The TCR value sets IRGN/ORGN to write-back and SH to inner-shareable. With a non-cacheable walker and `SCTLR_EL1.C` set, every mapping created after the caches come on is invisible to translation: `handle_page_fault` installs a correct PTE, reports success, and EL0 re-faults on the same instruction forever, silently. QEMU never showed it.
- **Caches must be on before the first lock.** With `SCTLR_EL1.C` clear every access is Normal non-cacheable, and the exclusive monitor can fail `STXR` permanently on non-cacheable memory, so the first `spin::Mutex::lock()` (`mm::buddy::reserve_range`) never completed on a Cortex-A76. TCG implements exclusives regardless of cacheability, which is why the direct path "worked" in emulation for years.

The history of getting AArch64 to EL0 at all — the switch from the physical to the virtual timer, page-table access through the HHDM, the dynamic `UART_BASE`, ELF cache maintenance — is the historical record [design/aarch64-boot-investigation.md](../design/aarch64-boot-investigation.md). Its "blocking issue at `eret`" is long resolved.

### x86-64 entry

Under Limine the CPU arrives in long mode with paging on at `_start` (`cli`, then the common path into `kernel_main(0)`; Limine boot data comes from the static request structs, not an argument). The PVH entry `_start_pvh` brings up the serial port, builds a GDT and identity/HHDM page tables for the low 2 GiB, enables long mode (setting `EFER.LME` only — `NXE` is set later by the kernel), and joins the same path with the multiboot2 information pointer. (`kernel/src/x86_64_start.rs` is an unused alternative naked-function entry; it is not a module of the kernel crate.)

### `kernel_main`, in order

The order matters and differs from the older README flow charts in one important way: **the memory manager comes up before arch init on both architectures**, because arch init needs the buddy allocator for the page tables it builds when it maps devices.

1. **Parse boot information.** Limine: `boot::limine::parse_with_requests`. Direct AArch64: validate `x0` as a DTB, otherwise scan 1–2 GiB of RAM for the FDT magic (QEMU `-kernel` with an ELF enters with `x0 = 0` but still loads a DTB), then `boot::device_tree::parse` ([boot/src/device_tree.rs](../../boot/src/device_tree.rs)); failing that, a fixed 1 GiB map at `0x4000_0000`. Direct x86-64: `boot::multiboot2::parse`, else a fixed map below 2 GiB.
2. **Direct paths only: reserve what the map does not.** A DTB calls *all* RAM available, unlike Limine, which marks the kernel and modules reserved. The kernel image (`KERNEL_PHYS..__bss_end`), the initrd (at a fixed physical address placed by `run-qemu.sh`'s `-device loader`, or `0x1000_0000` on the Pi) and, on the Pi, the VideoCore framebuffer are passed to `mm::buddy::reserve_range` (8 slots). On `rpi5` the PCIe ECAM base is zeroed: BCM2712 publishes an ECAM node, but scanning it without link training produces asynchronous external aborts that arrive, all at once, when the scheduler first unmasks `DAIF.A` to enter userspace — implicating an innocent `init`.
3. **`mm::init_with_map`** — HHDM offset, buddy (minus the low 1 MiB), per-call-site page tags, slab, atomic pool ([memory.md](memory.md)).
4. **Arch init** — `arch_x86_64::init` (PAT, GDT/TSS, IDT, SSE and `CR0.WP`, LAPIC/framebuffer mapping, MADT CPU discovery, APIC, IOAPIC, timer calibration, SYSCALL MSRs, SMP start-up) or `arch_aarch64::init` (FP/SIMD access, MAIR index 2, SCTLR EL0 cache bits, UART/GIC/RTC/framebuffer mapping, vectors, GIC, timer, PSCI SMP). APs come up last and park in `sched::ap_entry` until the BSP opens the scheduler. See [arch-x86_64.md](arch-x86_64.md) and [arch-aarch64.md](arch-aarch64.md).
5. On x86-64, ACPI FADT power registers and the PS/2 controller probe.
6. **`time_init`** (wall-clock epoch from the RTC) and **`kfacil_init`** (the kernel VA window's top-level entry must exist before the first user page table copies the kernel half; ACPI MCFG ECAM on x86-64).
7. AArch64 only: if Limine supplied no DTB-derived UART/ECAM, search RAM for a DTB, then fall back to ACPI MCFG. This runs after arch init because the DTB parser's struct zeroing used to emit SIMD instructions before FP was enabled.
8. **PCI** — map bus 0 of ECAM (AArch64: as Device memory; it is not in the HHDM) and scan.
9. **Framebuffer console** — the bootloader framebuffer if there is one; otherwise (the normal AArch64 `virtio-gpu-pci` case, which has no GOP) bring up virtio-gpu and create a scanout-backed surface. Then `tty_server::vt::init`. See [graphics/console.md](../graphics/console.md).
10. **Seed the CSPRNG** (virtio-rng, `/chosen/rng-seed`, CPU generator, jitter) before any user process exists.
11. **`init::init_task_main`** — next section.

### `init_task_main` and the hand-off

[kernel/src/init.rs](../../kernel/src/init.rs), still on the boot stack, single-threaded:

1. `ipc::init` (registers the task-exit hook that releases a dying task's ports), the file-backing hooks for demand-paged exec, and the exit-teardown hook that frees fds/pipes/sockets/TTY state on every path out of a task.
2. **In-kernel servers:** VFS, evdev (+ virtio keyboard), DRM, PipeWire. Their port numbers are recorded for auxv ([ipc.md](ipc.md#auxv-service-discovery)).
3. Tick hook and per-CPU deadline hook for poll/epoll/timerfd deadlines; the monotonic clock source for `sched` ([time.md](time.md)).
4. **Block devices** and their VFS backend, the boot-disk identity (the `/dev/root` tie-break), **USB** (xHCI, USB mass storage registered as `sdX` before userspace looks for its root), the read-only NVIDIA probe, the **persistent log**, then **networking** (virtio-net, `net_server`, and the `net_daemon` kernel task).
5. **Load `/bin/init` from the initrd** into a fresh address space (static ET_EXEC, bias 0), map a 1 MiB demand-paged stack ending at `0x1000_0000`, spawn it as PID 1 and record it as the reaper of orphans.
6. Start the system work queue (`[kworker]`), the `request_firmware` backend, the `ktest` thread if requested; enable per-CPU console staging; **`sched::run()`**, which opens `SCHED_ONLINE` and releases the parked APs.

The filesystems are **not** mounted by the kernel. Userspace `init` starts the servers it owns, waits for and mounts `/dev/root` (and `/data`, `nofail`), `pivot_root`s, and starts the graphical login and the serial getty, each supervised and respawned independently:

```
init (PID 1) → mount / (f2fs on /dev/root) and /data
             → graphical login (default; skipped if /etc/leandros/text-login exists):
                 greetd → cosmic-comp (kiosk) → greeter-launch
                        → cosmic-greeter → authenticates → cosmic-session → COSMIC desktop
             → serial getty loop (always): /bin/login → authenticate against /etc/shadow
                        → setresuid/setresgid → brush → (optionally) start-cosmic manually
```

The userspace half is documented in [desktop/login.md](../desktop/login.md), [getting-started/logging-in.md](../getting-started/logging-in.md) and [userland/programs.md](../userland/programs.md).

### Early boot on AArch64: a reachable UART, the HHDM fill, DTB reservations

- **Early exception vectors and UART (lane earlyuart, 2026-10-24).** `arch/aarch64/src/early.rs::setup` runs first in `kernel_main` on the Limine path. It installs the kernel vector table (`VBAR_EL1`, early flag set) so a fault before `arch_aarch64::init` is reported instead of spinning at `VBAR + 0x200`, and makes the physical PL011 reachable: an `AT S1E1W` probe decides whether the firmware's tables already map it; if not, and TTBR0 is 4 KiB/48-bit with an empty `L0[0]`, a static L1 table with one 1 GiB Device block is hooked in for EL1 only; failing both, early output is dropped (`EARLY_SILENT`) rather than faulting. `teardown()` removes the hook when the UART moves to its HHDM alias, so no process inherits a lower-half device map.
- **The HHDM fill is the default (lane hhdmfill).** Limine's HHDM covers only memory-map regions; the kernel fills the gaps. The long-standing "silent wedge" blamed on the fill was a stale TLB entry: on HVF the UART only "translated" through an entry left by the firmware's identity map, and the fill's `tlbi vmalle1is` removed it, so the next early print faulted recursively. `early.rs` now does `tlbi vmalle1` before the probe, and the fill's page-table pool is no longer placed where the DTB lives.
- **DTB reservations (lanes dtbres, dtblate).** `boot::device_tree::for_each_reserved_at` walks the header's `/memreserve/` block and every enabled `/reserved-memory` child (`reg` with the node's own cell sizes, `no-map` flag; dynamic `size`-only children are skipped). `parse()` stashes up to 32 ranges; `early_dtb_reserve()` in `main.rs` reserves each in the buddy allocator before `mm::init_with_map` and logs `[early] dtb reserved: <start>-<end> memreserve|reserved-memory/<name> [no-map]`. A DTB found only by the RAM search (the first 32 MiB of RAM in 4 KiB steps, `early_dtb_ram_scan`) is now parsed before the allocator as well; each page is probed with `AT S1E1R` first so an unmapped page is skipped instead of faulted on (`[early] dtb ram scan: found at <phys>|none (unmapped pages skipped: N)`). `no-map` ranges are also kept out of the HHDM on the Pi (lane pimem). The reserved-range table holds 64 entries (`MAX_RESERVED`).

### The kernel command line is 2048 bytes

One constant, `boot::COMMAND_LINE_SIZE` = 2048 (NUL included, as Linux on x86_64 and arm64), sizes the direct-boot buffer, the kernel's scrubbed copy behind `/proc/cmdline`, the per-driver knob copies and the kexec hand-over (`kexec/mod.rs` uses the same constant). It was 512 in the kernel copy, so a long `--append` silently lost its later knobs. A longer line is now cut at a token boundary and the cut is logged after the console is up (`[KERN] WARNING: cmdline truncated at N of M bytes`); `boot::cmdline_src_len()` keeps the length the bootloader gave. Guard: `cmdlinetest.py` on both architectures and a long `--append` in `kexecfdttest.py`.

### Choosing the root: `root=` is strict

The kernel never mounts the root (see above); it only decides which block device `/dev/root` is, in `drivers::blkdev::resolve_root`. With `root=` on the command line the answer is exactly that device or an error, never a guess:

- the accepted forms are `/dev/<name>`, `PARTUUID=<id>` and `LABEL=<f2fs label>` (`blockdev::root_form`); anything else (`UUID=`, a typo) is logged as `root=… is not understood` and refused, where it used to fall back to auto-detection;
- a `PARTUUID=` carried by two partitions is `Ambiguous` (`pick_unique`) and logged, not resolved by enumeration order;
- a value that matches nothing yet is `NotFound`, because the disk may still be enumerating; `init` retries every 100 ms for `rootwait=<seconds>` (default 30), saying so once a second, and with a named root it never falls back to another disk (the historical `/dev/vdb` fallback applies only when `root=` is absent);
- `root.fail=reboot` makes `init` wait 10 s (time to read the console), sync and restart after a root or `pivot_root` failure; the default is to park.

Without `root=`, resolution is the old chain (QEMU's `vdb`, else the unique removable or `sd*` f2fs volume that is not the home volume, ties broken by boot disk and partition type). On the Pi 5 the SD root is the partition with the F2FS superblock magic, not the first 0x83 partition, because dual-boot cards carry an ext4 0x83 as well. Why strict: an unrecognised or ambiguous `root=` used to be replaced by a guess (`vdb`, the lone removable f2fs volume), so a machine could boot a different disk from the one it was told to; a boot that cannot find its named root now says so and stops. Guard: `rootstricttest.py` (host test) and unit tests of the `rootspec` parser.

### Panic and fatal kernel faults

A panic and a CPU exception in the kernel that nothing can resolve end the same way ([kernel/src/main.rs](../../kernel/src/main.rs), `panic` and `kernel_fatal`):

1. The first CPU claims the report (`fatal_claim`); any other CPU that gets here parks. Every part of what follows is begun once: when one of them faults, the nested run prints where, goes on with the parts that are left (so the other CPUs are stopped and the log is saved in any case), and ends with the reset policy.
2. The hardware watchdog is no longer fed, the screen is taken back, and the other CPUs are stopped. On x86_64 that is an NMI and always arrives. On aarch64 it is an SGI: a CPU that waits for a lock with interrupts masked polls a hook in the wait loop, and one that spins masked on anything else is given up on after 50 ms and named in the report; the SGI stays pending and parks it as soon as it unmasks.
3. The report goes to the console, so to the serial line, the kernel log and the screen: `--- KERNEL PANIC ---`, then the panic message and location or the exception with its registers, then `bt:` with raw return addresses.
4. The log is written to the log partition (`klog::flush_panic`), then the machine restarts or stays (`power::panic_restart`). `panic=<s>` restarts after that many seconds (negative: at once), `panic=0` stays and also stops a running hardware watchdog; `panic.reset=` is an older name. Without it the machine stays, as Linux does, unless a hardware watchdog runs; only the Pi 5 restarts by default, after 5 s. The restart uses the reset steps of a normal reboot (x86_64: ACPI reset register, 8042, 0xCF9, triple fault, in the order `reboot.method=` gives; aarch64: PSCI) and nothing of the shutdown before them. A fault in these steps goes straight to the triple fault on x86_64; on aarch64 only a hardware watchdog helps then. An option given twice counts with its last value. Before a restart the report is not sent to a virtio-gpu host (that needs the allocator, which a stopped CPU may hold): it is on the serial line and in the log.

The report of a fault runs on a 64 KiB stack of its own: the exception stacks are too small for it. Before, a fault outside `panic!()` halted its CPU only; the others ran on into the locks it held, and on x86_64 the report existed on COM1 alone. Test knobs: `panic.test=<ms>`, `fault.test=<ms>`, `stop.test_hold=`, `stop.test_fault=<begin|report|restart>`; test: `stoplocktest.py`.

### Restart, power-off and the Pi 5 tryboot

`reboot(2)` ([kernel/src/power.rs](../../kernel/src/power.rs)) runs `shutdown_prepare` (one caller wins the `SYSTEM_RUNNING` transition, a second parks), then announces each phase on the console as `[POWER] phase N <name> at +X ms`, so a hang names its phase: 1 prepare (sync, f2fs clean-unmount checkpoint, NVMe queue delete and `CC.SHN`), 2 device quiesce, 3 machine prepare (console, persistent log, disks), 4 second quiesce (xHCI, bus mastering), 5 stop-other-cpus, 6 the arch's final PSCI/ACPI/reset step. After all flush phases and before the final step the other CPUs are stopped (Linux `smp_send_stop`: an NMI diverted to a park loop on x86-64, an SGI plus `IRQ_DIVERT` on aarch64), bounded at 500 ms and reported as `[POWER] other CPUs stopped: N of M in X us`, with the missing mask if some did not arrive. It is not done for kexec, which stops them itself. A stopped CPU may hold any lock for ever, so nothing after the stop waits for one: the console switches to no-wait mode first (`drivers::framebuffer::console_nowait`: UART and persistent-log ring always, the linear framebuffer when its lock is free, no virtio-gpu flush) and the last lines are formatted without the heap. A panic uses the same mode and sends its report to a virtio-gpu host as its very last step, unless it restarts the machine. Guard: the `stoplock` suite, where `stop.test_hold=gpu,fb,console,heap` ([kernel/src/stoptest.rs](../../kernel/src/stoptest.rs)) makes another CPU take those locks right before the stop. Restart and power-off also run the DMA engines' device-shutdown hooks (`drivers::dma_shutdown`, `Stage::Device`, the same ones kexec runs, as Linux `device_shutdown`) before the CPUs are stopped and report them as `[POWER] device-shutdown: quiesced N hook(s): ...`; the `Stage::Bus` hooks (PCIe `PERST#`) stay kexec-only, `Stage::Before` hooks are only asked before a kexec and refuse it with `EBUSY` while the system still runs (`[kexec] refused: ...`, a device job that nothing can stop), and a panic or emergency restart skips both. On aarch64 this matters under QEMU TCG, where parked CPUs no longer hammer MMIO while PSCI `SYSTEM_OFF` is processed (lane a64poweroff). An earlier design with a per-tick watchdog that forced the final action was dropped. The `reboot.*` command-line knobs (quiesce, reset method and type, HDA/xHCI reset, bus mastering) are documented at the top of that file's reboot-config block.

**One-shot boot partition and tryboot (Pi 5 only).** `reboot(LINUX_REBOOT_CMD_RESTART2, "[N] [tryboot]")` follows raspberrypi/linux: `N` goes into `PM_RSTS` and, when non-zero, into the PSCI `SYSTEM_RESET2` warm-reset cookie (`system_reset2_warm`, used only if `PSCI_FEATURES` reports it); a plain restart writes partition 0, the firmware default. `tryboot` sets the firmware `SET_REBOOT_FLAGS` bit, reads it back (`EIO` if it did not stick, and then no reboot happens) and notifies the firmware; a `tryboot` without `N` targets partition 1, where LeandrOS's `tryboot.txt` lives, so trials work when `autoboot.txt` defaults to Raspberry Pi OS on partition 3. The boot logs and clears a pending `PM_RSTS` request so a later watchdog or panic reset boots the firmware default. A trial boot (`leandros.tryboot=1` in the `cmdline_try.txt` the firmware read) starts a kernel thread that restarts plainly after `tryboot.deadline=<seconds>` (default 900) unless the trial is confirmed with the private reboot command `TBOK` (`reboot tryboot-commit`); a plain restart in a trial clears the one-shot flag, so the next boot reads `config.txt` and lands on the good slot. A kernel started by **kexec** ignores an inherited `leandros.tryboot=1` (`[tryboot] ignoring inherited trial marker (kexec boot)`): no firmware trial is pending for it, and arming the deadline would reset a Pi into the good slot, possibly another OS on a dual-boot card, 15 minutes after a deploy. `/bin/kexec --reuse-cmdline` and `remote.py pi-deploy` also drop `leandros.tryboot=` and `tryboot.deadline=` from the reused line (guard: the `kexectryboot` suite, both architectures). `TBHD` holds the deadline for up to a 300 s lease while a commit is writing the boot FAT.

### kexec: LeandrOS to LeandrOS

`kexec_file_load` and `reboot(LINUX_REBOOT_CMD_KEXEC)` replace the running kernel with another `kernel-direct` image without going through firmware, on both architectures. It was built in October 2026 so that kernel updates on the real laptop and the Pi 5 do not need a stick or card swap, and so that kernel changes can be chained in QEMU. The code is `kernel/src/kexec/`; the front end is `/bin/kexec` ([userland/kexec/kexec.c](../../userland/kexec/kexec.c)), a kexec-tools-compatible subset: `-l KERNEL [--initrd=F] [--append=S] [--reuse-cmdline]`, `-u`, `-e`, or `kexec KERNEL ...` for load plus exec, and `-c CPU` to start the jump from a chosen CPU (a test aid).

**The target image is entered through the protocols it already speaks.** x86-64 multiboot2 (`EAX = 0x36d76289`, `EBX` = a built multiboot info, 32-bit, paging off) and the arm64 Image protocol (`x0` = a freshly written FDT, MMU off, EL1). No private hand-off struct exists, except two optional tags/properties described below.

**Load.** `kexec_file_load` reads the kernel and initrd from file descriptors into buddy pages described by a Linux-style indirection list (`stage.rs`); nothing is copied to its destination until the jump. Every destination page must be RAM in the running kernel's map, and staging and purgatory pages are never inside a destination nor below 1 MiB. `elf.rs` takes the ELF `p_paddr` segments; `info.rs` builds the multiboot info (x86) or the FDT (aarch64). The initrd goes to a fixed address (`0x4800_0000` on QEMU virt, `0x1000_0000` on x86-64 and on the Pi 5, which probes there). The image is staged under `/boot/kexec` by the image builder, and the regress suite runs `kexec -l ... && kexec -u` as a smoke.

**Quiesce, then jump (`power.rs::kernel_kexec`).**

1. Filesystems are synced, drivers' own shutdown hooks and the xHCI halt run, and the NVIDIA GSP can be unloaded first (`nvidia.kexec_unload`, opt-in, with an FLR fallback; lane gspkexec).
2. `drivers::dma_shutdown` hooks stop every bus master at its own registers (`Stage::Device`: the Pi 5 GEM and RP1 xHCIs, the dma40 engine), then `quiesce_all_pci`, then `Stage::Bus` hooks cut the bus (pcie2 `PERST#` and bridge reset). These run even with `reboot.quiesce=0`. The reason is a real corruption: a Pi 5 left RP1 mastering across a kexec, a live IPv6 frame landed on a free-list link in the next kernel's buddy allocator and the boot died on `[BUDDY] CORRUPT LINK`. Clearing bus-master enable in config space had not stopped it; stopping the engine did.
3. `kexec/devreset.rs` resets every PCI function once the other CPUs are stopped and the interrupt controllers masked: FLR, then AF-FLR (integrated Intel functions with no PCIe capability), then D3hot to D0, then a secondary bus reset only when every function behind that bridge is a reset-class endpoint and none is the boot framebuffer (`kexec.sbr=0` disables). Resets start together with one shared settle wait; each function's header (BARs, ROM, cache line, DevCtl/LnkCtl/DevCtl2) is saved and restored with memory decode on and bus mastering off. LTR, L1SS and AER state is restored too (lane kexecpm: after one kexec the three FLR'd endpoints of the laptop had LTR max latency `0`, which blocks deep package C-states; `/proc/pcipm` shows the registers). `kexec.devreset=0` skips the resets, `kexec.fbreset=1` also resets the framebuffer device and stops the framebuffer hand-over.
4. The secondaries are stopped (x86: the BSP sends INIT to every other started CPU, leaving each in wait-for-SIPI as the next kernel's INIT-SIPI-SIPI expects; a caller on an AP first NMIs the BSP, because INIT to the BSP would restart the firmware; aarch64: a park loop on a mailbox). The Pi 5 cannot use PSCI `CPU_OFF`: its TF-A reports the core off and then never restarts it, so secondaries flush their L1/L2 by set/way, post an arrival word and spin in the park page's mailbox loop, and the next kernel's `CPU_ON` answers `ALREADY_ON`, which counts as started when a mailbox write is posted (`kexec.cpuoff=1|0` overrides; lane pikexeccpu). On the Pi the firmware mailbox is drained of stale words before each doorbell, and a reply is accepted only when it echoes that call's own doorbell, so a word left in flight across a kexec cannot answer the next kernel's property call (`rpi mailbox` ignores an echo whose word 1 is still the request code).
5. Purgatory (`purgatory_x86_64.s`, `purgatory_aarch64.s`) copies the segments and jumps. x86 clears PCIDE/LA57, sets `CR4 = PAE`, loads a null IDT and drops to 32-bit; aarch64 uses no SIMD, cleans the whole footprint including BSS, `ic iallu`, sets `SCTLR_EL1` and clears PAN.

**What survives the jump.**

- **Uptime stamps.** Console and klog lines carry a monotonic uptime prefix; `printk.time=0` on the command line turns it off.
- **The old kernel's last log.** From the start of `kernel_kexec` until the jump, every console line is also copied into a 16 KiB buffer allocated at load time (`prevlog.rs`). Its `(phys, size)` rides in a private multiboot2 tag (x86-64) or `/chosen/leandros,kexec-prevlog` (aarch64), never the command line, so nothing accumulates across generations or under `--reuse-cmdline`. The next kernel keeps the range out of its allocator (`reserve_early`), prints it as `[prevkexec] ...` lines once memory is up and frees it. This is how a machine without a serial port (the laptop) shows what the previous kernel did.
- **The last log of a restart.** The same capture runs for a restart, power-off or halt into 16 KiB at a fixed address (Pi 5: `0x0b000000`, elsewhere only with `ramlog=<phys>`; `ramlog=0` = off). The next boot prints it as `[prevreset] ...`. It holds what cannot be on the disk: the lines after the kernel log's last flush, such as `[POWER] device-shutdown: ...`. A power cut or another system booted in between loses it.
- **The kernel log's end over a reset (`klog.keep=1`, off by default).** Instead of those console lines, the last 32 KiB of the kernel log itself go into 64 KiB at one address (`ramlog=<phys>`; without it `0x0b000000` on the Pi 5, elsewhere the first free one of `0x0b000000`, `0x30000000` on x86-64 and of `0x60000000`, `0x58000000`, `0x47000000` on aarch64). It is written when a panic or kernel fault has made its report, before every restart, and after every line of a shutdown: no lock, no allocation, cleaned from the caches to RAM. Normal log lines cost nothing. Two slots take turns, each with magic, sequence, length and checksum ([`keptlog.rs`](../../kernel/src/keptlog.rs)), so a reset in the middle of a write leaves the record before it. The next boot reserves every free address of that list before the allocator starts (only page-aligned free RAM that no image, device tree or initrd covers, else `[early] klog.keep: <address> refused: <why>`), so it finds the record also where its own choice is another one. `[early] klog.keep: area at <address>` names its choice, `no area, off` means none was free. It takes the younger valid record, wipes the areas, gives back those it does not use and prints `[prevreset] [klog.keep] panic, record N: ...` with the last 4 KiB, or `no record`. The whole text is in `/proc/klog_prev` (0400), and `klogpersist` makes `/var/log/klog.persist.reset` (0600) of it, which stays until a reset leaves a newer one. Not kept: a hang that the hardware watchdog ends, a panic before memory is up, a power cut, and whatever another system or a kernel without the option overwrites in between. Suite `keptlog`.
- **The boot FDT block (lane kexecfdt).** On aarch64 each generation's 16 KiB (FDT plus AP park page) is left out of `/memory`, so a chain used to gain one hole per generation until `do_load` refused images that spanned one. `kexec::return_boot_fdt()` runs right after `arch_aarch64::init` (the APs are past the park page): when `/chosen` carries `leandros,kexec-ap-mailbox`, it copies the recorded DTB to the heap for drivers, adds the block back as Available and frees it (`[KEXEC] boot FDT block A-B returned to the map (4 pages)`). `kexec.fdt_low=1` (the next kernel's FDT goes in the 16 KiB right above the running image, reserved at boot) and `kexec.keep_fdt_hole=1` are debug knobs. The FDT also carries the non-coherent DMA mode (a Pi came up coherent after kexec before lane pigem-coh).
- **x86-64 uses all of RAM.** A direct (non-Limine) x86 boot used to map only 0-2 GiB; `direct_hhdm.rs` now gives `PML4[256]` its own PDPT and maps every Available/ACPI run above 2 GiB (1 GiB pages where possible and `pdpe1gb` exists, from a 256 KiB BSS pool), so a kexec'd or `-kernel` boot sees all memory.

**Status.** Chained kexec works on both architectures in QEMU (TCG, HVF and KVM; `kexectest`, `kexecfdt`, `kexecblk` suites), with SMEP/SMAP on, and on the real laptop. The Pi 5 flow (`remote.py pi-deploy`) depends on it ([remote.md](../development/remote.md#the-raspberry-pi-5-flow)); its DMA-quiesce and CPU-park fixes are verified by code and test but a given kexec on the real Pi still deserves a look at the serial log. Linux to LeandrOS and LeandrOS to Linux are not supported.

### The EL2 stub and kexec across KVM and non-KVM kernels

A non-KVM aarch64 kernel drops from EL2 to EL1 at boot ([KVM](kvm.md) builds stay at EL2). It does not throw EL2 away: the drop path (`kernel/src/entry_aarch64.s` for the BSP, the AP stub in `arch/aarch64/src/smp.rs`) first installs a small **EL2 hypervisor stub** ([arch/aarch64/src/el2stub.s](../../arch/aarch64/src/el2stub.s)) that speaks the Linux `hyp-stub` HVC ABI: `HVC_SET_VECTORS` (0), `HVC_SOFT_RESTART` (1), `HVC_RESET_VECTORS` (2), `HVC_FINALISE_EL2` (3, not implemented) and a private ping (`0x4c450001`, answer `0x4c454c32`). The boot line reads `[el] running at EL1 (EL2 stub)`. The stub is what lets `kexec` hand EL2 to the next kernel: a KVM kernel entered by kexec gets EL2 back and runs VHE, and a KVM kernel kexec'ing into a non-KVM kernel resets its EL2 state and drops to EL1 leaving the stub for the next hop. Without it a kernel kexec'd from an EL1 kernel could never provide `/dev/kvm` (the firmware only enters at EL2 once).

At `kexec -l` time the kernel decides whether the hand-over is by stub: only when CPU 0 proved at boot that it installed the stub and, if the secondaries are parked instead of PSCI-restarted at EL2, every secondary did (all or nothing). The stub is pinged then, because `HVC` is UNDEFINED when the firmware left `SCR_EL3.HCE` clear; a failed ping logs `[KEXEC] EL2 stub ping failed; EL1 handover` and falls back to the EL1 jump. The stub's 2 KiB vector table is copied into the AP park page, so the same code runs from the kernel image and from the copy. The jump logs `[KEXEC] EL2 handover: stub`, `vhe` or `none`. `kexec.el2=0` turns the EL2 hand-over off.

A **VHE host** (a KVM kernel) tears down what a guest may have left at EL2 before it kexecs (`hyp::kexec_reset_el2`, run on every CPU after the park IPI): `VTTBR`, `CNTVOFF`, `HSTR`, `VPIDR`/`VMPIDR` back to reset values, `ICH_HCR` (or the GICv2 GICH registers, zeroed) off, the EL2 and EL1 timers disabled, the PMU reset, `tlbi alle1`, and `VBAR_EL2` pointed at the park-page stub copy so a stray exception hangs instead of jumping into freed memory. The same teardown runs at the EL2 -> EL1 drop. `kexec.el2dump=1` prints the EL2, timer, PMU and GICH state of each CPU around the reset (`[el2dump]` lines), a diagnostic for leftover guest state. The GICH base and maintenance INTID are discovered from the device tree.

Three boot paths reach the drop with different hardware state, and each is handled:

- **MMU off** (the Pi firmware, QEMU direct boot): `HCR_EL2` is written `RW`, and the CNTHCTL/CPTR_EL2 layout used afterwards depends on whether `E2H` stuck. CPUs without `FEAT_E2H0` (`ID_AA64MMFR4_EL1.E2H0` reads NI) hold `E2H` RES1: both stubs read `E2H` back after the write and use the E2H layouts when it stays set. This last case has not been run on real hardware.
- **Limine with E2H already set and the MMU on** (QEMU `virtualization=on`, `el2_drop_mmu_on`): clearing `E2H` under a live EL2 translation regime would fault on the very next fetch, so the drop first tries to reach the same state as the MMU-off path. Limine rev 6 maps no identity range, so the drop gives the low half (`TTBR0_EL2`) a 1 GiB identity map, checks with `AT S1E2R` that every page of the drop code is identity-mapped, copies Limine's EL1 translation state to the `_EL12` aliases, converts to nVHE and installs the stub, so kexec keeps EL2. If any page is not identity-mapped (or on an LPA2 CPU) it restores `TTBR0_EL2`/`TCR_EL2` and falls back to the **E2H-kept drop**: keep `E2H`, clear only `TGE`, use the E2H `CNTHCTL`/`CPTR_EL2` layouts, copy `MAIR`, `TCR`, `TTBR0/1` and `SCTLR` through the `_EL12` aliases (PAuth enables masked in `SCTLR_EL12`, `tlbi vmalle1` after the `HCR` write) and `eret` to the virtual EL1 target; that kernel has no stub, so a later kexec falls back to the EL1 jump. Suites `el2boot` and `kexecel2` (cases A, P, F1-F3, L, G).

On the real Pi 5 all three kexec chains (non-KVM to KVM through the stub, KVM to KVM in VHE, KVM to non-KVM) pass with four CPUs each.

### Kernel command-line knobs added in December 2026

Read once at boot (`/proc/cmdline`); an unknown or malformed value keeps the default. The owning page has the detail.

| Knob | Default | Effect | Page |
|---|---|---|---|
| `fscore.fs=` | all on | `none`, `-xfs`, `-fuse`: keep that filesystem on its previous path (a f2fs token only logs a no-op line: its legacy path is deleted) | [fscore](../servers/fscore.md) |
| `fscore.pcache=` | `1` | per-CPU path cache: `0` off, `verify` compare | [fscore](../servers/fscore.md) |
| `memfd.memfs=`, `tmpfs.builtin=` | off | `memfd.memfs=1`: memfds on memfs. `tmpfs.builtin=` `all` or a comma list of `tmp`, `shm`, `run`: these trees are memfs instances from boot | [memfs](../design/fscore-memfs.md) |
| `tmpfs.memfs=` | `1` | `0` restores the previous VFS-served tmpfs | [fscore](../servers/fscore.md) |
| `xfs.mountro=`, `xfs.dirty=`, `xfs.cache_mb=` | `0`, `recover`, `8` | xfs mount policy and cache | [filesystems](../servers/filesystems.md#xfs) |
| `xfs.rw=`, `xfs.rw_uuid=`, `xfs.rw_data=`, `xfs.rw_recover=`, `xfs.rw_parent=`, `xfs.rw_reflink=` | `0`, none, `0`, `0`, `0`, `0` | `xfs.rw=1` allows read-write mounts of the volumes whose UUID is listed and that pass the feature gate; `xfs.rw_data=1` also writes file data there, `xfs.rw_recover=1` also mounts a volume with a dirty log and recovers it on the disk, `xfs.rw_parent=1` also mounts volumes with parent pointers, `xfs.rw_reflink=1` (with `xfs.rw_data=1`) lets files share blocks and also mounts volumes that hold shared blocks | [filesystems](../servers/filesystems.md#xfs) |
| `ovl.layer_read=` | `0` | `1`: `read(2)` on an overlay uses the page cache of the layer's file instead of a copy of its own | [overlay](../design/overlay.md) |
| `f2fs.ownerfix=` | off | `1` checks, `2` repairs block ownership at mount | [filesystems](../servers/filesystems.md) |
| `f2fs.wbatch=`, `serve.fastw=` | `1`, `1` | `0` turns off batched f2fs writes, the direct write path of served file systems | [filesystems](../servers/filesystems.md) |
| `f2fs.mra=` | `8` | f2fs metadata readahead batch | [filesystems](../servers/filesystems.md) |
| `landlock=` | `off` | `on` switches Landlock on | [namespaces](namespaces.md#landlock) |
| `yama.ptrace_scope=` | no `ptrace` | `0`-`3` switch `ptrace(2)`, `process_vm_readv`/`writev` and other processes' `/proc/<pid>/mem` on with that scope | [processes](processes.md#ptrace) |
| `mm.pcp=`, `mm.mag=` | on | `0` disables per-CPU page lists / slab magazines | [memory](memory.md) |
| `mm.kshrink=` | `0` | `1`: when memory stays short after page-cache reclaim, the file systems give back names, inodes and metadata as well | [memory](memory.md#dma-pins-fork-and-the-shrinker-registry-december-2026) |
| `mm.prefarr=` | `1` | `0` returns page reference counts to the map-based path | [memory](memory.md#page-references-fault-around-and-limits-december-2026) |
| `mm.fawin=`, `mm.faalign=`, `mm.faadapt=`, `mm.farun=` | `16`, forward, `0`, `0` | fault-around window in pages, window alignment, adaptive growth, neighbours mapped as one run | [memory](memory.md#page-references-fault-around-and-limits-december-2026) |
| `mm.tmplazy=1` | off | private maps of tmpfs files are copy-on-write aliases faulted in on demand (SIGBUS past EOF) instead of a copy made at mmap time | [memory](memory.md#shared-tmpfs-and-memfd-mappings-vmos) |
| `memcg=` | `0` | `1` counts the memory of each cgroup and enforces `memory.max` | [memory](memory.md) |
| `mm.shmmax_mb=` | `0` (no limit) | the most shared anonymous memory, System V segments, memfds and built-in tmpfs (both also on memfs) together, in MiB; over it an access gets SIGBUS and a write `ENOSPC` | [memory](memory.md) |
| `net.maxmem_mb=` | `0` (no limit) | the most memory the buffers of all sockets take, in MiB; at the limit new sockets get smaller buffers, then `ENOMEM` | [networking](../servers/networking.md) |
| `kstack.trace=` | `0` | `1` records the deepest kernel stacks per syscall in `/proc/kstackstat` | [invariants](invariants.md) |
| `pci.scan=` | (auto) | `flat` probes all 256 PCI buses also in a virtual machine with one root bus | [drivers](../hardware/drivers.md) |
| `usb-storage.fua=` | `1` | `0` never sends SCSI FUA writes | [drivers](../hardware/drivers.md) |
| `kalloc.kill=` | `0` | `1`: a kernel allocation that must not fail and finds no memory ends the program that asked, where its site is known to allow that, instead of stopping the machine; injected failures under a lock are only listed | [memory](memory.md) |
| `usb-storage.discard=` | `0` | `1` asks USB disks for UNMAP and uses it for discard when they announce it with its limits | [filesystems](../servers/filesystems.md) |
| `sdhci.discard=` | `0` | `1` lets `fstrim` and the mount option `discard` of the root file system erase free blocks on the Pi's SD card, when the card announces it | [filesystems](../servers/filesystems.md) |
| `net.syndiag=` | `0` | `1` traces SYN handling (diagnostic) | [networking](../servers/networking.md) |
| `fscore.fillg=`, `fscore.pattr=`, `vfs.fastopen=`, `vfs.fast=` | `1`, `1`, `1`, `0` | fscore and VFS fast-path knobs | [fscore](../servers/fscore.md#kernel-command-line-knobs) |
| `vfs.mnttree=` | `0` | `1` gives init a mount namespace with a tree of its own, and with it everything it starts; the state is in `/proc/leandros_mnttree` | [namespaces](namespaces.md#mount-namespaces) |
| `sched.fsctx=` | on | `0` disables the lock-free fs/credential snapshot | [processes](processes.md) |
| `sched.tickcyc=` | `0` | `1` (aarch64): the record of a late timer tick (`# late_tick` in `/proc/rqhold`) also says for how long the CPU executed meanwhile (`ran_ms`, from its cycle counter); near 0 the host did not run it, about the gap it ran with interrupts masked, and for how long the due interrupt waited although interrupts were open (`open_ms`); `host 0` or `1` is the verdict. `runtests.py` and `kmodkapitest.py` set it for the tests whose failures need it | |
| `sched.killunwind=` | `1` | a thread killed inside a system call leaves it by itself and gives back what the call held, instead of being freed where it sleeps; `0`: the old way | [processes](processes.md#threads-killed-inside-a-system-call) |
| `sched.rt=` | `0` | `1`: SCHED_FIFO, SCHED_RR and SCHED_IDLE have an effect; they are kept and reported either way | [scheduler](scheduler.md#scheduling-policies) |
| `sched.prof=` | `0` | `1` enables per-path profiling counters | [scheduler](scheduler.md) |
| `tlb.ipicast=` | `1` | `0` sends one shootdown IPI per CPU instead of one per x2APIC cluster | [arch-x86_64](arch-x86_64.md) |
| `tlb.off=N` | `0` | TLB-shootdown experiment selector (test aid) | [memory](memory.md) |
| `x86.sysret=` | `1` | `0` exits system calls with `iretq` | [arch-x86_64](arch-x86_64.md) |
| `apic.x2apic=`, `timer.tscdeadline=` | on | `0` disables x2APIC / TSC-deadline under a hypervisor | [arch-x86_64](arch-x86_64.md) |
| `pveoi=` | on | `0` sends every EOI to the APIC under KVM (no paravirtual EOI) | [arch-x86_64](arch-x86_64.md) |
| `amdvi.off=` | `0` | `1` skips AMD-Vi detection | [arch-x86_64](arch-x86_64.md) |
| `stop.fiq=` | `0` | `1` also stops CPUs that keep interrupts masked (panic, reboot, power-off, kexec), with an FIQ; GICv3, kernel at EL1 | [arch-aarch64](arch-aarch64.md) |
| `a64.retflush=` | `0` | `1` flushes the TLB on every return to user | [arch-aarch64](arch-aarch64.md) |
| `a64.tlbirepeat=` | auto | `1`/`0` forces the second TLBI + DSB of some cores' errata on/off | [arch-aarch64](arch-aarch64.md#tlb-maintenance) |
| `a64.zeroroot=` | `1` | `1`: no return to user space writes `TTBR0`, only dispatch and `execve` do; `0`: a return does if its frame names another root | [arch-aarch64](arch-aarch64.md#user-roots-between-tasks) |
| `a64.asid=` | `0` | `1` marks user pages non-global and flushes one ASID per dispatch instead of the TLB; includes `a64.zeroroot=1` | [arch-aarch64](arch-aarch64.md#user-asid) |
| `its.sweep=`, `its.lab=`, `its.diag2=`, `gic.its.force=` | off | GICv3 ITS diagnostics | [arch-aarch64](arch-aarch64.md) |
| `vdso.tsc=` | auto | `0`/`1` force the vDSO user-mode clock off/on | [time](time.md) |
| `kvm.srso=` | `ibpb_exit` | `off`: no IBPB per VM exit (trusted guests only) | [kvm](kvm.md) |
| `kvm.irqchip=` | `off` | `on`: VMs may have PIC, IOAPIC and PIT in the kernel (x86_64) | [kvm](kvm.md) |
| `kvm.tsc_scaling=` | `off` | `on`: a guest TSC may have another rate than the host's (x86_64, CPUs with TSC_RATIO) | [kvm](kvm.md) |
| `kvm.large_pages=` | `off` | `on`: guest memory in 2 MiB nested-table entries where possible (x86_64) | [kvm](kvm.md) |
| `kvm.smm=` | `off` | `on`: guests have system management mode (x86_64) | [kvm](kvm.md) |
| `net.lopoll=`, `net.loshard=`, `net.txresv=`, `net.rxresv=`, `tcp.sack=` | `1`, `0`, `4096`, `4096`, `2` | loopback and socket-path tuning | [networking](../servers/networking.md) |
| `nvme.queues=N`, `nvme.spin=NS` | auto, `0` | I/O queue pairs; microseconds an MSI-X waiter spins before parking (`0` parks at once) | [drivers](../hardware/drivers.md) |
| `stop.test_hang=sync` | off | test: a shutdown sleeps for ever before its first sync (suite `wdt`) | [drivers](../hardware/drivers.md) |
| `idle=hlt\|mwait\|poll`, `cpuidle.max=N\|NAME`, `idle.max_latency_us=N`, `cpuidle.governor=ladder\|teo` | `hlt`, all, no limit, `ladder` | x86_64 idle states (MWAIT: Skylake and Kaby Lake on bare metal); `/proc/cpuidle` shows use and package residency | [arch-x86_64](arch-x86_64.md) |
| `wdt.user=`, `tryboot.arm=SECS` | on, off | `/dev/watchdog`; arm a kexec trial deadline | [raspberry-pi-5](../hardware/raspberry-pi-5.md) |
| `panic=SECS` | `0` (Pi 5: `5`) | restart after a panic; `0` stays, negative restarts at once; the sysctl `kernel.panic` changes it at runtime | [boot](#panic-and-fatal-kernel-faults) |
| `ramlog=PHYS` | `0x0b000000` on the Pi 5, else off | 16 KiB of RAM that keep the last log lines over a restart; `0` = off | below |
| `klog.keep=1` | off | the end of the kernel log survives a reset in RAM, after a panic too; `ramlog=` fixes the address of the area (64 KiB), else the first free one of a short list | above, "What survives the jump" |
| `wdt.fch=SECS`, `trial.deadline=MIN` | off | AMD FCH hardware watchdog (a deadline trial turns it on at the default heartbeat) | [pc](../hardware/pc.md) |
| `mm.forkskip=` | `1` | `0`: fork also shares the clean pages of private file mappings | [memory](memory.md#copy-on-write-fork) |
| `mm.reserve=A-B` | none | keeps physical ranges out of the allocator | [memory](memory.md) |
| `aio=1` | off | Linux AIO: `io_setup`, `io_submit` and the others | [syscalls](syscalls.md) |
| `io_uring=1` | off | io_uring: `io_uring_setup`, `io_uring_enter`, `io_uring_register` | [syscalls](syscalls.md#io_uring-io_uring1) |
| `mm.failinj=`, `kmem.failinj=`, `tasktab.failgrow=` | off | allocation-failure injection (tests) | [memory](memory.md) |
| `epoll.ready=`, `epoll.kids=`, `poll.ready=` | `1` | `0` returns to re-probing every descriptor after a wake | [event-loop](event-loop.md) |
| `idle=`, `cpuidle.off=`, `cpuidle.max=`, `intel_idle.max_cstate=`, `idle.max_latency_us=` | `hlt` | x86-64 idle states | [scheduler](scheduler.md#idle-states) |
| `stealtime=` | `1` | `0` ignores the hypervisor's steal-time record | [scheduler](scheduler.md) |
| `thermal.crit_action=` | `poweroff` | `log`: only log a critical temperature | [drivers](../hardware/drivers.md) |
| `hb=`, `hb.secs=` | on for the Pi 5, `300` | periodic heartbeat line on the console | [raspberry-pi-5](../hardware/raspberry-pi-5.md) |
| `nvme.lat=1` | off | latency histograms in `/proc/nvme` | [drivers](../hardware/drivers.md) |
| `i2c.dev_write=1`, `i2c.stub=1` | off | root may write through `/dev/i2c-N`; fake SMBus host | [i2c](i2c.md) |
| `ena.keepalive=` | on | `0` ignores ENA keep-alive loss | [aws-ec2](../hardware/aws-ec2.md) |
| `amdgpu.fake=1`, `drm.testfmts=1`, `mt7921.sim=1` | off | test backends | [drivers](../hardware/drivers.md) |
| `mt7921=1 mt7921.test=bm1` (`bm2`, `bm3`) | off | one bring-up trial of the MediaTek Wi-Fi card, then the card is handed back | [drivers](../hardware/drivers.md) |
| `mt7921=1 mt7921.net=1` | off | use the MediaTek Wi-Fi card as a network interface | [drivers](../hardware/drivers.md) |

## Design decisions

### Limine everywhere, with the direct paths kept alive

*Choice:* boot through Limine on every supported target, including the RPi 5 (via a vendored UEFI firmware), and keep a direct path per architecture.
*Why:* one boot protocol means one memory-map shape, one HHDM, one framebuffer hand-off and one module loader across QEMU, real PCs and the Pi. The direct paths are kept because they are the only way to boot when firmware is the thing under test — the RPi firmware loading `kernel.elf` directly, and QEMU `-kernel` for bisecting a bootloader-independent problem.
*Cost:* every direct path must re-do what Limine does for free: reserve the image and initrd, supply fallback MMIO addresses, and zero BSS before building page tables in it. Most of the boot-path comments in `kernel_main` are about exactly that.

### Fixed QEMU fallbacks are gated by board

When neither a DTB nor ACPI is available the kernel assumes QEMU `virt`: PL011 at `0x0900_0000`, PCIe ECAM at `0x40_1000_0000` (the `-cpu max` high window). Those fallbacks are compiled out of `rpi5`/`raspi4b` builds, where the UART base is a compile-time constant and `raspi4b` has no PCIe window at all — probing a phantom ECAM there reads unbacked memory instead of taking the safe `ecam_base == 0` early return.

### Reserve the first megabyte, always

`mm::buddy` never hands out memory below 1 MiB, whatever the map says. The OVMF x86-64 map lists `[0, 0x87000)` as usable; before this rule a 512 KiB block sat at physical address 0, which is also the free lists' null-link sentinel — the block behind it became unreachable and "frame 0" was reported as out-of-memory. The same megabyte holds the AP start-up trampoline at `0x7000` and real-mode firmware structures. Linux reserves it for the same reasons (`5f48843`).

## Limitations and open work

- **DTB reservations are honoured, but only for what the loader hands over.** `/memreserve/` and `/reserved-memory` are applied before the allocator (above); the x86 direct paths still reserve the kernel, initrd and MBI explicitly.
- **AArch64 direct boot under HVF hangs** (vCPU spinning at PC `0x200`, no serial output) — an upstream QEMU PL011/HVF timer-starvation class, retested on QEMU 11.0.2. UEFI/Limine under HVF works and is the default; the launchers force TCG for direct boot.
- `entry_aarch64.s`'s direct-boot park loop still elects the boot CPU on `MPIDR.Aff0` (the `raspi4b` path only); dense CPU indices are assigned later, at SMP start-up ([scheduler.md](scheduler.md#cpu-bring-up-and-dense-cpu-indices)).
- `KASLR` is off.

## Code and tests

| What | Where |
|---|---|
| Entry assembly | [kernel/src/entry_x86_64.s](../../kernel/src/entry_x86_64.s), [kernel/src/entry_aarch64.s](../../kernel/src/entry_aarch64.s) |
| `kernel_main`, Limine requests, console staging | [kernel/src/main.rs](../../kernel/src/main.rs) |
| Kernel init task | [kernel/src/init.rs](../../kernel/src/init.rs) |
| Boot-information parsers | [boot/src/limine.rs](../../boot/src/limine.rs), [boot/src/device_tree.rs](../../boot/src/device_tree.rs), [boot/src/multiboot2.rs](../../boot/src/multiboot2.rs), [boot/src/acpi.rs](../../boot/src/acpi.rs) |
| Linker scripts | [linkers/](../../linkers) |
| Limine configuration | [limine/limine.conf](../../limine/limine.conf) |

Every change to boot is verified by booting **both** architectures to a login prompt (`./scripts/run-qemu.sh aarch64`, `./scripts/run-qemu.sh x86_64`); the regression suites then run on that boot ([development/testing.md](../development/testing.md)). Boot diagnostics worth knowing: `[MEMMAP]` prints the whole map once (the first question of every memory-corruption post-mortem), `[ARCH] MAIR_EL1 before=… after=…` and `[ARCH] IA32_PAT before=… after=… wc=1` prove the attribute setup on a live register, and `[SMP]`/`[GIC]` lines report CPU enumeration and GIC version detection.

## See also

- [arch-x86_64.md](arch-x86_64.md), [arch-aarch64.md](arch-aarch64.md) — what arch init sets up
- [memory.md](memory.md) — what `mm::init_with_map` builds
- [hardware/raspberry-pi-5.md](../hardware/raspberry-pi-5.md) and [hardware/pc.md](../hardware/pc.md) — real-hardware boot
- [getting-started/running.md](../getting-started/running.md) — boot modes and accelerators
- [development/conventions.md](../development/conventions.md) — the Limine revision rule as project policy

## EL2 / VHE (KVM builds only)

Default AArch64 builds (Kconfig `KVM` off, cargo feature `drv-kvm` off) drop every entry
path from EL2 to EL1 as always: `check_el2` in `kernel/src/entry_aarch64.s` and the
AP stub in `arch/aarch64/src/smp.rs` assemble with `KVM_VHE=0`, so the `.if KVM_VHE`
blocks are not emitted and the instruction stream is the pre-KVM one.

With `drv-kvm` (`KVM_VHE=1`) and a CPU with VHE (`ID_AA64MMFR1_EL1.VH`), the BSP
and the APs stay at EL2 with `HCR_EL2 = RW|TGE|E2H` (+`API|APK` with PAuth) on both
the Limine path (rev 6 already enters at EL2 with E2H=1, MMU on) and the direct path
(MMU off). `CNTHCTL_EL2` is written in the E2H layout, `CPTR_EL2` opens FP/SVE/SME,
and `ICC_SRE_EL2` gets SRE|Enable. A CPU without VHE, or an MMU-on entry with E2H=0,
still takes the EL1 drop. The host tick moves from CNTV (PPI 27) to CNTHP (INTID 26,
GTDT "EL2 timer GSIV" when ACPI provides it); `cntp_*_el0` at EL2 is redirected to
CNTHP by E2H. The boot log prints `[el] running at EL2 (VHE)`. Test: `runtests kvmvhe`
(QEMU `virt,virtualization=on`, `LEANDROS_VIRT=1`) and `ktest=elcheck`.

The rest of KVM (`/dev/kvm`, stage 2, the vGIC, dirty logging, MTE) is in [kvm.md](kvm.md); how a kernel that dropped to EL1 still hands EL2 across a kexec is in [The EL2 stub and kexec across KVM and non-KVM kernels](#the-el2-stub-and-kexec-across-kvm-and-non-kvm-kernels). A non-KVM kernel entered at EL2 with `E2H=1` and the MMU on (Limine under `virtualization=on`) boots too (suite `el2boot`).
