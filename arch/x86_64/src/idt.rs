//! Interrupt Descriptor Table (IDT) — exception and IRQ handlers.

use core::mem::size_of;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IdtEntry {
    offset_low:  u16,
    selector:    u16,
    ist:         u8,
    type_attr:   u8,
    offset_mid:  u16,
    offset_high: u32,
    _reserved:   u32,
}

impl IdtEntry {
    fn new(handler: usize, selector: u16, ist: u8, type_attr: u8) -> Self {
        Self {
            offset_low:  handler as u16,
            selector,
            ist,
            type_attr,
            offset_mid:  (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            _reserved:   0,
        }
    }
}

#[repr(C, align(16))]
struct Idt([IdtEntry; 256]);

static mut IDT: Idt = Idt([IdtEntry {
    offset_low: 0, selector: 0, ist: 0, type_attr: 0,
    offset_mid: 0, offset_high: 0, _reserved: 0,
}; 256]);

#[repr(C, packed)]
struct IdtPointer { limit: u16, base: u64 }

/// Interrupt stack frame pushed by the CPU on exception entry (x86-64).
#[repr(C)]
pub struct InterruptStackFrame {
    pub ip:    u64,
    pub cs:    u64,
    pub flags: u64,
    pub sp:    u64,
    pub ss:    u64,
}

pub fn init() {
    unsafe {
        // Default: catch-all for vectors 0-31.
        for i in 0..32usize {
            IDT.0[i] = IdtEntry::new(exc_misc as *const () as usize, 0x08, 0, 0x8E);
        }

        // Per-exception handlers with correct vector numbers. Every fault a
        // user program can commit goes through a `fault_stub_N` asm entry
        // (full `UserFrame`, signal delivery on the way out — see
        // `fault_common`); NMI, #DF and #MC are not the task's doing and keep
        // the print-and-halt handlers.
        IDT.0[0]  = IdtEntry::new(fault_stub_0  as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[1]  = IdtEntry::new(fault_stub_1  as *const () as usize, 0x08, 0, 0x8E);
        // NMI, #DF and #MC run on their own per-CPU IST stacks (gdt.rs): the
        // interrupted RSP may be a user stack (SYSCALL entry window) or blown.
        IDT.0[2]  = IdtEntry::new(nmi_stub as *const () as usize, 0x08, crate::gdt::IST_NMI, 0x8E);
        // DPL 3: `int3` is an instruction for programs (a debugger's breakpoint); with DPL 0 it is a #GP.
        IDT.0[3]  = IdtEntry::new(fault_stub_3  as *const () as usize, 0x08, 0, 0xEE);
        IDT.0[4]  = IdtEntry::new(fault_stub_4  as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[5]  = IdtEntry::new(fault_stub_5  as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[6]  = IdtEntry::new(fault_stub_6  as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[7]  = IdtEntry::new(fault_stub_7  as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[8]  = IdtEntry::new(exc_df  as *const () as usize, 0x08, crate::gdt::IST_DF, 0x8E);
        IDT.0[10] = IdtEntry::new(fault_stub_10 as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[11] = IdtEntry::new(fault_stub_11 as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[12] = IdtEntry::new(fault_stub_12 as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[13] = IdtEntry::new(fault_stub_13 as *const () as usize, 0x08, 0, 0x8E);
        // Vector 14 = page fault — CR2 is read inside `fault_common`.
        IDT.0[14] = IdtEntry::new(fault_stub_14 as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[16] = IdtEntry::new(fault_stub_16 as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[17] = IdtEntry::new(fault_stub_17 as *const () as usize, 0x08, 0, 0x8E);
        IDT.0[18] = IdtEntry::new(exc_mc  as *const () as usize, 0x08, crate::gdt::IST_MC, 0x8E);
        IDT.0[19] = IdtEntry::new(fault_stub_19 as *const () as usize, 0x08, 0, 0x8E);

        // Vector 32 = IRQ0 (8253/8254 timer after PIC remapping) and vector
        // 0x40 = reschedule IPI: full-frame stubs, so a return to ring 3
        // delivers pending signals (see `irq_common`).
        IDT.0[32] = IdtEntry::new(irq_stub_32 as *const () as usize, 0x08, 0, 0x8E);
        // Device vectors 0x21..=0xEF (except the resched IPI at 0x40): one
        // generic stub each, dispatched through `drivers::irq`'s handler
        // table (`irq_dyn_dispatch`). Vectors are handed out at runtime by
        // `drivers::irq::alloc_vector` (MSI/MSI-X); the PS/2 keyboard's
        // legacy IRQ1 (vector 33) is registered there as a fixed vector, and
        // virtio-gpu's control-queue MSI-X vector (formerly hardwired 0x41)
        // is allocated there like any other.
        for v in DYN_FIRST..=DYN_LAST {
            if v == 0x40 { continue; }
            let stub = irq_dyn_stubs as *const () as usize + (v - DYN_FIRST) * DYN_STUB_SIZE;
            IDT.0[v] = IdtEntry::new(stub, 0x08, 0, 0x8E);
        }
        drivers::irq::request_fixed_vector(33, keyboard_handler, 0);
        IDT.0[0x40] = IdtEntry::new(irq_stub_64 as *const () as usize, 0x08, 0, 0x8E);
        // Vector 0xFD = TLB shootdown IPI (remote TLB invalidation).
        IDT.0[0xFD] = IdtEntry::new(ipi_stub_tlb as *const () as usize, 0x08, 0, 0x8E);
        // Vector 0xFC = KVM vCPU kick (svm lane): forces a guest out through the INTR intercept.
        IDT.0[0xFC] = IdtEntry::new(ipi_stub_kick as *const () as usize, 0x08, 0, 0x8E);
        // Vector 0xFB = cross-CPU MSR read call (msr.rs).
        IDT.0[0xFB] = IdtEntry::new(ipi_stub_msr as *const () as usize, 0x08, 0, 0x8E);

        load();
    }
}

/// Load the (shared) IDT on the calling CPU.
///
/// The IDT contents are CPU-independent, but the `lidt` register is per-CPU:
/// every AP must call this before enabling interrupts.
pub unsafe fn load() {
    #[cfg(target_arch = "x86_64")]
    {
        let ptr = IdtPointer {
            limit: (size_of::<Idt>() - 1) as u16,
            base:  core::ptr::addr_of!(IDT) as u64,
        };
        core::arch::asm!("lidt [{}]", in(reg) &ptr, options(nostack));
    }
}

// ── Minimal serial output for exception dumps ─────────────────────────────────
// Direct port I/O to COM1 (0x3F8) avoids any dependency on the drivers crate.

#[cfg(target_arch = "x86_64")]
fn serial_byte(b: u8) {
    unsafe {
        // Spin on LSR.THRE (bit 5) — transmit-holding-register empty.
        loop {
            let lsr: u8;
            core::arch::asm!(
                "in al, dx", out("al") lsr, in("dx") 0x3F8u16 + 5,
                options(nomem, nostack)
            );
            if lsr & 0x20 != 0 { break; }
        }
        core::arch::asm!(
            "out dx, al", in("dx") 0x3F8u16, in("al") b,
            options(nomem, nostack)
        );
    }
}

#[cfg(target_arch = "x86_64")]
fn serial_str(s: &[u8]) {
    if FATAL.load(core::sync::atomic::Ordering::Relaxed) {
        // The report of a fatal exception, the other CPUs stopped: the kernel's console, for the log and the screen.
        extern "C" { fn serial_print(s: *const u8, len: usize); }
        unsafe { serial_print(s.as_ptr(), s.len()); }
        return;
    }
    for &b in s { serial_byte(b); }
}

/// Set for good once this kernel ends with a fatal exception.
#[cfg(target_arch = "x86_64")]
static FATAL: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// End this kernel as a panic does (kernel/src/main.rs `kernel_fatal`): the other CPUs stop, `report` prints `ctx`, the log is
/// saved, the reset policy applies. A plain halt here left the others running into the locks this CPU holds.
#[cfg(target_arch = "x86_64")]
fn fatal<T>(report: extern "C" fn(*const ()), ctx: &T) -> ! {
    extern "C" { fn kernel_fatal(report: extern "C" fn(*const ()), ctx: *const ()) -> !; }
    unsafe {
        // May have landed in a ring-0 window with user GS: everything from here on reads the per-CPU block.
        super::syscall::set_cpu_gs(crate::smp::arch_cpu_id_paranoid());
        kernel_fatal(report, ctx as *const T as *const ())
    }
}

/// Print a u64 as 16 hex digits.
#[cfg(target_arch = "x86_64")]
fn serial_hex64(v: u64) {
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut buf = [0u8; 16];
    for i in 0..16 {
        buf[15 - i] = HEX[((v >> (i * 4)) & 0xF) as usize];
    }
    serial_str(&buf);
}

/// Print a u64 in decimal.
#[cfg(target_arch = "x86_64")]
fn serial_dec(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop { i -= 1; buf[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    serial_str(&buf[i..]);
}

// ── Exception entry point shared by all handlers ──────────────────────────────

#[cfg(target_arch = "x86_64")]
fn print_exception(frame: &InterruptStackFrame, vector: u64, error_code: u64) {
    serial_str(b"\r\n*** KERNEL EXCEPTION ***\r\n");
    serial_str(b"Vector=0x");   serial_hex64(vector);     serial_str(b"\r\n");
    serial_str(b"ErrCode=0x");  serial_hex64(error_code); serial_str(b"\r\n");
    serial_str(b"RIP=0x");      serial_hex64(frame.ip);   serial_str(b"\r\n");
    serial_str(b"CS=0x");       serial_hex64(frame.cs);   serial_str(b"\r\n");
    serial_str(b"RFLAGS=0x");   serial_hex64(frame.flags);serial_str(b"\r\n");
    serial_str(b"RSP=0x");      serial_hex64(frame.sp);   serial_str(b"\r\n");
    serial_str(b"SS=0x");       serial_hex64(frame.ss);   serial_str(b"\r\n");
}

// ── Exception handlers ────────────────────────────────────────────────────────

/// Returns true if the exception was taken from ring 3 (user mode).
#[cfg(target_arch = "x86_64")]
#[inline]
fn _from_user(frame: &InterruptStackFrame) -> bool {
    frame.cs & 0x3 == 3
}

// POSIX signal numbers (same values as `sched/src/signal.rs` uses; they are
// architecture-independent).
const SIGILL:  u32 = 4;
const SIGTRAP: u32 = 5;
const SIGBUS:  u32 = 7;
const SIGFPE:  u32 = 8;
const SIGSEGV: u32 = 11;

/// The signal a user-mode CPU exception corresponds to, by vector.
///
/// Every fault handler below used to kill the task with `exit_group(1)`,
/// which `waitpid` reports as a clean exit with code 1 — indistinguishable
/// from a program that chose to `return 1`. The per-vector mapping (Linux's
/// `arch/x86/kernel/traps.c`) is what lets a shell say "Illegal instruction"
/// where it means it and "Floating point exception" where it means that.
///
/// `const fn` because each handler is generated by a macro that has the
/// vector as a literal: the call folds to a constant at every site.
const fn fault_signal(vector: u64) -> u32 {
    match vector {
        0  => SIGFPE,   // #DE divide error
        1  => SIGTRAP,  // #DB debug
        3  => SIGTRAP,  // #BP breakpoint
        4  => SIGSEGV,  // #OF overflow (Linux: do_overflow -> SIGSEGV)
        5  => SIGSEGV,  // #BR bound range exceeded
        6  => SIGILL,   // #UD invalid opcode
        7  => SIGILL,   // #NM device not available (no lazy-FPU path here)
        10 => SIGSEGV,  // #TS invalid TSS
        11 => SIGBUS,   // #NP segment not present
        12 => SIGBUS,   // #SS stack-segment fault
        13 => SIGSEGV,  // #GP general protection
        14 => SIGSEGV,  // #PF page fault
        16 => SIGFPE,   // #MF x87 floating-point error
        17 => SIGBUS,   // #AC alignment check
        18 => SIGBUS,   // #MC machine check
        19 => SIGFPE,   // #XF SIMD floating-point exception
        // NMI (2), #DF (8) and the 0xFE catch-all are not faults the task can
        // be said to have *committed*; killing it is still the only option
        // once it happened in ring 3, and SIGSEGV is the honest generic.
        _  => SIGSEGV,
    }
}

/// `si_code` and `si_addr` for a user-mode exception, alongside the signal.
///
/// Linux's `arch/x86/kernel/traps.c` conventions: a page fault reports the
/// faulting address with SEGV_MAPERR (not present) or SEGV_ACCERR (protection
/// violation, error-code bit 0); #UD/#DE/#DB report the faulting RIP; #BP, #GP
/// and the segment faults have no meaningful address and use SI_KERNEL.
const fn fault_siginfo(vector: u64, error_code: u64, cr2: u64, rip: u64) -> (u32, i32, usize) {
    let sig = fault_signal(vector);
    match vector {
        14 => (sig, if error_code & 1 != 0 { sched::SEGV_ACCERR } else { sched::SEGV_MAPERR }, cr2 as usize),
        0  => (sig, sched::FPE_INTDIV,  rip as usize),
        16 | 19 => (sig, sched::FPE_FLTINV, rip as usize),
        6  | 7  => (sig, sched::ILL_ILLOPC, rip as usize),
        3  => (sig, sched::SI_KERNEL, 0),
        1  => (sig, sched::TRAP_TRACE, rip as usize),
        17 => (sig, sched::BUS_ADRALN, 0),
        _  => (sig, sched::SI_KERNEL, 0),
    }
}

/// Generate the handler for exceptions that are never a user
/// task's own fault (the catch-all). Taken from ring 3 they still kill the
/// task — there is nothing else to do — but they never reach a user signal
/// handler. Not for the IST vectors (NMI, #DF, #MC): see `fatal_ist`.
macro_rules! fatal_no_err_handler {
    ($name:ident, $vector:expr) => {
        #[cfg(target_arch = "x86_64")]
        extern "x86-interrupt" fn $name(frame: InterruptStackFrame) {
            fatal_exception(&frame, $vector, 0);
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn fatal_exception(frame: &InterruptStackFrame, vector: u64, error_code: u64) -> ! {
    let from_user = (frame.cs & 3) != 0;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nomem, nostack, preserves_flags)); }
        serial_str(b"user fault vec="); serial_hex64(vector);
        serial_str(b" RIP=0x"); serial_hex64(frame.ip);
        serial_str(b" CS=0x"); serial_hex64(frame.cs);
        serial_str(b" RSP=0x"); serial_hex64(frame.sp);
        serial_str(b" err=0x"); serial_hex64(error_code);
        serial_str(b": task killed\r\n");
        // No core file: this entry saves no `UserFrame`, so there are no registers to write.
        sched::exit_group_signal_in_kernel(fault_signal(vector));
    }
    fatal(report_plain, &PlainFault { frame, vector, error_code, rbp: 0 })
}

/// A fatal exception of which only the hardware frame is known (`rbp` 0: no backtrace).
#[cfg(target_arch = "x86_64")]
struct PlainFault<'a> { frame: &'a InterruptStackFrame, vector: u64, error_code: u64, rbp: u64 }

#[cfg(target_arch = "x86_64")]
extern "C" fn report_plain(ctx: *const ()) {
    let f = unsafe { &*(ctx as *const PlainFault) };
    FATAL.store(true, core::sync::atomic::Ordering::Relaxed);
    print_exception(f.frame, f.vector, f.error_code);
    print_backtrace_from(f.rbp, f.frame.sp);
}

/// The return addresses of the interrupted kernel context.
#[cfg(target_arch = "x86_64")]
fn print_backtrace_from(rbp: u64, rsp: u64) {
    extern "C" { fn print_backtrace(bt: *const u64, n: usize); }
    let mut bt = [0u64; 24];
    let n = walk_frames(rbp, rsp, &mut bt);
    unsafe { print_backtrace(bt.as_ptr(), n); }
}

/// The end for the IST vectors (#DF, #MC): never the task's doing, and
/// never `exit_group_signal` -- that would schedule away while this CPU's
/// frame lives on its IST stack, which the next #DF/#MC on this CPU starts
/// over at the top. A machine check is fatal here (no MCE recovery).
#[cfg(target_arch = "x86_64")]
fn fatal_ist(frame: &InterruptStackFrame, vector: u64, error_code: u64) -> ! {
    fatal(report_ist, &PlainFault { frame, vector, error_code, rbp: 0 })
}

#[cfg(target_arch = "x86_64")]
extern "C" fn report_ist(ctx: *const ()) {
    let f = unsafe { &*(ctx as *const PlainFault) };
    let frame = f.frame;
    FATAL.store(true, core::sync::atomic::Ordering::Relaxed);
    // A kernel stack overflow ends here: the #PF on the guard page could not
    // push its frame, so the CPU escalated to #DF on its own IST stack.
    if f.vector == 8 && frame.cs & 3 == 0 {
        let sp = frame.sp as usize;
        if let Some(kind) = crate::gdt::ist_guard_hit(sp).map(|k| ("ist-", k)).or_else(|| mm::kstack::describe(sp.wrapping_sub(512)).map(|k| ("", k))) {
            serial_str(b"[KERN] kernel stack overflow cpu="); serial_dec(unsafe { crate::smp::arch_cpu_id_paranoid() } as u64);
            serial_str(b" task="); serial_dec(sched::current_pid() as u64);
            serial_str(b" sp=0x"); serial_hex64(frame.sp);
            serial_str(b" rip=0x"); serial_hex64(frame.ip);
            serial_str(b" ("); serial_str(kind.0.as_bytes()); serial_str(kind.1.as_bytes()); serial_str(b" stack guard)\r\n");
        }
    }
    print_exception(frame, f.vector, f.error_code);
}

/// kexec hand-off (`kernel/src/kexec/exec_x86_64.rs`) and the stop of the other
/// CPUs (`kernel/src/power.rs`): when non-zero, every NMI calls this `fn()`
/// first, on this CPU's NMI IST stack. It normally never returns, so NMIs stay
/// blocked; when it does return (the panicking CPU), the NMI is done.
pub static NMI_DIVERT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// NMIs that were neither a watchdog probe nor the kexec divert.
static NMI_UNKNOWN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static IST_CANARY_REPORTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Is `va` mapped in the live page tables? A lock-free walk through the HHDM
/// (page tables are buddy frames, always HHDM-reachable), for the NMI stack
/// walk, which must not fault (see `exc_nmi`).
#[cfg(target_arch = "x86_64")]
fn kernel_va_mapped(va: u64) -> bool {
    // Only the kernel half: never touch user memory from NMI context (SMAP,
    // user debug registers, and it can be anything).
    if va < 0xFFFF_8000_0000_0000 { return false; }
    let (cr3, cr4): (u64, u64);
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    }
    let levels: u64 = if cr4 & (1 << 12) != 0 { 5 } else { 4 };
    let mut table = cr3 & 0x000F_FFFF_FFFF_F000;
    for d in 0..levels {
        let shift = 12 + 9 * (levels - 1 - d);
        let idx = (va >> shift) & 511;
        let e = unsafe { core::ptr::read_volatile((mm::phys_to_virt(table as usize) as *const u64).add(idx as usize)) };
        if e & 1 == 0 { return false; }
        let from_bottom = levels - 1 - d;
        if from_bottom == 0 || ((from_bottom == 1 || from_bottom == 2) && e & 0x80 != 0) { return true; }
        table = e & 0x000F_FFFF_FFFF_F000;
    }
    false
}

// Entry of the NMI, before `exc_nmi`. The return from an NMI must not fault: it would do so on the IST stack, with NMIs still
// blocked. If the interrupted program was about to fetch from outside the user half, let it do that from the page at the end
// of the half, which is never mapped (`mm::vmm::USER_VA_END`): the fetch faults in ring 3 and the program gets its SIGSEGV.
// (Some CPUs take an interrupt between a jump to such an address and the fault on the fetch.) Here rather than in the handler:
// this is the frame the CPU pushed, whatever the compiler does with the handler's argument, and every return is covered.
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(r#"
.section .text, "ax", @progbits
.global nmi_stub
.type   nmi_stub, @function
nmi_stub:
    test  byte ptr [rsp + 8], 3    // CS
    jz    2f
    push  rax
    mov   rax, {limit}
    cmp   [rsp + 8], rax           // RIP
    jb    3f
    mov   [rsp + 8], rax
3:
    pop   rax
2:
    jmp   {handler}
.size nmi_stub, .-nmi_stub
"#, limit = const mm::vmm::USER_VA_END, handler = sym exc_nmi);
#[cfg(target_arch = "x86_64")]
extern "C" { fn nmi_stub(); }

/// NMI, on its own per-CPU IST stack (`gdt::IST_NMI`).
///
/// Who sends one: the tick watchdog's stall probe (`sched::nmi_probe_*`) and
/// an AP that initiates kexec (`NMI_DIVERT`). The probe only RECORDS where
/// this CPU was -- the interrupted RIP/RSP/RFLAGS/CS from the hardware frame
/// and up to eight return addresses from the frame-pointer chain of the
/// interrupted kernel stack -- into atomics; the observing CPU prints them.
///
/// Rules this handler keeps, because it can land on any instruction:
///
/// * **No GS.** Nothing on this path has a `gs:` operand (the CPU index comes
///   from RDTSCP/TSC_AUX or the LAPIC ID, the probe slots are plain statics),
///   so it needs no `swapgs` and is correct in every GS state an NMI can see:
///   ring 3 (user GS); the first instruction of `syscall_entry`, before its
///   `swapgs`, and the `restore_user_gs` .. `iretq` exit window (kernel CS
///   with user GS); ordinary kernel code. Whatever GS was, it still is at
///   IRET. A `swapgs` decided from CS RPL would be wrong in exactly those
///   kernel-CS/user-GS windows; anything added here that needs per-CPU data
///   through GS must decide from the GS_BASE MSR (paranoid entry), not RPL.
/// * **No faults, hence no nesting.** NMIs stay blocked until the next IRET --
///   *any* IRET, including one returning from an exception taken inside this
///   handler. That would reopen NMIs while this frame is live on the IST
///   stack, and a second NMI would restart at the same IST top and overwrite
///   it (what Linux's nested-NMI dance handles). Here nothing can fault: no
///   locks, no allocation, no user memory, and the stack walk reads only
///   words whose page `kernel_va_mapped` confirmed. #MC and #DF have their
///   own IST stacks and never return. So no nested-NMI guard is needed; a path that
///   can fault added here would need one.
/// * **No scheduling.** An unknown NMI is logged and ignored, never fatal: a
///   probe NMI arriving after the watchdog gave up waiting (2 ms) finds its
///   request already cleared and looks unknown. It used to halt the kernel,
///   or from ring 3 kill the task -- `exit_group_signal` from IST context,
///   which would schedule away from this stack.
#[cfg(target_arch = "x86_64")]
extern "x86-interrupt" fn exc_nmi(frame: InterruptStackFrame) {
    use core::sync::atomic::Ordering;
    // This handler's own prologue pushed the interrupted RBP at [rbp] (the
    // target builds with frame pointers everywhere). Read before any call.
    let rbp_here: u64;
    unsafe { core::arch::asm!("mov {}, rbp", out(reg) rbp_here, options(nomem, nostack, preserves_flags)); }
    // The NMI can land in a ring-0 window that runs with the user's GS: make GS_BASE
    // this CPU's block for the whole handler (restored on every exit).
    let _gs = super::syscall::NmiGs::enter();
    let divert = NMI_DIVERT.load(Ordering::Acquire);
    if divert != 0 {
        // A CPU leaving for good (kexec, reboot, panic stop) must not keep SVM on or GIF clear.
        super::kvm::svm::emergency_disable();
        super::pv_disable_self();
        // SAFETY: only ever set from a `fn()` or a `fn() -> !`, one ABI.
        let f: fn() = unsafe { core::mem::transmute::<usize, fn()>(divert) };
        f();
        return;
    }
    let cpu = unsafe { crate::smp::arch_cpu_id() };
    if super::kvm::svm::nmi_hook(cpu) { return; }
    if sched::nmi_probe_take(cpu) {
        let mut bt = [0u64; 8];
        let n = nmi_walk_interrupted(cpu, &frame, rbp_here, &mut bt);
        sched::nmi_probe_record(cpu, frame.ip, frame.sp, frame.flags, frame.cs, &bt[..n]);
    } else {
        let k = NMI_UNKNOWN.fetch_add(1, Ordering::Relaxed);
        if k < 8 {
            serial_str(b"\r\n[NMI] cpu=0x");
            serial_hex64(cpu as u64);
            serial_str(b": unknown NMI (no probe pending), ignored; RIP=0x");
            serial_hex64(frame.ip);
            serial_str(b" CS=0x");
            serial_hex64(frame.cs);
            serial_str(b" RSP=0x");
            serial_hex64(frame.sp);
            serial_str(b"\r\n");
        }
    }
    if !crate::gdt::ist_canaries_ok(cpu) && !IST_CANARY_REPORTED.swap(true, Ordering::Relaxed) {
        serial_str(b"\r\n[NMI] cpu=0x");
        serial_hex64(cpu as u64);
        serial_str(b": IST stack canary overwritten: an IST stack overflowed\r\n");
    }
}

/// Frame-pointer walk of the context an NMI interrupted; returns how many
/// return addresses it stored in `bt`.
///
/// The handler runs on the IST stack, so the interrupted context is reached
/// through the hardware frame (its RSP) and the RBP that `exc_nmi`'s prologue
/// saved at `rbp_here` -- which must lie inside this CPU's NMI stack -- never
/// through "our frame sits just below the interrupted SP" (true only without
/// an IST). The chain is followed only from a kernel-mode frame whose RSP is
/// a mapped kernel address, strictly upward within the interrupted kernel
/// stack (aligned to KERNEL_STACK_SIZE), and every word read is first checked
/// as mapped: an NMI in the SYSCALL entry window has CS=0x08 with the *user*
/// RSP, and an RBP from asm that uses it as a GPR can be anything.
#[cfg(target_arch = "x86_64")]
fn nmi_walk_interrupted(cpu: usize, frame: &InterruptStackFrame, rbp_here: u64, bt: &mut [u64; 8]) -> usize {
    if frame.cs & 3 != 0 { return 0; }
    let (ist_lo, ist_hi) = crate::gdt::nmi_stack_bounds(cpu);
    if rbp_here & 7 != 0 || rbp_here < ist_lo || rbp_here + 8 > ist_hi { return 0; }
    let mut fp = unsafe { core::ptr::read_volatile(rbp_here as *const u64) };
    let size = sched::KERNEL_STACK_SIZE as u64;
    let lo = frame.sp;
    if !kernel_va_mapped(lo) { return 0; }
    let hi = (lo & !(size - 1)).wrapping_add(size);
    let mut n = 0usize;
    while n < bt.len() && fp >= lo && fp & 7 == 0 && fp.wrapping_add(16) <= hi
        && kernel_va_mapped(fp) && kernel_va_mapped(fp + 8)
    {
        let ret = unsafe { core::ptr::read_volatile((fp + 8) as *const u64) };
        let next = unsafe { core::ptr::read_volatile(fp as *const u64) };
        if ret == 0 { break; }
        bt[n] = ret;
        n += 1;
        if next <= fp { break; }
        fp = next;
    }
    n
}

/// Panic-path backtrace of the calling context. Allocation- and lock-free.
#[cfg(target_arch = "x86_64")]
pub fn panic_backtrace(bt: &mut [u64]) -> usize {
    let (fp, sp): (u64, u64);
    unsafe { core::arch::asm!("mov {}, rbp", "mov {}, rsp", out(reg) fp, out(reg) sp, options(nomem, nostack)); }
    walk_frames(fp, sp, bt)
}

/// Follow the RBP chain from `fp` upward within the kernel stack that holds `sp`, every word checked as mapped first.
#[cfg(target_arch = "x86_64")]
fn walk_frames(mut fp: u64, sp: u64, bt: &mut [u64]) -> usize {
    let size = sched::KERNEL_STACK_SIZE as u64;
    let hi = (sp & !(size - 1)).wrapping_add(size);
    let mut n = 0usize;
    while n < bt.len() && fp >= sp && fp & 7 == 0 && fp.wrapping_add(16) <= hi
        && kernel_va_mapped(fp) && kernel_va_mapped(fp + 8)
    {
        let ret = unsafe { core::ptr::read_volatile((fp + 8) as *const u64) };
        let next = unsafe { core::ptr::read_volatile(fp as *const u64) };
        if ret == 0 { break; }
        bt[n] = ret;
        n += 1;
        if next <= fp { break; }
        fp = next;
    }
    n
}

#[cfg(target_arch = "x86_64")]
extern "x86-interrupt" fn exc_df(frame: InterruptStackFrame, error_code: u64) {
    fatal_ist(&frame, 8, error_code);
}
#[cfg(target_arch = "x86_64")]
extern "x86-interrupt" fn exc_mc(frame: InterruptStackFrame) {
    fatal_ist(&frame, 18, 0);
}
fatal_no_err_handler!(exc_misc, 0xFE);    // catch-all for other vectors

// ── Fault entry stubs: full UserFrame + signal delivery ──────────────────────
//
// A user-mode CPU exception is the only way a task reaches a SIGSEGV/SIGBUS/
// SIGILL/SIGFPE/SIGTRAP handler, and running one needs exactly what the
// SYSCALL path has: the complete user register file in a `UserFrame` on the
// kernel stack (`check_and_deliver_signals` snapshots it into the signal
// frame and rewrites rip/rsp/rdi/rsi/rdx to enter the handler) and a pop +
// `iretq` epilogue that honours the rewritten frame. The `extern
// "x86-interrupt"` handlers these stubs replace saw only the five words the
// CPU pushes and could therefore do nothing but kill the task.
//
// Layout built here is byte-for-byte `sched::context::UserFrame` — the same
// push order as `syscall_entry` in syscall.rs, so `sched::signal::x86_64`
// needs no second frame type. The CPU pushes `[err] rip cs rflags rsp ss`;
// vectors without an error code first push a 0 so the two shapes coincide,
// and `xchg r11, [rsp]` then swaps the error code out of the frame and the
// user r11 into its slot in one instruction (r11 is otherwise the only
// register the stub would have to save before it had a scratch register).
//
// Alignment: on a ring-3 → ring-0 fault the CPU aligns RSP to 16 before the
// 5-word frame, so `frame + err` = 48 bytes and the 14 pushes = 112 bytes
// leave RSP ≡ 0 (mod 16) — `call` then lands `fault_common` at the SysV
// RSP+8 alignment. Same-privilege (kernel-mode) faults are aligned the same
// way by the CPU.
//
// GS: from ring 3, `swapgs` on entry as the other handlers do, and again on
// exit (`restore_user_gs`, see syscall.rs). A kernel-mode fault leaves GS alone.
macro_rules! fault_stub {
    ($name:literal, $vector:literal, $push_zero:literal) => {
        core::arch::global_asm!(concat!(r#"
.section .text, "ax", @progbits
.balign 64
.global "#, $name, r#"
.type   "#, $name, r#", @function
"#, $name, r#":
    // DF: an interrupt or exception gate does not clear it, and user code
    // runs with DF=1 inside every backward memmove (musl: `std; rep movsb;
    // cld`) — exactly where a page fault on the next page or a timer tick
    // lands. The kernel is compiled for DF=0 (LLVM emits `rep movsq` for
    // struct copies), so clear it before any kernel code runs; iretq gives
    // the interrupted code its own RFLAGS back. The `extern "x86-interrupt"`
    // handlers get the same `cld` from LLVM.
    cld
    "#, $push_zero, r#"
    xchg  r11, [rsp]          // r11 = error code; user r11 -> frame slot
    push  rcx
    push  rax
    push  rdi
    push  rsi
    push  rdx
    push  r8
    push  r9
    push  r10
    push  rbx
    push  rbp
    push  r12
    push  r13
    push  r14
    push  r15
    mov   rdx, r11            // arg3 = error code
    mov   esi, "#, $vector, r#" // arg2 = vector
    jmp   fault_common_asm
"#));
    };
}

fault_stub!("fault_stub_0",  0,  "push 0");   // #DE Divide Error
fault_stub!("fault_stub_1",  1,  "push 0");   // #DB Debug
fault_stub!("fault_stub_3",  3,  "push 0");   // #BP Breakpoint
fault_stub!("fault_stub_4",  4,  "push 0");   // #OF Overflow
fault_stub!("fault_stub_5",  5,  "push 0");   // #BR Bound Range
fault_stub!("fault_stub_6",  6,  "push 0");   // #UD Invalid Opcode
fault_stub!("fault_stub_7",  7,  "push 0");   // #NM Device Not Available
fault_stub!("fault_stub_10", 10, "");         // #TS Invalid TSS (err)
fault_stub!("fault_stub_11", 11, "");         // #NP Segment Not Present (err)
fault_stub!("fault_stub_12", 12, "");         // #SS Stack-Segment Fault (err)
fault_stub!("fault_stub_13", 13, "");         // #GP General Protection (err)
fault_stub!("fault_stub_14", 14, "");         // #PF Page Fault (err)
fault_stub!("fault_stub_16", 16, "push 0");   // #MF x87 FPE
fault_stub!("fault_stub_17", 17, "");         // #AC Alignment Check (err)
fault_stub!("fault_stub_19", 19, "push 0");   // #XF SIMD FPE

// Return to ring 3. All paths but `sysretq` and the NMI handler end at the one instruction `iretq_to_user`, with the user's
// registers and GS loaded. It faults, in ring 0, on a frame the CPU does not accept. The frame should never be one: the user
// RIP is checked (`check_and_deliver_signals`) and no mapping reaches the end of the user half (`mm::vmm::USER_VA_END`); but
// interrupts return without that check. As on Linux, such a fault is the program's: `fault_common_asm` tells it by its
// address, takes the kernel's GS, moves the frame that was to be loaded to the top of the kernel stack (`bad_iret_frame`) and
// goes on as for a fault from ring 3, which becomes a signal.
core::arch::global_asm!(r#"
.macro POP_USER_REGS
    pop   r15
    pop   r14
    pop   r13
    pop   r12
    pop   rbp
    pop   rbx
    pop   r10
    pop   r9
    pop   r8
    pop   rdx
    pop   rsi
    pop   rdi
    pop   rax
    pop   rcx
    pop   r11
.endm
.section .text, "ax", @progbits
.global fault_common_asm
.type   fault_common_asm, @function
fault_common_asm:
    // rsi = vector, rdx = error code (set by the stub); rdi = frame.
    mov   rdi, rsp
    // UserFrame.cs is the 17th word: 15 GPR slots + rip.
    test  qword ptr [rsp + 128], 3
    jz    1f
    // ── from ring 3 ──
    swapgs
2:
    call  fault_common
    // Deliver the fault signal `fault_common` queued (and anything else
    // pending) — builds the signal frame and redirects this UserFrame.
    mov   rdi, rsp
    call  check_and_deliver_signals
    call  restore_user_gs
    POP_USER_REGS
.global iretq_to_user
iretq_to_user:
    iretq
1:
    // ── from ring 0 ── (rax, rcx, r12, r13 are saved in the frame)
    mov   rax, [rsp + 120]       // UserFrame.rip
    lea   rcx, [rip + iretq_to_user]
    cmp   rax, rcx
    je    3f
    // Kernel-mode fault on a demand-paged user address, interrupt of the kernel.
    call  fault_common
    POP_USER_REGS
    iretq
3:
    // ── the return to ring 3 faulted: GS is the user's ──
    swapgs
    mov   r12, rsi
    mov   r13, rdx
    call  bad_iret_frame
    mov   rsp, rax
    mov   rdi, rax
    mov   rsi, r12
    mov   rdx, r13
    jmp   2b
"#);

/// `iretq_to_user` faulted. `at` is the frame of that fault: the user's general registers, then the kernel's RIP and stack
/// pointer; the five words that were to be loaded are still at that stack pointer. Build the frame a fault in the user program
/// itself would have made, where it would have made it (Linux `fixup_bad_iret`).
///
/// The new place is above `at` and may overlap it, so everything is read first. This function runs below `at`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
unsafe extern "C" fn bad_iret_frame(at: *const sched::context::UserFrame) -> *mut sched::context::UserFrame {
    let mut f = core::ptr::read(at);
    [f.rip, f.cs, f.rflags, f.rsp, f.ss] = core::ptr::read(f.rsp as *const [u64; 5]);
    let top = super::syscall::syscall_stack_top() as usize;
    let to = (top - size_of::<sched::context::UserFrame>()) as *mut sched::context::UserFrame;
    core::ptr::write(to, f);
    to
}

/// A #GP on the load of a task's FS base in the context switch: load 0 instead. The value is checked where it comes in
/// (`arch_prctl`, `clone`), so this is a second line only.
#[cfg(target_arch = "x86_64")]
fn fs_load_fixup(frame: &mut sched::context::UserFrame) -> bool {
    extern "C" { static cpu_switch_to_fs_load: u8; static cpu_switch_from_sched_fs_load: u8; }
    let hit = frame.rip == core::ptr::addr_of!(cpu_switch_to_fs_load) as u64
        || frame.rip == core::ptr::addr_of!(cpu_switch_from_sched_fs_load) as u64;
    if hit { frame.rax = 0; frame.rdx = 0; }
    hit
}

extern "C" {
    fn fault_stub_0();  fn fault_stub_1();  fn fault_stub_3();  fn fault_stub_4();
    fn fault_stub_5();  fn fault_stub_6();  fn fault_stub_7();  fn fault_stub_10();
    fn fault_stub_11(); fn fault_stub_12(); fn fault_stub_13(); fn fault_stub_14();
    fn fault_stub_16(); fn fault_stub_17(); fn fault_stub_19();
    fn irq_stub_32();   fn irq_stub_64();
}

// ── IRQ entry stubs: full UserFrame + signal delivery on return to ring 3 ────
//
// The timer tick and the reschedule IPI used to be `extern "x86-interrupt"`
// handlers, which see only the five words the CPU pushes and can therefore
// never run `check_and_deliver_signals`. On this arch a signal was thus only
// ever delivered on a syscall or fault return: a thread spinning in user
// mode with no syscalls could not be killed at all — `kill -9` of such a
// process left it running forever (killmt `spin_all`), and a SIGKILL on a
// threaded process only reached the threads that happened to trap. AArch64
// has always delivered on its IRQ return path (`exc_el1_irq` in
// exception_asm.s), so this closes an arch asymmetry, not a design choice.
//
// Same frame layout and GS handling as the fault stubs above; the fake
// error-code push keeps the shapes identical. `irq_common` runs the
// device/IPI work and the preemption check; a fatal signal found on the way
// out ends in `exit_group` exactly as it does after a syscall.
fault_stub!("irq_stub_32", 32, "push 0");  // LAPIC timer
fault_stub!("irq_stub_64", 64, "push 0");  // reschedule IPI (0x40)

/// Common fault handler behind every `fault_stub_N`.
///
/// Returning resumes the interrupted context through the frame: either the
/// fault was serviced (demand paging), or `sched::fault_signal` queued the
/// signal for a user handler and the stub's `check_and_deliver_signals`
/// redirects the frame into it. Everything else ends here — a user fault
/// with no handler kills the group, a kernel fault halts for triage.
///
/// Page faults: error code bit 0 (P) 0 = not-present (demand-paging path),
/// 1 = protection violation — also routed through `handle_page_fault` so a
/// write to a read-only CoW page can be promoted instead of killing the
/// task. Bit 1 = write. Kernel-mode faults on a *user* address are kernel/
/// server code dereferencing a demand-paged user pointer (lazy heap, CoW, a
/// never-touched exec image page); the servers run synchronously in the
/// calling task's context, so its address space is the right one. Faults
/// that need a *file read* must never be taken while filesystem locks are
/// held — the syscall layer prefaults every user buffer it forwards into the
/// VFS to guarantee that; this path is the safety net for everything else.
/// A ring-0 access to user memory that SMEP or SMAP refused. `pan=audit`
/// (SMAP only): log the first sightings and let it through with AC set.
/// The deliberate `sys_secprobe` probe kills the task (SIGSEGV) so privtest
/// can observe it. Anything else is a kernel bug: panic, naming the site.
#[cfg(target_arch = "x86_64")]
fn smap_violation(frame: &mut sched::context::UserFrame, cr2: u64, smep: bool) {
    use core::sync::atomic::Ordering::Relaxed;
    use sched::uaccess as ua;
    ua::PAN_FAULTS.fetch_add(1, Relaxed);
    let probe = cr2 as usize == ua::PAN_PROBE_ADDR.load(Relaxed);
    if probe { ua::PAN_PROBE_HIT.store(true, Relaxed); }
    if !smep && ua::pan_mode() == ua::PAN_AUDIT {
        static LOGGED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if !probe && LOGGED.fetch_add(1, Relaxed) < 64 {
            serial_str(b"[SMAP] audit: raw user access RIP=0x"); serial_hex64(frame.rip);
            serial_str(b" CR2=0x"); serial_hex64(cr2);
            serial_str(b" PID=0x"); serial_hex64(sched::current_pid() as u64);
            serial_str(b"\r\n");
        }
        frame.rflags |= 1 << 18;
        return;
    }
    let what: &[u8] = if smep { b"SMEP" } else { b"SMAP" };
    serial_str(b"\r\n"); serial_str(what);
    serial_str(b" violation at 0x"); serial_hex64(frame.rip);
    serial_str(b" addr 0x"); serial_hex64(cr2);
    serial_str(b" PID=0x"); serial_hex64(sched::current_pid() as u64);
    serial_str(b"\r\n");
    if probe { sched::exit_group_signal_in_kernel(SIGSEGV); }
    panic!("{} violation at {:#x} addr {:#x}", if smep { "SMEP" } else { "SMAP" }, frame.rip, cr2);
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
extern "C" fn fault_common(frame: *mut sched::context::UserFrame, vector: u64, error_code: u64) {
    // SMAP: an interrupt or exception gate does not clear RFLAGS.AC, and
    // ring 3 may set it (popf). Close the user-access window for the handler;
    // iretq hands the interrupted code its own AC back.
    if sched::uaccess::pan_mode() != 0 {
        unsafe { core::arch::asm!("clac", options(nomem, nostack)); }
    }
    // IRQs routed through the fault stubs (see `irq_stub_*`): EOI, drive
    // the tick, preempt if asked, and return through the common epilogue,
    // which delivers pending signals when the frame is a ring-3 one.
    if vector == 32 || vector == 0x40 {
        super::apic::eoi();
        // Hard-IRQ context for the handler body only: the counter must be
        // back to zero before `preempt_check` can switch tasks.
        sched::irqctx::irq_enter();
        if vector == 32 {
            if sched::pcsample::ENABLED {
                let f = unsafe { &*frame };
                sched::pcsample::sample(f.rip, f.cs & 3 != 0);
            }
            super::timer::on_tick();
        } else {
            sched::membarrier::service();
        }
        sched::irqctx::irq_exit();
        sched::preempt_check();
        return;
    }
    let frame = unsafe { &mut *frame };
    let from_user = frame.cs & 3 != 0;

    let cr2: u64;
    let cr3: u64;
    unsafe {
        core::arch::asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack));
        core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack));
    }

    if vector == 14 {
        const USER_VA_LIMIT: u64 = 0x0000_8000_0000_0000;
        let is_write = error_code & 2 != 0;
        sched::note_fault_pc(frame.rip as usize);
        // SMEP / SMAP: a protection fault (P=1) on a user address taken in
        // ring 0 is either an instruction fetch from a user page (I/D=1,
        // SMEP) or a data access with RFLAGS.AC clear (SMAP), i.e. outside
        // `sched::uaccess`. Classified first: handle_page_fault would find
        // the page fine and the access would only fault again.
        if !from_user && cr2 < USER_VA_LIMIT && error_code & 1 != 0 {
            let smep = error_code & 0x10 != 0;
            let smap = !smep && sched::uaccess::pan_mode() != 0 && frame.rflags & (1 << 18) == 0;
            if smep || smap {
                smap_violation(frame, cr2, smep);
                return;
            }
        }
        // A copy under a spin lock: no page is brought in, the copy ends short.
        if !from_user && cr2 < USER_VA_LIMIT {
            if let Some(landing) = sched::uaccess::fixup_nofault(frame.rip as usize) {
                frame.rip = landing as u64;
                return;
            }
        }
        if (from_user || cr2 < USER_VA_LIMIT) && sched::handle_page_fault(cr2 as usize, is_write) {
            return; // fault handled — resume the interrupted instruction
        }
        if !from_user && cr2 < USER_VA_LIMIT {
            // A bad user pointer met inside the fault-tolerant copy: resume
            // at its landing pad, which returns the short count (EFAULT).
            if let Some(landing) = sched::uaccess::fixup(frame.rip as usize) {
                frame.rip = landing as u64;
                return;
            }
            // Any other kernel access to a bad user pointer is the task's
            // bad pointer, not a kernel bug: kill the task (SIGSEGV), as
            // aarch64 does, instead of halting this CPU. A halted CPU keeps
            // every lock the faulting code held, and the rest of the
            // machine spins on them (the laptop wgpu-session wedge: halted
            // in UnixRing::write with UNIX_CONNS held, QEMU at 300 %).
            serial_str(b"[EXC] kernel fault on user address CR2=0x"); serial_hex64(cr2);
            serial_str(b" RIP=0x"); serial_hex64(frame.rip);
            serial_str(b" err=0x"); serial_hex64(error_code);
            serial_str(b": killing PID=0x"); serial_hex64(sched::current_pid() as u64);
            serial_str(b" (unresolvable user-pointer fault in kernel)\r\n");
            // This context never unwinds: release the tracked locks it holds
            // so the exit path does not self-deadlock on them.
            let held = sched::lockwatch::force_release_held();
            if held != 0 {
                serial_str(b"[EXC] released locks held at the fault: mask=0x"); serial_hex64(held as u64);
                serial_str(b"\r\n");
            }
            sched::exit_group_signal_in_kernel(SIGSEGV);
        }
    }

    // #GP on a fault-tolerant rdmsr/wrmsr (cpufreq probing an MSR this CPU
    // or hypervisor does not implement): resume at its failure return.
    if vector == 13 && !from_user {
        if let Some(landing) = super::cpufreq::msr_fixup(frame.rip) {
            frame.rip = landing;
            return;
        }
        if fs_load_fixup(frame) { return; }
    }

    if !from_user {
        fatal(report_fault, &KernelFault { frame, vector, error_code, cr2, cr3 });
    }

    // The end of a debugger's single step.
    if vector == 1 && sched::ptrace::step_trap(frame as *mut _ as usize) { return; }

    // A user fault with a handler installed: queue SIGSEGV/SIGBUS/… with its
    // siginfo and let the stub deliver it. Silent on purpose — a program
    // that handles its own faults (GC barriers, stack probes, siglongjmp
    // recovery) must not spam the console on each one.
    // A file-mapping page past end of file is a bus error, not a bad
    // address (handle_page_fault recorded which it was).
    let (sig, si_code, si_addr) = if vector == 14 && sched::take_fault_sigbus() {
        (SIGBUS, sched::BUS_ADRERR, cr2 as usize)
    } else {
        fault_siginfo(vector, error_code, cr2, frame.rip)
    };
    if sched::fault_signal(sig, si_code, si_addr) {
        return;
    }

    if vector == 14 {
        serial_str(b"user page fault RIP=0x"); serial_hex64(frame.rip);
        serial_str(b" CR2=0x"); serial_hex64(cr2);
        serial_str(b" CR3=0x"); serial_hex64(cr3);
        serial_str(b" err=0x"); serial_hex64(error_code);
        serial_str(b": task killed\r\n");
        unsafe { super::paging::debug_walk_pte((cr3 & !0xFFF) as usize, cr2 as usize); }
        sched::log_user_fault_kill(cr2 as usize, frame.rip as usize);
    } else {
        serial_str(b"user fault vec="); serial_hex64(vector);
        serial_str(b" RIP=0x"); serial_hex64(frame.rip);
        serial_str(b" CS=0x"); serial_hex64(frame.cs);
        serial_str(b" RSP=0x"); serial_hex64(frame.rsp);
        serial_str(b" err=0x"); serial_hex64(error_code);
        serial_str(b": task killed\r\n");
    }
    sched::exit_group_signal(sig);
}

/// A fault in kernel mode that nothing handled, with the whole register file.
#[cfg(target_arch = "x86_64")]
struct KernelFault<'a> { frame: &'a sched::context::UserFrame, vector: u64, error_code: u64, cr2: u64, cr3: u64 }

#[cfg(target_arch = "x86_64")]
extern "C" fn report_fault(ctx: *const ()) {
    let &KernelFault { frame, vector, error_code, cr2, cr3 } = unsafe { &*(ctx as *const KernelFault) };
    FATAL.store(true, core::sync::atomic::Ordering::Relaxed);
    let isf = InterruptStackFrame {
        ip: frame.rip, cs: frame.cs, flags: frame.rflags, sp: frame.rsp, ss: frame.ss,
    };
    print_exception(&isf, vector, error_code);
    if vector == 14 { serial_str(b"CR2=0x"); serial_hex64(cr2); serial_str(b"\r\n"); }
    if vector == 14 && mm::tasktab::in_window(cr2 as usize) { serial_str(b"[KERN] tasktab idx beyond cap (slot index never published)\r\n"); }
    // The rest of the machine state a kernel-mode fault needs to be
    // diagnosed from one serial dump: which CPU and task, which page
    // table, the general registers (a corrupt pointer is usually still
    // sitting in one of them), and the page-table walk of the faulting
    // address so "not present" can be told apart from "wrong CR3".
    serial_str(b"CR3=0x");   serial_hex64(cr3);
    serial_str(b" CPU=0x");  serial_hex64(unsafe { sched::cpu_id() } as u64);
    serial_str(b" PID=0x");  serial_hex64(sched::current_pid() as u64);
    serial_str(b"\r\n");
    serial_str(b"RAX=0x"); serial_hex64(frame.rax); serial_str(b" RBX=0x"); serial_hex64(frame.rbx);
    serial_str(b" RCX=0x"); serial_hex64(frame.rcx); serial_str(b" RDX=0x"); serial_hex64(frame.rdx); serial_str(b"\r\n");
    serial_str(b"RSI=0x"); serial_hex64(frame.rsi); serial_str(b" RDI=0x"); serial_hex64(frame.rdi);
    serial_str(b" RBP=0x"); serial_hex64(frame.rbp); serial_str(b" R8 =0x"); serial_hex64(frame.r8);  serial_str(b"\r\n");
    serial_str(b"R9 =0x"); serial_hex64(frame.r9);  serial_str(b" R10=0x"); serial_hex64(frame.r10);
    serial_str(b" R11=0x"); serial_hex64(frame.r11); serial_str(b" R12=0x"); serial_hex64(frame.r12); serial_str(b"\r\n");
    serial_str(b"R13=0x"); serial_hex64(frame.r13); serial_str(b" R14=0x"); serial_hex64(frame.r14);
    serial_str(b" R15=0x"); serial_hex64(frame.r15); serial_str(b"\r\n");
    if vector == 14 {
        serial_str(b"page-table walk of CR2 in CR3:\r\n");
        unsafe { super::paging::debug_walk_pte((cr3 & !0xFFF) as usize, cr2 as usize); }
    }
    // A few words of the kernel stack: the return addresses in them are
    // the only backtrace a release kernel has.
    serial_str(b"stack:");
    for i in 0..24u64 {
        let p = (frame.rsp + i * 8) as *const u64;
        if !kernel_va_mapped(p as u64) { break; }
        if i % 4 == 0 { serial_str(b"\r\n  "); }
        serial_hex64(unsafe { p.read_volatile() }); serial_str(b" ");
    }
    serial_str(b"\r\n");
    print_backtrace_from(frame.rbp, frame.rsp);
}

// Non-x86 stubs (satisfy the compiler on other targets).
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn exc_misc(_frame: InterruptStackFrame) { loop {} }

// The timer IRQ (vector 32, APIC timer at 100 Hz) and the reschedule IPI
// (vector 0x40, sent by `sched::trigger_preempt`; the sender already set this
// CPU's `PREEMPT_NEEDED` slot) enter through `irq_stub_32`/`irq_stub_64` and
// are handled at the top of `fault_common`. An idle CPU parked in `sti; hlt`
// is woken by the interrupt itself and re-picks from the run queue when the
// handler returns.

/// The IPIs that never reschedule, from `irq_dyn_dispatch`: entry and return are those of a device vector.
///
/// 0xFD, TLB shootdown: flushes this CPU's TLB (CR3 reload) after bumping its flush generation, which is the initiator's
/// acknowledgement (see paging.rs). The initiator spins for the ack and the flush must complete on this CPU before any user
/// memory is touched again, so it comes before the EOI.
///
/// 0xFC, KVM vCPU kick: in a guest it only exists as the physical interrupt that forces the INTR exit (taken after STGI); the
/// handler counts, the run loop checks its own request flags.
///
/// 0xFB, cross-CPU MSR read (see `msr.rs`).
#[cfg(target_arch = "x86_64")]
fn ipi_dispatch(vector: u64) {
    sched::irqctx::irq_enter();
    match vector {
        0xFD => super::paging::tlb_shootdown_irq_body(),
        0xFC => super::kvm::svm::kick_note(unsafe { crate::smp::arch_cpu_id() }),
        _ => super::msr::call_irq_body(),
    }
    super::apic::eoi();
    sched::irqctx::irq_exit();
}

/// PS/2 keyboard, legacy IRQ1 (vector 33), through the dynamic dispatcher.
#[cfg(target_arch = "x86_64")]
extern "C" fn keyboard_handler(_ctx: usize) -> drivers::irq::IrqReturn {
    super::keyboard::on_irq();
    drivers::irq::IrqReturn::Handled
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn keyboard_handler(_ctx: usize) -> drivers::irq::IrqReturn { drivers::irq::IrqReturn::Handled }

// ── Dynamic device vectors ───────────────────────────────────────────────────
//
// `irq_dyn_stubs` is a table of 16-byte stubs, one per vector DYN_FIRST..=
// DYN_LAST: `push <vector>; jmp irq_dyn_common`. The common path saves the
// caller-saved registers (the kernel is soft-float: no vector state), does
// the GS swap when the interrupt came from ring 3 (exactly what the old
// `extern "x86-interrupt"` keyboard/virtio-gpu handlers did), calls
// `irq_dyn_dispatch(vector)` and returns with `iretq`. No reschedule and no
// signal delivery happen here, as before: a woken task runs at the next tick
// or on the idle CPU `kwake` kicked.
//
// Stack: the CPU aligns RSP to 16 and pushes 5 words; with the vector push
// and nine register pushes RSP is 8 mod 16, hence the `sub rsp, 8` around the
// call.

/// First and last vector served by the dynamic stubs.
pub const DYN_FIRST: usize = 0x21;
pub const DYN_LAST: usize = 0xEF;
const DYN_STUB_SIZE: usize = 16;

core::arch::global_asm!(r#"
.section .text, "ax", @progbits
.balign 16
.global irq_dyn_stubs
irq_dyn_stubs:
.set irq_dyn_vec, 0x21
.rept 0xEF - 0x21 + 1
    .balign 16
    push irq_dyn_vec
    jmp irq_dyn_common
    .set irq_dyn_vec, irq_dyn_vec + 1
.endr
.balign 16
.global ipi_stub_tlb
ipi_stub_tlb:
    push  0xFD
    jmp   irq_dyn_common
.balign 16
.global ipi_stub_kick
ipi_stub_kick:
    push  0xFC
    jmp   irq_dyn_common
.balign 16
.global ipi_stub_msr
ipi_stub_msr:
    push  0xFB
    jmp   irq_dyn_common
.macro POP_IRQ_REGS
    pop   r11
    pop   r10
    pop   r9
    pop   r8
    pop   rdi
    pop   rsi
    pop   rdx
    pop   rcx
    pop   rax
    add   rsp, 8                 // vector
.endm
.balign 16
.global irq_dyn_common
irq_dyn_common:
    cld
    push  rax
    push  rcx
    push  rdx
    push  rsi
    push  rdi
    push  r8
    push  r9
    push  r10
    push  r11
    mov   rdi, [rsp + 72]        // vector
    test  qword ptr [rsp + 88], 3 // CS of the interrupted context
    jz    1f
    swapgs
    sub   rsp, 8
    call  irq_dyn_dispatch
    call  restore_user_gs
    add   rsp, 8
    POP_IRQ_REGS
    jmp   iretq_to_user
1:
    sub   rsp, 8
    call  irq_dyn_dispatch
    add   rsp, 8
    POP_IRQ_REGS
    iretq
"#);

extern "C" {
    fn irq_dyn_stubs();
    fn ipi_stub_tlb();
    fn ipi_stub_kick();
    fn ipi_stub_msr();
}

/// Rust side of every dynamic vector (and of the three IPIs above them, `ipi_dispatch`): EOI first (as the old handlers did;
/// the vector is edge-triggered and IRQs stay masked until `iretq`), then
/// the registered handler in hard-IRQ context.
#[no_mangle]
extern "C" fn irq_dyn_dispatch(vector: u64) {
    #[cfg(target_arch = "x86_64")]
    if vector > DYN_LAST as u64 { return ipi_dispatch(vector); }
    super::apic::eoi();
    sched::irqctx::irq_enter();
    drivers::irq::dispatch_vector(vector as u8);
    sched::irqctx::irq_exit();
}
