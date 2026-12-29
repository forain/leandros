//! AArch64 exception vector table and handlers.
//!
//! The table must be 2 KiB aligned (VBAR_EL1 requirement).
//! Each of the 16 vector slots is 128 bytes; we branch to out-of-line
//! handlers so the slots only hold a single `b handler`.
//!
//! Spec: ARMv8-A Architecture Reference Manual §D1.10 (Exception Handling)

core::arch::global_asm!(include_str!("exception_asm.s"));

/// What `ret_to_user` does beyond the return, 0 by default. Read by asm.
#[no_mangle]
static A64_RET_OPT: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
/// `a64.retflush=1` on the kernel cmdline: rewrite TTBR0 and flush the local TLB on every return (the pre-F1 behaviour).
pub const RET_FLUSH: u8 = 1;
/// `sched.tickcyc=1`: note the time of every return (`timer::a64_note_return`).
pub const RET_NOTE: u8 = 2;
/// `a64.zeroroot=1`: TTBR0 is dispatch's alone (`userroot`), no return writes it. Without it a return to EL0 does if the frame
/// names another root; a return to EL1 never. With `RET_FLUSH` the TLB is still flushed.
pub const RET_KEEP: u8 = 4;
/// With `RET_KEEP`, in a test boot: check the root of every return to EL0 (`userroot::a64_check_return`).
pub const RET_CHECK: u8 = 8;
pub fn ret_opt(bit: u8) { A64_RET_OPT.fetch_or(bit, core::sync::atomic::Ordering::Relaxed); }

/// 1 = `gic::stop_fiq_init` succeeded: the EL0 entries open the FIQ. Read by asm.
#[no_mangle]
pub static mut A64_STOP_FIQ: u8 = 0;

/// Where the stop FIQ goes, a `fn() -> !`; 0 = no stop under way.
pub static FIQ_STOP: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[no_mangle]
unsafe extern "C" fn exc_fiq_handler(esr: u64, elr: u64) {
    let f = FIQ_STOP.load(core::sync::atomic::Ordering::Acquire);
    if f == 0 { fatal(report_unexpected, &[esr, elr]) }
    // SAFETY: only ever set from a `fn() -> !`.
    let f: fn() -> ! = core::mem::transmute::<usize, fn() -> !>(f);
    f()
}

extern "C" {
    fn serial_print(ptr: *const u8, len: usize);
    fn print_hex(n: usize);
    fn print_number(n: u32);
}

fn serial_print_str(s: &str) {
    unsafe { serial_print(s.as_ptr(), s.len()); }
}

#[allow(dead_code)]
extern "C" {
    /// Save all registers and call the appropriate Rust handler.
    fn exc_vector_table();
}

/// What an EL1 synchronous exception does besides the usual; one byte, so
/// that a normal boot pays for one load.
static EL1_SYNC: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
/// Set by `init_early` (first thing in `kernel_main`), cleared by `init`
/// (`arch_aarch64::init`): while set, an EL1 synchronous exception is
/// reported and halts instead of reaching the scheduler's fault paths.
const EARLY: u8 = 1;
/// Test boots: a serviced fault on the zero root panics.
const CHECK_ROOT: u8 = 2;
/// Boot CPU, before the others start.
pub(crate) fn check_user_root() { EL1_SYNC.fetch_or(CHECK_ROOT, core::sync::atomic::Ordering::Relaxed); }

/// Install the vector table before anything else can fault (L8.12).
pub fn init_early() {
    EL1_SYNC.fetch_or(EARLY, core::sync::atomic::Ordering::Relaxed);
    unsafe {
        let table_addr = exc_vector_table_ptr();
        core::arch::asm!("msr vbar_el1, {}", "isb", in(reg) table_addr);
    }
}

/// Initialize the exception vector table by setting `VBAR_EL1`.
pub fn init() {
    EL1_SYNC.fetch_and(!EARLY, core::sync::atomic::Ordering::Relaxed);
    unsafe {
        let table_addr = exc_vector_table_ptr();
        core::arch::asm!("msr vbar_el1, {}", in(reg) table_addr);
    }
}

fn exc_vector_table_ptr() -> usize {
    extern "C" {
        static __exception_vectors: u8;
    }
    core::ptr::addr_of!(__exception_vectors) as usize
}

/// Updates the per-CPU kernel stack pointer used on EL0 exception entry.
#[no_mangle]
pub unsafe extern "C" fn arch_set_kernel_stack(kst: u64) {
    core::arch::asm!("msr tpidr_el1, {}", in(reg) kst);
}

// ── Exception Frame ──────────────────────────────────────────────────────────

// Use the definition from sched::context to ensure consistency
pub use sched::context::UserFrame;

// ── IRQ dispatch ─────────────────────────────────────────────────────────────
//
// `handle_irq` used to be a hardcoded `if/else` chain over interrupt IDs, which
// meant every new interrupt-driven driver had to edit this file. It is now a
// table lookup in `gic`; the built-in handlers below are ordinary registrations
// with no privileged status, so the V3D driver's SPIs arrive by exactly the
// path the timer and UART do.

/// Generic timer PPI (virtual or physical).
///
/// Reloads the countdown, advances timekeeping and runs the scheduler tick.
/// A missed registration here is a dead machine, not a failing test, which is
/// why `gic::init` registers before it enables anything.
fn timer_irq() {
    super::timer::on_tick();
}

/// Reschedule IPI from another CPU.
///
/// Nothing to do for a reschedule: the sender already set this CPU's
/// `PREEMPT_NEEDED` flag, and the `preempt_check` at the end of `handle_irq`
/// acts on it. An idle CPU parked in `wfi` is woken by the interrupt's arrival
/// alone. membarrier(2) uses the same interrupt and wants an answer.
fn resched_ipi() { sched::membarrier::service(); }

/// PL011 UART receive.
///
/// Honours the IRQ-context contract in `gic::register_handler`: it reads only
/// MMIO, hands bytes to the tty/evdev servers' own queues, touches no user
/// memory, and clears the device condition before returning — required,
/// because INTID 33 is level-triggered and EOI follows immediately.
pub(crate) fn uart_irq() {
    super::uart::UART_RX_IRQS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    // Flow-controlled (evdev_server::serial_rx_drain). If it stopped with the
    // backlog full the FIFO may still hold bytes, and INTID 33 is level-
    // triggered: mask RX until the cpu0 tick drains without throttling.
    if evdev_server::serial_rx_drain(&mut || unsafe { super::uart::getc() }) {
        unsafe { super::uart::set_rx_irq(false); }
    }
    // This is the PRIMARY aarch64 console path, not the tick fallback, so
    // it flushes its own burst rather than waiting up to 10 ms for the next
    // tick to do it. No-op unless the burst mode is compiled in.
    evdev_server::flush_pending_wake();
    unsafe { super::uart::clear_irq(); }
}

/// Populate the dispatch table with the interrupts the kernel itself owns.
///
/// Called from `gic::init` (BSP) and `gic::init_cpu_interface` (each AP) before
/// either enables anything, so no interrupt can ever be delivered into an empty
/// slot. Idempotent — each entry is a single atomic store of the same pointer.
pub(crate) fn register_builtin_handlers() {
    use super::gic;
    gic::register_handler(gic::ppi_virt_timer(), timer_irq);
    gic::register_handler(gic::ppi_phys_timer(), timer_irq);
    gic::register_handler(gic::SGI_RESCHED,    resched_ipi);
    gic::register_handler(gic::uart_intid(), uart_irq);
}

/// kexec stop hook (`kernel::kexec`): once set, every IRQ this CPU takes ends
/// in it, after its EOI (so no active state survives into the next kernel).
/// It never returns: dense CPU 0 jumps to the new kernel, the rest power off.
pub static IRQ_DIVERT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Park this CPU for kexec from a non-IRQ context (a spin loop with IRQs
/// masked): take the pending IPI off the GIC and run the divert target.
pub fn divert() -> ! {
    let iar = super::gic::ack();
    if super::gic::irq_id(iar) != super::gic::SPURIOUS { super::gic::eoi(iar); }
    let divert = IRQ_DIVERT.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: only ever set from a `fn() -> !`.
    let f: fn() -> ! = unsafe { core::mem::transmute::<usize, fn() -> !>(divert) };
    f()
}

fn handle_irq(frame: *mut UserFrame) {
    let iar = super::gic::ack();
    let divert = IRQ_DIVERT.load(core::sync::atomic::Ordering::Acquire);
    if divert != 0 {
        if super::gic::irq_id(iar) != super::gic::SPURIOUS { super::gic::eoi(iar); }
        // SAFETY: only ever set from a `fn() -> !`.
        let f: fn() -> ! = unsafe { core::mem::transmute::<usize, fn() -> !>(divert) };
        f();
    }
    let irq_id = super::gic::irq_id(iar);
    if sched::pcsample::ENABLED
        && (irq_id == super::gic::ppi_virt_timer() || irq_id == super::gic::ppi_phys_timer())
    {
        let f = unsafe { &*frame };
        sched::pcsample::sample(f.elr_el1, f.spsr_el1 & 0xf == 0);
    }

    // Wedge trail (rpi5 default, wedge=1 elsewhere): last INTID / count / PC
    // per CPU, and mask an SPI that storms.
    let storm = irq_id != super::gic::SPURIOUS && {
        let f = unsafe { &*frame };
        let now: u64;
        unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) now, options(nomem, nostack)); }
        let cpu = unsafe { super::smp::arch_cpu_id() };
        super::timer::irq_open(cpu, irq_id, now, f.elr_el1, f.spsr_el1);
        // The trail is always kept; the storm detector only when armed.
        sched::wedge::irq_note(cpu, irq_id, f.elr_el1, now, super::timer::freq())
    };

    sched::irqctx::irq_enter();
    // Evaluate both: an INTID must never be in both tables (the line table's
    // storm guard only sees its own sharers' verdicts; shared PCI INTx lines
    // therefore all go through `drivers::irq`), but if one were,
    // short-circuiting would leave the second owner's level asserted.
    let by_arch = irq_id != super::gic::SPURIOUS && super::gic::dispatch(irq_id);
    let by_line = irq_id != super::gic::SPURIOUS && drivers::irq::dispatch_line(irq_id);
    if irq_id != super::gic::SPURIOUS && !by_arch && !by_line {
        serial_print_str("\n[EXC] Unhandled IRQ ");
        unsafe { print_number(irq_id); }
        serial_print_str("\n");
        // Mask an unclaimed SPI rather than leave it armed. Level-triggered
        // sources stay asserted after EOI, so an unhandled one re-fires
        // immediately and livelocks this CPU printing the line above forever —
        // an unrecoverable hang whose only symptom is console spam. Masking it
        // turns a wedged machine into one diagnostic line. SGIs and PPIs are
        // excluded by `disable_spi` itself: they are banked per CPU, and the
        // kernel's own are all registered above.
        super::gic::disable_spi(irq_id);
    }

    if storm { super::gic::disable_spi(irq_id); }
    super::gic::eoi(iar);
    sched::irqctx::irq_exit();
    sched::preempt_check();
}

#[no_mangle]
unsafe extern "C" fn exc_el1_irq_handler(frame: *mut UserFrame) {
    handle_irq(frame);
}

#[no_mangle]
unsafe extern "C" fn exc_el0_irq_handler(frame: *mut UserFrame) {
    handle_irq(frame);
}

// ── Sync Exception Handlers ──────────────────────────────────────────────────

// POSIX signal numbers (same values as `sched/src/signal.rs` uses; they are
// architecture-independent).
const SIGILL:  u32 = 4;
const SIGTRAP: u32 = 5;
const SIGBUS:  u32 = 7;
const SIGFPE:  u32 = 8;
const SIGSEGV: u32 = 11;

/// The signal a synchronous EL0 exception corresponds to, decoded from
/// `ESR_EL1.EC` (and, for aborts, `xFSC`).
///
/// `exc_el0_sync_handler` is a *single* kill site covering every non-`SVC`
/// EL0 sync class — data abort, instruction abort, illegal execution state,
/// undefined instruction, alignment, FP exception, breakpoint — so the
/// per-class distinction has to be made here or not at all. It killed every
/// one of them with `exit_group(1)`, which reported a clean exit with code 1
/// and lost the class entirely; reporting SIGSEGV for all of them would lose
/// it in a subtler way, since "Illegal instruction" and "Segmentation fault"
/// are the whole user-visible point of a `WTERMSIG` a shell can name.
///
/// The mapping follows Linux's `arch/arm64/kernel/{entry-common,fault}.c`.
///
/// Returns `(signal, si_code, si_addr)`: the data address (FAR) for memory
/// aborts, the faulting PC for everything else — what a SIGSEGV/SIGBUS/
/// SIGILL handler installed with `SA_SIGINFO` reads out of `siginfo_t`.
fn el0_fault_signal(esr: u64, far: u64, elr: u64, sp: u64) -> (u32, i32, usize) {
    let ec  = (esr >> 26) & 0x3F;
    let fsc = esr & 0x3F;
    match ec {
        // Unknown reason (undefined instruction), trapped WF*, trapped
        // SVE/SIMD/FP access, illegal execution state, trapped MSR/MRS, and
        // the SVE (0x19) and SME (0x1D) traps, which CPACR_EL1 leaves armed
        // because LeandrOS supports neither: Linux answers both with SIGILL,
        // and OpenSSL's capability probe (statically linked into cargo)
        // executes an SME instruction under a SIGILL handler. SIGSEGV killed
        // `cargo -V` outright.
        0x00 | 0x01 | 0x07 | 0x0E | 0x18 | 0x19 | 0x1D => (SIGILL, sched::ILL_ILLOPC, elr as usize),
        // Instruction / data abort from a lower EL. Most FSCs are a bad
        // access (SIGSEGV); alignment and synchronous external aborts —
        // including on a translation-table walk — are bus errors. A
        // permission fault (the page exists, the access is disallowed) is
        // SEGV_ACCERR; a translation/access-flag fault is SEGV_MAPERR.
        0x20 | 0x24 => match fsc {
            0x21 => (SIGBUS, sched::BUS_ADRALN, far as usize),
            0x10 | 0x11 | 0x14..=0x17 => (SIGBUS, sched::BUS_ADRERR, far as usize),
            0x0D..=0x0F => (SIGSEGV, sched::SEGV_ACCERR, far as usize),
            _ => (SIGSEGV, sched::SEGV_MAPERR, far as usize),
        },
        0x22 => (SIGBUS, sched::BUS_ADRALN, elr as usize), // PC alignment fault
        0x26 => (SIGBUS, sched::BUS_ADRALN, sp as usize),  // SP alignment fault
        0x2C => (SIGFPE, sched::FPE_FLTINV, elr as usize), // trapped floating-point exception
        // Breakpoint, software step, watchpoint, BKPT/BRK.
        0x30 | 0x34 | 0x38 | 0x3C => (SIGTRAP, sched::TRAP_BRKPT, elr as usize),
        0x32 => (SIGTRAP, sched::TRAP_TRACE, elr as usize),
        _ => (SIGSEGV, sched::SEGV_MAPERR, far as usize),
    }
}

/// Index of the saved ELR_EL1 in the exception frame (`[sp, #256]`, see
/// exception_asm.s).
const ELR_SLOT: usize = 256 / 8;
/// Index of the saved SPSR_EL1 (`[sp, #264]`).
const SPSR_SLOT: usize = 264 / 8;
/// SPSR_EL1.PAN / PSTATE.PAN.
const SPSR_PAN: u64 = 1 << 22;

/// PCs of raw user accesses already reported in PAN audit mode.
static PAN_SEEN: [core::sync::atomic::AtomicUsize; 512] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; 512];

/// First sighting of `pc` (called from `lr`) in audit mode? Records the
/// pair, so a shared helper such as memcpy reports once per caller (best
/// effort: once the table is full every further pair reports as seen).
fn pan_first_sighting(pc: usize, lr: usize) -> bool {
    use core::sync::atomic::Ordering::Relaxed;
    let pc = (pc ^ lr.rotate_left(29)) | 1;
    for slot in PAN_SEEN.iter() {
        let v = slot.load(Relaxed);
        if v == pc { return false; }
        if v == 0 {
            match slot.compare_exchange(0, pc, Relaxed, Relaxed) {
                Ok(_) => return true,
                Err(o) if o == pc => return false,
                Err(_) => continue,
            }
        }
    }
    false
}

#[no_mangle]
unsafe extern "C" fn exc_el1_sync_handler(esr: u64, elr: u64, frame: *mut u64) {
    let far: u64;
    let tcr: u64;
    core::arch::asm!("mrs {}, far_el1", out(reg) far);
    core::arch::asm!("mrs {}, tcr_el1", out(reg) tcr);

    // Kernel-mode data abort on a *user* (TTBR0) address: kernel/server code
    // dereferenced a user pointer whose page is demand-paged (lazy heap, CoW,
    // or a never-touched page of a file-backed exec image).  The servers run
    // synchronously in the calling task's context, so the current task's
    // address space is the right one — service it like a user fault; on
    // success the vector stub erets back to the faulting kernel instruction.
    //
    // Deadlock note: faults needing a *file read* must never be taken while
    // filesystem locks are held; the syscall layer prefaults every user
    // buffer it forwards into VFS.  This path is the safety net for the rest.
    //
    //   EC 0x25 = data abort from the current EL (kernel mode).
    //   DFSC 0x04..=0x07 translation fault, 0x0D..=0x0F permission fault.
    let extra = EL1_SYNC.load(core::sync::atomic::Ordering::Relaxed);
    if extra & EARLY != 0 {
        serial_print_str("\n[EXC] early EL1 fault ESR=");
        print_hex(esr as usize);
        serial_print_str(" ELR=");
        print_hex(elr as usize);
        serial_print_str(" FAR=");
        print_hex(far as usize);
        serial_print_str(" (before arch init; halted)\n");
        loop { core::arch::asm!("wfe"); }
    }

    let ec   = (esr >> 26) & 0x3F;
    let dfsc = esr & 0x3F;
    // `hvc` to the EL2 stub while SCR_EL3.HCE = 0 is UNDEFINED: land in the
    // probe's failure path (hyp::hvc_stub) instead of faulting.
    if ec == 0 {
        if let Some(landing) = super::hyp::hvc_fixup(elr as usize) {
            *frame.add(ELR_SLOT) = landing as u64;
            return;
        }
    }
    if ec == 0x25 && far >> 48 == 0 {
        let is_translation = (0x04..=0x07).contains(&dfsc);
        let is_permission  = (0x0D..=0x0F).contains(&dfsc);
        let is_write = (esr >> 6) & 1 != 0;
        // A copy under a spin lock: no page is brought in, the copy ends short.
        if let Some(landing) = sched::uaccess::fixup_nofault(elr as usize) {
            *frame.add(ELR_SLOT) = landing as u64;
            return;
        }
        sched::note_fault_pc(elr as usize);
        // Privileged Access Never: with PSTATE.PAN set every EL1 load/store
        // to an EL0-accessible page is a permission fault, before any CoW
        // or dirty check. So a permission fault taken with PAN set is a raw
        // kernel access to user memory, outside `sched::uaccess`. (It must
        // be classified first: retrying it after handle_page_fault would
        // only fault again.) The uaccess copy clears PAN, so its own faults
        // never get here.
        let spsr = *frame.add(SPSR_SLOT);
        let mode = sched::uaccess::pan_mode();
        if is_permission && mode != 0 && spsr & SPSR_PAN != 0 && far >> 48 == 0 {
            sched::uaccess::PAN_FAULTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let probe = far as usize == sched::uaccess::PAN_PROBE_ADDR.load(core::sync::atomic::Ordering::Relaxed);
            if probe {
                sched::uaccess::PAN_PROBE_HIT.store(true, core::sync::atomic::Ordering::Relaxed);
            }
            if mode == sched::uaccess::PAN_AUDIT {
                let lr = *frame.add(30) as usize;
                // The deliberate privtest probe (sys_secprobe op 1) is not a
                // finding: keep the audit log at zero lines for a clean kernel.
                if !probe && pan_first_sighting(elr as usize, lr) {
                    serial_print_str("[PAN] audit: raw user access pc=");
                    print_hex(elr as usize);
                    serial_print_str(" lr=");
                    print_hex(lr);
                    serial_print_str(" far=");
                    print_hex(far as usize);
                    serial_print_str(if is_write { " W pid=" } else { " R pid=" });
                    print_number(sched::current_pid());
                    serial_print_str("\n");
                }
                // Let it through: resume with PAN clear until this context's
                // next exception entry sets it again.
                *frame.add(SPSR_SLOT) = spsr & !SPSR_PAN;
                return;
            }
            // The deliberate privtest probe is tagged so it is not mistaken
            // for a missed raw access (L11.15).
            serial_print_str(if probe {
                "\n[PAN] raw kernel access to user memory (expected: sys_secprobe probe)\n"
            } else {
                "\n[PAN] raw kernel access to user memory\n"
            });
        } else if (is_translation || is_permission)
            && sched::handle_page_fault(far as usize, is_write)
        {
            // The page is in the task's tables, but this CPU does not walk
            // them: the access would fault for ever.
            if extra & CHECK_ROOT != 0 && super::userroot::detached() {
                panic!("kernel access to user address {:#x} on the zero root, pc={:#x}", far, elr);
            }
            return; // fault serviced — resume the interrupted kernel code
        }
        // A bad user pointer met inside the fault-tolerant copy: resume at
        // its landing pad (the frame's saved ELR, restored by ret_to_user),
        // which returns the short count so the syscall answers EFAULT.
        if let Some(landing) = sched::uaccess::fixup(elr as usize) {
            *frame.add(ELR_SLOT) = landing as u64;
            return;
        }
    }

    let fault = El1Fault { esr, elr, far, tcr, frame };
    // Not the task's doing (see below): the kernel ends here.
    if far >> 48 != 0 || !(ec == 0x25 || (ec == 0x21 && elr >> 48 == 0)) {
        fatal(report_el1_fault, &fault);
    }
    print_el1_fault(&fault);

    // A kernel-mode data abort (EC 0x25) on a *user* (TTBR0, FAR[63:48]==0)
    // address that handle_page_fault could not service means the CURRENT task
    // handed the kernel a bad/unmapped user pointer inside a syscall (e.g. a
    // stray argv/envp pointer during execve).  Kill that task — a
    // SIGSEGV-equivalent exit — instead of hanging the whole machine.  A
    // genuine kernel bug (a fault on a kernel TTBR1 address, or an instruction
    // abort at EL1) is not the task's fault and still halts here for triage.
    if ec == 0x25 {
        serial_print_str("[EXC] killing PID=");
        print_number(sched::current_pid());
        serial_print_str(" (unresolvable user-pointer fault in kernel)\n");
        // This context never unwinds: whatever tracked lock it holds (the
        // Pi 5 fault was under EPOLL) would be re-taken by the exit path and
        // wedge every CPU. Release them first.
        let held = sched::lockwatch::force_release_held();
        if held != 0 {
            serial_print_str("[EXC] released locks held at the fault: mask=");
            print_hex(held as usize);
            serial_print_str("\n");
        }
        // Always SIGSEGV, not a decode of this ESR: the faulting access was
        // the *kernel's*, and what the task did wrong was hand over a bad
        // pointer — exactly what a userspace dereference of the same pointer
        // would have been. `exit_group(1)` reported it as a clean exit with
        // code 1, which no WIFSIGNALED consumer can tell from a program that
        // chose to return 1.
        sched::exit_group_signal_in_kernel(SIGSEGV);
    }
    // An instruction abort at EL1 (EC 0x21) on a user address: the kernel
    // branched into user memory, which PXN (set on every EL0 page) refuses.
    // Whatever steered it there came from the current task (a corrupted
    // function pointer, or the root-only `secprobe` test), so it dies the
    // same way instead of halting the machine.
    serial_print_str("[EXC] killing PID=");
    print_number(sched::current_pid());
    serial_print_str(" (kernel instruction fetch from user memory, PXN)\n");
    sched::exit_group_signal_in_kernel(SIGSEGV)
}

/// End this kernel as a panic does (kernel/src/main.rs `kernel_fatal`): the other CPUs stop, `report` prints `ctx`, the log is
/// saved, the reset policy applies.
fn fatal<T>(report: extern "C" fn(*const ()), ctx: &T) -> ! {
    extern "C" { fn kernel_fatal(report: extern "C" fn(*const ()), ctx: *const ()) -> !; }
    unsafe { kernel_fatal(report, ctx as *const T as *const ()) }
}

fn hex(v: u64) { unsafe { print_hex(v as usize) } }
fn num(v: u32) { unsafe { print_number(v) } }

struct El1Fault { esr: u64, elr: u64, far: u64, tcr: u64, frame: *const u64 }

fn print_el1_fault(f: &El1Fault) {
    serial_print_str("\n[EXC] EL1 Sync Fault! ESR=");
    hex(f.esr);
    serial_print_str(" ELR=");
    hex(f.elr);
    serial_print_str(" FAR=");
    hex(f.far);
    serial_print_str(" TCR=");
    hex(f.tcr);
    serial_print_str("\n");
}

/// The fault, who had it, the registers and the return addresses of the interrupted kernel code.
extern "C" fn report_el1_fault(ctx: *const ()) {
    extern "C" { fn print_backtrace(bt: *const u64, n: usize); }
    let f = unsafe { &*(ctx as *const El1Fault) };
    print_el1_fault(f);
    serial_print_str("cpu=");
    num(unsafe { crate::smp::arch_cpu_id() } as u32);
    serial_print_str(" task=");
    num(sched::current_pid() as u32);
    // The stub's frame: x0-x30, then SP_EL0, ELR, SPSR, TTBR0. The interrupted SP is right above it.
    let reg = |i: usize| unsafe { *f.frame.add(i) };
    for i in 0..31 {
        serial_print_str(if i % 4 == 0 { "\nx" } else { " x" });
        num(i as u32);
        serial_print_str("=");
        hex(reg(i));
    }
    serial_print_str("\n");
    let mut bt = [0u64; 24];
    let n = walk_frames(reg(29), f.frame as u64, &mut bt);
    unsafe { print_backtrace(bt.as_ptr(), n); }
}

#[no_mangle]
unsafe extern "C" fn exc_el0_sync_handler(esr: u64, elr: u64, frame: *mut UserFrame) {
    let ec = (esr >> 26) & 0x3F;
    if ec == 0x15 {
        serial_print_str("[EXC] Unexpected syscall in Rust handler\n");
    } else {
        let far: u64;
        core::arch::asm!("mrs {}, far_el1", out(reg) far);

        // Demand paging: a translation fault on a lazily-mapped region (BSS,
        // growable heap/stack) just means the page has not been backed yet.
        // Fault it in and return — the vector's `ret_to_user` path then `eret`s
        // back to ELR_EL1, retrying the faulting instruction.  This mirrors the
        // x86_64 #PF handler, which the shared ELF loader relies on to zero-fill
        // BSS pages where `p_memsz > p_filesz`.
        //
        //   EC 0x24 = data abort, 0x20 = instruction abort, both from a lower EL.
        //   DFSC 0x04..=0x07 = translation fault (levels 0–3 ⇒ page not present).
        //   DFSC 0x0D..=0x0F = permission fault (levels 1–3 ⇒ present but
        //   disallowed) — also routed here so a write to a read-only CoW
        //   page can be promoted instead of killing the task outright.
        //   WnR (ISS bit 6) only applies to data aborts; an instruction
        //   abort is a fetch, never a CoW write.
        let dfsc = esr & 0x3F;
        if ec == 0x24 || ec == 0x20 {
            let is_translation = (0x04..=0x07).contains(&dfsc);
            let is_permission  = (0x0D..=0x0F).contains(&dfsc);
            // A cache-maintenance instruction (DC CVAU/CIVAC, IC IVAU — EL0 may
            // run them since SCTLR_EL1.UCI) sets ISS.CM (bit 8) and, on most
            // cores, WnR too. It needs only read permission, so service it as a
            // read, as Linux does (`is_write_abort` masks CM): a JIT flushing
            // freshly mprotect()ed PROT_READ|PROT_EXEC code must not be refused
            // as a write to a read-only mapping.
            let is_cm = (esr >> 8) & 1 != 0;
            let is_write = ec == 0x24 && (esr >> 6) & 1 != 0 && !is_cm;
            sched::note_fault_pc(elr as usize);

            if (is_translation || is_permission) && sched::handle_page_fault(far as usize, is_write) {
                return; // page mapped — resume EL0 and retry the faulting access
            }
        }

        // The end of a debugger's single step.
        if ec == 0x32 && sched::ptrace::step_trap(frame as usize) { return; }

        // The task may have a handler for this fault. If so, queue the
        // signal with its `siginfo_t` (SEGV_MAPERR/ACCERR, si_addr) and
        // return: the vector stub runs `check_and_deliver_signals` next,
        // which builds the signal frame and `eret`s into the handler. The
        // diagnostics below are for the process that is about to die, not
        // for a fault the program handles as a matter of course (a GC
        // write barrier, a stack-probe, a `siglongjmp` recovery).
        // A file-mapping page past end of file is a bus error, not a bad
        // address (handle_page_fault recorded which it was).
        let (sig, si_code, si_addr) = if (ec == 0x24 || ec == 0x20) && sched::take_fault_sigbus() {
            (SIGBUS, sched::BUS_ADRERR, far as usize)
        } else {
            el0_fault_signal(esr, far, elr, (*frame).sp_el0)
        };
        if sched::fault_signal(sig, si_code, si_addr) {
            return;
        }

        if ec == 0x24 || ec == 0x20 {
            serial_print_str("[FAULT] far=");
            print_hex(far as usize);
            serial_print_str(" dfsc=");
            print_hex(dfsc as usize);
            serial_print_str(" elr=");
            print_hex(elr as usize);
            serial_print_str("\n");
            sched::log_user_fault_kill(far as usize, elr as usize);
        }

        serial_print_str("\n[EXC] EL0 Fault! PID=");
        print_number(sched::current_pid());
        serial_print_str(" ESR=");
        print_hex(esr as usize);
        serial_print_str(" FAR=");
        print_hex(far as usize);
        serial_print_str(" EC=");
        print_hex(ec as usize);
        serial_print_str(" DFSC=");
        print_hex((esr & 0x3F) as usize);
        serial_print_str(" ELR=");
        print_hex(elr as usize);
        
        // Print instruction at ELR if possible
        if elr >= 0x200000 && elr < 0x80000000 {
            // We need to be in the same address space to read this!
            // But wait! We are in EL1, we can't easily read TTBR0 memory if it's not mapped in EL1.
            // However, we are identity mapped for the first 1GB in some boot paths.
            // For now, let's just print the ESR/ELR and try to deduce.
            let _instr_ptr = elr as *const u32;
        }
        
        // Print some regs from frame
        serial_print_str("\n[EXC] x0=");
        print_hex((*frame).x[0] as usize);
        serial_print_str(" x1=");
        print_hex((*frame).x[1] as usize);
        serial_print_str(" sp=");
        print_hex((*frame).sp_el0 as usize);
        serial_print_str("\n");

        // ── EL0 fault-time user backtrace (gated diagnostic) ─────────────────
        // Walks the AArch64 frame-pointer (x29) chain to name an unbounded
        // userspace recursion whose only clue is a write-fault at sp driven to
        // the main-stack base. (This cracked W3: a signal_hook_registry handler
        // chaining to itself in brush after execve failed to reset a caught
        // disposition — fixed by sched::signal::reset_handlers_on_exec.)
        // AArch64 prologues save the caller's fp/lr as
        // `stp x29,x30,[sp,#-N]!` + `add x29,sp,#k`, so at any frame
        // `*(fp) = caller_fp` and `*(fp+8) = return_addr`. Every read is bounded
        // to the main thread's eagerly-mapped 8 MiB user stack window (mirrors
        // kernel/src/syscall.rs USER_STACK_TOP/USER_STACK_SIZE) so a read cannot
        // fault-in-fault and re-enter this EL1 abort handler → deadlock. A worker
        // thread's fp (musl mmap stack) falls outside the window ⇒ the walk is a
        // safe no-op there. Symbolize offline:
        //   llvm-addr2line -f -i -C -e cosmic-comp-<arch> <ret − 0x200000>
        const EL0_BACKTRACE: bool = false;
        if EL0_BACKTRACE {
            // Hardware translation probes (AT S1E0R/W): re-run the stage-1 EL0
            // walk for the fault addresses without any manual page-table
            // dereference, so a bad/absent descriptor lands in PAR_EL1 instead
            // of re-faulting this EL1 handler. PAR_EL1.F(bit0)=1 ⇒ fault, with
            // the DFSC-style status in bits[6:1]; F=0 ⇒ bits[47:12]=output PA.
            let at_probe = |va: usize, write: bool| -> u64 {
                let par: u64;
                unsafe {
                    if write {
                        core::arch::asm!("at s1e0w, {}", "isb", in(reg) va);
                    } else {
                        core::arch::asm!("at s1e0r, {}", "isb", in(reg) va);
                    }
                    core::arch::asm!("mrs {}, par_el1", out(reg) par);
                }
                serial_print_str("[AT] va=");
                print_hex(va);
                serial_print_str(if write { " W par=" } else { " R par=" });
                print_hex(par as usize);
                serial_print_str("\n");
                par
            };
            // Real user page table active at fault time (saved by the vector),
            // plus the task/leader identity the fault resolver will consult.
            serial_print_str("[BT] frame.pt(ttbr0)=");
            print_hex((*frame).pt as usize);
            serial_print_str("\n");
            sched::dump_task_ident();
            let is_write_bt = ec == 0x24 && ((esr >> 6) & 1) != 0;
            let far_par = at_probe(far as usize, is_write_bt);
            let elr_par = at_probe(elr as usize, false);
            let _ = (far_par, elr_par);
            const STACK_TOP: usize = 0x0000_7fff_ffff_f000;
            const STACK_SIZE: usize = 2048 * 4096; // 8 MiB, USER_STACK_SIZE
            const STACK_BASE: usize = STACK_TOP - STACK_SIZE;
            serial_print_str("[BT] base=0x200000 elr=");
            print_hex(elr as usize);
            serial_print_str(" fp=");
            print_hex((*frame).x[29] as usize);
            serial_print_str(" lr=");
            print_hex((*frame).x[30] as usize);
            serial_print_str("\n");
            let mut fp = (*frame).x[29] as usize;
            let mut i: u32 = 0;
            while i < 64 {
                // Bound every dereference to the mapped main-stack window.
                if fp < STACK_BASE || fp > STACK_TOP - 16 || (fp & 0x7) != 0 {
                    break;
                }
                let next = core::ptr::read_volatile(fp as *const u64) as usize;
                let ret = core::ptr::read_volatile((fp + 8) as *const u64) as usize;
                serial_print_str("[BT] ");
                print_number(i);
                serial_print_str(" ret=");
                print_hex(ret);
                serial_print_str("\n");
                // Frames ascend (stack grows down ⇒ caller fp is higher).
                if next <= fp {
                    break;
                }
                fp = next;
                i += 1;
            }
            serial_print_str("[BT] end\n");

            // Ground-truth the faulting instruction bytes from the live process
            // image (TTBR0 still active in this EL0 fault handler). Resolves the
            // base-vs-symbolization paradox: print the runtime instruction word
            // at ELR, at the return site (x30), and a small window — read only
            // within the main-image VA range so this cannot fault-in-fault.
            // Only read an instruction word after an AT probe shows the page
            // translates cleanly (PAR_EL1.F==0); otherwise the EL1 read would
            // hit the same SEA/translation fault and re-enter this handler.
            let dump = |addr: usize| {
                if (0x0020_0000..0x3000_0000).contains(&addr) && (addr & 0x3) == 0 {
                    let par: u64;
                    unsafe {
                        core::arch::asm!("at s1e0r, {}", "isb", in(reg) addr);
                        core::arch::asm!("mrs {}, par_el1", out(reg) par);
                    }
                    if par & 1 != 0 {
                        serial_print_str("[BT] insn @");
                        print_hex(addr);
                        serial_print_str(" = <notranslate par=");
                        print_hex(par as usize);
                        serial_print_str(">\n");
                        return;
                    }
                    let w = core::ptr::read_volatile(addr as *const u32);
                    serial_print_str("[BT] insn @");
                    print_hex(addr);
                    serial_print_str(" = ");
                    print_hex(w as usize);
                    serial_print_str("\n");
                }
            };
            let elr_u = elr as usize;
            dump(elr_u.wrapping_sub(4));
            dump(elr_u);
            dump(elr_u.wrapping_add(4));
            let lr_u = (*frame).x[30] as usize;
            dump(lr_u.wrapping_sub(8));
            dump(lr_u.wrapping_sub(4));
            dump(lr_u);
            // Module map: which VMA (base + file offset) contains the faulting PC
            // and (separately) the faulting data address — the latter reveals
            // whether a stack/anon write-fault landed in a registered region.
            sched::dump_user_vma(elr as usize);
            sched::dump_user_vma(far as usize);
        }

        sched::exit_group_signal(sig);
    }
}

// ── SError (asynchronous external abort) ────────────────────────────────────
//
// The kernel runs with DAIF.A masked, so an abort raised by a device access
// (e.g. a register of an unpowered block) stays pending until the next eret to
// EL0 unmasks it, where it used to land in exc_unexpected and spin cpu0 with
// IRQs masked. Now it is logged (ESR, DISR, optionally the RAS error records)
// and execution continues. Drivers bracket risky probes with
// [`serror_checkpoint`] so the abort is attributed to them, not to init.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering as SeOrd};

/// SErrors taken through the vectors or consumed by [`serror_checkpoint`].
static SERROR_COUNT: AtomicU64 = AtomicU64::new(0);
/// Syndrome of the most recent one (ESR_EL1 or DISR_EL1).
static SERROR_LAST: AtomicU64 = AtomicU64::new(0);
/// SERROR_COUNT as of the previous checkpoint.
static SERROR_SEEN: AtomicU64 = AtomicU64::new(0);
/// Also dump the RAS error records (ERR<n>STATUS/ADDR/MISC0) and clear them.
/// Off by default: firmware may trap ERR* accesses to EL3 (SCR_EL3.TERR), which
/// would turn the log into an undefined-instruction fault. `serror.errrec=1`.
pub static SERROR_ERRREC: AtomicBool = AtomicBool::new(false);

pub fn serror_count() -> u64 {
    SERROR_COUNT.load(SeOrd::Relaxed)
}

fn has_ras() -> bool {
    let pfr0: u64;
    unsafe { core::arch::asm!("mrs {}, id_aa64pfr0_el1", out(reg) pfr0) };
    (pfr0 >> 28) & 0xf != 0
}

unsafe fn serror_dump_records() {
    if !has_ras() || !SERROR_ERRREC.load(SeOrd::Relaxed) {
        return;
    }
    let erridr: u64;
    core::arch::asm!("mrs {}, s3_0_c5_c3_0", out(reg) erridr); // ERRIDR_EL1
    let n = (erridr & 0xffff).min(8);
    for i in 0..n {
        let (st, addr, misc0): (u64, u64, u64);
        core::arch::asm!("msr s3_0_c5_c3_1, {}", "isb", in(reg) i); // ERRSELR_EL1
        core::arch::asm!("mrs {}, s3_0_c5_c4_2", out(reg) st); // ERXSTATUS_EL1
        if st & (1 << 30) == 0 {
            continue; // V: record not valid
        }
        core::arch::asm!("mrs {}, s3_0_c5_c4_3", out(reg) addr); // ERXADDR_EL1
        core::arch::asm!("mrs {}, s3_0_c5_c5_0", out(reg) misc0); // ERXMISC0_EL1
        serial_print_str("[SERROR]   err");
        print_hex(i as usize);
        serial_print_str(" status=");
        print_hex(st as usize);
        serial_print_str(" addr=");
        print_hex(addr as usize);
        serial_print_str(" misc0=");
        print_hex(misc0 as usize);
        serial_print_str("\n");
        core::arch::asm!("msr s3_0_c5_c4_2, {}", "isb", in(reg) st); // write-1-to-clear
    }
}

fn serror_should_log(n: u64) -> bool {
    n <= 16 || n % 1024 == 0
}

/// SError vector (EL1 and EL0 entries). Logs and returns; never spins.
#[no_mangle]
unsafe extern "C" fn exc_serror_handler(frame: *mut UserFrame, from_el0: u64) {
    let esr: u64;
    core::arch::asm!("mrs {}, esr_el1", out(reg) esr);
    let n = SERROR_COUNT.fetch_add(1, SeOrd::Relaxed) + 1;
    SERROR_LAST.store(esr, SeOrd::Relaxed);
    if serror_should_log(n) {
        serial_print_str("\n[SERROR] from=");
        serial_print_str(if from_el0 != 0 { "el0" } else { "el1" });
        serial_print_str(" ESR=");
        print_hex(esr as usize);
        serial_print_str(" ELR=");
        print_hex(*(frame as *const u64).add(32) as usize); // frame+256 = ELR_EL1
        serial_print_str(" n=");
        print_hex(n as usize);
        serial_print_str(" (logged, continuing)\n");
        serror_dump_records();
    }
}

/// Consumes any SError raised since the previous checkpoint: `Some(syndrome)`
/// if there was one (DISR_EL1 via ESB on a RAS CPU, else ESR from a briefly
/// unmasked take, or one the vectors already took), `None` if clean.
pub fn serror_checkpoint() -> Option<u64> {
    unsafe {
        core::arch::asm!("dsb sy", "isb");
        let mut hit: Option<u64> = None;
        if has_ras() {
            let disr: u64;
            // ESB defers a pending, masked SError into DISR_EL1 and clears it.
            core::arch::asm!("hint #16", "isb", "mrs {}, s3_0_c12_c1_1", out(reg) disr);
            if disr & (1 << 31) != 0 {
                core::arch::asm!("msr s3_0_c12_c1_1, xzr", "isb");
                let n = SERROR_COUNT.fetch_add(1, SeOrd::Relaxed) + 1;
                SERROR_LAST.store(disr, SeOrd::Relaxed);
                if serror_should_log(n) {
                    serial_print_str("[SERROR] deferred DISR=");
                    print_hex(disr as usize);
                    serial_print_str(" (logged, continuing)\n");
                    serror_dump_records();
                }
                hit = Some(disr);
            }
        }
        let isr: u64;
        core::arch::asm!("mrs {}, isr_el1", out(reg) isr);
        if isr & (1 << 8) != 0 {
            // Pending and not deferrable (no RAS): take it now through the vector.
            core::arch::asm!("msr daifclr, #4", "isb", "msr daifset, #4", "isb");
        }
        let now = SERROR_COUNT.load(SeOrd::Relaxed);
        let before = SERROR_SEEN.swap(now, SeOrd::Relaxed);
        if hit.is_none() && now != before {
            hit = Some(SERROR_LAST.load(SeOrd::Relaxed));
        }
        hit
    }
}

// The vector stubs hard-code the stack region (exception_asm.s stack_guard_check).
const _: () = assert!(mm::kstack::BASE == 0xfffff03c00000000 && mm::kstack::REGION == 1 << 34 && mm::kstack::SLOT == 1 << 19);

/// Kernel stack overflow, from `stack_guard_check` in exception_asm.s: runs on
/// the private `ovf_stack`, reports, halts. `sp` is the overflowed pointer.
#[no_mangle]
unsafe extern "C" fn exc_stack_overflow(sp: u64, elr: u64, esr: u64, far: u64) -> ! {
    fatal(report_stack_overflow, &[sp, elr, esr, far])
}

extern "C" fn report_stack_overflow(ctx: *const ()) {
    let [sp, elr, esr, far] = unsafe { *(ctx as *const [u64; 4]) };
    let kind = mm::kstack::describe((sp as usize).wrapping_sub(288)).unwrap_or("?");
    serial_print_str("\n[KERN] kernel stack overflow cpu=");
    num(unsafe { crate::smp::arch_cpu_id() } as u32);
    serial_print_str(" task=");
    num(sched::current_pid() as u32);
    serial_print_str(" sp=");
    hex(sp);
    serial_print_str(" elr=");
    hex(elr);
    serial_print_str(" esr=");
    hex(esr);
    serial_print_str(" far=");
    hex(far);
    serial_print_str(" (");
    serial_print_str(kind);
    serial_print_str(" stack guard)\n");
}

#[no_mangle]
unsafe extern "C" fn exc_unexpected_handler(esr: u64, elr: u64) {
    fatal(report_unexpected, &[esr, elr])
}

extern "C" fn report_unexpected(ctx: *const ()) {
    let [esr, elr] = unsafe { *(ctx as *const [u64; 2]) };
    serial_print_str("\n[EXC] Unexpected Exception! ESR=");
    hex(esr);
    serial_print_str(" ELR=");
    hex(elr);
    serial_print_str("\n");
}

/// True when a kernel-half address translates for a privileged read right now (`AT S1E1R`), so the
/// panic-path frame walk never faults. Under VHE the same instruction translates in the EL2&0 regime.
fn kernel_va_readable(va: u64) -> bool {
    if va < 0xFFFF_0000_0000_0000 { return false; }
    let par: u64;
    unsafe {
        core::arch::asm!("at s1e1r, {va}", "isb", "mrs {par}, par_el1", va = in(reg) va, par = out(reg) par,
                         options(nomem, nostack));
    }
    par & 1 == 0
}

/// Panic-path backtrace of the calling context.
pub fn panic_backtrace(bt: &mut [u64]) -> usize {
    let (fp, sp): (u64, u64);
    unsafe { core::arch::asm!("mov {}, x29", "mov {}, sp", out(reg) fp, out(reg) sp, options(nomem, nostack)); }
    walk_frames(fp, sp, bt)
}

/// Follow the frame-pointer chain from `fp` (x29; every kernel build keeps frame pointers) upward within the kernel stack
/// that holds `sp`, each frame checked as readable first. Raw return addresses only; allocation- and lock-free, bounded by
/// `bt.len()`.
fn walk_frames(mut fp: u64, sp: u64, bt: &mut [u64]) -> usize {
    let size = sched::KERNEL_STACK_SIZE as u64;
    let hi = (sp & !(size - 1)).wrapping_add(size);
    let mut n = 0usize;
    while n < bt.len() && fp >= sp && fp & 15 == 0 && fp.wrapping_add(16) <= hi
        && kernel_va_readable(fp) && kernel_va_readable(fp + 8)
    {
        let next = unsafe { core::ptr::read_volatile(fp as *const u64) };
        let ret = unsafe { core::ptr::read_volatile((fp + 8) as *const u64) };
        if ret == 0 { break; }
        bt[n] = ret;
        n += 1;
        if next <= fp { break; }
        fp = next;
    }
    n
}
