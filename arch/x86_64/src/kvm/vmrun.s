// SVM world switch (lane svmhost of orch/designs/svm.md). Intel syntax (Rust global_asm default).
//
// extern "C" fn svm_vmrun_asm(ctx: *mut VmrunCtx)    rdi = ctx
// VmrunCtx (kvm/svm.rs, repr(C)):
//   +0 vmcb_pa  +8 host_vmcb_pa  +16.. gpr[14] = rbx rcx rdx rsi rdi rbp r8 r9 r10 r11 r12 r13 r14 r15
//   +128 spec_swap  +136 guest_spec  +144 host_spec  +152 ibpb_exit
//
// Called with IF=0 and GIF=0 (CLGI) by the Rust caller, which has already switched XCR0, TSC_AUX and
// written the guest SPEC_CTRL. Host state outside the VMRUN world (FS/GS/KernelGSbase/TR/LDTR/STAR/
// LSTAR/CSTAR/SFMASK/SYSENTER) is saved with VMSAVE into the per-CPU host page before the guest is
// VMLOADed and restored with VMLOAD right after the exit; no per-CPU (GS) access happens in between.
// VMRUN/VMLOAD/VMSAVE are encoded as bytes (they take RAX implicitly).
//
// After the exit, in this order: guest GPRs saved, host VMLOAD, SPEC_CTRL restored (swap mode), RSB
// stuffed, every caller-saved register zeroed (guest values never reach host code), callee-saved
// registers popped. Returns 0 in rax.
.section .text, "ax", @progbits
.balign 16
.global svm_vmrun_asm
svm_vmrun_asm:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    push rdi                      // ctx survives the exit on the host stack
    mov  rax, [rdi + 8]
    .byte 0x0f, 0x01, 0xdb        // vmsave: host state -> host page
    mov  rax, [rdi + 0]
    .byte 0x0f, 0x01, 0xda        // vmload: guest state <- guest VMCB
    mov  rbx, [rdi + 16]
    mov  rcx, [rdi + 24]
    mov  rdx, [rdi + 32]
    mov  rsi, [rdi + 40]
    mov  rbp, [rdi + 56]
    mov  r8,  [rdi + 64]
    mov  r9,  [rdi + 72]
    mov  r10, [rdi + 80]
    mov  r11, [rdi + 88]
    mov  r12, [rdi + 96]
    mov  r13, [rdi + 104]
    mov  r14, [rdi + 112]
    mov  r15, [rdi + 120]
    mov  rdi, [rdi + 48]          // last: rdi was the ctx pointer
    sti                           // host IF=1 for the guest: with V_INTR_MASKING it gates physical
                                  // interrupts, which then exit through the INTR intercept (GIF is
                                  // still 0 here, so nothing is taken before the guest runs)
    .byte 0x0f, 0x01, 0xd8        // vmrun (rax = guest VMCB pa)
    // ---- #VMEXIT: RSP is the host's again, RAX the host's old value (free), GPRs are the guest's
    cli                           // exit restored host IF=1; GIF is 0 until the Rust caller's STGI
    pop  rax                      // ctx
    mov  [rax + 16], rbx
    mov  [rax + 24], rcx
    mov  [rax + 32], rdx
    mov  [rax + 40], rsi
    mov  [rax + 48], rdi
    mov  [rax + 56], rbp
    mov  [rax + 64], r8
    mov  [rax + 72], r9
    mov  [rax + 80], r10
    mov  [rax + 88], r11
    mov  [rax + 96], r12
    mov  [rax + 104], r13
    mov  [rax + 112], r14
    mov  [rax + 120], r15
    mov  rbx, rax                 // rbx = ctx (callee-saved, restored below)
    mov  rax, [rbx + 0]
    .byte 0x0f, 0x01, 0xdb        // vmsave: guest FS/GS/TR/LDTR/KernelGSbase/STAR/... -> guest VMCB
    mov  rax, [rbx + 8]
    .byte 0x0f, 0x01, 0xda        // vmload: host state back
    cmp  qword ptr [rbx + 152], 0
    je   8f
    mov  ecx, 0x49                // IA32_PRED_CMD.IBPB: drop what the guest trained, before any host return runs on it
    mov  eax, 1
    xor  edx, edx
    wrmsr
8:
    cmp  qword ptr [rbx + 128], 0
    je   2f
    mov  ecx, 0x48                // IA32_SPEC_CTRL: keep the guest's value, put the host's back
    rdmsr
    shl  rdx, 32
    or   rax, rdx
    mov  [rbx + 136], rax
    mov  rax, [rbx + 144]
    mov  rdx, rax
    shr  rdx, 32
    wrmsr
2:
    // RSB fill: 32 benign return targets, so a guest-trained RSB is not used by the host's returns
    mov  ecx, 16
3:
    call 4f
5:  pause
    lfence
    jmp  5b
4:  call 6f
7:  pause
    lfence
    jmp  7b
6:  dec  ecx
    jnz  3b
    add  rsp, 32 * 8
    // guest GPR clear
    xor  eax, eax
    xor  ecx, ecx
    xor  edx, edx
    xor  esi, esi
    xor  edi, edi
    xor  r8d, r8d
    xor  r9d, r9d
    xor  r10d, r10d
    xor  r11d, r11d
    pop  r15
    pop  r14
    pop  r13
    pop  r12
    pop  rbx
    pop  rbp
    ret

// extern "C" fn svm_vmrun_canary(ctx) -> u64 : svm_vmrun_asm plus an ABI check.
// bit0 = a caller-saved register was not zeroed, bits1..6 = rbx rbp r12 r13 r14 r15 were not preserved.
.global svm_vmrun_canary
svm_vmrun_canary:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov  rbx, 0x1111111111111111
    mov  rbp, 0x2222222222222222
    mov  r12, 0x3333333333333333
    mov  r13, 0x4444444444444444
    mov  r14, 0x5555555555555555
    mov  r15, 0x6666666666666666
    call svm_vmrun_asm
    or   rcx, rdx
    or   rcx, rsi
    or   rcx, rdi
    or   rcx, r8
    or   rcx, r9
    or   rcx, r10
    or   rcx, r11
    or   rcx, rax
    xor  eax, eax
    test rcx, rcx
    jz   1f
    mov  eax, 1
1:  mov  rdx, 0x1111111111111111
    cmp  rbx, rdx
    je   1f
    or   rax, 2
1:  mov  rdx, 0x2222222222222222
    cmp  rbp, rdx
    je   1f
    or   rax, 4
1:  mov  rdx, 0x3333333333333333
    cmp  r12, rdx
    je   1f
    or   rax, 8
1:  mov  rdx, 0x4444444444444444
    cmp  r13, rdx
    je   1f
    or   rax, 16
1:  mov  rdx, 0x5555555555555555
    cmp  r14, rdx
    je   1f
    or   rax, 32
1:  mov  rdx, 0x6666666666666666
    cmp  r15, rdx
    je   1f
    or   rax, 64
1:  pop  r15
    pop  r14
    pop  r13
    pop  r12
    pop  rbx
    pop  rbp
    ret
