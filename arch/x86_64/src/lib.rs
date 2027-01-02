//! x86-64 architecture support.

#![no_std]
#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]

extern crate alloc;

pub mod gdt;
pub mod idt;
#[cfg(target_arch = "x86_64")]
pub mod early_idt;
pub mod ioapic;
pub mod amdvi;
mod kbd_led;
pub mod keyboard;
pub mod psmouse;
pub mod paging;
#[cfg(target_arch = "x86_64")]
pub mod apic;
#[cfg(target_arch = "x86_64")]
pub mod cpufreq;
pub mod cpuidle;
mod teo;
#[cfg(target_arch = "x86_64")]
pub mod msr;
#[cfg(target_arch = "x86_64")]
pub mod svm;
#[cfg(target_arch = "x86_64")]
pub mod kvm;
#[cfg(target_arch = "x86_64")]
pub mod cpus;
#[cfg(target_arch = "x86_64")]
pub mod pic;
#[cfg(target_arch = "x86_64")]
pub mod power;
#[cfg(target_arch = "x86_64")]
pub mod rtc;
#[cfg(target_arch = "x86_64")]
pub mod smp;
#[cfg(target_arch = "x86_64")]
pub mod s3;
#[cfg(target_arch = "x86_64")]
pub mod syscall;
#[cfg(target_arch = "x86_64")]
pub mod timer;
pub mod pvclock;
mod pvwatch;
pub mod steal;
#[cfg(target_arch = "x86_64")]
pub mod pveoi;

/// A CPU leaving this kernel for good (kexec, reboot, panic halt): stop the
/// host writing the kvmclock, steal-time and EOI records into RAM the next kernel
/// may reuse. The MSRs are per vCPU, so every CPU clears its own.
pub fn pv_disable_self() {
    steal::disable_self();
    #[cfg(target_arch = "x86_64")]
    pveoi::disable_self();
    pvclock::disable_self();
}

#[no_mangle]
pub unsafe extern "C" fn arch_flush_cache_range(_addr: usize, _len: usize) {
    // x86-64 is coherent for framebuffer writes usually, or we use NO_CACHE.
    // If we wanted to be absolutely sure, we could use CLFLUSH, but it's slow.
}

/// Initialise x86-64 hardware: GDT, IDT, APIC, APIC timer, SYSCALL.
///
/// Init order matters:
///   1. GDT  — segments must be valid before IDT exceptions fire.
///   2. IDT  — exception/IRQ handlers must exist before APIC unmasks.
///   3. SSE  — enable OSFXSR/OSXMMEXCPT before any FPU/SSE use.
///   4. APIC — masks 8259 PIC, enables LAPIC; must precede timer init.
///   5. Timer — programs APIC timer (calibration uses PIT ch2 briefly).
///   6. SYSCALL — LSTAR/STAR/SFMASK, independent of interrupt routing.
///
/// IA32_PAT comes before all of it: it needs nothing but `rdmsr`/`wrmsr` and
/// the I/O-port UART, and everything after it — the LAPIC and framebuffer
/// mappings below, and every AP `smp_init` starts at the end — must already see
/// the finished value.
pub fn init(info: &boot::BootInfo) {
    #[cfg(target_arch = "x86_64")]
    unsafe { paging::init_pat_bsp(); }

    gdt::init();
    idt::init();
    #[cfg(target_arch = "x86_64")]
    unsafe { uart_fifo_init(); }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        enable_sse(true);
        boot::earlyfb::mark(3);
        apic::set_hhdm_offset(info.hhdm_offset);

        // Limine Base Revision 1+ (Revision 6) does not map MMIO in HHDM.
        // We must map the LAPIC explicitly into our current page tables.
        // Since we swapped init order, mm is now initialized, and we can
        // use HHDM to access page tables.
        let apic_msr = apic::rdmsr(0x1B); // IA32_APIC_BASE_MSR
        let phys_base = apic_msr & 0x0000_FFFF_FFFF_F000; // APIC_BASE_MASK
        let virt_base = (phys_base as u64 + info.hhdm_offset) as usize;

        let cr3: usize;
        core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack));
        let root = cr3 & !0xFFF;

        paging::map_4k(root, virt_base, phys_base as usize, 
            paging::PageTableFlags::PRESENT | paging::PageTableFlags::WRITABLE | paging::PageTableFlags::NO_CACHE);

        // Also map the framebuffer if present, as Limine might not have mapped it in HHDM.
        //
        // Write Combining rather than the NO_CACHE (PCD/UC-) this used to use.
        // Both are uncached and equally coherent with the scanout, but UC-
        // forbids merging stores, and the console moves pixels in bulk: a
        // full-screen scroll copies the whole surface, so at 1920x1080x4 that is
        // ~2.07M writes that under UC- cannot combine with their neighbours.
        // `init_pat_bsp` ran at the top of this function and falls back to UC-
        // on a CPU that will not confirm WC, so this is never worse.
        if info.framebuffer_base != 0 {
            let fb_size = info.framebuffer_pitch as usize * info.framebuffer_height as usize;
            let num_pages = (fb_size + 4095) / 4096;
            let fb_flags = paging::PageTableFlags::PRESENT
                | paging::PageTableFlags::WRITABLE
                | paging::fb_cacheability_flags();
            for i in 0..num_pages {
                let offset = i * 4096;
                let virt = info.framebuffer_base as usize + info.hhdm_offset as usize + offset;
                let phys = info.framebuffer_base as usize + offset;
                if !paging::map_4k(root, virt, phys, fb_flags) {
                    // This might happen if we hit a huge page that we can't split yet.
                }
            }
        }

        // Flush TLB to ensure the new mappings are active.
        core::arch::asm!("mov rax, cr3", "mov cr3, rax", out("rax") _);

        // Enumerate the CPUs (MADT) before the LAPIC comes up: the APIC mode
        // (xAPIC vs x2APIC) depends on the IDs found, and the BSP's dense
        // index 0 must be in place before `apic::init` seeds `arch_cpu_id`.
        cpus::discover(info.rsdp_addr, info.hhdm_offset);
        boot::earlyfb::mark(4);

        apic::init();

        ioapic::init(info.hhdm_offset, root, info.rsdp_addr);
        amdvi::init(info.hhdm_offset, root, info.rsdp_addr, info.cmdline());
        // Route IRQ 1 (keyboard) -> the BSP, Vector 33, through the MADT
        // overrides. (The BSP's APIC ID is usually but not necessarily 0.)
        ioapic::set_isa_irq(1, cpus::bsp_apic_id().min(0xFF) as u8, 33);
        keyboard::log_irq1_route();
        boot::earlyfb::mark(5);
    }
    #[cfg(target_arch = "x86_64")]
    unsafe { timer::init(); }
    boot::earlyfb::mark(6);
    #[cfg(target_arch = "x86_64")]
    syscall::init();
    // P-states (HWP / EIST) on the BSP; the IDT is loaded, so an MSR this
    // CPU or hypervisor lacks lands on rdmsr_safe's fixup instead of a #GP
    // halt. The APs do the same in smp::sched_ap_entry.
    #[cfg(target_arch = "x86_64")]
    cpufreq::init_cpu(0);
    #[cfg(target_arch = "x86_64")]
    cpuidle::init();
    #[cfg(target_arch = "x86_64")]
    svm::init_cpu(0);

    // Remember the boot CR3 as the canonical kernel page table.  The
    // scheduler resets every CPU to it after running a task so a freed task
    // root is never left loaded (see paging::arch_load_kernel_page_table).
    #[cfg(target_arch = "x86_64")]
    unsafe { paging::capture_kernel_root(); }
    boot::earlyfb::mark(7);

    // Bring up the Application Processors last: everything they inherit
    // (page tables, LAPIC mapping, timer calibration, IDT contents) is ready
    // now.  They initialise their per-CPU state in smp::sched_ap_entry and
    // then park in sched::ap_entry until the BSP calls sched::run().
    #[cfg(target_arch = "x86_64")]
    {
        // The AP trampoline lives at physical 0x7000 and is written through
        // the HHDM, which Limine (base revision 6) builds from usable /
        // reclaimable RAM only. If this firmware's memory map does not list
        // 0x7000-0x7FFF as usable RAM (it differs with HP Fast Boot on or
        // off), writing it would page-fault before the console exists, or
        // overwrite firmware data: boot on the BSP alone instead.
        let ok = info.memory_regions().iter().any(|r| r.kind == boot::MemoryType::Available
            && r.base <= 0x7000 && r.base + r.length >= 0x8000);
        if ok && smp::nosmp() {
            cpus::log("[SMP] nosmp: application processors NOT started (1 CPU)\n");
        } else if ok {
            unsafe { smp::smp_init(); }
            timer::update_coherence();
        } else {
            cpus::log("[SMP] trampoline page 0x7000 is not usable RAM in the firmware memory map; application processors NOT started (1 CPU)\n");
        }
    }
    boot::earlyfb::mark(8);
}

/// Enable SSE/SSE2 instructions in the CPU.
///
/// Must be called before any code path that uses XMM registers or
/// FXSAVE/FXRSTOR.  The context-switch assembly (`cpu_switch_to`) saves and
/// restores XMM0-XMM15 via `movdqu`, which requires CR4.OSFXSR=1.
///
/// Without this:
///   - CR4.OSFXSR=0  → `movdqu` raises #UD (Invalid Opcode, vector 6).
///   - CR0.TS=1      → any FPU/SSE access raises #NM (Device Not Available).
#[cfg(target_arch = "x86_64")]
pub(crate) unsafe fn enable_sse(bsp: bool) {
    use core::arch::asm;
    let mut cr0: u64;
    asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack));
    cr0 &= !((1u64 << 2) | (1u64 << 3)); // clear EM (bit 2) and TS (bit 3)
    // WP (bit 16): supervisor stores honour read-only user PTEs. Limine hands
    // the BSP over with WP set, but the APs come up through our own SIPI
    // trampoline, which sets only PE and PG — so on every AP a kernel store
    // into a copy-on-write-shared user page (recv(2), read(2), a wait status,
    // a signal frame) went straight into the frame the parent still maps,
    // and a store into a PROT_READ page succeeded instead of faulting.
    cr0 |= 1u64 << 16;
    asm!("mov cr0, {}", in(reg) cr0, options(nomem, nostack));

    let mut cr4: u64;
    asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack));
    cr4 |= (1u64 << 9) | (1u64 << 10) | (1u64 << 16); // OSFXSR, OSXMMEXCPT, FSGSBASE
    // SMEP (bit 20): a supervisor instruction fetch from a user page faults.
    // SMAP (bit 21): a supervisor data access to a user page faults unless
    // RFLAGS.AC is set — which only `sched::uaccess` does, around its copies
    // (the x86 counterpart of aarch64 PAN, same `pan=` knob). Each only when
    // CPUID.(EAX=7,ECX=0):EBX advertises it. The BSP decides: without SMAP
    // on it, PAN_MODE drops to 0 so no stac/clac (#UD there) ever runs.
    let (smep, smap) = smep_smap();
    if smep { cr4 |= 1u64 << 20; }
    if sched::uaccess::pan_mode() != 0 {
        if smap { cr4 |= 1u64 << 21; }
        else if bsp { sched::uaccess::PAN_MODE.store(0, core::sync::atomic::Ordering::Relaxed); }
        else { panic!("AP without SMAP on a BSP with SMAP (boot with pan=off)"); }
    }
    // AVX: needs CPUID.1:ECX XSAVE(26)+AVX(28) and XCR0 support for x87|SSE|AVX.
    // Only XCR0 = 7 is ever enabled (no AVX-512); the context switch then
    // preserves the upper YMM halves itself (sched::context::AVX_ON).
    // `avx=off` is not parsed here; AVX_ON is decided per CPU and the BSP's
    // answer is what the switch code sees.
    let avx = {
        use core::arch::x86_64::{__cpuid, __cpuid_count};
        let l1 = __cpuid(1).ecx;
        __cpuid(0).eax >= 0xD && (l1 & (1 << 26)) != 0 && (l1 & (1 << 28)) != 0
            && (__cpuid_count(0xD, 0).eax & 7) == 7
    };
    if avx { cr4 |= 1u64 << 18; } // OSXSAVE
    asm!("mov cr4, {}", in(reg) cr4, options(nomem, nostack));
    if avx {
        asm!("xsetbv", in("ecx") 0u32, in("eax") 7u32, in("edx") 0u32, options(nomem, nostack));
        if bsp { sched::context::AVX_ON.store(1, core::sync::atomic::Ordering::Release); }
    } else if !bsp && sched::context::AVX_ON.load(core::sync::atomic::Ordering::Acquire) != 0 {
        panic!("AP without AVX on a BSP with AVX");
    }
}

/// CPUID.(EAX=7,ECX=0):EBX bit 7 (SMEP) and bit 20 (SMAP).
fn smep_smap() -> (bool, bool) {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    if __cpuid(0).eax < 7 { return (false, false); }
    let ebx = __cpuid_count(7, 0).ebx;
    (ebx & (1 << 7) != 0, ebx & (1 << 20) != 0)
}

/// Returns the ID of the current CPU (LAPIC-derived).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn cpu_id() -> usize {
    unsafe { smp::arch_cpu_id() }
}

/// x86_64 serial output for early debugging.
///
/// Uses 16550 UART at COM1 (0x3F8).
#[cfg(target_arch = "x86_64")]
pub unsafe fn putc(c: u8) {
    putc_within(c, uart_tx_wait_cycles(), &TX_WEDGED);
}

/// `putc` for process-context console output (a user `write(2)` to the
/// console): the same deadline-and-latch shape, but a 40x longer wait
/// (200 ms) and its own latch, because here the 5 ms IRQ-context bound turns
/// ordinary host back-pressure into lost user output.
///
/// QEMU's 16550 hands the chardev ONE byte per write(2), and a Linux AF_UNIX
/// stream socket charges every one-byte skb its full truesize, so the
/// `-chardev socket` back end accepts only ~278 bytes before EAGAIN (measured
/// on the x86_64/KVM desktop; macOS takes 8192). Any burst longer than that --
/// a shell prompt repaint plus a test's first lines -- therefore stalls THRE
/// until the reading process on the host gets scheduled. When that took more
/// than 5 ms, `putc` latched TX_WEDGED and dropped every byte until the reader
/// caught up: `driver.py cmd "pthreadtest; echo RC=$?"` lost ~600 bytes
/// (the rest of the command echo, the [FORK]/ld.so lines and the first PASS
/// line) in 1 of 20 runs, so the harness never saw its own command echoed and
/// waited out its timeout. A writer waiting for a slow line is what a tty is
/// supposed to do; only a consumer that is gone for a whole 200 ms still costs
/// output, and then one deadline per episode, as before.
#[cfg(target_arch = "x86_64")]
pub unsafe fn putc_patient(c: u8) {
    if !putc_within(c, uart_tx_wait_cycles().saturating_mul(40), &USER_TX_WEDGED) {
        USER_TX_DROPPED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn putc_within(c: u8, wait_cycles: u64, wedged: &core::sync::atomic::AtomicBool) -> bool {
    use core::arch::asm;
    use core::sync::atomic::Ordering::Relaxed;

    // Wait for the transmit holding register to be empty (LSR bit 5) — with a
    // DEADLINE, and it has to keep one.
    //
    // `putc` runs in IRQ context: the timer tick's 0.5 Hz diagnostics census,
    // panic paths and `pci::serial_debug` all reach it. QEMU's 16550 withholds
    // LSR.THRE for exactly as long as its chardev back end refuses the byte
    // (`hw/char/serial.c:serial_xmit` installs a G_IO_OUT watch on EAGAIN and
    // returns without setting THRE), so a serial consumer that stops reading
    // used to park this loop *forever* inside the timer IRQ handler — freezing
    // TICK_COUNT, the scheduler tick and `virtio_keyboard::poll_events` on this
    // CPU. Measured cost of that wedge: 1086 of 1200 injected pointer frames
    // dropped by the host for want of a posted eventq buffer, which is the loss
    // a rate ladder had previously read as the input path starving under load.
    //
    // It takes no load at all to provoke: a host that merely holds the serial
    // socket open and stops reading is enough. Measured on one boot, 60
    // pointer moves/s, three phases differing in nothing else -- consumer
    // parked 9.5% of frames delivered, consumer reading 100%, no consumer
    // attached 100% (QEMU discards output when nobody is connected, so it never
    // back-pressures). artifacts/m15_serial_stall.py is that measurement.
    //
    // THE CONTRACT IS: console output may be lost, an interrupt handler may not
    // be stalled. Two parts to keeping it cheap —
    //   * the wait is bounded by the cycle counter, not by an iteration count,
    //     because one `in al, dx` costs ~1 us against a real UART and a full
    //     exit to host userspace (~10 us) against an emulated one; an iteration
    //     bound safe for the first is a ~100 ms stall in the second.
    //   * once the wait expires, TX_WEDGED latches, and while it is set each
    //     later byte costs a single LSR probe instead of a whole deadline. The
    //     first probe that finds THRE clears it. So a back-pressured console
    //     costs one deadline per episode, not one per byte.
    // Hypervisor guests: every `in` of LSR is a userspace round trip (~10 us).
    // TX_OCC bounds how many bytes may sit in the 16-byte TX FIFO: a slot is
    // claimed (CAS) BEFORE the byte is written, so any number of CPUs can
    // write concurrently without ever exceeding the FIFO. Only when the bound
    // is reached is LSR probed; THRE (FIFO empty) then releases every slot
    // that was claimed before the probe began. Bare metal keeps one probe per
    // byte (no accounting).
    let batching = tx_batching();
    if batching {
        let mut o = TX_OCC.load(Relaxed);
        while o < TX_FIFO {
            match TX_OCC.compare_exchange_weak(o, o + 1, Relaxed, Relaxed) {
                Ok(_) => {
                    asm!("out dx, al", in("dx") 0x3F8u16, in("al") c, options(nomem, nostack));
                    return true;
                }
                Err(n) => o = n,
            }
        }
    }
    let occ_before = if batching { TX_OCC.load(Relaxed) } else { 0 };
    if wedged.load(Relaxed) {
        let lsr: u8;
        asm!("in al, dx", out("al") lsr, in("dx") 0x3FDu16, options(nomem, nostack));
        if lsr & 0x20 == 0 {
            UART_TX_DROPPED.fetch_add(1, Relaxed);
            return false;
        }
        wedged.store(false, Relaxed);
    } else {
        let deadline = rdtsc_raw().wrapping_add(wait_cycles);
        loop {
            let lsr: u8;
            asm!("in al, dx", out("al") lsr, in("dx") 0x3FDu16, options(nomem, nostack));
            if lsr & 0x20 != 0 { break; }
            if rdtsc_raw().wrapping_sub(deadline) < (1u64 << 63) {
                wedged.store(true, Relaxed);
                UART_TX_DROPPED.fetch_add(1, Relaxed);
                return false;
            }
            core::hint::spin_loop();
        }
    }

    if batching {
        // THRE: the FIFO was empty when probed, so the `occ_before` bytes
        // claimed before the probe are out; keep later claims. This byte's
        // slot is claimed here.
        let _ = TX_OCC.fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(occ_before) + 1));
    }
    // Send the character
    asm!("out dx, al", in("dx") 0x3F8u16, in("al") c, options(nomem, nostack));
    true
}

/// TX FIFO depth (16550A).
const TX_FIFO: u32 = 16;
/// Upper bound of bytes possibly still in the TX FIFO (claimed slots).
static TX_OCC: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Serial batching applies in a hypervisor guest only (CPUID read once: it exits).
#[cfg(target_arch = "x86_64")]
fn tx_batching() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering::Relaxed};
    static HYP: AtomicU8 = AtomicU8::new(0);
    match HYP.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let h = apic::under_hypervisor();
            HYP.store(if h { 2 } else { 1 }, Relaxed);
            h
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn rdtsc_raw() -> u64 {
    let lo: u32;
    let hi: u32;
    core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi,
                     options(nomem, nostack, preserves_flags));
    ((hi as u64) << 32) | (lo as u64)
}

/// How long `putc` will wait for the UART transmitter before giving the byte
/// up, in TSC cycles, before `timer::init` has resolved the TSC frequency: a
/// raw cycle count because nothing better exists yet. ~7 ms at 3 GHz, ~20 ms
/// on a 1 GHz part — either way orders of magnitude above the ~87 us a real
/// 16550 needs at 115200 baud, and short enough that a wedged host back end
/// cannot eat a scheduling quantum's worth of ticks.
pub const UART_TX_WAIT_CYCLES: u64 = 20_000_000;

/// The `putc` wait in TSC cycles: half a scheduler tick (5 ms) once the TSC
/// frequency is known, so the bound means the same on a 4.5 GHz host TSC as
/// on TCG's virtual one, and `UART_TX_WAIT_CYCLES` before that.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn uart_tx_wait_cycles() -> u64 {
    match timer::tsc_per_tick() {
        0 => UART_TX_WAIT_CYCLES,
        per => per / 2,
    }
}

/// Latched when a `putc` wait expires; cleared by the first later probe that
/// finds the transmitter free. Keeps a back-pressured console at one probe per
/// byte instead of one full deadline per byte.
static TX_WEDGED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// `putc_patient`'s own latch, so an IRQ-context expiry (5 ms) never turns the
/// next user write into single-probe drops, and vice versa.
static USER_TX_WEDGED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Bytes of a user `write(2)` to the console dropped (subset of `UART_TX_DROPPED`).
pub static USER_TX_DROPPED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Console bytes dropped because the UART transmitter never reported itself
/// empty in time. Non-zero means console output was traded away to keep this
/// CPU's interrupt handler making progress.
pub static UART_TX_DROPPED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Program the COM1 16550 FCR (0xC7: FIFOs on, both cleared, RX trigger level
/// 14 bytes) and say once on the console what IIR reported before and after.
///
/// Nothing in the kernel ever wrote FCR, so the UART kept what the firmware
/// left: FIFOs on (IIR 0xc1 on QEMU) with the 1-byte RX trigger level. QEMU's
/// 16550 advertises receive room only up to that trigger level
/// (`serial_can_receive`: `itl - count`, else 1), so it took ONE byte from its
/// chardev per host main-loop pass, and only after the guest had read the
/// previous one; x86 drains the UART only from the cpu0 tick
/// (`timer::on_tick`, 100 Hz), stopping at the first empty LSR. Serial input
/// thus arrived at a few bytes per tick, a few hundred B/s, and less on a
/// loaded KVM host whose QEMU main loop runs late -- below the harness's own
/// paced typing rate (8 bytes per 20 ms = 400 B/s). A 3-4 KB typed line piled
/// up in the host socket and needed tens of seconds to reach the shell, which
/// (reedline repaints once input pauses) echoed nothing meanwhile; the harness
/// saw "8 bytes echoed, then silence", cancelled and retyped the line twice
/// behind the still-queued first copy, and the suite timed out minutes later
/// with the guest idle in the scheduler loop the whole time (lane conrx). With
/// the 14-byte trigger QEMU hands over up to 14 bytes per pass and the tick
/// drains them all: a 4.4 KB unpaced line now arrives in under a second. A
/// real 16550A behaves the same; with no UART decoding COM1 nothing is written.
#[cfg(target_arch = "x86_64")]
unsafe fn uart_fifo_init() {
    use core::arch::asm;
    let lsr: u8;
    asm!("in al, dx", out("al") lsr, in("dx") 0x3FDu16, options(nomem, nostack));
    if lsr == 0xFF { return; }
    let iir: u8;
    asm!("in al, dx", out("al") iir, in("dx") 0x3FAu16, options(nomem, nostack));
    asm!("out dx, al", in("dx") 0x3FAu16, in("al") 0xC7u8, options(nomem, nostack));
    let after: u8;
    asm!("in al, dx", out("al") after, in("dx") 0x3FAu16, options(nomem, nostack));
    UART_FIFO_IIR.store(((iir as u32) << 8) | after as u32, core::sync::atomic::Ordering::Relaxed);
    let hex = |v: u8| [b"0123456789abcdef"[(v >> 4) as usize], b"0123456789abcdef"[(v & 15) as usize]];
    for &c in b"[uart] 16550 FCR=0xc7, 14-byte RX trigger (IIR before 0x" { putc(c); }
    for c in hex(iir) { putc(c); }
    for &c in b", after 0x" { putc(c); }
    for c in hex(after) { putc(c); }
    for &c in b")\n" { putc(c); }
}

/// `(IIR before << 8) | IIR after` from `uart_fifo_init` (0: no UART / not run).
/// IIR bits 7:6 = 11 means the FIFOs are on.
pub static UART_FIFO_IIR: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Compatibility wrapper for serial output.
pub fn arch_serial_putc(c: u8) {
    unsafe { putc(c); }
}

/// Blocking putc for the explicit, human-triggered Ctrl-T task dump
/// (`sched::dump_tasks`) only — never for routine IRQ-context output.
///
/// `putc` shares one sticky `TX_WEDGED` latch across every caller so that a
/// back-pressured console costs one deadline per episode rather than one per
/// byte (see its comment). That is the wrong trade for a diagnostic dump:
/// dump_tasks() emits on the order of a kilobyte in one burst, and if a
/// single byte's deadline expires mid-dump (a transient stall while the
/// socket-backed chardev on the other end catches up, not a genuinely dead
/// consumer), `TX_WEDGED` latches and every later byte in the *same dump*
/// takes the single-probe-and-drop fast path with no wait at all — turning
/// one transient blip into a dropped chunk the size of "however many bytes
/// this loop emits before the host catches up", which is exactly the
/// ~1.5 KB hole seen in the middle of Ctrl-T dumps. This path polls LSR.THRE
/// with a full per-byte deadline and never reads or sets `TX_WEDGED`, so a
/// transient stall costs at most one byte, not the rest of the dump — while
/// still bounded (not a true indefinite wait) if the host is truly gone.
pub unsafe fn putc_dump(c: u8) {
    use core::arch::asm;
    let deadline = rdtsc_raw().wrapping_add(UART_TX_WAIT_CYCLES);
    loop {
        let lsr: u8;
        asm!("in al, dx", out("al") lsr, in("dx") 0x3FDu16, options(nomem, nostack));
        if lsr & 0x20 != 0 { break; }
        if rdtsc_raw().wrapping_sub(deadline) < (1u64 << 63) {
            UART_TX_DROPPED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return;
        }
        core::hint::spin_loop();
    }
    asm!("out dx, al", in("dx") 0x3F8u16, in("al") c, options(nomem, nostack));
}

#[no_mangle]
pub extern "C" fn arch_interrupt_save() -> usize {
    let rflags: usize;
    unsafe {
        core::arch::asm!("pushfq", "pop {}", out(reg) rflags);
        core::arch::asm!("cli");
    }
    rflags
}

#[no_mangle]
pub extern "C" fn arch_interrupt_restore(flags: usize) {
    if flags & (1 << 9) != 0 {
        unsafe { core::arch::asm!("sti"); }
    }
}

/// IRQs enabled on this CPU (lockdep).
#[no_mangle]
pub extern "C" fn arch_irqs_enabled() -> bool {
    let rflags: usize;
    unsafe { core::arch::asm!("pushfq", "pop {}", out(reg) rflags); }
    rflags & (1 << 9) != 0
}

/// Monotonic nanoseconds since boot, for kernel crates that sit below this one
/// in the dependency graph and so cannot call `timer::monotonic_ns` directly —
/// `evdev-server` stamps input events with it. Same contract as the function it
/// forwards to: whole ticks plus a TSC fraction scaled by the PIT-measured
/// cycles-per-tick, never decreasing, and callable from IRQ context (two atomic
/// loads and an `rdtsc`, no locks, no user memory).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn arch_monotonic_ns() -> u64 {
    timer::monotonic_ns()
}

/// The TSC, read in program order (`sched::set_clock_rate`).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn arch_clock_count() -> u64 { timer::clock_count() }

/// Cumulative KVM steal nanoseconds of `cpu` (see `steal`); the calling CPU
/// registers its record on first use, and its EOI word (`pveoi`) with it. 0 without the feature.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn arch_steal_ns_self(cpu: usize) -> u64 {
    pveoi::enable_self(cpu);
    steal::steal_ns_self(cpu)
}

/// Cumulative KVM steal nanoseconds of `cpu`, readable from any CPU.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn arch_steal_ns(cpu: usize) -> u64 { steal::steal_ns(cpu) }

/// The host reports the stolen time of `cpu`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn arch_steal_known(cpu: usize) -> bool { steal::known(cpu) }

/// The TSC frequency `timer::init` resolved, in kHz, for crates below this one
/// (`/proc/cpuinfo` in the VFS server reports it as `cpu MHz`, which is how a
/// userspace test checks that `clock_gettime` and a raw `rdtsc` agree). 0
/// before `timer::init`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn arch_tsc_khz() -> u64 {
    timer::tsc_khz()
}

/// x86_64 serial input.
///
/// Returns Some(byte) if a character is available in the UART RX FIFO.
#[cfg(target_arch = "x86_64")]
pub unsafe fn serial_read_byte() -> Option<u8> {
    use core::arch::asm;
    let lsr: u8;
    asm!("in al, dx", out("al") lsr, in("dx") 0x3FDu16, options(nomem, nostack));

    // 0xFF: nothing decodes COM1 (many current PCs have no UART at 0x3F8).
    // Its "data ready" bit would otherwise feed an endless stream of 0xFF
    // bytes into the console.
    if lsr != 0xFF && lsr & 0x01 != 0 {
        let b: u8;
        asm!("in al, dx", out("al") b, in("dx") 0x3F8u16, options(nomem, nostack));
        Some(b)
    } else {
        None
    }
}

/// Returns true if the UART RX FIFO is not empty.
#[cfg(target_arch = "x86_64")]
pub unsafe fn serial_has_data() -> bool {
    use core::arch::asm;
    let lsr: u8;
    asm!("in al, dx", out("al") lsr, in("dx") 0x3FDu16, options(nomem, nostack));
    lsr != 0xFF && lsr & 0x01 != 0
}

/// Scheduler hook: the LAPIC timer is periodic except while a one-shot
/// deadline countdown is armed; restore periodic mode if that one-shot's
/// interrupt was lost (see `timer::check_alive`).
#[no_mangle]
pub extern "C" fn arch_timer_check_alive() -> bool { timer::check_alive() }

/// Scheduler hook: arm this CPU's one-shot deadline (see
/// `timer::arm_deadline`).
#[no_mangle]
pub extern "C" fn arch_timer_arm_deadline(deadline_ns: u64) { timer::arm_deadline(deadline_ns) }

/// MSI message for IDT `vector`: LAPIC address window 0xFEE0_0000, destination
/// the BSP's APIC ID (physical mode), fixed delivery, edge-triggered — the
/// data word carries only the vector. For `drivers::irq`.
///
/// The destination is an APIC ID, not a CPU index. The compatibility MSI
/// format has 8 destination bits; a BSP with an APIC ID above 255 would need
/// interrupt remapping, which this kernel does not program, so refuse rather
/// than aim the interrupt at the wrong CPU.
#[no_mangle]
pub unsafe extern "C" fn arch_msi_message(vector: u32, addr: *mut u64, data: *mut u32) -> bool {
    arch_msi_message_cpu(vector, 0, addr, data)
}

/// [`arch_msi_message`] aimed at CPU index `cpu` (its APIC ID, which is what the destination field
/// carries in both xAPIC and x2APIC mode: the compatibility format has 8 destination bits, so a CPU
/// whose x2APIC ID exceeds 255 cannot be targeted without interrupt remapping and is refused).
/// Index 0 is always accepted (the BSP); any other index must be a CPU that has been assigned.
#[no_mangle]
pub unsafe extern "C" fn arch_msi_message_cpu(vector: u32, cpu: u32, addr: *mut u64, data: *mut u32) -> bool {
    if vector < 0x20 || vector > 0xFE { return false; }
    const MSI_ADDR_BASE: u64 = 0xFEE0_0000;
    let dest_apic_id = if cpu == 0 { cpus::bsp_apic_id() } else {
        if cpu as usize >= cpus::assigned() { return false; }
        cpus::apic_id_of(cpu as usize)
    } as u64;
    if dest_apic_id > 0xFF { return false; }
    *addr = MSI_ADDR_BASE | (dest_apic_id << 12);
    *data = vector & 0xFF;
    true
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
            1 | if timer::tsc_coherent() { 2 } else { 0 }
        }
    }
}
