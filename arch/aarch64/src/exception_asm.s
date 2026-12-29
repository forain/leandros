// AArch64 Exception Vector Table — arch/aarch64/src/exception_asm.s

.macro ventry label
    .align 7
    b \label
.endm

// Kernel stack overflow test, run first thing on every EL1-origin entry
// (before anything is pushed). With no register to spare it parks x0 in
// TPIDRRO_EL0 (scratch at every entry; EL0 entries do the same with x9).
// `sp - 288` is where the frame would start. It is an overflow when that is
//   * in the stack region (16 GiB at KSTACK_BASE, mm/src/kstack.rs) and in the
//     never-mapped lower half of its 512 KiB slot (bit 18 clear: every guarded
//     stack lies in the upper half), or
//   * within 64 KiB below / at the guard page of the boot CPU's static stack
//     (EARLY_STACK .. +0x1000; kernel/src/main.rs).
// Either way the frame push would fault again and again, walking `sp` down
// through whatever lies below; instead switch to a private stack and report.
.macro stack_guard_check
    msr  tpidrro_el0, x0
    sub  x0, sp, #288
    tbnz x0, #18, 8f
    ldr  x0, =0xfffff03c00000000       // KSTACK_BASE
    sub  x0, sp, x0
    lsr  x0, x0, #34                   // 16 GiB region
    cbz  x0, exc_stack_overflow_entry
8:  adrp x0, EARLY_STACK
    sub  x0, sp, x0
    add  x0, x0, #0xf, lsl #12
    add  x0, x0, #0xee0                // + 0x10000 - 288
    cmp  x0, #0x11, lsl #12            // [base - 64 KiB, base + 4 KiB)
    b.lo exc_stack_overflow_entry
    mrs  x0, tpidrro_el0
    msr  tpidrro_el0, xzr              // never leave kernel x0 readable at EL0
.endm

.section ".text", "ax"
.align 11
.globl __exception_vectors
__exception_vectors:
    // Current EL with SP0 (should not happen)
    ventry exc_unexpected
    ventry exc_unexpected
    ventry exc_unexpected
    ventry exc_unexpected

    // Current EL with SPx
    ventry exc_el1_sync
    ventry exc_el1_irq
    ventry exc_fiq
    ventry exc_el1_serror

    // Lower EL using AArch64
    ventry exc_el0_sync
    ventry exc_el0_irq
    ventry exc_fiq
    ventry exc_el0_serror

    // Lower EL using AArch32
    ventry exc_unexpected
    ventry exc_unexpected
    ventry exc_unexpected
    ventry exc_unexpected

// ── Exception Handlers ────────────────────────────────────────────────────────

// Kernel-mode synchronous exceptions go straight to exc_el1_sync.
//
// Until 2026-09-25 they first went through a diagnostic capture stub
// (exc_el1_sync_capture, from the HVF fork-race investigation) that stashed
// x1 in PAR_EL1 while it recorded ESR/ELR/FAR. PAR_EL1 is not a full 64-bit
// scratch register on real hardware: with F=0 several fields are RES0/RES1,
// so the read-back returned a different x1. Under TCG the round trip was
// exact, which hid it; under HVF every recoverable EL1 fault (a kernel store
// into a demand-paged or copy-on-write user page) resumed the interrupted
// kernel code with a corrupted x1 — observed as a unix-socket recv that
// reported 64 bytes and stored them nowhere the caller could see.

exc_el1_sync:
    stack_guard_check
    // Full frame save (mirrors exc_el1_irq): kernel-mode faults on user
    // addresses are recoverable — the handler demand-pages the address and
    // returns, and ret_to_user erets back to the faulting kernel instruction.
    sub  sp, sp, #288
    stp  x0, x1, [sp, #0]
    stp  x2, x3, [sp, #16]
    stp  x4, x5, [sp, #32]
    stp  x6, x7, [sp, #48]
    stp  x8, x9, [sp, #64]
    stp  x10, x11, [sp, #80]
    stp  x12, x13, [sp, #96]
    stp  x14, x15, [sp, #112]
    stp  x16, x17, [sp, #128]
    stp  x18, x19, [sp, #144]
    stp  x20, x21, [sp, #160]
    stp  x22, x23, [sp, #176]
    stp  x24, x25, [sp, #192]
    stp  x26, x27, [sp, #208]
    stp  x28, x29, [sp, #224]
    str  x30,      [sp, #240]

    mrs  x21, sp_el0
    mrs  x22, elr_el1
    mrs  x23, spsr_el1
    mrs  x24, ttbr0_el1
    stp  x21, x22, [sp, #248]
    stp  x23, x24, [sp, #264]

.globl exc_el1_sync_prologue_end
exc_el1_sync_prologue_end:
    // The stop FIQ (gic.rs, `stop.fiq=1`) stays open where it was open.
    tbnz x23, #6, 1f
    msr  daifclr, #1
1:
    mrs  x0, esr_el1
    mrs  x1, elr_el1
    mov  x2, sp
    bl   exc_el1_sync_handler

    b    ret_to_user

exc_el0_sync:
    // 1. We are in EL1. SP is already SP_EL1.
    // However, SP_EL1 might not have been initialized if this is the first entry?
    // No, scheduler sets it.
    // But we MUST ensure we use the kernel stack designated for this CPU.
    // We store the kernel stack top in tpidr_el1.
    
    msr  tpidrro_el0, x9
    mrs  x9, tpidr_el1
    // If tpidr_el1 is 0, we are in early boot, just use current SP.
    cbz  x9, 1f
    
    // Swap SP with the one in tpidr_el1 if we came from EL0.
    // Wait! If we came from EL0, SP is already SP_EL1 (because of SPSel=1).
    // So we just need to ensure SP is at the top of the kernel stack.
    mov  sp, x9
1:  mrs  x9, tpidrro_el0

    // 2. Save full frame
    sub  sp, sp, #288
    stp  x0, x1, [sp, #0]
    stp  x2, x3, [sp, #16]
    stp  x4, x5, [sp, #32]
    stp  x6, x7, [sp, #48]
    stp  x8, x9, [sp, #64]
    stp  x10, x11, [sp, #80]
    stp  x12, x13, [sp, #96]
    stp  x14, x15, [sp, #112]
    stp  x16, x17, [sp, #128]
    stp  x18, x19, [sp, #144]
    stp  x20, x21, [sp, #160]
    stp  x22, x23, [sp, #176]
    stp  x24, x25, [sp, #192]
    stp  x26, x27, [sp, #208]
    stp  x28, x29, [sp, #224]
    str  x30,      [sp, #240]
    
    mrs  x21, sp_el0
    mrs  x22, elr_el1
    mrs  x23, spsr_el1
    mrs  x24, ttbr0_el1
    stp  x21, x22, [sp, #248]
    stp  x23, x24, [sp, #264]
    // Open the stop FIQ (gic.rs, `stop.fiq=1`): the frame is complete.
    adrp x25, A64_STOP_FIQ
    ldrb w25, [x25, :lo12:A64_STOP_FIQ]
    cbz  w25, 1f
    msr  daifclr, #1
1:

    // 3. Dispatch syscall or fault
    // x0-x5 and x8 still hold the caller's values: .Lsyscall passes them on.
    mrs  x25, esr_el1
    lsr  x26, x25, #26
    cmp  x26, #0x15          // EC 0x15 = SVC AArch64
    b.eq .Lsyscall

    // Fault
    mov  x0, x25             // esr
    mov  x1, x22             // elr
    mov  x2, sp              // frame
    bl   exc_el0_sync_handler
    mov  x0, sp
    bl   check_and_deliver_signals
    b    ret_to_user

exc_el1_irq:
    stack_guard_check
    sub  sp, sp, #288
    stp  x0, x1, [sp, #0]
    stp  x2, x3, [sp, #16]
    stp  x4, x5, [sp, #32]
    stp  x6, x7, [sp, #48]
    stp  x8, x9, [sp, #64]
    stp  x10, x11, [sp, #80]
    stp  x12, x13, [sp, #96]
    stp  x14, x15, [sp, #112]
    stp  x16, x17, [sp, #128]
    stp  x18, x19, [sp, #144]
    stp  x20, x21, [sp, #160]
    stp  x22, x23, [sp, #176]
    stp  x24, x25, [sp, #192]
    stp  x26, x27, [sp, #208]
    stp  x28, x29, [sp, #224]
    str  x30,      [sp, #240]
    
    mrs  x21, sp_el0
    mrs  x22, elr_el1
    mrs  x23, spsr_el1
    mrs  x24, ttbr0_el1
    stp  x21, x22, [sp, #248]
    stp  x23, x24, [sp, #264]
    // The stop FIQ (gic.rs, `stop.fiq=1`) stays open where it was open.
    tbnz x23, #6, 1f
    msr  daifclr, #1
1:

    mov  x0, sp
    bl   exc_el1_irq_handler

    b    ret_to_user

exc_el0_irq:
    msr  tpidrro_el0, x9
    mrs  x9, tpidr_el1
    cbz  x9, 1f
    mov  sp, x9
1:  mrs  x9, tpidrro_el0

    sub  sp, sp, #288
    stp  x0, x1, [sp, #0]
    stp  x2, x3, [sp, #16]
    stp  x4, x5, [sp, #32]
    stp  x6, x7, [sp, #48]
    stp  x8, x9, [sp, #64]
    stp  x10, x11, [sp, #80]
    stp  x12, x13, [sp, #96]
    stp  x14, x15, [sp, #112]
    stp  x16, x17, [sp, #128]
    stp  x18, x19, [sp, #144]
    stp  x20, x21, [sp, #160]
    stp  x22, x23, [sp, #176]
    stp  x24, x25, [sp, #192]
    stp  x26, x27, [sp, #208]
    stp  x28, x29, [sp, #224]
    str  x30,      [sp, #240]
    
    mrs  x21, sp_el0
    mrs  x22, elr_el1
    mrs  x23, spsr_el1
    mrs  x24, ttbr0_el1
    stp  x21, x22, [sp, #248]
    stp  x23, x24, [sp, #264]
    // Open the stop FIQ (gic.rs, `stop.fiq=1`): the frame is complete.
    adrp x25, A64_STOP_FIQ
    ldrb w25, [x25, :lo12:A64_STOP_FIQ]
    cbz  w25, 1f
    msr  daifclr, #1
1:

    mov  x0, sp
    bl   exc_el0_irq_handler
    mov  x0, sp
    bl   check_and_deliver_signals

    b    ret_to_user

.Lsyscall:
    // Syscall ABI: x8=nr, x0-x5=args. Return in x0.
    // Regs x0-x5 are saved in the frame and unchanged since.
    // We pass (nr, a0, a1, a2, a3, a4, a5, frame) to syscall_dispatch.
    mov  x7, sp
    mov  x6, x5
    mov  x5, x4
    mov  x4, x3
    mov  x3, x2
    mov  x2, x1
    mov  x1, x0
    mov  x0, x8
    bl   syscall_dispatch
    str  x0, [sp, #0]        // result to frame.x0
    mov  x0, sp
    bl   check_and_deliver_signals

.globl ret_to_user
ret_to_user:
    // 1. Restore state
    ldp  x21, x22, [sp, #248] // SP_EL0, ELR_EL1
    ldp  x23, x24, [sp, #264] // SPSR_EL1, PAGE_TABLE
    msr  sp_el0,   x21
    msr  elr_el1,  x22
    msr  spsr_el1, x23
    
    // Switch address space if needed
    // Skip the write + flush when TTBR0 already holds this root: every TTBR0
    // write (arch_set_page_table) flushes, so an unchanged root has nothing
    // stale. A return to EL1 never writes it: the kernel needs no user root to
    // go on, dispatch and exec load the task's own, and the frame may name one
    // whose tables were freed since. A64_RET_OPT: bit 0 (a64.retflush=1)
    // restores the unconditional write + flush (EL1: flush only), bit 1 (sched.tickcyc=1) notes
    // when the CPU left the kernel, bit 2 (a64.zeroroot=1) leaves TTBR0 alone
    // for EL0 and EL1 frames alike, bit 3 checks it (test boots). x24 and w26
    // survive the calls; every other register is loaded from the frame below.
    adrp x26, A64_RET_OPT
    ldrb w26, [x26, :lo12:A64_RET_OPT]
    cbnz w26, 3f
4:
    tst  x23, #0xf            // SPSR.M: 0 = EL0
    b.ne 1f
    cbz  x24, 1f
    mrs  x25, ttbr0_el1
    cmp  x25, x24
    b.eq 1f
2:
    msr  ttbr0_el1, x24
    tlbi vmalle1
    dsb  sy
    isb
1:
    ldp  x0, x1, [sp, #0]
    ldp  x2, x3, [sp, #16]
    ldp  x4, x5, [sp, #32]
    ldp  x6, x7, [sp, #48]
    ldp  x8, x9, [sp, #64]
    ldp  x10, x11, [sp, #80]
    ldp  x12, x13, [sp, #96]
    ldp  x14, x15, [sp, #112]
    ldp  x16, x17, [sp, #128]
    ldp  x18, x19, [sp, #144]
    ldp  x20, x21, [sp, #160]
    ldp  x22, x23, [sp, #176]
    ldp  x24, x25, [sp, #192]
    ldp  x26, x27, [sp, #208]
    ldp  x28, x29, [sp, #224]
    ldr  x30,      [sp, #240]
    add  sp, sp, #288
    eret
3:
    tbz  w26, #1, 5f
    bl   a64_note_return
5:
    tbnz w26, #2, 6f
    tbz  w26, #0, 4b
    tst  x23, #0xf
    b.ne 7f
    cbz  x24, 1b
    b    2b
6:
    tbz  w26, #3, 7f
    mov  x0, x23
    mov  x1, x24
    bl   a64_check_return
7:
    tbz  w26, #0, 1b
    tlbi vmalle1
    dsb  nsh
    isb
    b    1b

.globl ret_to_user_fork
ret_to_user_fork:
    mov  x0, #0
    str  x0, [sp, #0]
    mov  x0, sp
    bl   check_and_deliver_signals    // the first return owes what every return does
    b    ret_to_user

// SError (asynchronous external abort). Logged and survived instead of the
// fatal exc_unexpected spin: an async abort from a device access is usually a
// one-shot event, and wedging a CPU with IRQs masked loses the whole boot.
// Same frame and exit path as the IRQ entries.
exc_el1_serror:
    sub  sp, sp, #288
    stp  x0, x1, [sp, #0]
    stp  x2, x3, [sp, #16]
    stp  x4, x5, [sp, #32]
    stp  x6, x7, [sp, #48]
    stp  x8, x9, [sp, #64]
    stp  x10, x11, [sp, #80]
    stp  x12, x13, [sp, #96]
    stp  x14, x15, [sp, #112]
    stp  x16, x17, [sp, #128]
    stp  x18, x19, [sp, #144]
    stp  x20, x21, [sp, #160]
    stp  x22, x23, [sp, #176]
    stp  x24, x25, [sp, #192]
    stp  x26, x27, [sp, #208]
    stp  x28, x29, [sp, #224]
    str  x30,      [sp, #240]
    mrs  x21, sp_el0
    mrs  x22, elr_el1
    mrs  x23, spsr_el1
    mrs  x24, ttbr0_el1
    stp  x21, x22, [sp, #248]
    stp  x23, x24, [sp, #264]
    mov  x0, sp
    mov  x1, #0
    bl   exc_serror_handler
    b    ret_to_user

exc_el0_serror:
    msr  tpidrro_el0, x9
    mrs  x9, tpidr_el1
    cbz  x9, 1f
    mov  sp, x9
1:  mrs  x9, tpidrro_el0
    sub  sp, sp, #288
    stp  x0, x1, [sp, #0]
    stp  x2, x3, [sp, #16]
    stp  x4, x5, [sp, #32]
    stp  x6, x7, [sp, #48]
    stp  x8, x9, [sp, #64]
    stp  x10, x11, [sp, #80]
    stp  x12, x13, [sp, #96]
    stp  x14, x15, [sp, #112]
    stp  x16, x17, [sp, #128]
    stp  x18, x19, [sp, #144]
    stp  x20, x21, [sp, #160]
    stp  x22, x23, [sp, #176]
    stp  x24, x25, [sp, #192]
    stp  x26, x27, [sp, #208]
    stp  x28, x29, [sp, #224]
    str  x30,      [sp, #240]
    mrs  x21, sp_el0
    mrs  x22, elr_el1
    mrs  x23, spsr_el1
    mrs  x24, ttbr0_el1
    stp  x21, x22, [sp, #248]
    stp  x23, x24, [sp, #264]
    mov  x0, sp
    mov  x1, #1
    bl   exc_serror_handler
    b    ret_to_user

// Kernel stack overflow (see stack_guard_check): x0 is parked in TPIDRRO_EL0,
// sp is the overflowed stack pointer. Report on a private stack and halt.
exc_stack_overflow_entry:
    mov  x0, sp
    // ovf_stack is shared: the first overflowing CPU owns it and reports; any
    // other CPU parks without touching it.
    adrp x4, ovf_lock
    add  x4, x4, :lo12:ovf_lock
1:  ldaxr w5, [x4]
    cbnz w5, 2f
    mov  w5, #1
    stxr w6, w5, [x4]
    cbnz w6, 1b
    b    3f
2:  wfe
    b    2b
3:
    adrp x1, ovf_stack_top
    add  x1, x1, :lo12:ovf_stack_top
    mov  sp, x1
    mrs  x1, elr_el1
    mrs  x2, esr_el1
    mrs  x3, far_el1
    bl   exc_stack_overflow
    b    .

.section ".bss"
.balign 16
ovf_stack:
    .space 16384
ovf_stack_top:
.balign 8
ovf_lock:
    .space 8
.section ".text", "ax"

// The only FIQ is the stop SGI, and it never returns: it may land anywhere, also
// where ELR/SPSR are already loaded for an eret.
exc_fiq:
    mrs  x0, esr_el1
    mrs  x1, elr_el1
    bl   exc_fiq_handler
    b    .

exc_unexpected:
    mrs  x0, esr_el1
    mrs  x1, elr_el1
    bl   exc_unexpected_handler
    b    .

.section ".text", "ax"
