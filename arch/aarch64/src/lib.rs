//! AArch64 architecture support (ARMv8-A).

#![no_std]

pub mod early;
pub mod exception;
pub mod gic;
pub mod hyp;
pub mod its;
pub mod kvm;
pub mod mmu;
pub mod paging;
pub mod power;
pub mod rtc;
pub mod smp;
pub mod timer;
pub mod tlbi;
pub mod userroot;
pub mod uart;

#[no_mangle]
pub unsafe extern "C" fn arch_flush_cache_range(addr: usize, len: usize) {
    let mut curr = addr & !63;
    let end = addr + len;
    while curr < end {
        core::arch::asm!("dc cvau, {}", in(reg) curr, options(nostack));
        curr += 64;
    }
    core::arch::asm!("dsb ish", "isb", options(nostack));
}

/// Clean **and invalidate** a range to the Point of Coherency.
///
/// Distinct from `arch_flush_cache_range` above, which issues `dc cvau` —
/// clean to the Point of *Unification*. PoU is the level at which this PE's
/// instruction and data caches agree, which is what self-modifying code needs
/// and all that function was ever written for. A non-coherent DMA master
/// sitting outside the PE — the Raspberry Pi's VideoCore, which reads our
/// mailbox property buffer through an uncached bus alias — needs the Point of
/// *Coherency* instead, and `dc cvau` does not reach it. Using the wrong one
/// fails silently: the request looks correct in memory from the CPU's side and
/// the device reads stale bytes.
///
/// The line size comes from CTR_EL0.DminLine rather than a constant, so the
/// sweep neither skips lines on a machine with smaller ones nor wastes
/// operations on one with larger. Callers must pass a range that is
/// cache-line aligned and a whole number of lines long if neighbouring data
/// must not be disturbed — the "invalidate" half discards, and on a shared
/// line it discards someone else's bytes too.
#[no_mangle]
pub unsafe extern "C" fn arch_dcache_clean_inval_range(addr: usize, len: usize) {
    if len == 0 { return; }
    let ctr: u64;
    core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
    // DminLine (bits 19:16) is log2 of the line size in *words*.
    let line = 4usize << ((ctr >> 16) & 0xF);
    let mut curr = addr & !(line - 1);
    let end = addr + len;
    while curr < end {
        core::arch::asm!("dc civac, {}", in(reg) curr, options(nostack));
        curr += line;
    }
    core::arch::asm!("dsb sy", "isb", options(nostack));
}

#[no_mangle]
pub extern "C" fn arch_interrupt_save() -> usize {
    let daif: usize;
    unsafe {
        core::arch::asm!("mrs {}, daif", out(reg) daif);
        core::arch::asm!("msr daifset, #2"); // Disable IRQ
    }
    daif
}

#[no_mangle]
pub extern "C" fn arch_interrupt_restore(flags: usize) {
    unsafe {
        core::arch::asm!("msr daif, {}", in(reg) flags);
    }
}

/// IRQs enabled on this CPU (lockdep).
#[no_mangle]
pub extern "C" fn arch_irqs_enabled() -> bool {
    let daif: usize;
    unsafe { core::arch::asm!("mrs {}, daif", out(reg) daif); }
    daif & (1 << 7) == 0
}

/// Monotonic nanoseconds since boot, for kernel crates that sit below this one
/// in the dependency graph and so cannot call `timer::monotonic_ns` directly —
/// `evdev-server` stamps input events with it. Same contract as the function it
/// forwards to: whole ticks plus a CNTVCT_EL0 fraction, never decreasing, and
/// callable from IRQ context (two atomic loads and an `mrs`, no locks, no user
/// memory).
#[no_mangle]
pub extern "C" fn arch_monotonic_ns() -> u64 {
    timer::monotonic_ns()
}

/// The time at a system call's entry (`sched::sysacct`), see `timer::syscall_entry_ns`.
#[no_mangle]
pub extern "C" fn arch_syscall_entry_ns() -> u64 { timer::syscall_entry_ns() }

/// The counter behind the clocks, read in program order (`sched::set_clock_rate`).
#[no_mangle]
pub extern "C" fn arch_clock_count() -> u64 { timer::clock_count() }

/// KVM steal time is an x86 paravirtual feature here: nothing is stolen as far
/// as the aarch64 accounting is concerned.
#[no_mangle]
pub extern "C" fn arch_steal_ns_self(_cpu: usize) -> u64 { 0 }

/// See `arch_steal_ns_self`.
#[no_mangle]
pub extern "C" fn arch_steal_ns(_cpu: usize) -> u64 { 0 }

/// See `arch_steal_ns_self`.
#[no_mangle]
pub extern "C" fn arch_steal_known(_cpu: usize) -> bool { false }

pub fn init(boot_info: &boot::BootInfo) {
    unsafe {
        // Before the other CPUs start, and before the first flush below.
        tlbi::init(boot_info.cmdline());

        // Initialize MMU features and memory attributes (MAIR_EL1)
        mmu::enable_identity(boot_info);

        // Limine Base Revision 1+ (Revision 6) does not map MMIO in HHDM.
        // We must map critical devices explicitly into our current page tables.
        let ttbr1: usize;
        core::arch::asm!("mrs {}, ttbr1_el1", out(reg) ttbr1);
        let root_phys = ttbr1 & 0x0000_FFFF_FFFF_F000;

        let device_flags = paging::PageDescFlags::VALID | paging::PageDescFlags::AF | paging::PageDescFlags::INNER_SHR | paging::PageDescFlags::ATTR_DEV;
        
        // Map UART to its HHDM address
        let uart_phys = uart::phys_base();
        let uart_virt = if boot_info.hhdm_offset != 0 {
            uart_phys + boot_info.hhdm_offset as usize
        } else {
            uart_phys
        };
        
        // We need to map it in the current page table.
        // paging::map_4k uses mm::phys_to_virt which is now set.
        paging::map_4k(root_phys as *mut u64, uart_virt, uart_phys, device_flags);

        // Switch to the HHDM virtual address immediately so serial output works
        // before the TLB flush. New mappings are visible to the page table walker
        // on TLB miss without an explicit invalidation.
        uart::set_base(uart_virt);
        uart::reinit(uart_virt);

        // The divisor in force, which on rpi5 is whatever the firmware left and
        // is our only direct measurement of BCM2712's UARTCLK: the port is
        // running at 115200, so UARTCLK = 16 * 115200 * (IBRD + FBRD/64).
        uart::serial_print_str("[ARCH] PL011 IBRD=");
        uart::print_hex(uart::UART_IBRD_SEEN as usize);
        uart::serial_print_str(" FBRD=");
        uart::print_hex(uart::UART_FBRD_SEEN as usize);
        uart::serial_print_str("\n");

        // First point at which the MAIR read-modify-write above can be shown.
        uart::serial_print_str("[ARCH] MAIR_EL1 before=0x");
        uart::print_hex(mmu::MAIR_BEFORE as usize);
        uart::serial_print_str(" after=0x");
        uart::print_hex(mmu::MAIR_AFTER as usize);
        uart::serial_print_str("\n");

        // Map GIC Distributor and CPU interface to their HHDM addresses
        let gicd_phys = gic::gicd_base();
        let gicc_phys = gic::gicc_base();
        let gicd_virt = if boot_info.hhdm_offset != 0 {
            gicd_phys + boot_info.hhdm_offset as usize
        } else {
            gicd_phys
        };
        let gicc_virt = if boot_info.hhdm_offset != 0 {
            gicc_phys + boot_info.hhdm_offset as usize
        } else {
            gicc_phys
        };
        paging::map_4k(root_phys as *mut u64, gicd_virt, gicd_phys, device_flags);
        paging::map_4k(root_phys as *mut u64, gicc_virt, gicc_phys, device_flags);
        // GICv2 virtualization frame: mapped so `gic::init` can zero a KVM parent's
        // leftover GICH state (discovery only fills it for GICv2 GIC-400-style nodes).
        gic::discover_gich();
        if gic::gich_base() != 0 {
            let gich_phys = gic::gich_base();
            let gich_virt = gich_phys + boot_info.hhdm_offset as usize;
            paging::map_4k(root_phys as *mut u64, gich_virt, gich_phys, device_flags);
        }

        // virt may be a GICv3 (it must be, under HVF): the distributor is then
        // a 64 KiB frame whose IROUTER and ID registers lie above the first
        // page, and each CPU's redistributor lives in its own frame at
        // GICR_BASE. Mapped unconditionally on the virt build — nothing is
        // touched unless `gic::init` detects a v3 — and never on the Pi
        // builds, whose GIC-400 has neither and where the addresses are
        // not ours to map.
        #[cfg(not(any(feature = "rpi5", feature = "raspi4b")))]
        {
            let hhdm = boot_info.hhdm_offset as usize;
            for off in (4096..gic::GICD_SIZE).step_by(4096) {
                paging::map_4k(root_phys as *mut u64, gicd_virt + off, gicd_phys + off, device_flags);
            }
            let mut left = gic::GICR_STRIDE * gic::GICR_MAX_FRAMES;
            for r in 0..gic::GICR_MAX_RANGES {
                let Some((gb, gl)) = gic::gicr_ranges(r) else { break; };
                let gl = gl.min(left);
                left -= gl;
                for off in (0..gl).step_by(4096) {
                    let phys = gb + off;
                    paging::map_4k(root_phys as *mut u64, phys + hhdm, phys, device_flags);
                }
            }
            // PL031 RTC: one page, the wall-clock epoch (virt only, like the
            // GICv3 frames above — the Pi boards have no battery clock).
            paging::map_4k(root_phys as *mut u64, rtc::BASE + hhdm, rtc::BASE, device_flags);
            rtc::set_base(rtc::BASE + hhdm);
        }
        if boot_info.framebuffer_base != 0 {
            let fb_start_phys = boot_info.framebuffer_base as usize & !4095;
            // ONE source for this number, shared with the buddy reservation and
            // the cache sweep in kernel_main: `BootInfo::framebuffer_bytes()`.
            // It folds in both the zero-`stride` fallback (some firmware DTBs
            // omit it, and mapping fewer pages than the console then writes into
            // aborts on the very first `clear`) and the case where the surface
            // is taller than the display, which the Raspberry Pi mailbox asks
            // for so a later lane can scroll by panning instead of copying.
            //
            // Deriving it here independently is exactly what produced a level-2
            // translation fault at `fb_virt + size - 4` the first time the two
            // halves disagreed. See that method's doc comment.
            let fb_size = boot_info.framebuffer_bytes();
            let fb_end_phys = (boot_info.framebuffer_base as usize + fb_size + 4095) & !4095;
            let num_pages = (fb_end_phys - fb_start_phys) / 4096;
            // ATTR_NORMAL_NC, not ATTR_NOCACHE. The latter selects MAIR index 3,
            // which on both boot paths is an undefined (0x00) attribute byte —
            // i.e. Device-nGnRnE, the strictest type the architecture has: no
            // Gathering, no Reordering, no Early write acknowledgement. Under it
            // every 4-byte pixel store is an individual non-posted bus
            // transaction the CPU may not merge with its neighbour, and the
            // console's whole cost is bulk pixel movement: a full-screen scroll
            // `core::ptr::copy`s the surface through this mapping, so at
            // 1920x1080x4 it pays ~2.07M reads plus ~2.07M writes that cannot
            // combine, and a single glyph cell pays ~150 more.
            //
            // Index 2 is Normal Inner/Outer Non-cacheable (0x44), installed by
            // `mmu::enable_identity` — which runs at the top of `init`, before
            // this maps anything. Normal-NC is still uncached, so the surface
            // stays coherent with the host/scanout with no cache maintenance,
            // but it permits gathering and reordering, which lets those same
            // copies issue as wide combined bursts.
            //
            // Normal memory is buffered, so writes are no longer implicitly
            // ordered against the virtio-gpu doorbell that publishes them; the
            // transfer path takes a `dsb` for that (see `framebuffer::fb_flush`).
            let fb_flags = paging::PageDescFlags::VALID | paging::PageDescFlags::AF | paging::PageDescFlags::INNER_SHR | paging::PageDescFlags::ATTR_NORMAL_NC;

            crate::uart::serial_print_str("[ARCH] Mapping framebuffer 0x");
            crate::uart::print_hex(boot_info.framebuffer_base as usize);
            crate::uart::serial_print_str(" size=0x");
            crate::uart::print_hex(fb_size);
            crate::uart::serial_print_str("\n");

            for i in 0..num_pages {
                let offset = i * 4096;
                let virt = 0xFFFF_A000_0000_0000 + offset;
                let phys = fb_start_phys + offset;
                if !paging::map_4k(root_phys as *mut u64, virt, phys, fb_flags) {
                    crate::uart::serial_print_str("[ARCH] Failed to map framebuffer page at 0x");
                    crate::uart::print_hex(virt);
                    crate::uart::serial_print_str("\n");
                }
            }
        }

        // Flush TLB to ensure the new mappings are active.
        core::arch::asm!("tlbi vmalle1", "dsb ish", "isb", options(nostack));

        // Initialize exception vectors
        exception::init();
        if boot_info.cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "a64.retflush=1")) {
            exception::ret_opt(exception::RET_FLUSH);
        }

        // Initialize GIC (needs virtual addresses; helpers use mm::phys_to_virt)
        // `kexec.el2dump=1`: what the previous kernel left behind (read before
        // `gic::init` zeroes the GICH registers).
        if boot_info.cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "kexec.el2dump=1")) {
            hyp::dump_state("boot");
        }
        gic::init();
        if boot_info.cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "stop.fiq=1")) { gic::stop_fiq_init(); }
        // Boot line: which exception level the kernel runs at (see hyp.rs).
        hyp::report();
        tlbi::report();

        // Ensure timer is in a sane state
        init_timer();

        // Privileged Access Never (FEAT_PAN, ARMv8.1): the mode the command
        // line asked for (`pan=`, set by kmain), or none without the feature.
        // Before smp_init, which copies this CPU's SCTLR_EL1 (SPAN) to the APs.
        if !mmu::has_pan() { sched::uaccess::PAN_MODE.store(0, core::sync::atomic::Ordering::Relaxed); }
        mmu::pan_enable_this_cpu();
        {
            let m = sched::uaccess::pan_mode();
            uart::serial_print_str(if m == sched::uaccess::PAN_STRICT { "[MMU] PAN on (strict)\n" }
                else if m == sched::uaccess::PAN_AUDIT { "[MMU] PAN on (audit)\n" }
                else if mmu::has_pan() { "[MMU] PAN off (pan=off)\n" }
                else { "[MMU] PAN off (no FEAT_PAN)\n" });
        }

        // Before smp_init: the other CPUs follow this one.
        userroot::init(boot_info.cmdline());

        // Bring up secondary CPUs last: page tables, GIC distributor and the
        // buddy allocator are all ready now.  The AP MPIDRs come from the
        // ACPI MADT or the device tree (see smp::smp_init_enumerated), each
        // AP gets the next dense CPU index as it comes up.  The APs initialise
        // their banked GIC/timer state and park in sched::ap_entry until the
        // BSP calls sched::run().
        //
        // Skipped on raspi4b: unlike `virt` (APs stay PSCI-powered-off until
        // this call) and presumably real RPi5 hardware, QEMU's raspi4b board
        // releases all cores simultaneously at reset (see
        // kernel/src/entry_aarch64.s's park loop) — APs 1-3 are already
        // alive, just parked in our own WFE loop, not powered off. A CPU_ON
        // SMC on an already-running core should return PSCI's ALREADY_ON
        // error harmlessly per spec, but empirically (confirmed via GDB
        // stub register dumps: the BSP gets stuck at PC=0x200/EL3h with
        // X00 still holding the CPU_ON function ID) this board's SMC
        // dispatch hangs instead. SMP is out of scope for this QEMU-only
        // sdhci-driver test target — single-CPU operation is sufficient.
        #[cfg(not(feature = "raspi4b"))]
        smp::smp_init_enumerated(boot_info.rsdp_addr, boot_info.hhdm_offset);
    }
}

/// Map a physical MMIO range into the kernel (TTBR1) page tables with device memory
/// attributes (nGnRE, MAIR index 1). Must be called after mm::init_with_map so
/// the buddy allocator can supply intermediate page table pages.
///
/// `phys` and `size` need not be page-aligned; the function rounds up internally.
/// The mapping appears at `phys + hhdm_offset` in the kernel address space.
pub unsafe fn map_mmio_range(phys: usize, size: usize, hhdm_offset: usize) {
    let ttbr1: usize;
    core::arch::asm!("mrs {}, ttbr1_el1", out(reg) ttbr1);
    let root_phys = (ttbr1 & 0x0000_FFFF_FFFF_F000) as *mut u64;

    let device_flags = paging::PageDescFlags::VALID
        | paging::PageDescFlags::AF
        | paging::PageDescFlags::INNER_SHR
        | paging::PageDescFlags::ATTR_DEV;

    let virt = phys + hhdm_offset;
    paging::map_range(root_phys, virt, phys, size, device_flags);

    // DSB + ISB to ensure page table writes are ordered before any subsequent
    // load/store that targets the newly-mapped region.
    core::arch::asm!("dsb ish", "isb", options(nostack));
}

/// Early timer check/init.
fn init_timer() {
    let freq: u64;
    unsafe {
        core::arch::asm!("mrs {}, cntfrq_el0", out(reg) freq);
    }
    // Frequency should be non-zero.
    const MIN_FREQ: u64 = 1_000_000;    // 1 MHz — no credible board is slower
    const MAX_FREQ: u64 = 250_000_000;  // 250 MHz — generous upper bound
    if freq < MIN_FREQ || freq > MAX_FREQ {
        // Don't panic, just log if possible
    }
    timer::init();
}

/// Scheduler hook: detect and repair a local virtual timer that stopped
/// firing (see `timer::check_alive`).
#[no_mangle]
pub extern "C" fn arch_timer_check_alive() -> bool { timer::check_alive() }

/// Scheduler hook: arm this CPU's one-shot timer for an absolute
/// `monotonic_ns()` deadline (see `timer::arm_deadline`).
#[no_mangle]
pub extern "C" fn arch_timer_arm_deadline(deadline_ns: u64) { timer::arm_deadline(deadline_ns) }

/// Driver-side entry to the GIC dispatch table, for crates below this one in
/// the dependency graph (`drivers` cannot name `gic`; same seam as
/// `arch_monotonic_ns`). `handler` is a `fn()` pointer cast to `usize`, and
/// must honour the IRQ-context contract on `gic::register_handler`: no user
/// memory, no blocking lock, and the device condition cleared before it
/// returns, because the SPI is configured level-sensitive and EOI follows
/// immediately. Registers before enabling (`gic::request_irq`) so a condition
/// already latched in the device cannot arrive at an empty slot.
///
/// Returns false for an id outside the table or a null handler; nothing is
/// enabled then and the caller keeps whatever polling path it had.
#[no_mangle]
pub extern "C" fn arch_request_irq(id: u32, handler: usize) -> bool {
    if handler == 0 || (id as usize) >= gic::NUM_IRQS || id < 32 { return false; }
    // SAFETY: the caller passes a `fn()` cast to usize, the representation
    // `gic::dispatch` reads back.
    let f: fn() = unsafe { core::mem::transmute::<usize, fn()>(handler) };
    gic::request_irq(id, f);
    true
}

/// Mask an SPI again and drop its pending state, for a driver whose interrupt
/// turned out to be unusable (a shared level line another function holds
/// asserted, for instance). The dispatch slot is released too, so a later
/// delivery — impossible while masked — would take the unhandled path.
#[no_mangle]
pub extern "C" fn arch_disable_irq(id: u32) {
    gic::disable_spi(id);
    gic::unregister_handler(id);
}

/// Enable GIC line `id` for `drivers::irq` (whose table the GIC dispatcher
/// falls back to). Level-triggered unless `edge`. SPIs only (32..NUM_IRQS).
#[no_mangle]
pub extern "C" fn arch_irq_line_enable(id: u32, edge: bool) -> bool {
    if (id as usize) >= gic::NUM_IRQS || id < 32 { return false; }
    if edge { gic::enable_spi_edge(id) } else { gic::enable_spi(id) }
    true
}

/// Route SPI `id` to all CPUs (1-of-N).
#[no_mangle]
pub extern "C" fn arch_irq_line_route_any(id: u32) {
    gic::set_spi_any_cpu(id);
}

/// Distributor state of GIC line `id` for `drivers` self-tests: bit0 pending,
/// bit1 active, bit2 enabled. Read-only (nothing is acknowledged).
#[no_mangle]
pub extern "C" fn arch_irq_line_state(id: u32) -> u32 {
    gic::spi_state(id)
}

/// Mask GIC line `id` again (last `drivers::irq` sharer gone, or storm).
#[no_mangle]
pub extern "C" fn arch_irq_line_disable(id: u32) {
    if (id as usize) >= gic::NUM_IRQS || id < 32 { return; }
    gic::disable_spi(id);
}


/// vDSO feed: writes `[epoch cycles, mult, shift]` of the monotonic clock to
/// `out` and returns 0 when the clock is not running yet, 1 when it is, 3 when
/// it is also safe for userspace to read the counter itself (x86: invariant
/// TSC; aarch64: the architected counter).
#[no_mangle]
pub extern "C" fn arch_clock_params(out: *mut u64) -> u32 {
    match timer::clock_params() {
        None => 0,
        Some((e, m, s)) => {
            unsafe { out.write(e); out.add(1).write(m); out.add(2).write(s as u64); }
            1 | if true { 2 } else { 0 }
        }
    }
}
