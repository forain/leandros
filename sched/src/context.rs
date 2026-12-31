//! CPU context save/restore — the foundation of context switching.
//!
//! `cpu_switch_to(old, new)` saves callee-saved registers into `*old` and
//! restores them from `*new`, transferring execution to the new task.

#[cfg(target_arch = "x86_64")]
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy)]
pub struct CpuContext {
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rsp: u64,
    pub fs_base: u64,
    /// FXSAVE64 area (x87 + XMM0-15 + MXCSR), 16-byte aligned at offset 64.
    ///
    /// Preemptive switches (timer tick / resched IPI) interrupt a thread at
    /// an arbitrary instruction where *every* XMM register may be live —
    /// the SysV "caller-saved" convention only protects them across calls
    /// the compiler can see. Without saving this state here, two SSE-using
    /// threads scheduled on the same CPU silently corrupt each other's
    /// vector registers (first seen as garbage pointers in MAME, whose
    /// main + sound threads both run SSE memcpy concurrently).
    pub fpu: [u8; 512],
    /// RFLAGS at the switch, of which only AC (bit 18, the SMAP user-access
    /// window) is restored, at offset 576: a task preempted or blocked inside
    /// a `uaccess::UserAccess` window gets it back open, and no other task
    /// inherits it. Zero (window closed) for a fresh context.
    pub rflags: u64,
    /// Upper 128 bits of YMM0-15 (AVX state the FXSAVE area lacks), at offset
    /// 584. Saved/restored with vextractf128/vinsertf128 only while `AVX_ON`
    /// (CR4.OSXSAVE + XCR0 enabled by `arch::enable_sse`); zero otherwise.
    pub ymmh: [u8; 256],
    /// The user GS base, at offset 840. While the kernel runs it is in `KERNEL_GS_BASE` (every entry from ring 3 does
    /// `swapgs`, every exit does it again), so it is saved and loaded there.
    pub gs_base: u64,
}

#[cfg(target_arch = "aarch64")]
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy)]
pub struct CpuContext {
    pub gregs: [u64; 12],
    pub sp:    u64,
    pub tpidr_el0: u64,
    /// Full FP/SIMD state (q0-q31), 16-byte aligned at offset 112 — same
    /// preemption rationale as the x86_64 `fpu` field above.
    pub vregs: [u8; 512],
    pub fpsr:  u64,
    pub fpcr:  u64,
    /// PSTATE.PAN XOR (1 << 22), at offset 640: 0 means PAN set, so a
    /// zeroed context starts with user access closed. Only saved and
    /// restored while `uaccess::PAN_MODE` is non-zero (FEAT_PAN in use).
    pub pan_clear: u64,
}

/// Saved CPU state on exception entry.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UserFrame {
    #[cfg(target_arch = "x86_64")]
    pub r15: u64,
    #[cfg(target_arch = "x86_64")]
    pub r14: u64,
    #[cfg(target_arch = "x86_64")]
    pub r13: u64,
    #[cfg(target_arch = "x86_64")]
    pub r12: u64,
    #[cfg(target_arch = "x86_64")]
    pub rbp: u64,
    #[cfg(target_arch = "x86_64")]
    pub rbx: u64,
    #[cfg(target_arch = "x86_64")]
    pub r10: u64,
    #[cfg(target_arch = "x86_64")]
    pub r9:  u64,
    #[cfg(target_arch = "x86_64")]
    pub r8:  u64,
    #[cfg(target_arch = "x86_64")]
    pub rdx: u64,
    #[cfg(target_arch = "x86_64")]
    pub rsi: u64,
    #[cfg(target_arch = "x86_64")]
    pub rdi: u64,
    #[cfg(target_arch = "x86_64")]
    pub rax: u64,
    #[cfg(target_arch = "x86_64")]
    pub rcx: u64,
    #[cfg(target_arch = "x86_64")]
    pub r11: u64,
    #[cfg(target_arch = "x86_64")]
    pub rip: u64,
    #[cfg(target_arch = "x86_64")]
    pub cs:  u64,
    #[cfg(target_arch = "x86_64")]
    pub rflags: u64,
    #[cfg(target_arch = "x86_64")]
    pub rsp: u64,
    #[cfg(target_arch = "x86_64")]
    pub ss:  u64,

    #[cfg(target_arch = "aarch64")]
    pub x:        [u64; 31],
    #[cfg(target_arch = "aarch64")]
    pub sp_el0:   u64,
    #[cfg(target_arch = "aarch64")]
    pub elr_el1:  u64,
    #[cfg(target_arch = "aarch64")]
    pub spsr_el1: u64,
    #[cfg(target_arch = "aarch64")]
    pub pt:       u64,
}

impl UserFrame {
    pub const SIZE: usize = core::mem::size_of::<Self>();
    /// What the entry stubs take for it from the top of the kernel stack: the stack pointer stays a multiple of 16, so on
    /// aarch64 the frame begins 8 bytes below `top - SIZE`.
    pub const ON_STACK: usize = (Self::SIZE + 15) & !15;
}

#[cfg(target_arch = "x86_64")]
const _: () = assert!(core::mem::offset_of!(CpuContext, rflags) == 576);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(core::mem::offset_of!(CpuContext, ymmh) == 584 && core::mem::offset_of!(CpuContext, gs_base) == 840);

/// Non-zero once AVX state is enabled on this machine (set by the BSP in
/// `arch::enable_sse` before any task switch that matters). Read by the
/// context-switch assembly.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub static AVX_ON: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

impl CpuContext {
    pub const fn zeroed() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            // FXRSTOR64 validates the area, so a fresh task needs sane
            // defaults: x87 FCW = 0x037F (all exceptions masked, 64-bit
            // precision), MXCSR = 0x1F80 (all SSE exceptions masked).
            // An all-zero MXCSR would UNMASK every SSE exception and the
            // first float op after the first switch would raise #XM.
            let mut fpu = [0u8; 512];
            fpu[0] = 0x7F; fpu[1] = 0x03;   // FCW
            fpu[24] = 0x80; fpu[25] = 0x1F; // MXCSR
            Self { rbx: 0, rbp: 0, r12: 0, r13: 0, r14: 0, r15: 0, rsp: 0, fs_base: 0, fpu, rflags: 0, ymmh: [0; 256], gs_base: 0 }
        }
        #[cfg(target_arch = "aarch64")]
        {
            Self { gregs: [0; 12], sp: 0, tpidr_el0: 0, vregs: [0; 512], fpsr: 0, fpcr: 0, pan_clear: 0 }
        }
    }

    pub fn new_task(entry: usize, stack_top: usize) -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            let mut c = Self::zeroed();
            c.rsp = (stack_top - 8) as u64;
            unsafe { (c.rsp as *mut u64).write(entry as u64); }
            c
        }
        #[cfg(target_arch = "aarch64")]
        {
            let mut c = Self::zeroed();
            c.gregs[11] = entry as u64;
            c.sp = stack_top as u64;
            c
        }
    }

    /// A kernel task that starts in `kthread_trampoline`, which calls
    /// `func(arg)` (SysV/AAPCS first argument) and never returns from it.
    /// `func` and `arg` ride in callee-saved registers the first
    /// `cpu_switch_to` restores (x86_64: rbx/r12; aarch64: x19/x20).
    pub fn new_task_with_arg(func: usize, arg: usize, stack_top: usize) -> Self {
        extern "C" { fn kthread_trampoline(); }
        #[cfg(target_arch = "x86_64")]
        {
            let mut c = Self::new_task(kthread_trampoline as *const () as usize, stack_top);
            c.rbx = func as u64;
            c.r12 = arg as u64;
            c
        }
        #[cfg(target_arch = "aarch64")]
        {
            let mut c = Self::new_task(kthread_trampoline as *const () as usize, stack_top);
            c.gregs[0] = func as u64; // x19
            c.gregs[1] = arg as u64;  // x20
            c
        }
    }

    pub fn new_user_task(user_entry: usize, user_sp: usize, kernel_stack_top: usize) -> Self {
        Self::new_user_task_with_pt(user_entry, user_sp, kernel_stack_top, 0)
    }

    pub fn new_user_task_with_pt(user_entry: usize, user_sp: usize, kernel_stack_top: usize, page_table: usize) -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            let _ = page_table;
            extern "C" { fn iret_to_user(); }
            // iretq frame: RIP, CS, RFLAGS, RSP, SS (5 * 8 bytes)
            // Plus return address for cpu_switch_to (8 bytes)
            let frame = kernel_stack_top.wrapping_sub(6 * 8);
            unsafe {
                let p = frame as *mut u64;
                p.add(0).write(iret_to_user as *const () as u64);
                p.add(1).write(user_entry as u64);
                p.add(2).write(0x23);
                p.add(3).write(0x202);
                p.add(4).write(user_sp as u64);
                p.add(5).write(0x1B);
            }
            let mut c = Self::zeroed();
            c.rsp = frame as u64;
            c
        }

        #[cfg(target_arch = "aarch64")]
        {
            extern "C" { fn ret_to_user(); }
            // Correct for 288-byte alignment in exception_asm.s
            let frame_aligned_size = 288usize;
            let frame = kernel_stack_top.wrapping_sub(frame_aligned_size);
            unsafe {
                let p = frame as *mut UserFrame;
                (*p).x = [0u64; 31];
                (*p).sp_el0 = user_sp as u64;
                (*p).elr_el1 = user_entry as u64;
                (*p).spsr_el1 = 0x0u64;
                (*p).pt = page_table as u64;
            }
            let mut c = Self::zeroed();
            c.gregs[11] = ret_to_user as *const () as u64;
            c.sp = frame as u64;
            c
        }
    }
}

extern "C" {
    pub fn cpu_switch_to(old: *mut CpuContext, new: *const CpuContext);
}

// Task -> scheduler and scheduler -> task switches (see the CPU_SWITCH macros
// below): the first only saves the user state (FP/SIMD, TLS base), the second
// only loads it.
extern "C" {
    pub fn cpu_switch_to_sched(old: *mut CpuContext, new: *const CpuContext);
    pub fn cpu_switch_from_sched(old: *mut CpuContext, new: *const CpuContext);
}

/// The TLS base of the running task, from the register. There is no copy to trust: user mode changes it without a system
/// call, with `msr tpidr_el0` on AArch64 and with `wrfsbase` on x86-64 (`CR4.FSGSBASE` is on). `cpu_switch_to` saves and
/// loads the register with the task. Everything that needs the value (fork, clone without CLONE_SETTLS, ARCH_GET_FS) asks here.
#[cfg(target_arch = "x86_64")]
pub fn current_tls_base() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("rdfsbase {}", out(reg) v, options(nomem, nostack, preserves_flags)); }
    v
}

/// The user GS base of the running task: user mode sets it without a system call too, with `wrgsbase`. See
/// `CpuContext::gs_base` for where it is. Interrupts are off for the moment in which `gs:` is not this CPU's block.
#[cfg(target_arch = "x86_64")]
pub fn current_gs_base() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("pushfq", "cli", "swapgs", "rdgsbase {}", "swapgs", "popfq", out(reg) v); }
    v
}

/// Set it. `base` is a user address: the instruction refuses a non-canonical one with #GP.
#[cfg(target_arch = "x86_64")]
pub fn set_current_gs_base(base: u64) {
    debug_assert!(base < 1 << 47);
    unsafe { core::arch::asm!("pushfq", "cli", "swapgs", "wrgsbase {}", "swapgs", "popfq", in(reg) base); }
}

#[cfg(target_arch = "aarch64")]
pub fn current_tls_base() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!("mrs {}, tpidr_el0", out(reg) v, options(nomem, nostack, preserves_flags));
    }
    v
}

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(r#"
// The kernel itself is built with -neon,-fp-armv8 (targets/
// aarch64-unknown-kernel.json) so that no kernel code can ever lower through a
// q register and land on the interrupted thread's vector state. This routine is
// the one deliberate exception: it *saves and restores* userspace FP/SIMD, so it
// needs those instructions. Enable the extension for this block only and drop
// back to the plain baseline at the end, so the relaxation cannot leak into any
// assembly emitted after it.
.arch armv8-a+fp+simd
.global kthread_trampoline
.type   kthread_trampoline, @function
kthread_trampoline:
    mov  x0, x20
    blr  x19
    brk  #0x1
.size kthread_trampoline, .-kthread_trampoline

// One body, three entry points, as on x86_64. The scheduler context uses neither
// FP/SIMD (the kernel is soft-float) nor tpidr_el0, so the switch into it saves
// the task's and loads nothing, and the switch out of it loads the task's and
// saves nothing: one save and one load per task switch instead of two of each.
.macro CPU_SWITCH name, saveuser, restuser
.global \name
.type   \name, @function
\name:
    stp  x19, x20, [x0, #0]
    stp  x21, x22, [x0, #16]
    stp  x23, x24, [x0, #32]
    stp  x25, x26, [x0, #48]
    stp  x27, x28, [x0, #64]
    stp  x29, x30, [x0, #80]
    mov  x9, sp
    str  x9, [x0, #96]
.if \saveuser
    // User code may clean and invalidate caches itself (dc cvau, ic ivau). Only a
    // DSB on the CPU that issued them waits for their end, and the task can go on
    // on another CPU before it reaches its own: wait here, before on_cpu is
    // released. Ahead of the stores below, so that they need no waiting for.
    dsb  ish
    mrs  x9, tpidr_el0
    str  x9, [x0, #104]

    // Full FP/SIMD state: a preempted thread can have any of q0-q31 live
    // (AAPCS only makes v8-v15 callee-saved across visible calls). vregs
    // starts at offset 112, fpsr/fpcr at 624/632 (see CpuContext).
    stp  q0,  q1,  [x0, #112]
    stp  q2,  q3,  [x0, #144]
    stp  q4,  q5,  [x0, #176]
    stp  q6,  q7,  [x0, #208]
    stp  q8,  q9,  [x0, #240]
    stp  q10, q11, [x0, #272]
    stp  q12, q13, [x0, #304]
    stp  q14, q15, [x0, #336]
    stp  q16, q17, [x0, #368]
    stp  q18, q19, [x0, #400]
    stp  q20, q21, [x0, #432]
    stp  q22, q23, [x0, #464]
    stp  q24, q25, [x0, #496]
    stp  q26, q27, [x0, #528]
    stp  q28, q29, [x0, #560]
    stp  q30, q31, [x0, #592]
    mrs  x9, fpsr
    str  x9, [x0, #624]
    mrs  x9, fpcr
    str  x9, [x0, #632]
.endif

    // PSTATE.PAN is per task: a task can block inside a user-access window
    // (uaccess::UserAccess) and must get its window back, and the next task
    // must not inherit it. Skipped without FEAT_PAN (the register would be
    // UNDEFINED).
    adrp x10, PAN_MODE
    ldrb w10, [x10, :lo12:PAN_MODE]
    cbz  w10, 1f
    mrs  x9, S3_0_C4_C2_3
    eor  x9, x9, #(1 << 22)
    str  x9, [x0, #640]
    ldr  x9, [x1, #640]
    eor  x9, x9, #(1 << 22)
    msr  S3_0_C4_C2_3, x9
1:

    ldp  x19, x20, [x1, #0]
    ldp  x21, x22, [x1, #16]
    ldp  x23, x24, [x1, #32]
    ldp  x25, x26, [x1, #48]
    ldp  x27, x28, [x1, #64]
    ldp  x29, x30, [x1, #80]
    ldr  x9, [x1, #96]
    mov  sp, x9
.if \restuser
    ldr  x9, [x1, #104]
    msr  tpidr_el0, x9

    ldp  q0,  q1,  [x1, #112]
    ldp  q2,  q3,  [x1, #144]
    ldp  q4,  q5,  [x1, #176]
    ldp  q6,  q7,  [x1, #208]
    ldp  q8,  q9,  [x1, #240]
    ldp  q10, q11, [x1, #272]
    ldp  q12, q13, [x1, #304]
    ldp  q14, q15, [x1, #336]
    ldp  q16, q17, [x1, #368]
    ldp  q18, q19, [x1, #400]
    ldp  q20, q21, [x1, #432]
    ldp  q22, q23, [x1, #464]
    ldp  q24, q25, [x1, #496]
    ldp  q26, q27, [x1, #528]
    ldp  q28, q29, [x1, #560]
    ldp  q30, q31, [x1, #592]
    ldr  x9, [x1, #624]
    msr  fpsr, x9
    ldr  x9, [x1, #632]
    msr  fpcr, x9
.endif

    ret
.size \name, .-\name
.endm
CPU_SWITCH cpu_switch_to, 1, 1
CPU_SWITCH cpu_switch_to_sched, 1, 0
CPU_SWITCH cpu_switch_from_sched, 0, 1

// Signal-frame FP/SIMD save/restore (see sched/src/signal.rs, mod aarch64).
// x0 = 16-byte-aligned buffer: q0-q31 at +0..+512, fpsr (u32) at +512,
// fpcr (u32) at +516. The kernel is a softfloat build and never touches the
// vector registers, so at signal delivery / rt_sigreturn the live registers
// ARE the interrupted user thread's.
.global fpsimd_save_live
.type   fpsimd_save_live, @function
fpsimd_save_live:
    stp  q0,  q1,  [x0, #0]
    stp  q2,  q3,  [x0, #32]
    stp  q4,  q5,  [x0, #64]
    stp  q6,  q7,  [x0, #96]
    stp  q8,  q9,  [x0, #128]
    stp  q10, q11, [x0, #160]
    stp  q12, q13, [x0, #192]
    stp  q14, q15, [x0, #224]
    stp  q16, q17, [x0, #256]
    stp  q18, q19, [x0, #288]
    stp  q20, q21, [x0, #320]
    stp  q22, q23, [x0, #352]
    stp  q24, q25, [x0, #384]
    stp  q26, q27, [x0, #416]
    stp  q28, q29, [x0, #448]
    stp  q30, q31, [x0, #480]
    mrs  x9, fpsr
    str  w9, [x0, #512]
    mrs  x9, fpcr
    str  w9, [x0, #516]
    ret
.size fpsimd_save_live, .-fpsimd_save_live

.global fpsimd_load_live
.type   fpsimd_load_live, @function
fpsimd_load_live:
    ldp  q0,  q1,  [x0, #0]
    ldp  q2,  q3,  [x0, #32]
    ldp  q4,  q5,  [x0, #64]
    ldp  q6,  q7,  [x0, #96]
    ldp  q8,  q9,  [x0, #128]
    ldp  q10, q11, [x0, #160]
    ldp  q12, q13, [x0, #192]
    ldp  q14, q15, [x0, #224]
    ldp  q16, q17, [x0, #256]
    ldp  q18, q19, [x0, #288]
    ldp  q20, q21, [x0, #320]
    ldp  q22, q23, [x0, #352]
    ldp  q24, q25, [x0, #384]
    ldp  q26, q27, [x0, #416]
    ldp  q28, q29, [x0, #448]
    ldp  q30, q31, [x0, #480]
    ldr  w9, [x0, #512]
    msr  fpsr, x9
    ldr  w9, [x0, #516]
    msr  fpcr, x9
    ret
.size fpsimd_load_live, .-fpsimd_load_live
.arch armv8-a
"#);

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(r#"
.section .text
.global kthread_trampoline
.type   kthread_trampoline, @function
kthread_trampoline:
    mov   rdi, r12
    call  rbx
    ud2
.size kthread_trampoline, .-kthread_trampoline

// One body, three entry points (lane ctxsw). The scheduler context never
// uses FPU state (the kernel is soft-float) nor a user FS or GS base, so the switch
// into it saves the task's and restores nothing, and the switch out of it
// restores the task's and saves nothing: one FXSAVE and one FXRSTOR per task
// switch instead of two of each. The FS base goes by RDFSBASE/WRFSBASE
// (`enable_sse` sets CR4.FSGSBASE on every CPU): WRMSR would serialize.
// Interrupts are off from the first CLI to the POPFQ: between the two SWAPGS
// `gs:` is not this CPU's block. (An NMI, #MC or #DF does not rely on it.)
.macro CPU_SWITCH name, savefs, savefpu, restfpu, restfs
.global \name
.type   \name, @function
\name:
.if \savefs
    rdfsbase rax
    mov   [rdi + 56], rax
.endif

    mov   [rdi + 0],  rbx
    mov   [rdi + 8],  rbp
    mov   [rdi + 16], r12
    mov   [rdi + 24], r13
    mov   [rdi + 32], r14
    mov   [rdi + 40], r15
    mov   [rdi + 48], rsp

    // Full x87/SSE state: live XMM registers of a preempted thread must
    // survive the switch (see CpuContext::fpu). Area is 16-byte aligned.
    pushfq
    pop   r8
    mov   [rdi + 576], r8
    cli

.if \savefs
    swapgs
    rdgsbase rax
    swapgs
    mov   [rdi + 840], rax
.endif
.if \savefpu
    fxsave64  [rdi + 64]
    cmp   byte ptr [rip + AVX_ON], 0
    je    2f
    vextractf128 xmmword ptr [rdi + 584], ymm0, 1
    vextractf128 xmmword ptr [rdi + 600], ymm1, 1
    vextractf128 xmmword ptr [rdi + 616], ymm2, 1
    vextractf128 xmmword ptr [rdi + 632], ymm3, 1
    vextractf128 xmmword ptr [rdi + 648], ymm4, 1
    vextractf128 xmmword ptr [rdi + 664], ymm5, 1
    vextractf128 xmmword ptr [rdi + 680], ymm6, 1
    vextractf128 xmmword ptr [rdi + 696], ymm7, 1
    vextractf128 xmmword ptr [rdi + 712], ymm8, 1
    vextractf128 xmmword ptr [rdi + 728], ymm9, 1
    vextractf128 xmmword ptr [rdi + 744], ymm10, 1
    vextractf128 xmmword ptr [rdi + 760], ymm11, 1
    vextractf128 xmmword ptr [rdi + 776], ymm12, 1
    vextractf128 xmmword ptr [rdi + 792], ymm13, 1
    vextractf128 xmmword ptr [rdi + 808], ymm14, 1
    vextractf128 xmmword ptr [rdi + 824], ymm15, 1
2:
.endif
.if \restfpu
    fxrstor64 [rsi + 64]
    cmp   byte ptr [rip + AVX_ON], 0
    je    3f
    vinsertf128 ymm0, ymm0, xmmword ptr [rsi + 584], 1
    vinsertf128 ymm1, ymm1, xmmword ptr [rsi + 600], 1
    vinsertf128 ymm2, ymm2, xmmword ptr [rsi + 616], 1
    vinsertf128 ymm3, ymm3, xmmword ptr [rsi + 632], 1
    vinsertf128 ymm4, ymm4, xmmword ptr [rsi + 648], 1
    vinsertf128 ymm5, ymm5, xmmword ptr [rsi + 664], 1
    vinsertf128 ymm6, ymm6, xmmword ptr [rsi + 680], 1
    vinsertf128 ymm7, ymm7, xmmword ptr [rsi + 696], 1
    vinsertf128 ymm8, ymm8, xmmword ptr [rsi + 712], 1
    vinsertf128 ymm9, ymm9, xmmword ptr [rsi + 728], 1
    vinsertf128 ymm10, ymm10, xmmword ptr [rsi + 744], 1
    vinsertf128 ymm11, ymm11, xmmword ptr [rsi + 760], 1
    vinsertf128 ymm12, ymm12, xmmword ptr [rsi + 776], 1
    vinsertf128 ymm13, ymm13, xmmword ptr [rsi + 792], 1
    vinsertf128 ymm14, ymm14, xmmword ptr [rsi + 808], 1
    vinsertf128 ymm15, ymm15, xmmword ptr [rsi + 824], 1
3:
.endif

    mov   rbx, [rsi + 0]
    mov   rbp, [rsi + 8]
    mov   r12, [rsi + 16]
    mov   r13, [rsi + 24]
    mov   r14, [rsi + 32]
    mov   r15, [rsi + 40]
    mov   rsp, [rsi + 48]

    // RFLAGS.AC <- the incoming task's (SMAP window); every other flag,
    // IF included, stays as it is now.
.if \restfs
    mov   rax, [rsi + 840]
    swapgs
    wrgsbase rax
    swapgs
.endif
    and   r8, -0x40001
    mov   rdx, [rsi + 576]
    and   edx, 0x40000
    or    r8, rdx
    push  r8
    popfq

.if \restfs
    mov   rax, [rsi + 56]
.global \name\()_fs_load
\name\()_fs_load:
    wrfsbase rax
.endif

    ret
.size \name, .-\name
.endm
CPU_SWITCH cpu_switch_to, 1, 1, 1, 1
CPU_SWITCH cpu_switch_to_sched, 1, 1, 0, 0
CPU_SWITCH cpu_switch_from_sched, 0, 0, 1, 1

// Signal-frame x87/SSE save/restore (see sched/src/signal.rs, mod x86_64).
// rdi = 16-byte-aligned 512-byte FXSAVE area. The kernel is soft-float, so
// at signal delivery / rt_sigreturn the live FPU state is the user thread's.
.global fpu_save_live
.type   fpu_save_live, @function
fpu_save_live:
    fxsave64  [rdi]
    ret
.size fpu_save_live, .-fpu_save_live

.global fpu_load_live
.type   fpu_load_live, @function
fpu_load_live:
    fxrstor64 [rdi]
    ret
.size fpu_load_live, .-fpu_load_live

// rdi = 256-byte buffer (any alignment): upper YMM halves. No-ops without AVX.
.global ymmh_save_live
.type   ymmh_save_live, @function
ymmh_save_live:
    cmp   byte ptr [rip + AVX_ON], 0
    je    4f
    vextractf128 xmmword ptr [rdi + 0], ymm0, 1
    vextractf128 xmmword ptr [rdi + 16], ymm1, 1
    vextractf128 xmmword ptr [rdi + 32], ymm2, 1
    vextractf128 xmmword ptr [rdi + 48], ymm3, 1
    vextractf128 xmmword ptr [rdi + 64], ymm4, 1
    vextractf128 xmmword ptr [rdi + 80], ymm5, 1
    vextractf128 xmmword ptr [rdi + 96], ymm6, 1
    vextractf128 xmmword ptr [rdi + 112], ymm7, 1
    vextractf128 xmmword ptr [rdi + 128], ymm8, 1
    vextractf128 xmmword ptr [rdi + 144], ymm9, 1
    vextractf128 xmmword ptr [rdi + 160], ymm10, 1
    vextractf128 xmmword ptr [rdi + 176], ymm11, 1
    vextractf128 xmmword ptr [rdi + 192], ymm12, 1
    vextractf128 xmmword ptr [rdi + 208], ymm13, 1
    vextractf128 xmmword ptr [rdi + 224], ymm14, 1
    vextractf128 xmmword ptr [rdi + 240], ymm15, 1
4:
    ret
.size ymmh_save_live, .-ymmh_save_live

.global ymmh_load_live
.type   ymmh_load_live, @function
ymmh_load_live:
    cmp   byte ptr [rip + AVX_ON], 0
    je    5f
    vinsertf128 ymm0, ymm0, xmmword ptr [rdi + 0], 1
    vinsertf128 ymm1, ymm1, xmmword ptr [rdi + 16], 1
    vinsertf128 ymm2, ymm2, xmmword ptr [rdi + 32], 1
    vinsertf128 ymm3, ymm3, xmmword ptr [rdi + 48], 1
    vinsertf128 ymm4, ymm4, xmmword ptr [rdi + 64], 1
    vinsertf128 ymm5, ymm5, xmmword ptr [rdi + 80], 1
    vinsertf128 ymm6, ymm6, xmmword ptr [rdi + 96], 1
    vinsertf128 ymm7, ymm7, xmmword ptr [rdi + 112], 1
    vinsertf128 ymm8, ymm8, xmmword ptr [rdi + 128], 1
    vinsertf128 ymm9, ymm9, xmmword ptr [rdi + 144], 1
    vinsertf128 ymm10, ymm10, xmmword ptr [rdi + 160], 1
    vinsertf128 ymm11, ymm11, xmmword ptr [rdi + 176], 1
    vinsertf128 ymm12, ymm12, xmmword ptr [rdi + 192], 1
    vinsertf128 ymm13, ymm13, xmmword ptr [rdi + 208], 1
    vinsertf128 ymm14, ymm14, xmmword ptr [rdi + 224], 1
    vinsertf128 ymm15, ymm15, xmmword ptr [rdi + 240], 1
5:
    ret
.size ymmh_load_live, .-ymmh_load_live

.section .text
.global iret_to_user
.type   iret_to_user, @function
iret_to_user:
    // Defined in arch-x86_64 (syscall.rs); resolved at kernel link time.
    call restore_user_gs
    mov ax, 0x1B
    mov ds, ax
    mov es, ax
    jmp iretq_to_user
.size iret_to_user, .-iret_to_user
"#);
