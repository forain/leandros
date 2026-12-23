//! x86-64 SYSCALL/SYSRET entry point and MSR setup.
//!
//! On SYSCALL (hardware behaviour):
//!   CS  = STAR[47:32] = 0x08 (kernel code)
//!   SS  = STAR[47:32] + 8 = 0x10 (kernel data)
//!   RIP = LSTAR (→ syscall_entry)
//!   RFLAGS &= ~FMASK  (IF, DF, TF, NT, AC cleared; see init_msrs)
//!   RCX = user RIP  (restored by SYSRET)
//!   R11 = user RFLAGS (restored by SYSRET)
//!   RSP = unchanged (still user RSP — we switch it manually)
//!
//! Register convention from user space:
//!   RAX = syscall number
//!   RDI = a0, RSI = a1, RDX = a2, R10 = a3, R8 = a4, R9 = a5
//!   (R10 instead of RCX because SYSCALL clobbers RCX)
//!
//! `syscall_dispatch(number, a0, a1, a2)` uses System V C ABI:
//!   RDI = number (from RAX)
//!   RSI = a0     (from RDI)
//!   RDX = a1     (from RSI)
//!   RCX = a2     (from RDX)
//!
//! # Per-CPU stacks and SWAPGS
//!
//! The old implementation used a single global `_syscall_user_rsp` save-slot
//! and a single `_syscall_stack`, both SMP-unsafe.
//!
//! The new implementation uses per-CPU data accessed via the GS segment:
//!   - Each CPU has a `PerCpuSyscall` struct with a private kernel stack top
//!     and a user-RSP save slot.
//!   - `IA32_KERNEL_GS_BASE` MSR is set to point to that struct.
//!   - On SYSCALL entry `swapgs` activates kernel GS (→ per-CPU struct);
//!     on SYSRET `swapgs` restores user GS.
//!
//! `init()` calls `init_per_cpu(0)` for the BSP.
//! `init_ap()` is called by each AP in `smp::sched_ap_entry` after LAPIC init.

const MSR_EFER:         u32 = 0xC000_0080;
const MSR_STAR:         u32 = 0xC000_0081;
const MSR_LSTAR:        u32 = 0xC000_0082;
const MSR_FMASK:        u32 = 0xC000_0084;
const MSR_GSBASE:       u32 = 0xC000_0101;
const MSR_KERNEL_GSBASE: u32 = 0xC000_0102;

unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    core::arch::asm!(
        "rdmsr",
        in("ecx")  msr,
        out("eax") lo,
        out("edx") hi,
        options(nomem, nostack, preserves_flags)
    );
    (hi as u64) << 32 | lo as u64
}

unsafe fn wrmsr(msr: u32, val: u64) {
    core::arch::asm!(
        "wrmsr",
        in("ecx")  msr,
        in("eax")  val as u32,
        in("edx")  (val >> 32) as u32,
        options(nomem, nostack, preserves_flags)
    );
}

// ── Per-CPU SYSCALL data ──────────────────────────────────────────────────────

/// Number of CPUs supported (must match `sched::MAX_CPUS`).
const MAX_CPUS:   usize = sched::MAX_CPUS;

/// Per-CPU metadata accessed via GS during the SYSCALL path.
///
/// Field offsets are part of the assembly ABI:
///   offset 0  (`gs:0`)  — `kernel_stack_top`: kernel RSP to load on entry.
///   offset 8  (`gs:8`)  — `user_rsp_save`:    slot for the user RSP.
///   offset 16 (`gs:16`) — `cpu`:              this CPU's dense index (`arch_cpu_id`).
///   offset 24 (`gs:24`) — `user_gs`:          the user GS base the next exit installs, or `GS_LIVE`.
///
/// GS invariant: in ring 0 `GS_BASE` is always this CPU's block (set by
/// `set_cpu_gs` at bring-up, S3 resume restores it), so `arch_cpu_id` is one
/// `mov gs:[16]`. In ring 3 `GS_BASE` is the user's and `KERNEL_GS_BASE` is
/// this block; `swapgs` on entry puts it back and leaves the user's GS base in
/// `KERNEL_GS_BASE`, where it stays until the exit (see `restore_user_gs`). The only ring-0 windows with
/// user GS are `syscall_entry` before its `swapgs` and `restore_user_gs` ..
/// `iretq`; NMI/#MC/#DF can land there and use `arch_cpu_id_paranoid`.
#[repr(C, align(32))]
struct PerCpuSyscall {
    kernel_stack_top: u64,
    user_rsp_save:    u64,
    cpu:              u64,
    user_gs:          u64,
}

/// Per-CPU SYSCALL metadata (KERNEL_GS_BASE points here for each CPU).
#[export_name = "LEANDROS_PERCPU"]
static mut PER_CPU: [PerCpuSyscall; MAX_CPUS] =
    [const { PerCpuSyscall { kernel_stack_top: 0, user_rsp_save: 0, cpu: 0, user_gs: 0 } }; MAX_CPUS];

/// Update the kernel stack top for the current CPU.
/// Called by `arch_set_kernel_stack` during context switches.
pub fn set_syscall_stack(rsp: u64) {
    let cpu_id = unsafe { crate::smp::arch_cpu_id() };
    let idx = cpu_id.min(MAX_CPUS - 1);
    unsafe {
        PER_CPU[idx].kernel_stack_top = rsp;
    }
}

/// Initialise the per-CPU SYSCALL state for `cpu_id`.
///
/// Writes the address of `PER_CPU[cpu_id]` into the `IA32_KERNEL_GS_BASE`
/// MSR so that `swapgs` on SYSCALL entry makes GS point directly to the
/// per-CPU struct.
fn init_per_cpu(cpu_id: usize) {
    unsafe { set_cpu_gs(cpu_id); }
}

/// NMI-time GS fixup: `enter` points `GS_BASE` at this CPU's block (index from
/// `arch_cpu_id_paranoid`), dropping restores the interrupted value. KERNEL_GS_BASE
/// is left alone.
pub struct NmiGs(u64);
impl NmiGs {
    pub fn enter() -> NmiGs {
        unsafe {
            let saved = rdmsr(MSR_GSBASE);
            let idx = crate::smp::arch_cpu_id_paranoid().min(MAX_CPUS - 1);
            wrmsr(MSR_GSBASE, core::ptr::addr_of!(PER_CPU[idx]) as u64);
            NmiGs(saved)
        }
    }
}
impl Drop for NmiGs {
    fn drop(&mut self) { unsafe { wrmsr(MSR_GSBASE, self.0); } }
}

/// Make this CPU's `PER_CPU` block current: index at `gs:[16]`, `GS_BASE` (ring 0)
/// and `KERNEL_GS_BASE` (the next user entry's `swapgs`) both pointing at it.
/// Called at bring-up on every CPU (BSP asm entry, `seed_cpu_id_fastpath`).
/// Drops a user's base from `KERNEL_GS_BASE` but leaves `user_gs` alone: S3 resume
/// puts the saved `KERNEL_GS_BASE` back, everything else dispatches a task first.
pub unsafe fn set_cpu_gs(cpu_id: usize) {
    let idx = cpu_id.min(MAX_CPUS - 1);
    PER_CPU[idx].cpu = idx as u64;
    let per_cpu_ptr = core::ptr::addr_of!(PER_CPU[idx]) as u64;
    wrmsr(MSR_GSBASE, per_cpu_ptr);
    wrmsr(MSR_KERNEL_GSBASE, per_cpu_ptr);
}

/// Program the SYSCALL/SYSRET machine-state registers on the calling CPU.
///
/// EFER.SCE, STAR, LSTAR and FMASK are **per-CPU** MSRs: every CPU that will
/// execute user code must run this, not just the BSP.
unsafe fn init_msrs() {
    // Enable SCE (System Call Extensions) and NXE (No-Execute Enable) in EFER.
    // SCE is bit 0, NXE is bit 11.
    wrmsr(MSR_EFER, rdmsr(MSR_EFER) | 0x801);

    // STAR segments:
    //   bits[47:32] = 0x08  → SYSCALL CS = 0x08, SS = 0x10
    //   bits[63:48] = 0x13  → SYSRET64 CS = 0x13+16 = 0x23, SS = 0x13+8 = 0x1B.
    //   The RPL (3) is part of the STAR value as in Linux.  GDT: 0x18 user
    //   data (DPL 3), 0x20 user code64 (DPL 3), so base+8 = 0x1B and base+16
    //   = 0x23 (0x13 + 8 = 0x1B, + 16 = 0x23) land on exactly those two
    //   descriptors with RPL 3.  Intel SYSRET ORs 3 into both selectors (a
    //   no-op here); AMD (and KVM on it) loads the STAR-derived selector
    //   as is, so with base 0x10 SS would be 0x18 (RPL 0) and the next iretq
    //   to user mode would #GP(0x18).  The 32-bit SYSRET form (CS = base
    //   = 0x13) is never executed: there is no compat descriptor and
    //   user code always runs with CS=0x23 (REX.W SYSRET).  FS/GS bases
    //   (ARCH_SET_FS/GS, wrfsbase/wrgsbase, MSRs) are not selector-based and
    //   unaffected; the exit path never loads DS/ES/FS/GS selectors.
    wrmsr(MSR_STAR, (0x0008u64 << 32) | (0x0013u64 << 48));

    // LSTAR: entry point for 64-bit SYSCALL.
    wrmsr(MSR_LSTAR, syscall_entry as *const () as u64);

    // FMASK: the RFLAGS bits SYSCALL clears on entry (user RFLAGS is in r11).
    //   IF (9):  run with interrupts disabled.
    //   DF (10): the kernel is compiled for DF=0 — LLVM turns struct copies
    //            into `rep movsq`, which with DF=1 copies downwards, from
    //            below the source into below the destination. The SysV ABI
    //            only guarantees DF=0 at call boundaries, so a hand-rolled
    //            `std; syscall` would otherwise corrupt the kernel.
    //   TF (8):  a user single-step must not trap on the first kernel
    //            instruction (a ring-0 #DB halts the CPU).
    //   NT (14), AC (18): as Linux.
    wrmsr(MSR_FMASK, (1 << 8) | (1 << 9) | (1 << 10) | (1 << 14) | (1 << 18));
}

/// Configure SYSCALL/SYSRET MSRs and initialise per-CPU state for the BSP (CPU 0).
pub fn init() {
    unsafe { init_msrs(); }

    // BSP is CPU 0.
    init_per_cpu(0);
}

/// `PerCpuSyscall::user_gs`: `KERNEL_GS_BASE` holds the user's GS base as user mode left it. Not a
/// canonical address, so never a base to install.
const GS_LIVE: u64 = 1 << 63;

/// `x86.gslive=0` clears this: every return to user mode then installs the base the kernel knows,
/// and a `wrgsbase` of user code is lost at the next kernel exit (what was done before 2026-12-23).
static GS_KEEP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Keep the user's own `wrgsbase` (`x86.gslive` knob). Set once from the command line.
#[no_mangle]
pub extern "C" fn arch_set_gslive(on: bool) {
    GS_KEEP.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// Re-establish the user-mode GS invariant for the **current** CPU: `KERNEL_GS_BASE` =
/// `&PER_CPU[cpu]` (consumed by the next entry `swapgs`) and `GS_BASE` = the user's.
///
/// Every kernel→user transition runs this. While a task that came in from user mode stays on its
/// CPU, `KERNEL_GS_BASE` still holds its GS base (the entry `swapgs` put it there and nothing in
/// ring 0 writes it), so `swapgs` alone is right, and it keeps what the task loaded with `wrgsbase`
/// (CR4.FSGSBASE lets it, as on Linux). A dispatch, ARCH_SET_GS and execve leave the base to
/// install in `gs:[24]` instead: the task may have entered the kernel on another CPU, whose GS pair
/// a bare `swapgs` would mix up with this one's. `arch_user_gs` is the reading side.
///
/// Interrupts are disabled first so a preemption can't migrate this task
/// between reading the slot and the `iretq`/`sysret` that follows.
#[no_mangle]
pub unsafe extern "C" fn restore_user_gs() {
    let ug: u64;
    core::arch::asm!("cli", "mov {}, gs:[24]", out(reg) ug, options(nostack, readonly));
    if ug == GS_LIVE {
        core::arch::asm!("swapgs", options(nomem, nostack, preserves_flags));
        return;
    }
    if GS_KEEP.load(core::sync::atomic::Ordering::Relaxed) {
        core::arch::asm!("mov gs:[24], {}", in(reg) GS_LIVE, options(nostack, preserves_flags));
    }
    // `swapgs` leaves GS_BASE = the stale KERNEL_GS_BASE and puts this CPU's block into
    // KERNEL_GS_BASE; `wrgsbase` (CR4.FSGSBASE, lib.rs) then installs the user GS: no `wrmsr`
    // (serializing and slow) on any exit.
    core::arch::asm!(
        "swapgs",
        "wrgsbase {ug}",
        ug = in(reg) ug,
        options(nomem, nostack, preserves_flags)
    );
}

/// `x86.sysret=0` clears this: every syscall exit then takes the `iretq`
/// path. Read by `syscall_entry` (rip-relative), set once from the cmdline.
#[export_name = "LEANDROS_SYSRET_ON"]
static SYSRET_ON: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(1);

/// Enable/disable the `sysretq` syscall exit (`x86.sysret` knob).
#[no_mangle]
pub extern "C" fn arch_set_sysret(on: bool) {
    SYSRET_ON.store(on as u8, core::sync::atomic::Ordering::Relaxed);
}

/// Set the user GS base the next return to user mode on this CPU installs (ARCH_SET_GS, execve, and
/// the scheduler at every dispatch). wasm2c's "segue" sandboxes (Firefox's RLBox libraries on
/// x86-64) keep their linear-memory base in GS and abort when ARCH_SET_GS fails. One store through
/// GS: it cannot land in another CPU's block.
#[no_mangle]
pub unsafe extern "C" fn arch_set_user_gs(base: u64) {
    core::arch::asm!("mov gs:[24], {}", in(reg) base, options(nostack, preserves_flags));
}

/// The GS base of the task that runs, or ran last, on this CPU, with what it loaded itself
/// (`wrgsbase`). Called with interrupts masked: GS is the user's between the two `swapgs` (an NMI
/// there is fine, see `NmiGs`).
#[no_mangle]
pub unsafe extern "C" fn arch_user_gs() -> u64 {
    let mut ug: u64;
    core::arch::asm!("mov {}, gs:[24]", out(reg) ug, options(nostack, preserves_flags, readonly));
    if ug == GS_LIVE {
        core::arch::asm!("swapgs", "rdgsbase {}", "swapgs", out(reg) ug, options(nomem, nostack, preserves_flags));
    }
    ug
}

/// Initialise SYSCALL support on an Application Processor: the full MSR set
/// (all per-CPU) plus this CPU's KERNEL_GS_BASE.
///
/// Must be called after `apic::init()` (so `arch_cpu_id()` returns the
/// correct LAPIC-derived CPU index).  Called from `smp::sched_ap_entry`.
pub fn init_ap() {
    unsafe { init_msrs(); }
    let cpu_id = unsafe { crate::smp::arch_cpu_id() };
    init_per_cpu(cpu_id);
}

// ── SYSCALL entry trampoline ──────────────────────────────────────────────────
//
// Uses per-CPU stacks and save slots accessed through the GS segment.
// FMASK clears IF on SYSCALL so no maskable interrupt can fire between
// swapgs and the callq, preventing GS from being in an inconsistent state.
//
// Register convention on SYSCALL entry:
//   rax = syscall number
//   rdi = a0, rsi = a1, rdx = a2, r10 = a3, r8 = a4, r9 = a5
//   rcx = user RIP (written by SYSCALL; NOT a user arg)
//   r11 = user RFLAGS (written by SYSCALL)
//
// syscall_dispatch(number, a0, a1, a2, a3, a4, a5, frame_ptr) uses SysV ABI:
//   rdi=number, rsi=a0, rdx=a1, rcx=a2, r8=a3, r9=a4
//   [rsp+8]=a5, [rsp+16]=frame_ptr  (stack args)
//
// Linux x86-64 syscall ABI: the kernel must preserve all registers except
// rax (return value), rcx (user RIP, trashed by SYSCALL), and r11 (user
// RFLAGS, trashed by SYSCALL).  We save rdi/rsi/rdx/r8/r9/r10 because the
// register-rearrangement below clobbers them before syscall_dispatch, and
// syscall_dispatch may further trash caller-saved regs.
//
// Stack layout (RSP grows downward from kernel_stack_top = 16-byte aligned):
//   top -  8 : r11  (user RFLAGS, for SYSRET)
//   top - 16 : rcx  (user RIP,    for SYSRET)   ← 16-byte aligned
//   top - 24 : r10  (user r10 = a3, to restore)
//   top - 32 : r9   (user r9  = a5, to restore) ← 16-byte aligned
//   top - 40 : r8   (user r8  = a4, to restore)
//   top - 48 : rdx  (user rdx = a2, to restore) ← 16-byte aligned
//   top - 56 : rsi  (user rsi = a1, to restore)
//   top - 64 : rdi  (user rdi = a0, to restore) ← 16-byte aligned
//   top - 72 : 0    (arg8 = frame_ptr)
//   top - 80 : r9   (arg7 = a5, original value)  RSP%16==0 before call ✓

core::arch::global_asm!(r#"
.section .text, "ax", @progbits
.global syscall_entry
.type   syscall_entry, @function
syscall_entry:
    // 1. Activate kernel GS (IA32_KERNEL_GS_BASE → GS; user GS stashed).
    swapgs

    // 2. Save user RSP in scratch slot, then switch to kernel stack.
    mov   gs:[8], rsp     // user RSP → scratch
    mov   rsp, gs:[0]     // RSP = kernel stack top (16-byte aligned)

    // 3. Build an IRETQ frame on the kernel stack.
    //    Layout: SS, RSP, RFLAGS, CS, RIP
    push  0x1B            // user data selector (DPL 3)
    push  gs:[8]          // user RSP
    push  r11             // user RFLAGS (from SYSCALL instruction)
    push  0x23            // user code selector (DPL 3)
    push  rcx             // user RIP (from SYSCALL instruction)

    // 4. Save user registers to complete the UserFrame.
    push  r11             // r11 (user RFLAGS)
    push  rcx             // rcx (user RIP)
    push  rax             // rax
    push  rdi             // rdi
    push  rsi             // rsi
    push  rdx             // rdx
    push  r8              // r8
    push  r9              // r9
    push  r10             // r10
    push  rbx             // rbx
    push  rbp             // rbp
    push  r12             // r12
    push  r13             // r13
    push  r14             // r14
    push  r15             // r15

    // 5. Prepare arguments for syscall_dispatch.
    // Our dispatch: number, a0, a1, a2, a3, a4, a5, frame_ptr

    mov   r11, rsp        // frame_ptr = current RSP (pointing to r15)

    // Stack args: [rsp+8]=a5, [rsp+16]=frame_ptr
    // Initial RSP was 16-byte aligned.
    // We pushed 21 words (gs[0] + 5-word iret + 15-regs) = 168 bytes.
    // 168 is not 16-aligned. We need one padding word to make it 176,
    // then the call will push 8 bytes to make it 184 (not aligned) or...
    // Actually, System V says RSP+8 must be 16-aligned on entry.
    // So RSP must be 16-aligned BEFORE the call.
    // 168 + 24 (3 pushes) = 192 (16-aligned).
    push  0               // padding (ensure 16-byte alignment for call)
    push  r11             // arg8 = frame_ptr
    push  r9              // arg7 = a5 (original value)

    // 6. Rearrange regs for System V 6-register calling convention.
    // number(rax), a0(rdi), a1(rsi), a2(rdx), a3(r10), a4(r8)
    mov   r9,  r8         // a4 (r8)  → r9  (arg6)
    mov   r8,  r10        // a3 (r10) → r8  (arg5)
    mov   rcx, rdx        // a2 (rdx) → rcx (arg4)
    mov   rdx, rsi        // a1 (rsi) → rdx (arg3)
    mov   rsi, rdi        // a0 (rdi) → rsi (arg2)
    mov   rdi, rax        // number (rax) → rdi (arg1)

    call  syscall_dispatch
    // rax = return value

    // 7. Clean up stack args.
    add   rsp, 24

    // 7b. Publish syscall_dispatch's return value into the UserFrame's rax
    // slot ([rsp+96]; see the push order in step 4) BEFORE anything else can
    // look at the frame.
    //
    // This ordering is load-bearing, not tidiness. check_and_deliver_signals
    // may build a signal frame, and that frame snapshots user_frame.rax as
    // the value to restore on rt_sigreturn. The return value used to live
    // only in a live register (stashed in rbx across the call, with step 8
    // deliberately skipping the rax slot), so the frame still held the value
    // saved on entry — the *syscall number*. Any syscall interrupted by a
    // handled signal therefore returned its own number to userspace once the
    // handler returned. musl's clock_nanosleep negates the raw result, so
    // std::thread::sleep saw -230 (SYS_clock_nanosleep = 230) where it
    // asserts EINTR; a blocked poll/read/wait4 came back as a bogus count or
    // pid, which is how a shell reaping a pipeline ended up dereferencing
    // garbage. AArch64 never had this: its trap stub does the equivalent
    // `str x0, [sp, #0]` before calling check_and_deliver_signals, which is
    // also exactly what sys_rt_sigreturn's "the asm stores this function's
    // return value into the frame's x0/rax slot" comment already assumed.
    mov   [rsp + 96], rax
    mov   rdi, rsp
    call  check_and_deliver_signals
    // Re-establish this CPU's user-mode GS invariant (migration-proof
    // form of an exit swapgs — see restore_user_gs). Free to
    // clobber caller-saved registers now: the return value lives in the
    // frame and step 8 pops it back.
    call  restore_user_gs

    // 8. Restore user registers.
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
    pop   rax             // return value, published to the frame in step 7b
                          // (was: "add rsp, 8 // skip rax" — see step 7b)
    pop   rcx             // restore user RIP
    pop   r11             // restore user RFLAGS

    // 9. Return to user space.  GS was already restored by restore_user_gs
    // above.  The remaining frame is rip, cs, rflags, rsp, ss.  Take SYSRETQ
    // only when the frame is exactly what SYSCALL built (no signal frame,
    // ptrace/execve/sigreturn rewrite): rcx == rip, r11 == rflags, standard
    // user CS/SS, no TF/RF/NT/IOPL/VM, and a canonical lower-half RIP.  A
    // non-canonical RIP at SYSRET raises #GP in ring 0 on the user stack
    // (CVE-2012-0217), hence the rotate check; anything else uses IRETQ.
    // (AMD: SYSRET sets the SS selector but not the cached attributes, and SS is
    // NULL here when this CPU last entered ring 0 by an interrupt from user mode
    // and then switched to this task. 64-bit user code never uses the
    // attributes and there is no compat mode, so nothing sees it; a compat
    // descriptor would need Linux's reload of SS at the context switch.)
    cmp   byte ptr [rip + LEANDROS_SYSRET_ON], 0
    je    9f
    cmp   rcx, [rsp]              // rcx == frame rip
    jne   9f
    cmp   r11, [rsp + 16]         // r11 == frame rflags
    jne   9f
    cmp   qword ptr [rsp + 8], 0x23
    jne   9f
    cmp   qword ptr [rsp + 32], 0x1B
    jne   9f
    test  r11, 0x37100            // TF | IOPL | NT | RF | VM
    jnz   9f
    ror   rcx, 47                 // bits 63:47 -> 16:0
    test  rcx, 0x1ffff            // must all be clear: canonical user half
    rol   rcx, 47                 // restore rip (rotates leave ZF alone)
    jnz   9f
    mov   rsp, [rsp + 24]         // user RSP
    sysretq
9:
    iretq

// ── fork_ret_to_user — first entry into a child process after fork ───────
//
// Called from cpu_switch_to when a newly-forked task is first scheduled.
// RSP points to the GP register part of a UserFrame.
.global fork_ret_to_user
.type   fork_ret_to_user, @function
fork_ret_to_user:
    // A child copies its parent's frame: reject a non-canonical RIP (SIGSEGV)
    // before the iretq below can #GP in ring 0.  rsp = frame base; keep the
    // call 16-byte aligned and the frame intact.
    mov   rdi, rsp
    mov   rbx, rsp
    and   rsp, -16
    call  user_rip_fixup
    mov   rsp, rbx
    // Establish this CPU's user-mode GS invariant before touching the frame
    // (restore_user_gs clobbers caller-saved registers, so it must run
    // before the register pops below).
    call  restore_user_gs

    // UserFrame layout: r15, r14, r13, r12, rbp, rbx, r10, r9, r8, rdx, rsi, rdi, rax, rcx, r11,
    // followed by [rip, cs, rflags, rsp, ss].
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
    pop   rax             // Restore rax (contains 0 in child)
    pop   rcx             // restore user RIP
    pop   r11             // restore user RFLAGS
    // GS already restored by restore_user_gs at function entry.
    iretq

// ── arch_execve_return — drop into user space at a new entry / stack ──────
//
// Called from sched::replace_address_space after the new address space is
// installed.  Constructs an IRETQ frame on the kernel stack and iretq's.
// Never returns.
//
// System V AMD64 calling convention: rdi = entry, rsi = user_sp.
//
// GDT layout (from arch/x86_64/src/gdt.rs):
//   0x18 = user data  (DPL 3)  → SS  = 0x18|3 = 0x1B
//   0x20 = user code  (DPL 3)  → CS  = 0x20|3 = 0x23
//   RFLAGS = 0x202 (IF=1, reserved bit 1 set)
.global arch_execve_return
.type   arch_execve_return, @function
arch_execve_return:
    // Establish this CPU's user-mode GS invariant.  rdi/rsi carry the
    // entry/user_sp arguments and restore_user_gs clobbers caller-saved
    // registers, so preserve them across the call.
    push  rdi
    push  rsi
    call  restore_user_gs
    pop   rsi
    pop   rdi

    // Build 5-word IRET frame: [RIP, CS, RFLAGS, RSP, SS]
    // Pushed in reverse order (stack grows down).
    push  0x1B            // SS  = user data selector
    push  rsi             // RSP = user stack pointer
    push  0x202           // RFLAGS = IF=1
    push  0x23            // CS  = user code selector
    push  rdi             // RIP = entry point
    // Zero all general-purpose registers so the new process starts clean.
    xor   rax, rax
    xor   rbx, rbx
    xor   rcx, rcx
    xor   rdx, rdx
    xor   rsi, rsi
    xor   rdi, rdi
    xor   rbp, rbp
    xor   r8,  r8
    xor   r9,  r9
    xor   r10, r10
    xor   r11, r11
    xor   r12, r12
    xor   r13, r13
    xor   r14, r14
    xor   r15, r15
    // GS already restored by restore_user_gs at function entry.
    iretq
"#);

extern "C" {
    fn syscall_entry();
}
