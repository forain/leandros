// EL2 hypervisor stub (Linux hyp-stub.S contract, plus a LeandrOS ping).
//
// Installed as VBAR_EL2 by the EL2 -> EL1 drop (kernel/src/entry_aarch64.s,
// smp.rs AP stub) so a kernel that dropped can still hand EL2 to the next
// one (kexec). Fully PC-relative, no stack, no memory: only x0 and x17 are
// clobbered, so callers may keep state in x5-x16 across HVC_SOFT_RESTART.
//
// The 2 KiB table is copied byte for byte (offsets 0x200..0x7ff) to the AP
// park page at kexec time (exec_aarch64.rs), so the same code runs from
// the kernel image and from the copy.
//
//   x0 = 0 HVC_SET_VECTORS    VBAR_EL2 = x1
//        1 HVC_SOFT_RESTART   br x1 at EL2h, (x2,x3,x4) -> (x0,x1,x2), x3 = 0
//        2 HVC_RESET_VECTORS  VBAR_EL2 = this table
//        3 HVC_FINALISE_EL2   not implemented (HVC_STUB_ERR)
//        0x4c450001           ping, returns 0x4c454c32 ("LEL2")
//   other: x0 = HVC_STUB_ERR (0xbadca11), eret.

    .section .text.el2stub, "ax"
    .balign 2048
    .globl el2_stub_vectors
el2_stub_vectors:
    // 0x000 .. 0x1ff: EL2t, never used (overlaps park-page mailbox/stage words).
    .rept 128
    b       .
    .endr
    // 0x200: current EL2h (diagnosable stop)
    .rept 128
    b       .
    .endr
    // 0x400: lower EL A64 sync
    b       el2_stub_hvc
    .rept 31
    b       .                           // 0x404.. (unused slots)
    .endr
    // 0x480 .. 0x5ff: lower A64 IRQ/FIQ/SError (never taken: IMO/FMO/AMO = 0)
    .rept 96
    b       .
    .endr
    // 0x600 .. 0x7ff: lower A32 (never taken: HCR.RW = 1); holds the body.
el2_stub_hvc:
    mrs     x17, esr_el2
    lsr     x17, x17, #26
    cmp     x17, #0x16                  // EC = HVC from AArch64
    b.ne    .Lel2_hang
    mrs     x17, esr_el2
    ands    x17, x17, #0xffff           // imm16 must be 0
    b.ne    .Lel2_hang
    cbz     x0, .Lel2_set
    cmp     x0, #1
    b.eq    .Lel2_restart
    cmp     x0, #2
    b.eq    .Lel2_reset
    movz    x17, #0x0001
    movk    x17, #0x4c45, lsl #16       // 0x4c450001 ping
    cmp     x0, x17
    b.eq    .Lel2_ping
    movz    x0, #0xca11                 // HVC_STUB_ERR = 0xbadca11
    movk    x0, #0x0bad, lsl #16
    eret
.Lel2_set:
    msr     vbar_el2, x1
    isb
    mov     x0, xzr
    eret
.Lel2_restart:
    mov     x17, x1
    mov     x0, x2
    mov     x1, x3
    mov     x2, x4
    mov     x3, xzr
    br      x17                         // exception entry left DAIF masked
.Lel2_reset:
    adr     x17, el2_stub_vectors
    msr     vbar_el2, x17
    isb
    mov     x0, xzr
    eret
.Lel2_ping:
    movz    x0, #0x4c32
    movk    x0, #0x4c45, lsl #16        // "LEL2"
    eret
.Lel2_hang:
    b       .Lel2_hang
    .balign 2048
