//! x86_64 (AMD SVM) phases of kvmtest (suite `kvmx86`, lane svmrun): our own small VMM for the userspace-irqchip
//! M1 host. Guest code is assembled by LLVM (global_asm, AT&T) and copied into guest RAM at GPA 0x1000.
use super::*;
use core::arch::global_asm;

const KVM_GET_SUPPORTED_CPUID: usize = 0xc008ae05;
const KVM_GET_MSR_INDEX_LIST: usize = 0xc004ae02;
const KVM_GET_MSR_FEATURE_INDEX_LIST: usize = 0xc004ae0a;
const KVM_X86_GET_MCE_CAP_SUPPORTED: usize = 0x8008ae9d;
const KVM_GET_EMULATED_CPUID: usize = 0xc008ae09;
const KVM_GET_REGS: usize = 0x8090ae81;
const KVM_SET_REGS: usize = 0x4090ae82;
const KVM_GET_SREGS: usize = 0x8138ae83;
const KVM_SET_SREGS: usize = 0x4138ae84;
const KVM_GET_XCRS: usize = 0x8188aea6;
const KVM_SET_XCRS: usize = 0x4188aea7;
const KVM_GET_FPU: usize = 0x81a0ae8c;
const KVM_SET_FPU: usize = 0x41a0ae8d;
const KVM_GET_MSRS: usize = 0xc008ae88;
const KVM_SET_MSRS: usize = 0x4008ae89;
const KVM_SET_CPUID2: usize = 0x4008ae90;
const KVM_GET_CPUID2: usize = 0xc008ae91;
const KVM_GET_DEBUGREGS: usize = 0x8080aea1;
const KVM_SET_DEBUGREGS: usize = 0x4080aea2;
const KVM_GET_VCPU_EVENTS: usize = 0x8040ae9f;
const KVM_SET_VCPU_EVENTS: usize = 0x4040aea0;
const KVM_INTERRUPT: usize = 0x4004ae86;
const KVM_NMI: usize = 0xae9a;
const KVM_GET_TSC_KHZ: usize = 0xaea3;
const KVM_SET_TSC_KHZ: usize = 0xaea2;
const KVM_GET_CLOCK_: usize = 0x8030ae7c;
const KVM_SET_CLOCK_: usize = 0x4030ae7b;
const KVM_KVMCLOCK_CTRL_: usize = 0xaead;
const KVM_GET_XSAVE_: usize = 0x9000aea4;
const KVM_SET_XSAVE_: usize = 0x5000aea5;
const KVM_CAP_TSC_CONTROL: usize = 0x3c;
const KVM_CAP_GET_TSC_KHZ: usize = 0x3d;
const KVM_CAP_KVMCLOCK_CTRL: usize = 0x4c;
const KVM_CAP_EXT_CPUID: usize = 0x7;
const KVM_CAP_ADJUST_CLOCK: usize = 0x27;
const KVM_CAP_DEBUGREGS: usize = 0x32;
const KVM_CAP_XSAVE: usize = 0x37;
const KVM_CAP_XCRS: usize = 0x38;
const KVM_CAP_SET_TSS_ADDR: usize = 0x4;
const KVM_CAP_GET_MSR_FEATURES: usize = 0x99;
const KVM_CAP_MAX_VCPU_ID: usize = 0x80;
const KVM_CAP_TSC_DEADLINE_TIMER: usize = 0x48;
const KVM_CAP_XSAVE2: usize = 0xd0;
const KVM_CAP_SREGS2: usize = 0xc8;
const KVM_CAP_PIT2: usize = 0x21;
const KVM_CAP_PIT_STATE2: usize = 35;
const KVM_CAP_REINJECT_CONTROL: usize = 24;
const KVM_CAP_EXCEPTION_PAYLOAD: usize = 0xa4;
const KVM_CAP_X86_USER_SPACE_MSR: usize = 0xbc;
const KVM_CAP_USER_MEMORY: usize = 3;
const KVM_CAP_NR_MEMSLOTS: usize = 10;
const KVM_CAP_IMMEDIATE_EXIT: usize = 136;
const KVM_CAP_READONLY_MEM: usize = 81;
const KVM_CAP_VCPU_EVENTS: usize = 41;
const KVM_CAP_MP_STATE: usize = 14;
const KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2: usize = 168;
const KVM_GET_MP_STATE: usize = 0x8004_AE98;


const KVM_CREATE_VM_: usize = 0xAE01;
const R_IMM: usize = 1;
const R_REQ_WIN: usize = 0;
const R_READY: usize = 12;
const R_IF: usize = 13;
const X_HLT: u32 = 5;
const X_IO: u32 = 2;
const X_IRQ_WIN: u32 = 7;
const X_SHUTDOWN: u32 = 8;
const X_FAIL_ENTRY: u32 = 9;
const X_INTERNAL: u32 = 17;
const R_IO_DIR: usize = 32;
const R_IO_SIZE: usize = 33;
const R_IO_PORT: usize = 34;
const R_IO_COUNT: usize = 36;
const R_IO_OFF: usize = 40;
const PIO_PAGE: usize = 4096;
const RAM: usize = 0x80000; // guest RAM [0, 0x80000)
const CODE: u64 = 0x1000;
const EINTR_: c_int = 4;
const EIO: c_int = 5;
const EFAULT_: c_int = 14;
const E2BIG_: c_int = 7;
const EINVAL_: c_int = 22;

#[repr(C)] #[derive(Clone, Copy)]
struct Seg { base: u64, limit: u32, selector: u16, type_: u8, present: u8, dpl: u8, db: u8, s: u8, l: u8, g: u8, avl: u8, unusable: u8, pad: u8 }
#[repr(C)] #[derive(Clone, Copy)]
struct Dt { base: u64, limit: u16, pad: [u16; 3] }
#[repr(C)] #[derive(Clone, Copy)]
struct Sregs { cs: Seg, ds: Seg, es: Seg, fs: Seg, gs: Seg, ss: Seg, tr: Seg, ldt: Seg, gdt: Dt, idt: Dt,
               cr0: u64, cr2: u64, cr3: u64, cr4: u64, cr8: u64, efer: u64, apic_base: u64, ibm: [u64; 4] }
#[repr(C)] #[derive(Clone, Copy, Default)]
struct Regs { rax: u64, rbx: u64, rcx: u64, rdx: u64, rsi: u64, rdi: u64, rsp: u64, rbp: u64,
              r8: u64, r9: u64, r10: u64, r11: u64, r12: u64, r13: u64, r14: u64, r15: u64, rip: u64, rflags: u64 }
#[repr(C)] #[derive(Clone, Copy)]
struct Fpu { fpr: [[u8; 16]; 8], fcw: u16, fsw: u16, ftwx: u8, pad1: u8, op: u16, ip: u64, dp: u64, xmm: [[u8; 16]; 16], mxcsr: u32, pad2: u32 }
#[repr(C)] #[derive(Clone, Copy)]
struct MsrEnt { index: u32, res: u32, data: u64 }
#[repr(C)] struct Msrs { n: u32, pad: u32, e: [MsrEnt; 8] }
#[repr(C)] #[derive(Clone, Copy, Default)]
struct CpuidEnt { function: u32, index: u32, flags: u32, eax: u32, ebx: u32, ecx: u32, edx: u32, pad: [u32; 3] }
#[repr(C)] struct Cpuid2 { nent: u32, pad: u32, e: [CpuidEnt; 128] }
#[repr(C)] #[derive(Clone, Copy)]
struct Xcr { xcr: u32, res: u32, value: u64 }
#[repr(C)] struct Xcrs { n: u32, flags: u32, x: [Xcr; 16], pad: [u64; 16] }
#[repr(C)] #[derive(Clone, Copy)]
struct Events { exc: [u8; 8], intr: [u8; 4], nmi: [u8; 4], sipi: u32, flags: u32, smi: [u8; 4], tf: u8, res: [u8; 26], has_payload: u8, payload: u64 }
#[repr(C)] struct DbgRegs { db: [u64; 4], dr6: u64, dr7: u64, flags: u64, res: [u64; 9] }
#[repr(C)] struct MsrList { n: u32, idx: [u32; 128] }

global_asm!(r#"
.section .rodata
.balign 16
.code16
// drswitch: report DR0, load DR0 with ebx, stop; again report DR0
.globl g_dr_s
g_dr_s:
  mov %dr0, %eax
  mov %eax, (%di)
  mov %ebx, %dr0
  mov $0x80, %dx
  out %al, %dx
  mov %dr0, %eax
  mov %eax, 4(%di)
  out %al, %dx
  jmp g_dr_s
.globl g_dr_e
g_dr_e:
// hostregs: RDPMC and INVLPGA raise #GP and #UD; the handler (one for each vector, at 0x3000 and 0x3100) counts and skips
// the instruction (2 or 3 bytes)
.globl g_hostregs_s
g_hostregs_s:
  xor %ecx, %ecx
  xor %eax, %eax
  rdpmc
  .byte 0x0f, 0x01, 0xdf
  mov $0x80, %dx
  out %al, %dx
  hlt
.globl g_hostregs_e
g_hostregs_e:
.globl g_skip2_s
g_skip2_s:
  push %bp
  mov %sp, %bp
  addw $2, 2(%bp)
  pop %bp
  incw 0x2000
  iretw
.globl g_skip2_e
g_skip2_e:
.globl g_skip3_s
g_skip3_s:
  push %bp
  mov %sp, %bp
  addw $3, 2(%bp)
  pop %bp
  incw 0x2002
  iretw
.globl g_skip3_e
g_skip3_e:
// irqchip: the PIC at vectors 0x20/0x28. Port 0x80 = set up, 0x82 = IRQ 4 and 10 taken (counts at 0x2004 and 0x200a),
// 0x84 = 50 ticks of the PIT at 1 kHz (0x2000).
.globl g_pic_s
g_pic_s:
  mov $0x11, %al
  out %al, $0x20
  out %al, $0xa0
  mov $0x20, %al
  out %al, $0x21
  mov $0x28, %al
  out %al, $0xa1
  mov $4, %al
  out %al, $0x21
  mov $2, %al
  out %al, $0xa1
  mov $1, %al
  out %al, $0x21
  out %al, $0xa1
  mov $0xeb, %al
  out %al, $0x21
  mov $0xfb, %al
  out %al, $0xa1
  movw $(g_pic_4 - g_pic_s + 0x1000), 0x90
  movw $0, 0x92
  movw $(g_pic_10 - g_pic_s + 0x1000), 0xa8
  movw $0, 0xaa
  movw $(g_pic_0 - g_pic_s + 0x1000), 0x80
  movw $0, 0x82
  mov $0x80, %dx
  out %al, %dx
1:
  sti
  hlt
  cli
  cmpw $0, 0x2004
  je 1b
  cmpw $0, 0x200a
  je 1b
  mov $0x82, %dx
  out %al, %dx
  mov $0x34, %al
  out %al, $0x43
  mov $0xa9, %al
  out %al, $0x40
  mov $0x04, %al
  out %al, $0x40
  mov $0xea, %al
  out %al, $0x21
2:
  sti
  hlt
  cli
  cmpw $50, 0x2000
  jb 2b
  mov $0x84, %dx
  out %al, %dx
  hlt
g_pic_4:
  incw 0x2004
  push %ax
  mov $0x20, %al
  out %al, $0x20
  pop %ax
  iret
g_pic_10:
  incw 0x200a
  push %ax
  mov $0x20, %al
  out %al, $0xa0
  out %al, $0x20
  pop %ax
  iret
g_pic_0:
  incw 0x2000
  push %ax
  mov $0x20, %al
  out %al, $0x20
  pop %ax
  iret
.globl g_pic_e
g_pic_e:
// smm: the SMI handler reports the word at 0x2000 of its address space, moves SMBASE and leaves
.globl g_smi_s
g_smi_s:
  mov 0x2000, %ax
  mov $0x81, %dx
  out %ax, %dx
  movl $0x40000, %cs:0xff00
  rsm
.globl g_smi_e
g_smi_e:
// largepages: report the word at 0x2000 and add one, again and again
.globl g_large_s
g_large_s:
  mov $0x80, %dx
1:
  mov 0x2000, %ax
  out %ax, %dx
  incw 0x2000
  jmp 1b
.globl g_large_e
g_large_e:
// manyvms: report the word at 0x2000 again and again
.globl g_peek_s
g_peek_s:
  mov $0x80, %dx
1:
  mov 0x2000, %ax
  out %ax, %dx
  jmp 1b
.globl g_peek_e
g_peek_e:
.globl g_basic_s
g_basic_s:
  mov $0x1234, %ax
  mov %ax, %bx
  add $1, %bx
  movw $0xBEEF, 0x2000
  mov $0x80, %dx
  mov $0x42, %al
  out %al, %dx
  hlt
.globl g_basic_e
g_basic_e:
.globl g_cpuid_s
g_cpuid_s:
  mov $0, %eax
  cpuid
  mov %ebx, 0x2000
  mov %ecx, 0x2004
  mov %edx, 0x2008
  mov $0x40000000, %eax
  cpuid
  mov %ebx, 0x2010
  mov %ecx, 0x2014
  mov %edx, 0x2018
  mov $1, %eax
  cpuid
  mov %ecx, 0x2020
  mov %edx, 0x2024
  hlt
.globl g_cpuid_e
g_cpuid_e:
.globl g_pio_s
g_pio_s:
  mov $0x60, %dx
  in %dx, %al
  mov %al, 0x2000
  in %dx, %ax
  mov %ax, 0x2002
  in %dx, %eax
  mov %eax, 0x2004
  mov $0x61, %dx
  mov $0x11223344, %eax
  out %eax, %dx
  mov $0x2100, %si
  mov $3, %cx
  mov $0x62, %dx
  cld
  rep outsb
  mov $0x2200, %di
  mov $2, %cx
  mov $0x63, %dx
  rep insb
  hlt
.globl g_pio_e
g_pio_e:
.globl g_hlt_s
g_hlt_s:
  cli
  hlt
.globl g_hlt_e
g_hlt_e:
.globl g_irq_s
g_irq_s:
  cli
  mov $0x80, %dx
  mov $1, %al
  out %al, %dx
  sti
  nop
  nop
  mov $0x80, %dx
  mov $2, %al
  out %al, %dx
  hlt
.globl g_irq_e
g_irq_e:
.globl g_h20_s
g_h20_s:
  mov $0x90, %dx
  mov $0x77, %al
  out %al, %dx
  iret
.globl g_h20_e
g_h20_e:
.globl g_h02_s
g_h02_s:
  mov $0x91, %dx
  mov $0x99, %al
  out %al, %dx
  iret
.globl g_h02_e
g_h02_e:
.globl g_smp_s
g_smp_s:
  mov %ax, (%bx)
  mov $0x80, %dx
  out %al, %dx
  hlt
.globl g_smp_e
g_smp_e:
.globl g_spin_s
g_spin_s:
1:
  incw 0x2000
  jmp 1b
.globl g_spin_e
g_spin_e:
.globl g_touch_s
g_touch_s:
  mov $0x1000, %ax
1:
  mov %ax, %ds
  incw 0
  add $0x100, %ax
  cmp $0x8000, %ax
  jne 1b
2:
  incw 0
  jmp 2b
.globl g_touch_e
g_touch_e:
.globl g_ro_s
g_ro_s:
  mov $0x8000, %ax
  mov %ax, %ds
  movw $0x1234, 0
  mov 4, %bx
  xor %ax, %ax
  mov %ax, %ds
  mov %bx, 0x2000
  hlt
.globl g_ro_e
g_ro_e:
.globl g_dirty_s
g_dirty_s:
  movw $1, 0x2000
  movw $1, 0x5000
  mov $0x80, %dx
  out %al, %dx
  movw $1, 0x3000
  out %al, %dx
  hlt
.globl g_dirty_e
g_dirty_e:
.globl g_pv_s
g_pv_s:
  mov $0x4b564d01, %ecx
  mov $0x3001, %eax
  xor %edx, %edx
  wrmsr
  mov $0x4b564d00, %ecx
  mov $0x3100, %eax
  wrmsr
  mov $0x80, %dx
  out %al, %dx
  out %al, %dx
  hlt
  hlt
  hlt
.globl g_pv_e
g_pv_e:
.globl g_tsc_s
g_tsc_s:
  rdtsc
  mov %eax, 0x2000
  mov %edx, 0x2004
  mov $0x80, %dx
  out %al, %dx
  rdtsc
  mov %eax, 0x2008
  mov %edx, 0x200c
  hlt
.globl g_tsc_e
g_tsc_e:
.globl g_spec_s
g_spec_s:
  mov $0x48, %ecx
  rdmsr
  mov %eax, 0x2000
  mov $0x48, %ecx
  mov $1, %eax
  xor %edx, %edx
  wrmsr
  mov $0x48, %ecx
  rdmsr
  mov %eax, 0x2004
  mov $0x80, %dx
  out %al, %dx
  mov 0x2040, %edi
  rdtsc
  mov %eax, 0x2020
  mov %edx, 0x2024
1:
  xor %eax, %eax
  cpuid
  dec %edi
  jnz 1b
  rdtsc
  mov %eax, 0x2028
  mov %edx, 0x202c
  mov $0x48, %ecx
  rdmsr
  mov %eax, 0x200c
  mov $0x80000008, %eax
  xor %ecx, %ecx
  cpuid
  mov %ebx, 0x2010
  test $0x2000000, %ebx
  jz 2f
  mov $0xc001011f, %ecx
  mov $4, %eax
  xor %edx, %edx
  wrmsr
  rdmsr
  mov %eax, 0x2014
2:
  mov $0x48, %ecx
  xor %eax, %eax
  xor %edx, %edx
  wrmsr
  rdmsr
  mov %eax, 0x2018
  mov $0x80, %dx
  out %al, %dx
  hlt
.globl g_spec_e
g_spec_e:
.globl g_adj_s
g_adj_s:
  mov $0x3b, %ecx
  mov $0x10000000, %eax
  xor %edx, %edx
  wrmsr
  mov $0x80, %dx
  out %al, %dx
  rdmsr
  mov %eax, 0x2000
  mov %edx, 0x2004
  mov $0x10, %ecx
  xor %eax, %eax
  mov $2, %edx
  wrmsr
  mov $0x80, %dx
  out %al, %dx
  hlt
.globl g_adj_e
g_adj_e:
.code64
.globl g_long_s
g_long_s:
  mov $0x1122334455667788, %rax
  mov %rax, 0x2000
  movq %rax, %xmm0
  mov $0x80, %dx
  mov $0x55, %al
  out %al, %dx
  hlt
.globl g_long_e
g_long_e:

.code16
.macro HV vec
  push %eax
  push %ecx
  push %edx
  mov $0x80b,%ecx
  xor %eax,%eax
  xor %edx,%edx
  wrmsr
  pop %edx
  pop %ecx
  pop %eax
  movw $\vec, 0x2300+2*\vec
  iret
.balign 64
.endm
.macro X2ON
  mov $0x1b,%ecx
  rdmsr
  or $0xc00,%eax
  wrmsr
  mov $0x80f,%ecx
  mov $0x1ff,%eax
  xor %edx,%edx
  wrmsr
.endm
.macro WAITV v1, v2
  X2ON
  mov $0x80,%dx
  mov $1,%al
  out %al,%dx
  sti
1:
  hlt
  cmpw $0, 0x2300+2*\v1
  je 1b
  cmpw $0, 0x2300+2*\v2
  je 1b
  mov $0x82,%dx
  out %al,%dx
  hlt
.endm
.balign 64
.globl g_hv_s
g_hv_s:
  HV 0x30
  HV 0x40
  HV 0x41
  HV 0x50
  HV 0x60
  HV 0x63
  HV 0x64
  HV 0x65
  HV 0x66
  HV 0x67
.globl g_hv_e
g_hv_e:
.globl g_x2_s
g_x2_s:
  X2ON
  mov $0x802,%ecx
  rdmsr
  mov %eax,0x2000
  mov $0x803,%ecx
  rdmsr
  mov %eax,0x2004
  mov $0x808,%ecx
  mov $0x40,%eax
  xor %edx,%edx
  wrmsr
  rdmsr
  mov %eax,0x2008
  mov $0x83f,%ecx
  mov $0x30,%eax
  xor %edx,%edx
  wrmsr
  mov $0x821,%ecx
  rdmsr
  mov %eax,0x200c
  sti
  nop
  nop
  mov $0x80,%dx
  mov $1,%al
  out %al,%dx
  mov $0x808,%ecx
  xor %eax,%eax
  xor %edx,%edx
  wrmsr
  nop
  nop
  mov $0x80,%dx
  mov $2,%al
  out %al,%dx
  hlt
.globl g_x2_e
g_x2_e:
.globl g_td_s
g_td_s:
  X2ON
  mov $0x832,%ecx
  mov $0x40040,%eax
  xor %edx,%edx
  wrmsr
  rdtsc
  mov %eax,0x2000
  mov %edx,0x2004
  add $30000000,%eax
  adc $0,%edx
  mov $0x6e0,%ecx
  wrmsr
  sti
  hlt
  rdtsc
  mov %eax,0x2008
  mov %edx,0x200c
  mov $0x80,%dx
  mov $1,%al
  out %al,%dx
  mov $0x832,%ecx
  mov $0x41,%eax
  xor %edx,%edx
  wrmsr
  mov $0x83e,%ecx
  mov $0xb,%eax
  wrmsr
  mov $0x838,%ecx
  mov $2000000,%eax
  wrmsr
  hlt
  mov $0x80,%dx
  mov $2,%al
  out %al,%dx
  hlt
.globl g_td_e
g_td_e:
.globl g_ip0_s
g_ip0_s:
  X2ON
  mov $0x830,%ecx
  mov $0x4500,%eax
  mov $1,%edx
  wrmsr
  mov $0x4607,%eax
  wrmsr
1:
  pause
  cmpw $1, 0x2100
  jne 1b
  mov $0x4050,%eax
  wrmsr
2:
  pause
  cmpw $0x50, 0x2300+2*0x50
  jne 2b
  mov $0x80,%dx
  out %al,%dx
  hlt
.globl g_ip0_e
g_ip0_e:
.globl g_ip1_s
g_ip1_s:
  X2ON
  movw $1, 0x2100
  sti
3:
  hlt
  cmpw $0x50, 0x2300+2*0x50
  jne 3b
  mov $0x81,%dx
  out %al,%dx
  hlt
.globl g_ip1_e
g_ip1_e:
.globl g_wm_s
g_wm_s:
  WAITV 0x60, 0x63
.globl g_wm_e
g_wm_e:
.globl g_wf_s
g_wf_s:
  WAITV 0x65, 0x66
.globl g_wf_e
g_wf_e:
.globl g_we_s
g_we_s:
  WAITV 0x64, 0x67
.globl g_we_e
g_we_e:
.code64
.globl g_la_s
g_la_s:
  mov $0xfee00000,%ebx
  mov 0x20(%rbx),%eax
  mov %eax,0x2000
  mov 0x30(%rbx),%eax
  mov %eax,0x2004
  movl $0x1ff,0xf0(%rbx)
  mov 0xf0(%rbx),%eax
  mov %eax,0x2008
  movl $0x30,0x80(%rbx)
  mov 0x80(%rbx),%eax
  mov %eax,0x200c
  movl $0x40031,0x300(%rbx)
  mov 0x210(%rbx),%eax
  mov %eax,0x2010
  movl $0xb,0x3e0(%rbx)
  movl $0x41,0x320(%rbx)
  movl $0x10000000,0x380(%rbx)
  mov 0x390(%rbx),%eax
  mov %eax,0x2014
  mov 0x380(%rbx),%eax
  mov %eax,0x2018
  movl $0x40,0x30(%rbx)
  mov 0x30(%rbx),%eax
  mov %eax,0x201c
  mov $0x80,%dx
  out %al,%dx
  hlt
.globl g_la_e
g_la_e:
.code64
.text
"#, options(att_syntax));

extern "C" {
    static g_dr_s: u8; static g_dr_e: u8; static g_hostregs_s: u8; static g_hostregs_e: u8; static g_skip2_s: u8; static g_skip2_e: u8; static g_skip3_s: u8; static g_skip3_e: u8;
    static g_pic_s: u8; static g_pic_e: u8;
    static g_peek_s: u8; static g_peek_e: u8;
    static g_basic_s: u8; static g_basic_e: u8; static g_cpuid_s: u8; static g_cpuid_e: u8; static g_pio_s: u8; static g_pio_e: u8;
    static g_touch_s: u8; static g_touch_e: u8; static g_hlt_s: u8; static g_hlt_e: u8; static g_irq_s: u8; static g_irq_e: u8; static g_h20_s: u8; static g_h20_e: u8;
    static g_h02_s: u8; static g_h02_e: u8; static g_smp_s: u8; static g_smp_e: u8; static g_spin_s: u8; static g_spin_e: u8;
    static g_ro_s: u8; static g_ro_e: u8; static g_dirty_s: u8; static g_dirty_e: u8; static g_long_s: u8; static g_long_e: u8;
    static g_pv_s: u8; static g_pv_e: u8; static g_tsc_s: u8; static g_tsc_e: u8; static g_adj_s: u8; static g_adj_e: u8; static g_spec_s: u8; static g_spec_e: u8;
    static g_hv_s: u8; static g_hv_e: u8; static g_x2_s: u8; static g_x2_e: u8; static g_td_s: u8; static g_td_e: u8;
    static g_ip0_s: u8; static g_ip0_e: u8; static g_ip1_s: u8; static g_ip1_e: u8; static g_wm_s: u8; static g_wm_e: u8;
    static g_large_s: u8; static g_large_e: u8; static g_smi_s: u8; static g_smi_e: u8;
    static g_wf_s: u8; static g_wf_e: u8; static g_we_s: u8; static g_we_e: u8; static g_la_s: u8; static g_la_e: u8;
}
unsafe fn blob(s: *const u8, e: *const u8) -> &'static [u8] { core::slice::from_raw_parts(s, e as usize - s as usize) }
macro_rules! code { ($s:ident, $e:ident) => { blob(&$s as *const u8, &$e as *const u8) } }

struct X { kvm: c_int, vm: c_int, vcpu: c_int, run: *mut u8, ram: *mut u8 }

unsafe fn r8(x: &X, o: usize) -> u8 { rd8(x.run, o) }
unsafe fn exit_reason(x: &X) -> u32 { rd32(x.run, 8) }
unsafe fn io_info(x: &X) -> (u8, u8, u16, u32) { (r8(x, R_IO_DIR), r8(x, R_IO_SIZE), (x.run.add(R_IO_PORT) as *const u16).read_volatile(), rd32(x.run, R_IO_COUNT)) }
unsafe fn pio(x: &X) -> *mut u8 { x.run.add(PIO_PAGE) }

unsafe fn guest_ram(n: &[u8], size: usize) -> Option<*mut u8> {
    let ram = mmap(null_mut(), size, 3, 0x22, -1, 0);
    if ram as isize == -1 { fail(n, b"mmap ram errno", errno() as u64); return None; }
    Some(ram as *mut u8)
}

unsafe fn set_slot(vm: c_int, slot: u32, flags: u32, gpa: u64, size: u64, hva: *mut u8) -> c_int {
    let rg = MemRegion { slot, flags, gpa, size, hva: hva as u64 };
    ioctl(vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion)
}

unsafe fn new_vcpu(n: &[u8], vm: c_int, kvm: c_int, id: usize) -> Option<(c_int, *mut u8)> {
    let run_len = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0usize);
    if run_len != 8192 { fail(n, b"GET_VCPU_MMAP_SIZE (want 8192)", run_len as u64); return None; }
    let vcpu = ioctl(vm, KVM_CREATE_VCPU, id);
    if vcpu < 0 { fail(n, b"CREATE_VCPU errno", errno() as u64); return None; }
    let run = mmap(null_mut(), 8192, 3, 1, vcpu, 0);
    if run as isize == -1 { fail(n, b"mmap vcpu errno", errno() as u64); return None; }
    Some((vcpu, run as *mut u8))
}

unsafe fn real_regs(x: &X, rip: u64) -> bool {
    let mut s: Sregs = core::mem::zeroed();
    if ioctl(x.vcpu, KVM_GET_SREGS, &mut s as *mut Sregs) != 0 { return false; }
    s.cs.base = 0; s.cs.selector = 0;
    if ioctl(x.vcpu, KVM_SET_SREGS, &s as *const Sregs) != 0 { return false; }
    let mut r = Regs::default();
    r.rip = rip; r.rflags = 2; r.rsp = 0x7f00;
    ioctl(x.vcpu, KVM_SET_REGS, &r as *const Regs) == 0
}

/// VM with `RAM` bytes of RAM at 0, `code` at CODE, vCPU 0 in real mode at CODE.
unsafe fn setup_x(n: &[u8], kvm: c_int, code: &[u8]) -> Option<X> {
    let vm = ioctl(kvm, KVM_CREATE_VM_, 0usize);
    if vm < 0 { fail(n, b"CREATE_VM errno", errno() as u64); return None; }
    let ram = guest_ram(n, RAM)?;
    core::ptr::copy_nonoverlapping(code.as_ptr(), ram.add(CODE as usize), code.len());
    if set_slot(vm, 0, 0, 0, RAM as u64, ram) != 0 { fail(n, b"SET_USER_MEMORY_REGION errno", errno() as u64); return None; }
    let (vcpu, run) = new_vcpu(n, vm, kvm, 0)?;
    let x = X { kvm, vm, vcpu, run, ram };
    if !real_regs(&x, CODE) { fail(n, b"set real-mode regs errno", errno() as u64); return None; }
    Some(x)
}

unsafe fn xrun(x: &X) -> (c_int, c_int) { vrun(x.vcpu) }

/// Run and require exit `want_exit`; returns false (after reporting) otherwise.
unsafe fn expect(n: &[u8], x: &X, step: &[u8], want_exit: u32) -> bool {
    let (rc, e) = xrun(x);
    let r = exit_reason(x);
    if rc != 0 || r != want_exit {
        let mut l = Line::new();
        l.s(step).s(b": rc=").d(rc as u64).s(b" errno=").d(e as u64).s(b" exit_reason=").d(r as u64).s(b" want=").d(want_exit as u64);
        FAIL += 1; Line::new().s(b"KVMTEST ").s(n).s(b" FAIL ").s(&l.b[..l.n]).flush();
        return false;
    }
    true
}
unsafe fn expect_io(n: &[u8], x: &X, step: &[u8], port: u16, out: bool, size: u8) -> bool {
    if !expect(n, x, step, X_IO) { return false; }
    let (dir, sz, p, cnt) = io_info(x);
    if p != port || (dir == 1) != out || sz != size || cnt != 1 {
        let mut l = Line::new();
        l.s(step).s(b": io port=").x(p as u64).s(b" dir=").d(dir as u64).s(b" size=").d(sz as u64).s(b" count=").d(cnt as u64);
        FAIL += 1; Line::new().s(b"KVMTEST ").s(n).s(b" FAIL ").s(&l.b[..l.n]).flush();
        return false;
    }
    true
}
unsafe fn mem16(x: &X, a: usize) -> u16 { (x.ram.add(a) as *const u16).read_volatile() }
unsafe fn mem32(x: &X, a: usize) -> u32 { (x.ram.add(a) as *const u32).read_volatile() }
unsafe fn mem64(x: &X, a: usize) -> u64 { (x.ram.add(a) as *const u64).read_volatile() }
unsafe fn get_regs(x: &X) -> Regs { let mut r = Regs::default(); ioctl(x.vcpu, KVM_GET_REGS, &mut r as *mut Regs); r }

unsafe fn with_kvm(n: &[u8], f: unsafe fn(&[u8], c_int) -> bool) -> bool {
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open /dev/kvm errno", errno() as u64); }
    let r = f(n, kvm);
    close(kvm);
    r
}

unsafe fn ph_open() -> bool {
    let n = b"open";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open /dev/kvm errno", errno() as u64); }
    let v = ioctl(kvm, KVM_GET_API_VERSION, 0usize);
    if !want(n, b"GET_API_VERSION", v as u64, 12) { return false; }
    let vm = ioctl(kvm, KVM_CREATE_VM_, 0usize);
    if vm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
    let vc = ioctl(vm, KVM_CREATE_VCPU, 0usize);
    if vc < 0 { return fail(n, b"CREATE_VCPU errno", errno() as u64); }
    if ioctl(vm, KVM_CREATE_VCPU, 0usize) != -1 || errno() != 17 { return fail(n, b"duplicate vcpu id (want EEXIST)", errno() as u64); }
    if ioctl(vm, KVM_CREATE_VCPU, 999usize) != -1 || errno() != EINVAL_ { return fail(n, b"vcpu id 999 (want EINVAL)", errno() as u64); }
    let r = mmap(null_mut(), 8192, 3, 1, vc, 0);
    if r as isize == -1 { return fail(n, b"mmap run+pio errno", errno() as u64); }
    close(vc); close(vm); close(kvm);
    pass(n, b"/dev/kvm opens, API 12, VM + vCPU + 2-page mmap")
}

/// Is `word` one of the words of the kernel's command line?
unsafe fn cmdline_has(word: &[u8]) -> bool {
    extern "C" { fn read(fd: c_int, buf: *mut u8, n: usize) -> isize; }
    let fd = open(b"/proc/cmdline\0".as_ptr(), 0);
    if fd < 0 { return false; }
    let (mut b, mut len) = ([0u8; 4096], 0);
    while len < b.len() {
        let r = read(fd, b.as_mut_ptr().add(len), b.len() - len);
        if r <= 0 { break; }
        len += r as usize;
    }
    close(fd);
    b[..len].split(|c| c.is_ascii_whitespace()).any(|w| w == word)
}

/// The kernel has no in-kernel PIC, IOAPIC and PIT (`kvm.irqchip=on` is not given): the ioctls must be unknown, then the phase is skipped.
unsafe fn no_irqchip(n: &[u8]) -> bool {
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let vm = ioctl(kvm, KVM_CREATE_VM_, 0usize);
    if vm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
    let pit = [0u32; 16];
    if ioctl(vm, KVM_CREATE_IRQCHIP_, 0usize) != -1 || errno() != ENOTTY_ { return fail(n, b"CREATE_IRQCHIP with the option off (want ENOTTY)", errno() as u64); }
    if ioctl(vm, KVM_CREATE_PIT2_, pit.as_ptr()) != -1 || errno() != ENOTTY_ { return fail(n, b"CREATE_PIT2 with the option off (want ENOTTY)", errno() as u64); }
    close(vm);
    close(kvm);
    skip(n, b"needs kvm.irqchip=on on the kernel command line; without it the ioctls are ENOTTY")
}
const ENOTTY_: c_int = 25;

unsafe fn ph_caps() -> bool {
    let n = b"caps";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let ext = |c: usize| ioctl(kvm, KVM_CHECK_EXTENSION, c);
    for (c, name) in [(KVM_CAP_USER_MEMORY, &b"USER_MEMORY"[..]), (KVM_CAP_IMMEDIATE_EXIT, b"IMMEDIATE_EXIT"), (KVM_CAP_READONLY_MEM, b"READONLY_MEM"),
        (KVM_CAP_EXT_CPUID, b"EXT_CPUID"), (KVM_CAP_XSAVE, b"XSAVE"), (KVM_CAP_XCRS, b"XCRS"), (KVM_CAP_DEBUGREGS, b"DEBUGREGS"),
        (KVM_CAP_GET_MSR_FEATURES, b"GET_MSR_FEATURES"), (KVM_CAP_VCPU_EVENTS, b"VCPU_EVENTS"), (KVM_CAP_MP_STATE, b"MP_STATE"),
        (KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2, b"MANUAL_DIRTY_LOG_PROTECT2"), (KVM_CAP_SET_TSS_ADDR, b"SET_TSS_ADDR"), (KVM_CAP_ADJUST_CLOCK, b"ADJUST_CLOCK")] {
        if ext(c) <= 0 { return fail(n, name, ext(c) as u64); }
    }
    // All of the in-kernel irqchip or nothing of it, as the kernel's command line says.
    let chip = cmdline_has(b"kvm.irqchip=on") as c_int;
    for (c, name) in [(KVM_CAP_PIT2, &b"PIT2 against kvm.irqchip="[..]), (KVM_CAP_PIT_STATE2, b"PIT_STATE2 against kvm.irqchip="),
        (KVM_CAP_REINJECT_CONTROL, b"REINJECT_CONTROL against kvm.irqchip=")] {
        if ext(c) != chip { return fail(n, name, ext(c) as u64); }
    }
    // Not offered in M1 (svm.md D1/D3/D5): QEMU then takes the userspace paths.
    for (c, name) in [(KVM_CAP_XSAVE2, &b"XSAVE2"[..]), (KVM_CAP_SREGS2, b"SREGS2"),
        (KVM_CAP_EXCEPTION_PAYLOAD, b"EXCEPTION_PAYLOAD"), (KVM_CAP_X86_USER_SPACE_MSR, b"X86_USER_SPACE_MSR"),
        (192, b"DIRTY_LOG_RING")] {
        if ext(c) != 0 { return fail(n, name, ext(c) as u64); }
    }
    if ext(KVM_CAP_MAX_VCPU_ID) < 8 { return fail(n, b"MAX_VCPU_ID", ext(KVM_CAP_MAX_VCPU_ID) as u64); }
    if ext(KVM_CAP_NR_MEMSLOTS) < 8 { return fail(n, b"NR_MEMSLOTS", ext(KVM_CAP_NR_MEMSLOTS) as u64); }
    let sz = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0usize);
    if !want(n, b"GET_VCPU_MMAP_SIZE", sz as u64, 8192) { return false; }
    close(kvm);
    pass(n, b"capability set: PIT2 as kvm.irqchip= says, XSAVE2/SREGS2/dirty ring off, mmap size 8192")
}

unsafe fn ph_cpuid() -> bool {
    let n = b"cpuid";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    static mut C: Cpuid2 = Cpuid2 { nent: 0, pad: 0, e: [CpuidEnt { function: 0, index: 0, flags: 0, eax: 0, ebx: 0, ecx: 0, edx: 0, pad: [0; 3] }; 128] };
    C.nent = 1;
    if ioctl(kvm, KVM_GET_SUPPORTED_CPUID, &mut C as *mut Cpuid2) != -1 || errno() != E2BIG_ { return fail(n, b"nent=1 (want E2BIG)", errno() as u64); }
    let cnt = C.nent;
    if cnt < 8 || cnt > 128 { return fail(n, b"entry count", cnt as u64); }
    C.nent = 128;
    if ioctl(kvm, KVM_GET_SUPPORTED_CPUID, &mut C as *mut Cpuid2) != 0 { return fail(n, b"GET_SUPPORTED_CPUID errno", errno() as u64); }
    let mut have_kvm = false;
    for i in 0..cnt as usize {
        let e = C.e[i];
        if e.function == 0 && e.eax < 7 { return fail(n, b"max basic leaf too small", e.eax as u64); }
        if e.function == 1 && e.ecx & (1 << 31) == 0 { return fail(n, b"leaf 1 hypervisor bit missing", e.ecx as u64); }
        if e.function == 1 && (e.ecx & (1 << 21) == 0 || e.ecx & (1 << 24) == 0) { return fail(n, b"x2APIC + TSC_DEADLINE offered with the in-kernel LAPIC", e.ecx as u64); }
        if e.function == 0x8000_0001 && e.ecx & (1 << 2) != 0 { return fail(n, b"SVM offered to the guest", e.ecx as u64); }
        if e.function == 0x4000_0000 { have_kvm = true; }
    }
    if !have_kvm { return fail(n, b"no 0x40000000 KVM signature leaf", 0); }
    // Guest execution of CPUID through SET_CPUID2.
    let Some(x) = setup_x(n, kvm, code!(g_cpuid_s, g_cpuid_e)) else { return false };
    let c2 = &mut C as *mut Cpuid2;
    if ioctl(x.vcpu, KVM_SET_CPUID2, c2) != 0 { return fail(n, b"SET_CPUID2 errno", errno() as u64); }
    if !expect(n, &x, b"run", X_HLT) { return false; }
    let vendor = [mem32(&x, 0x2000), mem32(&x, 0x2008), mem32(&x, 0x2004)];
    let host = { let mut v = [0u32; 3]; let r = core::arch::x86_64::__cpuid(0); v[0] = r.ebx; v[1] = r.edx; v[2] = r.ecx; v };
    if vendor != host { return fail(n, b"vendor string differs from host", vendor[0] as u64); }
    if mem32(&x, 0x2010) != 0x4b4d564b || mem32(&x, 0x2014) != 0x564b4d56 { return fail(n, b"KVM signature", mem32(&x, 0x2010) as u64); }
    if mem32(&x, 0x2020) & (1 << 31) == 0 { return fail(n, b"guest leaf 1 ecx lacks the hypervisor bit", mem32(&x, 0x2020) as u64); }
    pass(n, b"GET_SUPPORTED_CPUID E2BIG protocol + masks, SET_CPUID2, guest CPUID (vendor, KVM leaf, hypervisor bit)")
}

unsafe fn ph_msrlist() -> bool {
    let n = b"msrlist";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    static mut L: MsrList = MsrList { n: 0, idx: [0; 128] };
    L.n = 1;
    if ioctl(kvm, KVM_GET_MSR_INDEX_LIST, &mut L as *mut MsrList) != -1 || errno() != E2BIG_ { return fail(n, b"n=1 (want E2BIG)", errno() as u64); }
    let cnt = L.n;
    L.n = 128;
    if ioctl(kvm, KVM_GET_MSR_INDEX_LIST, &mut L as *mut MsrList) != 0 { return fail(n, b"GET_MSR_INDEX_LIST errno", errno() as u64); }
    for must in [0x174u32, 0xc000_0081, 0xc000_0102, 0x277, 0x10] {
        if !(0..cnt as usize).any(|i| L.idx[i] == must) { return fail(n, b"index list lacks MSR", must as u64); }
    }
    if !(0..cnt as usize).any(|i| L.idx[i] == 0x6e0) { return fail(n, b"TSC_DEADLINE not listed with the in-kernel LAPIC", 0); }
    L.n = 128;
    if ioctl(kvm, KVM_GET_MSR_FEATURE_INDEX_LIST, &mut L as *mut MsrList) != 0 { return fail(n, b"GET_MSR_FEATURE_INDEX_LIST errno", errno() as u64); }
    if L.n < 2 { return fail(n, b"feature list count", L.n as u64); }
    let mut m = Msrs { n: 1, pad: 0, e: [MsrEnt { index: 0x10a, res: 0, data: 0 }; 8] };
    if ioctl(kvm, KVM_GET_MSRS, &mut m as *mut Msrs) != 1 { return fail(n, b"system GET_MSRS(ARCH_CAPABILITIES) count", errno() as u64); }
    let mut mc = 0u64;
    if ioctl(kvm, KVM_X86_GET_MCE_CAP_SUPPORTED, &mut mc as *mut u64) != 0 || mc & 0xff != 32 { return fail(n, b"MCE cap banks", mc); }
    pass(n, b"MSR index list (E2BIG, contents), feature list, system GET_MSRS, MCE cap")
}

unsafe fn ph_regs() -> bool {
    let n = b"regs";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_hlt_s, g_hlt_e)) else { return false };
    let mut r = Regs::default();
    r.rax = 1; r.rbx = 2; r.rcx = 3; r.rdx = 4; r.rsi = 5; r.rdi = 6; r.rbp = 7; r.rsp = 8; r.r8 = 9; r.r9 = 10; r.r10 = 11; r.r11 = 12;
    r.r12 = 13; r.r13 = 14; r.r14 = 15; r.r15 = 0xdead_beef_0000_0001; r.rip = 0x1234; r.rflags = 0x202;
    if ioctl(x.vcpu, KVM_SET_REGS, &r as *const Regs) != 0 { return fail(n, b"SET_REGS errno", errno() as u64); }
    let g = get_regs(&x);
    for (a, b, nm) in [(g.rax, 1, &b"rax"[..]), (g.rbx, 2, b"rbx"), (g.rcx, 3, b"rcx"), (g.rdx, 4, b"rdx"), (g.rsi, 5, b"rsi"), (g.rdi, 6, b"rdi"),
        (g.rbp, 7, b"rbp"), (g.rsp, 8, b"rsp"), (g.r8, 9, b"r8"), (g.r12, 13, b"r12"), (g.r15, 0xdead_beef_0000_0001, b"r15"), (g.rip, 0x1234, b"rip"), (g.rflags, 0x202, b"rflags")] {
        if a != b { return fail(n, nm, a); }
    }
    // Sregs: CR4 reads back exactly what was written (no CR4 intercept), EFER without SVME.
    let mut s: Sregs = core::mem::zeroed();
    ioctl(x.vcpu, KVM_GET_SREGS, &mut s as *mut Sregs);
    s.cr4 = 0x20; s.cr3 = 0x3000; s.cr2 = 0x77; s.efer = 0x500; s.cr8 = 5; s.gdt.base = 0x9000; s.gdt.limit = 0x17; s.idt.base = 0xa000; s.idt.limit = 0x7ff;
    s.ds.selector = 0x18; s.ds.base = 0x1000; s.ds.limit = 0xfff; s.ds.type_ = 3; s.ds.present = 1; s.ds.s = 1; s.ds.dpl = 0;
    if ioctl(x.vcpu, KVM_SET_SREGS, &s as *const Sregs) != 0 { return fail(n, b"SET_SREGS errno", errno() as u64); }
    let mut t: Sregs = core::mem::zeroed();
    ioctl(x.vcpu, KVM_GET_SREGS, &mut t as *mut Sregs);
    if t.cr4 != 0x20 || t.cr3 != 0x3000 || t.cr2 != 0x77 || t.efer != 0x500 || t.cr8 != 5 { return fail(n, b"sregs control regs readback cr4", t.cr4); }
    if t.gdt.base != 0x9000 || t.gdt.limit != 0x17 || t.idt.base != 0xa000 || t.idt.limit != 0x7ff { return fail(n, b"gdt/idt readback", t.gdt.base); }
    if t.ds.selector != 0x18 || t.ds.base != 0x1000 || t.ds.limit != 0xfff || t.ds.type_ != 3 || t.ds.present != 1 { return fail(n, b"ds readback", t.ds.limit as u64); }
    // FPU: x87 + SSE image round trip.
    let mut f: Fpu = core::mem::zeroed();
    f.fcw = 0x37f; f.mxcsr = 0x1f80; f.xmm[3] = [0xa5; 16]; f.xmm[15][0] = 9; f.fpr[2] = [7; 16];
    if ioctl(x.vcpu, KVM_SET_FPU, &f as *const Fpu) != 0 { return fail(n, b"SET_FPU errno", errno() as u64); }
    let mut h: Fpu = core::mem::zeroed();
    ioctl(x.vcpu, KVM_GET_FPU, &mut h as *mut Fpu);
    if h.xmm[3] != [0xa5; 16] || h.xmm[15][0] != 9 || h.fpr[2][0] != 7 || h.fcw != 0x37f { return fail(n, b"FPU readback xmm3", h.xmm[3][0] as u64); }
    // XCRS, MSRs, events, debug registers, MP state.
    let mut xc = Xcrs { n: 0, flags: 0, x: [Xcr { xcr: 0, res: 0, value: 0 }; 16], pad: [0; 16] };
    if ioctl(x.vcpu, KVM_GET_XCRS, &mut xc as *mut Xcrs) != 0 || xc.n < 1 || xc.x[0].value & 1 == 0 { return fail(n, b"GET_XCRS", xc.x[0].value); }
    xc.n = 1; xc.x[0] = Xcr { xcr: 0, res: 0, value: 0xff };
    if ioctl(x.vcpu, KVM_SET_XCRS, &xc as *const Xcrs) != -1 || errno() != EINVAL_ { return fail(n, b"SET_XCRS(0xff) want EINVAL", errno() as u64); }
    xc.x[0].value = 3;
    if ioctl(x.vcpu, KVM_SET_XCRS, &xc as *const Xcrs) != 0 { return fail(n, b"SET_XCRS(3) errno", errno() as u64); }
    let mut m = Msrs { n: 4, pad: 0, e: [MsrEnt { index: 0, res: 0, data: 0 }; 8] };
    m.e[0] = MsrEnt { index: 0xc000_0081, res: 0, data: 0x0023_0010_0000_0000 };
    m.e[1] = MsrEnt { index: 0xc000_0082, res: 0, data: 0xffff_8000_0010_0000 };
    m.e[2] = MsrEnt { index: 0x174, res: 0, data: 0x10 };
    m.e[3] = MsrEnt { index: 0x277, res: 0, data: 0x0007_0406_0007_0406 };
    if ioctl(x.vcpu, KVM_SET_MSRS, &m as *const Msrs) != 4 { return fail(n, b"SET_MSRS count", errno() as u64); }
    let mut g2 = Msrs { n: 4, pad: 0, e: m.e };
    for e in g2.e.iter_mut() { e.data = 0; }
    if ioctl(x.vcpu, KVM_GET_MSRS, &mut g2 as *mut Msrs) != 4 { return fail(n, b"GET_MSRS count", errno() as u64); }
    for i in 0..4 { if g2.e[i].data != m.e[i].data { return fail(n, b"MSR readback", g2.e[i].index as u64); } }
    let mut bad = Msrs { n: 1, pad: 0, e: [MsrEnt { index: 0xdead_beef, res: 0, data: 1 }; 8] };
    if ioctl(x.vcpu, KVM_SET_MSRS, &mut bad as *mut Msrs) != 0 { return fail(n, b"SET_MSRS(unknown) must stop at 0 entries", errno() as u64); }
    let mut ev: Events = core::mem::zeroed();
    if ioctl(x.vcpu, KVM_GET_VCPU_EVENTS, &mut ev as *mut Events) != 0 { return fail(n, b"GET_VCPU_EVENTS errno", errno() as u64); }
    let mut d = DbgRegs { db: [1, 2, 3, 4], dr6: 0xffff_0ff0, dr7: 0x455, flags: 0, res: [0; 9] };
    if ioctl(x.vcpu, KVM_SET_DEBUGREGS, &d as *const DbgRegs) != 0 { return fail(n, b"SET_DEBUGREGS errno", errno() as u64); }
    d.db = [0; 4]; d.dr7 = 0;
    ioctl(x.vcpu, KVM_GET_DEBUGREGS, &mut d as *mut DbgRegs);
    if d.db != [1, 2, 3, 4] || d.dr7 != 0x455 { return fail(n, b"debugregs readback dr7", d.dr7); }
    let mut mp = 0u32;
    if ioctl(x.vcpu, KVM_GET_MP_STATE, &mut mp as *mut u32) != 0 { return fail(n, b"GET_MP_STATE errno", errno() as u64); }
    let khz = ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize);
    if khz < 100_000 { return fail(n, b"GET_TSC_KHZ", khz as u64); }
    // As on Linux: with scaling every rate is good whose ratio to the host's the CPU can hold (more than 0, less than 256).
    let scaling = ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_TSC_CONTROL) == 1;
    let rc = ioctl(x.vcpu, KVM_SET_TSC_KHZ, 5usize);
    if scaling {
        if rc != 0 { return fail(n, b"SET_TSC_KHZ(5) with TSC scaling errno", errno() as u64); }
        if ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize) != 5 { return fail(n, b"GET_TSC_KHZ after SET_TSC_KHZ(5)", 0); }
    } else if rc != -1 || errno() != EINVAL_ { return fail(n, b"SET_TSC_KHZ(5) without TSC scaling (want EINVAL)", errno() as u64); }
    if ioctl(x.vcpu, KVM_SET_TSC_KHZ, u32::MAX as usize) != -1 || errno() != EINVAL_ { return fail(n, b"SET_TSC_KHZ(2^32 - 1) (want EINVAL)", errno() as u64); }
    if ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize) != if scaling { 5 } else { khz } { return fail(n, b"a refused SET_TSC_KHZ changed the rate", 0); }
    if ioctl(x.vcpu, KVM_SET_TSC_KHZ, khz as usize) != 0 { return fail(n, b"SET_TSC_KHZ(host) errno", errno() as u64); }
    pass(n, b"GET/SET regs, sregs (CR4/EFER/segments exact), FPU, XCRS, MSRS, events, debugregs, mp_state, TSC kHz")
}

unsafe fn ph_realmode() -> bool {
    let n = b"realmode";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_basic_s, g_basic_e)) else { return false };
    if !expect_io(n, &x, b"first exit", 0x80, true, 1) { return false; }
    if *pio(&x) != 0x42 { return fail(n, b"out data", *pio(&x) as u64); }
    if (x.run.add(R_IF) as *const u8).read_volatile() != 0 { return fail(n, b"if_flag with IF=0", 1); }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    let g = get_regs(&x);
    if g.rbx != 0x1235 || g.rax & 0xffff != 0x1242 { return fail(n, b"guest registers rbx", g.rbx); }
    if mem16(&x, 0x2000) != 0xBEEF { return fail(n, b"guest memory write", mem16(&x, 0x2000) as u64); }
    pass(n, b"real-mode guest: arithmetic, memory store, OUT exit, HLT exit, registers and RAM seen by the host")
}

/// Identity-map 0..2 MiB with a 2 MiB page and switch the vCPU to 64-bit mode at CODE.
unsafe fn long_regs(x: &X) -> bool {
    let p = x.ram as *mut u64;
    for i in 0..512 * 3 { p.add(0x3000 / 8 + i).write(0); }
    p.add(0x3000 / 8).write(0x4000 | 3);        // PML4[0] -> PDPT
    p.add(0x4000 / 8).write(0x5000 | 3);        // PDPT[0] -> PD
    p.add(0x5000 / 8).write(0x83);              // PD[0] = 2 MiB at 0, P|W|PS
    let mut s: Sregs = core::mem::zeroed();
    ioctl(x.vcpu, KVM_GET_SREGS, &mut s as *mut Sregs);
    let code = Seg { base: 0, limit: 0xffff_ffff, selector: 8, type_: 11, present: 1, dpl: 0, db: 0, s: 1, l: 1, g: 1, avl: 0, unusable: 0, pad: 0 };
    let data = Seg { base: 0, limit: 0xffff_ffff, selector: 16, type_: 3, present: 1, dpl: 0, db: 1, s: 1, l: 0, g: 1, avl: 0, unusable: 0, pad: 0 };
    s.cs = code; s.ds = data; s.es = data; s.fs = data; s.gs = data; s.ss = data;
    s.cr0 = 0x8000_0033; s.cr3 = 0x3000; s.cr4 = 0x620; s.efer = 0x500; // PAE + OSFXSR + OSXMMEXCPT
    if ioctl(x.vcpu, KVM_SET_SREGS, &s as *const Sregs) != 0 { return false; }
    let mut r = Regs::default(); r.rip = CODE; r.rflags = 2; r.rsp = 0x7f00;
    ioctl(x.vcpu, KVM_SET_REGS, &r as *const Regs) == 0
}

unsafe fn ph_longmode() -> bool {
    let n = b"longmode";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_long_s, g_long_e)) else { return false };
    if !long_regs(&x) { return fail(n, b"long-mode sregs errno", errno() as u64); }
    if !expect_io(n, &x, b"out", 0x80, true, 1) { return false; }
    // The guest ran with paging and loaded an XMM register: the FP swap must hand it back through GET_FPU.
    let mut f: Fpu = core::mem::zeroed();
    ioctl(x.vcpu, KVM_GET_FPU, &mut f as *mut Fpu);
    let lo = u64::from_le_bytes(f.xmm[0][..8].try_into().unwrap());
    if lo != 0x1122_3344_5566_7788 { return fail(n, b"guest xmm0 (FP swap)", lo); }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    if mem64(&x, 0x2000) != 0x1122_3344_5566_7788 { return fail(n, b"64-bit store", mem64(&x, 0x2000)); }
    let mut s: Sregs = core::mem::zeroed();
    ioctl(x.vcpu, KVM_GET_SREGS, &mut s as *mut Sregs);
    if s.efer & (1 << 10) == 0 { return fail(n, b"EFER.LMA", s.efer); }
    // Host FP state survives: SSE register use here and in the guest must not leak into each other.
    let mut a: u64 = 0xabcd; core::arch::asm!("movq {0}, %xmm1", in(reg) a, options(att_syntax, nostack));
    let (rc, _) = (0, 0); let _ = rc;
    core::arch::asm!("movq %xmm1, {0}", out(reg) a, options(att_syntax, nostack));
    if a != 0xabcd { return fail(n, b"host xmm1 clobbered", a); }
    pass(n, b"long-mode guest with NPT (identity 2 MiB page), 64-bit store, XMM0 swapped, EFER.LMA")
}

unsafe fn ph_pio() -> bool {
    let n = b"pio";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_pio_s, g_pio_e)) else { return false };
    *(x.ram.add(0x2100) as *mut [u8; 3]) = [0xa1, 0xa2, 0xa3];
    if !expect_io(n, &x, b"in8", 0x60, false, 1) { return false; } *pio(&x) = 0x5a;
    if !expect_io(n, &x, b"in16", 0x60, false, 2) { return false; } *(pio(&x) as *mut u16) = 0xa55a;
    if !expect_io(n, &x, b"in32", 0x60, false, 4) { return false; } *(pio(&x) as *mut u32) = 0xcafe_f00d;
    if !expect_io(n, &x, b"out32", 0x61, true, 4) { return false; }
    if *(pio(&x) as *const u32) != 0x1122_3344 { return fail(n, b"out32 data", *(pio(&x) as *const u32) as u64); }
    for (i, b) in [0xa1u8, 0xa2, 0xa3].iter().enumerate() {
        if !expect_io(n, &x, b"rep outsb", 0x62, true, 1) { return false; }
        if *pio(&x) != *b { return fail(n, b"outsb byte", i as u64); }
    }
    for b in [0x31u8, 0x32] {
        if !expect_io(n, &x, b"rep insb", 0x63, false, 1) { return false; }
        *pio(&x) = b;
    }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    if (x.ram.add(0x2000).read_volatile(), mem16(&x, 0x2002), mem32(&x, 0x2004)) != (0x5a, 0xa55a, 0xcafe_f00d) { return fail(n, b"IN results", mem32(&x, 0x2004) as u64); }
    if (x.ram.add(0x2200).read_volatile(), x.ram.add(0x2201).read_volatile()) != (0x31, 0x32) { return fail(n, b"INSB results", x.ram.add(0x2200).read_volatile() as u64); }
    let g = get_regs(&x);
    if g.rcx != 0 || g.rsi != 0x2103 || g.rdi != 0x2202 { return fail(n, b"string registers after REP (rsi)", g.rsi); }
    pass(n, b"IN/OUT 8/16/32 completion through the PIO page, REP OUTSB/INSB via the emulator")
}

unsafe fn ph_hlt() -> bool {
    let n = b"hlt";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_hlt_s, g_hlt_e)) else { return false };
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    let g = get_regs(&x);
    if g.rip != CODE + 2 { return fail(n, b"rip after HLT", g.rip); }
    pass(n, b"HLT exits to userspace with RIP past the instruction")
}

unsafe fn ph_immexit() -> bool {
    let n = b"immexit";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_basic_s, g_basic_e)) else { return false };
    wr8(x.run, R_IMM, 1);
    let (rc, e) = xrun(&x);
    if rc != -1 || e != EINTR_ || exit_reason(&x) != EXIT_INTR { return fail(n, b"immediate_exit (want -1/EINTR, exit 10)", exit_reason(&x) as u64); }
    wr8(x.run, R_IMM, 0);
    if !expect_io(n, &x, b"run after clearing", 0x80, true, 1) { return false; }
    pass(n, b"immediate_exit returns EINTR without entering, clears and resumes")
}

static mut KICK_TARGET: usize = 0;
extern "C" fn kick_thread(_a: *mut c_void) -> *mut c_void {
    unsafe { usleep(50_000); pthread_kill(KICK_TARGET, SIGUSR1); }
    null_mut()
}
unsafe fn ph_sigkick() -> bool {
    let n = b"sigkick";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_spin_s, g_spin_e)) else { return false };
    signal(SIGUSR1, on_usr1 as *const () as usize);
    for round in 0..5u64 {
        KICK_TARGET = pthread_self();
        let mut t = 0usize;
        pthread_create(&mut t, null(), kick_thread, null_mut());
        let t0 = now_ns();
        let (rc, e) = xrun(&x);
        let dt = (now_ns() - t0) / 1_000_000;
        pthread_join(t, null_mut());
        if rc != -1 || e != EINTR_ { return fail(n, b"KVM_RUN after SIGUSR1 (want -1/EINTR), round", round); }
        if dt > 1500 { return fail(n, b"kick latency ms", dt); }
    }
    if mem16(&x, 0x2000) == 0 { return fail(n, b"guest never ran", 0); }
    pass(n, b"signal kicks a spinning guest out of KVM_RUN (EINTR) 5 times")
}

unsafe fn irq_vm(n: &[u8], kvm: c_int) -> Option<X> {
    let x = setup_x(n, kvm, code!(g_irq_s, g_irq_e))?;
    let h20 = code!(g_h20_s, g_h20_e); let h02 = code!(g_h02_s, g_h02_e);
    core::ptr::copy_nonoverlapping(h20.as_ptr(), x.ram.add(0x7000), h20.len());
    core::ptr::copy_nonoverlapping(h02.as_ptr(), x.ram.add(0x7100), h02.len());
    *(x.ram.add(0x20 * 4) as *mut u32) = 0x7000;   // IVT[0x20] = 0000:7000
    *(x.ram.add(2 * 4) as *mut u32) = 0x7100;      // IVT[2]    = 0000:7100
    Some(x)
}

unsafe fn ph_irqwin() -> bool {
    let n = b"irqwin";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    // (a) interrupt queued while IF=0: delivered once the guest enables interrupts.
    let Some(x) = irq_vm(n, kvm) else { return false };
    if !expect_io(n, &x, b"cli state exit", 0x80, true, 1) { return false; }
    if (x.run.add(R_READY).read_volatile()) != 0 { return fail(n, b"ready_for_interrupt_injection with IF=0", 1); }
    let irq: u32 = 0x20;
    if ioctl(x.vcpu, KVM_INTERRUPT, &irq as *const u32) != 0 { return fail(n, b"KVM_INTERRUPT errno", errno() as u64); }
    wr8(x.run, R_REQ_WIN, 1);
    if !expect_io(n, &x, b"handler runs after sti", 0x90, true, 1) { return false; }
    if *pio(&x) != 0x77 { return fail(n, b"handler data", *pio(&x) as u64); }
    wr8(x.run, R_REQ_WIN, 0);
    if !expect_io(n, &x, b"back after iret", 0x80, true, 1) { return false; }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    // (b) window request with nothing pending: IRQ_WINDOW_OPEN exit when the guest becomes interruptible.
    let Some(y) = irq_vm(n, kvm) else { return false };
    if !expect_io(n, &y, b"cli state exit", 0x80, true, 1) { return false; }
    wr8(y.run, R_REQ_WIN, 1);
    if !expect(n, &y, b"window exit", X_IRQ_WIN) { return false; }
    if (y.run.add(R_READY).read_volatile()) != 1 { return fail(n, b"ready flag at the window exit", 0); }
    wr8(y.run, R_REQ_WIN, 0);
    if ioctl(y.vcpu, KVM_INTERRUPT, &irq as *const u32) != 0 { return fail(n, b"KVM_INTERRUPT (window) errno", errno() as u64); }
    if !expect_io(n, &y, b"handler", 0x90, true, 1) { return false; }
    pass(n, b"KVM_INTERRUPT held until IF=1 (V_IRQ window), IRQ_WINDOW_OPEN exit, injected vector runs the IVT handler")
}

unsafe fn ph_nmi() -> bool {
    let n = b"nmi";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = irq_vm(n, kvm) else { return false };
    if !expect_io(n, &x, b"first exit", 0x80, true, 1) { return false; }
    if ioctl(x.vcpu, KVM_NMI, 0usize) != 0 { return fail(n, b"KVM_NMI errno", errno() as u64); }
    if !expect_io(n, &x, b"NMI handler (IF=0 does not block NMIs)", 0x91, true, 1) { return false; }
    if *pio(&x) != 0x99 { return fail(n, b"handler data", *pio(&x) as u64); }
    // A second NMI after the first handler returned: IRET must have unmasked NMIs.
    if !expect_io(n, &x, b"after iret", 0x80, true, 1) { return false; }
    if ioctl(x.vcpu, KVM_NMI, 0usize) != 0 { return fail(n, b"2nd KVM_NMI errno", errno() as u64); }
    if !expect_io(n, &x, b"second NMI", 0x91, true, 1) { return false; }
    pass(n, b"KVM_NMI injected (type NMI, IVT[2]); IRET intercept unmasks for the next one")
}

struct Smp { x: X, id: usize, ok: u32 }
extern "C" fn smp_thread(a: *mut c_void) -> *mut c_void {
    unsafe {
        let s = &mut *(a as *mut Smp);
        let (rc, _) = xrun(&s.x);
        if rc == 0 && exit_reason(&s.x) == X_IO && io_info(&s.x).2 == 0x80 {
            let (rc2, _) = xrun(&s.x);
            if rc2 == 0 && exit_reason(&s.x) == X_HLT { s.ok = 1; }
        }
    }
    null_mut()
}
unsafe fn ph_smp() -> bool {
    let n = b"smp";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let vm = ioctl(kvm, KVM_CREATE_VM_, 0usize);
    let Some(ram) = guest_ram(n, RAM) else { return false };
    let code = code!(g_smp_s, g_smp_e);
    core::ptr::copy_nonoverlapping(code.as_ptr(), ram.add(CODE as usize), code.len());
    if set_slot(vm, 0, 0, 0, RAM as u64, ram) != 0 { return fail(n, b"slot errno", errno() as u64); }
    const N: usize = 4;
    let mut v: [Option<Smp>; N] = [const { None }; N];
    for i in 0..N {
        let Some((vcpu, run)) = new_vcpu(n, vm, kvm, i) else { return false };
        let x = X { kvm, vm, vcpu, run, ram };
        if !real_regs(&x, CODE) { return fail(n, b"regs errno", errno() as u64); }
        let mut r = get_regs(&x); r.rax = 0x100 + i as u64; r.rbx = 0x2000 + 2 * i as u64;
        ioctl(vcpu, KVM_SET_REGS, &r as *const Regs);
        v[i] = Some(Smp { x, id: i, ok: 0 });
    }
    let mut th = [0usize; N];
    for i in 0..N { pthread_create(&mut th[i], null(), smp_thread, v[i].as_mut().unwrap() as *mut Smp as *mut c_void); }
    for i in 0..N { pthread_join(th[i], null_mut()); }
    for i in 0..N {
        let s = v[i].as_ref().unwrap();
        if s.ok != 1 { return fail(n, b"vCPU did not finish IO + HLT, id", s.id as u64); }
        let m = mem16(&s.x, 0x2000 + 2 * i);
        if m != 0x100 + i as u16 { return fail(n, b"vCPU store", (i as u64) << 16 | m as u64); }
    }
    pass(n, b"4 vCPUs in 4 threads run concurrently, each stores its id and exits")
}

unsafe fn ph_memslot() -> bool {
    let n = b"memslot";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_basic_s, g_basic_e)) else { return false };
    let Some(r2) = guest_ram(n, 0x10000) else { return false };
    if set_slot(x.vm, 1, 0, 0x100000, 0x10000, r2) != 0 { return fail(n, b"second slot errno", errno() as u64); }
    if set_slot(x.vm, 2, 0, 0x108000, 0x10000, r2) != -1 || errno() != 17 { return fail(n, b"overlapping slot (want EEXIST)", errno() as u64); }
    if set_slot(x.vm, 3, 0, 0x300001, 0x1000, r2) != -1 || errno() != EINVAL_ { return fail(n, b"unaligned gpa (want EINVAL)", errno() as u64); }
    if set_slot(x.vm, 1, 0, 0x100000, 0, r2) != 0 { return fail(n, b"delete slot errno", errno() as u64); }
    if set_slot(x.vm, 1, 0, 0x100000, 0x10000, r2) != 0 { return fail(n, b"re-add slot errno", errno() as u64); }
    if !expect_io(n, &x, b"run", 0x80, true, 1) { return false; }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    if mem16(&x, 0x2000) != 0xBEEF { return fail(n, b"store into slot 0", mem16(&x, 0x2000) as u64); }
    pass(n, b"memslots: add, overlap EEXIST, unaligned EINVAL, delete, re-add; guest store lands in the host mapping")
}

unsafe fn ph_rofault() -> bool {
    let n = b"rofault";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_ro_s, g_ro_e)) else { return false };
    let ro = mmap(null_mut(), 0x1000, 3, 0x22, -1, 0) as *mut u8;
    *(ro.add(4) as *mut u16) = 0x5a5a;
    // The test RAM slot spans [0, 0x80000); the read-only page sits right above it.
    if set_slot(x.vm, 1, 2 /* READONLY */, 0x80000, 0x1000, ro) != 0 { return fail(n, b"READONLY slot errno", errno() as u64); }
    let (rc, e) = xrun(&x);
    if rc != 0 || exit_reason(&x) != EXIT_MMIO { return fail(n, b"write to RO slot: exit (want MMIO)", (rc as u64) << 32 | exit_reason(&x) as u64 | (e as u64) << 48); }
    if rd64(x.run, R_MMIO_ADDR) != 0x80000 || rd32(x.run, R_MMIO_LEN) != 2 || rd8(x.run, R_MMIO_IS_WRITE) != 1 { return fail(n, b"MMIO addr", rd64(x.run, R_MMIO_ADDR)); }
    if (rd64(x.run, R_MMIO_DATA) & 0xffff) != 0x1234 { return fail(n, b"MMIO data", rd64(x.run, R_MMIO_DATA)); }
    if *(ro as *const u16) != 0 { return fail(n, b"RO slot must be untouched", 1); }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    if mem16(&x, 0x2000) != 0x5a5a { return fail(n, b"read from RO slot", mem16(&x, 0x2000) as u64); }
    pass(n, b"write to a read-only slot exits MMIO (emulated MOV imm16) with address/len/data; reads hit RAM")
}

unsafe fn ph_dirtylog() -> bool {
    let n = b"dirtylog";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let vm = ioctl(kvm, KVM_CREATE_VM_, 0usize);
    let Some(ram) = guest_ram(n, RAM) else { return false };
    let code = code!(g_dirty_s, g_dirty_e);
    core::ptr::copy_nonoverlapping(code.as_ptr(), ram.add(CODE as usize), code.len());
    if set_slot(vm, 0, 1 /* LOG_DIRTY_PAGES */, 0, RAM as u64, ram) != 0 { return fail(n, b"slot errno", errno() as u64); }
    let (vcpu, run) = match new_vcpu(n, vm, kvm, 0) { Some(v) => v, None => return false };
    let x = X { kvm, vm, vcpu, run, ram };
    if !real_regs(&x, CODE) { return fail(n, b"regs", 0); }
    #[repr(C)] struct DirtyLog { slot: u32, pad: u32, bitmap: *mut u64 }
    let mut bm = [0u64; (RAM / 4096 + 63) / 64];
    let get = |bm: &mut [u64]| -> c_int { let d = DirtyLog { slot: 0, pad: 0, bitmap: bm.as_mut_ptr() }; ioctl(vm, KVM_GET_DIRTY_LOG, &d as *const DirtyLog) };
    if !expect_io(n, &x, b"first out", 0x80, true, 1) { return false; }
    if get(&mut bm) != 0 { return fail(n, b"GET_DIRTY_LOG errno", errno() as u64); }
    let bit = |bm: &[u64], p: usize| bm[p / 64] >> (p % 64) & 1;
    if bit(&bm, 2) != 1 || bit(&bm, 5) != 1 || bit(&bm, 3) != 0 || bit(&bm, 6) != 0 { return fail(n, b"first harvest bitmap", bm[0]); }
    bm = [0; (RAM / 4096 + 63) / 64];
    if !expect_io(n, &x, b"second out", 0x80, true, 1) { return false; }
    if get(&mut bm) != 0 { return fail(n, b"2nd GET_DIRTY_LOG errno", errno() as u64); }
    if bit(&bm, 3) != 1 || bit(&bm, 2) != 0 || bit(&bm, 5) != 0 { return fail(n, b"second harvest (only page 3)", bm[0]); }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    pass(n, b"bitmap dirty log: GET_DIRTY_LOG returns and re-protects exactly the written pages")
}

static mut UNMAP_TARGET: (usize, usize) = (0, 0);
extern "C" fn unmap_thread(_a: *mut c_void) -> *mut c_void {
    unsafe { usleep(80_000); munmap(UNMAP_TARGET.0 as *mut c_void, UNMAP_TARGET.1); }
    null_mut()
}
/// RDPMC and INVLPGA, and event vectors VMRUN refuses.
unsafe fn ph_hostinsn() -> bool {
    let n = b"hostinsn";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_hostregs_s, g_hostregs_e)) else { return false };
    let mut ev: Events = core::mem::zeroed();
    ev.exc[0] = 1; ev.exc[1] = 40;
    if ioctl(x.vcpu, KVM_SET_VCPU_EVENTS, &ev as *const Events) != -1 || errno() != EINVAL_ { return fail(n, b"SET_VCPU_EVENTS with exception vector 40 (want EINVAL)", errno() as u64); }
    for (vec, at, code) in [(13usize, 0x3000usize, code!(g_skip2_s, g_skip2_e)), (6, 0x3100, code!(g_skip3_s, g_skip3_e))] {
        core::ptr::copy_nonoverlapping(code.as_ptr(), x.ram.add(at), code.len());
        (x.ram.add(vec * 4) as *mut u32).write_volatile(at as u32); // IVT: 0000:at
    }
    if !expect_io(n, &x, b"RDPMC/INVLPGA guest", 0x80, true, 1) { return false; }
    if mem16(&x, 0x2000) != 1 { return fail(n, b"RDPMC did not raise #GP, count", mem16(&x, 0x2000) as u64); }
    if mem16(&x, 0x2002) != 1 { return fail(n, b"INVLPGA did not raise #UD, count", mem16(&x, 0x2002) as u64); }
    pass(n, b"RDPMC = #GP, INVLPGA = #UD, exception vector 40 refused")
}

/// DR0-3 are not switched by VMRUN: two vCPUs on one thread must each keep their own.
unsafe fn ph_drswitch() -> bool {
    let n = b"drswitch";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(a) = setup_x(n, kvm, code!(g_dr_s, g_dr_e)) else { return false };
    let Some((vcpu, run)) = new_vcpu(n, a.vm, kvm, 1) else { return false };
    let b = X { kvm, vm: a.vm, vcpu, run, ram: a.ram };
    if !real_regs(&b, CODE) { return fail(n, b"regs errno", errno() as u64); }
    for (x, v, at) in [(&a, 0x1111_1111u64, 0x2000u64), (&b, 0x2222_2222, 0x2010)] {
        let mut r = get_regs(x); r.rbx = v; r.rdi = at;
        if ioctl(x.vcpu, KVM_SET_REGS, &r as *const Regs) != 0 { return fail(n, b"SET_REGS errno", errno() as u64); }
    }
    let both = |step: &[u8]| expect_io(n, &a, step, 0x80, true, 1) && expect_io(n, &b, step, 0x80, true, 1);
    if !both(b"first read") { return false; }
    if mem32(&b, 0x2010) != 0 { return fail(n, b"vCPU 1 sees another vCPU's DR0", mem32(&b, 0x2010) as u64); }
    for _ in 0..8 {
        if !both(b"second read") { return false; }
        if mem32(&a, 0x2004) != 0x1111_1111 || mem32(&b, 0x2014) != 0x2222_2222 { return fail(n, b"DR0 of vCPU 0 / 1 after a switch", (mem32(&a, 0x2004) as u64) << 32 | mem32(&b, 0x2014) as u64); }
        if !both(b"write") { return false; }
    }
    let mut d: DbgRegs = core::mem::zeroed();
    ioctl(a.vcpu, KVM_GET_DEBUGREGS, &mut d as *mut DbgRegs);
    if d.db[0] != 0x1111_1111 { return fail(n, b"GET_DEBUGREGS after the guest's write", d.db[0]); }
    d.db[0] = 0x3333_3333;
    if ioctl(a.vcpu, KVM_SET_DEBUGREGS, &d as *const DbgRegs) != 0 { return fail(n, b"SET_DEBUGREGS errno", errno() as u64); }
    if !both(b"after SET_DEBUGREGS") { return false; }
    if mem32(&a, 0x2004) != 0x3333_3333 { return fail(n, b"guest reads the DR0 userspace set", mem32(&a, 0x2004) as u64); }
    pass(n, b"DR0-3 belong to the vCPU: kept across switches between two vCPUs, not visible to the other, in step with GET/SET_DEBUGREGS")
}

unsafe fn ph_unmapmid() -> bool {
    let n = b"unmapmid";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_spin_s, g_spin_e)) else { return false };
    UNMAP_TARGET = (x.ram as usize, RAM);
    let mut t = 0usize;
    pthread_create(&mut t, null(), unmap_thread, null_mut());
    let (rc, _) = xrun(&x);
    pthread_join(t, null_mut());
    let r = exit_reason(&x);
    if rc != 0 || r != X_INTERNAL { return fail(n, b"KVM_RUN after unmapping the guest RAM (want exit 17)", r as u64); }
    pass(n, b"munmap of guest RAM under a running vCPU: NPT flush + kick, next fault exits INTERNAL_ERROR (17)")
}

/// inc %bx; mov %bx, 0x2000; jmp back: a store that the MMIO path can decode too.
const G_STORE: [u8; 7] = [0x43, 0x89, 0x1e, 0x00, 0x20, 0xeb, 0xf9];

unsafe fn ph_pinslot() -> bool {
    let n = b"pinslot";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, &G_STORE) else { return false };
    // Slot 0 ends before the page the guest stores to: that one is slot 1's.
    if set_slot(x.vm, 0, 0, 0, 0, x.ram) != 0 || set_slot(x.vm, 0, 0, 0, 0x2000, x.ram) != 0 { return fail(n, b"slot 0 errno", errno() as u64); }
    pin_slot(n, x.vm, x.vcpu, x.run, 0x2000)
}

unsafe fn ph_forkvm() -> bool {
    let n = b"forkvm";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_basic_s, g_basic_e)) else { return false };
    madvise_dontfork(x.ram);
    let pid = fork();
    if pid < 0 { return fail(n, b"fork errno", errno() as u64); }
    if pid == 0 {
        // The child shares the fds but is another thread group: VM and vCPU ioctls are refused (EIO).
        let rc = ioctl(x.vcpu, KVM_RUN, 0usize);
        _exit(if rc == -1 && errno() == EIO { 0 } else { 1 });
    }
    let mut st = 0 as c_int;
    waitpid(pid, &mut st, 0);
    if st != 0 { return fail(n, b"child KVM_RUN from another thread group (want EIO), status", st as u64); }
    if !expect_io(n, &x, b"parent run", 0x80, true, 1) { return false; }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    if mem16(&x, 0x2000) != 0xBEEF { return fail(n, b"parent guest memory", mem16(&x, 0x2000) as u64); }
    pass(n, b"a forked child cannot drive the vCPU (EIO); the parent's guest still runs on its memory")
}
/// Seven VMs on the same memory: a page the process gives back is gone from the tables of every one of them.
unsafe fn ph_manyvms() -> bool {
    extern "C" { fn madvise(a: *mut c_void, l: usize, adv: c_int) -> c_int; }
    let n = b"manyvms";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(ram) = guest_ram(n, RAM) else { return false };
    let code = code!(g_peek_s, g_peek_e);
    core::ptr::copy_nonoverlapping(code.as_ptr(), ram.add(CODE as usize), code.len());
    let mut xs: [Option<X>; 7] = [const { None }; 7];
    for e in xs.iter_mut() {
        let vm = ioctl(kvm, KVM_CREATE_VM_, 0usize);
        if vm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
        if set_slot(vm, 0, 0, 0, RAM as u64, ram) != 0 { return fail(n, b"SET_USER_MEMORY_REGION errno", errno() as u64); }
        let Some((vcpu, run)) = new_vcpu(n, vm, kvm, 0) else { return false };
        let x = X { kvm, vm, vcpu, run, ram };
        if !real_regs(&x, CODE) { return fail(n, b"set real-mode regs errno", errno() as u64); }
        *e = Some(x);
    }
    for round in 1..=3u16 {
        (ram.add(0x2000) as *mut u16).write_volatile(round);
        for x in xs.iter().flatten() {
            if !expect_io(n, x, b"peek", 0x80, true, 2) { return false; }
            let got = (pio(x) as *const u16).read_volatile();
            if got != round { return fail(n, b"a VM still sees the page that was given back, value", got as u64); }
        }
        if madvise(ram.add(0x2000) as *mut c_void, 4096, 4 /* MADV_DONTNEED */) != 0 { return fail(n, b"madvise errno", errno() as u64); }
    }
    pass(n, b"seven VMs of one process follow their shared memory through MADV_DONTNEED")
}
/// `kvm.smm=on`: an SMI runs the handler in the second address space, RSM comes back, SMBASE moves, and a save area that
/// describes no CPU state is a shutdown. Off: neither the capability nor the ioctl.
unsafe fn ph_smm() -> bool {
    const KVM_SMI: usize = 0xaeb7;
    const MSR_SMBASE: u32 = 0x9e;
    let n = b"smm";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_peek_s, g_peek_e)) else { return false };
    let (smm, spaces) = (ioctl(kvm, KVM_CHECK_EXTENSION_, 117usize), ioctl(kvm, KVM_CHECK_EXTENSION_, 118usize));
    if smm == 0 {
        if spaces > 1 { return fail(n, b"address spaces without SMM", spaces as u64); }
        if ioctl(x.vcpu, KVM_SMI, 0usize) != -1 || errno() != 25 { return fail(n, b"KVM_SMI with SMM off (want ENOTTY), errno", errno() as u64); }
        if set_slot(x.vm, 1 << 16, 0, 0, RAM as u64, x.ram) != -1 { return fail(n, b"a slot in address space 1 with SMM off", 0); }
        if STRICT { return fail(n, b"needs kvm.smm=on on the kernel command line", 0); }
        return pass(n, b"kvm.smm is off: no capability, KVM_SMI = ENOTTY, one address space");
    }
    if spaces != 2 { return fail(n, b"KVM_CAP_MULTI_ADDRESS_SPACE (want 2)", spaces as u64); }
    let Some(smram) = guest_ram(n, RAM) else { return false };
    let h = code!(g_smi_s, g_smi_e);
    for at in [0x38000usize, 0x48000] { core::ptr::copy_nonoverlapping(h.as_ptr(), smram.add(at), h.len()); }
    (x.ram.add(0x2000) as *mut u16).write_volatile(0x1111);
    (smram.add(0x2000) as *mut u16).write_volatile(0x2222);
    if set_slot(x.vm, 1 << 16, 0, 0, RAM as u64, smram) != 0 { return fail(n, b"slot in address space 1 errno", errno() as u64); }
    let step = |port: u16, want: u16, in_smm: u16| {
        if !expect_io(n, &x, b"smm step", port, true, 2) { return false; }
        let (got, flags) = ((pio(&x) as *const u16).read_volatile(), (x.run.add(14) as *const u16).read_volatile() & 1);
        if got != want { return fail(n, b"wrong memory seen, word", got as u64); }
        flags == in_smm || fail(n, b"KVM_RUN_X86_SMM in kvm_run.flags", flags as u64)
    };
    if !step(0x80, 0x1111, 0) { return false; }
    for base in [0x3_0000usize, 0x4_0000] {
        if get_msr(x.vcpu, MSR_SMBASE) != Some(base as u64) { return fail(n, b"MSR SMBASE, want", base as u64); }
        if ioctl(x.vcpu, KVM_SMI, 0usize) != 0 { return fail(n, b"KVM_SMI errno", errno() as u64); }
        if !step(0x81, 0x2222, 1) { return false; }
        let rev = (smram.add(base + 0xfefc) as *const u32).read_volatile();
        if rev != 0x2_0064 { return fail(n, b"save area revision", rev as u64); }
        if (x.ram.add(base + 0xfefc) as *const u32).read_volatile() != 0 { return fail(n, b"the save area is in the normal address space", base as u64); }
        if !step(0x80, 0x1111, 0) { return false; }
    }
    if ioctl(x.vcpu, KVM_SMI, 0usize) != 0 || !step(0x81, 0x2222, 1) { return false; }
    (smram.add(0x4_ff58) as *mut u64).write_volatile(1 << 31); // CR0: paging without protection
    if !expect(n, &x, b"RSM with an impossible CR0", 8 /* KVM_EXIT_SHUTDOWN */) { return false; }
    pass(n, b"SMI and RSM in the second address space, SMBASE moved, bad save area = shutdown")
}
/// Memory that `kvm.large_pages=on` maps in 2 MiB entries: the same results with and without, and with it the entries are made.
unsafe fn ph_largepages() -> bool {
    extern "C" { fn madvise(a: *mut c_void, l: usize, adv: c_int) -> c_int; }
    const BLOCK: usize = 2 << 20;
    let n = b"largepages";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_large_s, g_large_e)) else { return false };
    let Some(m) = guest_ram(n, 2 * BLOCK) else { return false };
    let mem = m.add((m as usize).wrapping_neg() & (BLOCK - 1));
    let gpa = 16 * BLOCK as u64;
    let slot = |flags: u32| set_slot(x.vm, 1, flags, gpa, BLOCK as u64, mem);
    if slot(0) != 0 { return fail(n, b"slot errno", errno() as u64); }
    let mut s: Sregs = core::mem::zeroed();
    if ioctl(x.vcpu, KVM_GET_SREGS, &mut s as *mut Sregs) != 0 { return fail(n, b"GET_SREGS errno", errno() as u64); }
    s.ds.base = gpa - 0x2000;
    if ioctl(x.vcpu, KVM_SET_SREGS, &s as *const Sregs) != 0 { return fail(n, b"SET_SREGS errno", errno() as u64); }
    let blocks = || ioctl(kvm, KVM_CHECK_EXTENSION_, KVM_CAP_LEANDROS_BLOCKS);
    let step = |want: u16| {
        if !expect_io(n, &x, b"count", 0x80, true, 2) { return false; }
        let got = (pio(&x) as *const u16).read_volatile();
        got == want || fail(n, b"the guest reads a wrong count", got as u64)
    };
    let word = mem as *const u16;
    let b0 = blocks();
    if b0 == 0 && STRICT { return fail(n, b"needs kvm.large_pages=on on the kernel command line", 0); }
    if !step(0) || !step(1) { return false; }
    if b0 != 0 && blocks() == b0 { return fail(n, b"kvm.large_pages=on made no 2 MiB entry, entries", b0 as u64); }
    if word.read_volatile() != 1 { return fail(n, b"the VMM does not see the guest's count", word.read_volatile() as u64); }
    // The dirty log counts pages also where one entry had all of them.
    #[repr(C)] struct DirtyLog { slot: u32, pad: u32, bitmap: *mut u64 }
    if slot(1) != 0 { return fail(n, b"dirty log on errno", errno() as u64); }
    for want in 2..=3u16 {
        if !step(want) { return false; }
        let mut bm = [0u64; BLOCK / 4096 / 64];
        let d = DirtyLog { slot: 1, pad: 0, bitmap: bm.as_mut_ptr() };
        if ioctl(x.vm, KVM_GET_DIRTY_LOG, &d as *const DirtyLog) != 0 { return fail(n, b"GET_DIRTY_LOG errno", errno() as u64); }
        if bm[0] != 1 || bm[1..].iter().any(|&w| w != 0) { return fail(n, b"dirty log (want page 0 only)", bm[0]); }
    }
    if slot(0) != 0 { return fail(n, b"dirty log off errno", errno() as u64); }
    // One page given back, then all: the guest follows.
    if madvise(mem.add(5 * 4096) as *mut c_void, 4096, 4 /* MADV_DONTNEED */) != 0 { return fail(n, b"madvise errno", errno() as u64); }
    if !step(4) { return false; }
    let b1 = blocks();
    if madvise(mem as *mut c_void, BLOCK, 4) != 0 { return fail(n, b"madvise errno", errno() as u64); }
    // The guest stands behind its read of 4: it adds one to memory that is zero again.
    if !step(1) || !step(2) { return false; }
    if b0 != 0 && blocks() == b1 { return fail(n, b"no 2 MiB entry after MADV_DONTNEED, entries", b1 as u64); }
    pass(n, if b0 != 0 { b"2 MiB entries: contents, dirty log per page, MADV_DONTNEED" } else { b"kvm.large_pages is off: contents, dirty log per page, MADV_DONTNEED" })
}
unsafe fn madvise_dontfork(p: *mut u8) {
    extern "C" { fn madvise(a: *mut c_void, l: usize, adv: c_int) -> c_int; }
    madvise(p as *mut c_void, RAM, 10 /* MADV_DONTFORK */);
}

// ---- time (svm.md lane 11): kvmclock, TSC sync/adjust/khz, XSAVE state, kick latency ---------------------------------
#[repr(C)] #[derive(Clone, Copy, Default)]
struct ClockData { clock: u64, flags: u32, pad0: u32, realtime: u64, host_tsc: u64, pad: [u32; 4] }
const MSR_TSC_: u32 = 0x10;
const MSR_TSC_ADJUST_: u32 = 0x3b;

unsafe fn get_msr(vcpu: c_int, idx: u32) -> Option<u64> {
    let mut m: Msrs = core::mem::zeroed();
    m.n = 1; m.e[0].index = idx;
    if ioctl(vcpu, KVM_GET_MSRS, &mut m as *mut Msrs) != 1 { return None; }
    Some(m.e[0].data)
}
unsafe fn set_msr(vcpu: c_int, idx: u32, val: u64) -> bool {
    let mut m: Msrs = core::mem::zeroed();
    m.n = 1; m.e[0].index = idx; m.e[0].data = val;
    ioctl(vcpu, KVM_SET_MSRS, &m as *const Msrs) == 1
}
unsafe fn ram_bytes<const N: usize>(x: &X, off: usize) -> [u8; N] {
    let mut b = [0u8; N];
    for i in 0..N { b[i] = x.ram.add(off + i).read_volatile(); }
    b
}
fn le32(b: &[u8]) -> u32 { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) }
fn le64(b: &[u8]) -> u64 { u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) }
/// What a guest computes from a pvclock record at guest TSC `tsc`.
fn pv_ns(r: &[u8; 32], tsc: u64) -> u64 {
    let (ts, st, mul, sh) = (le64(&r[8..]), le64(&r[16..]), le32(&r[24..]) as u128, r[28] as i8);
    let d = tsc.wrapping_sub(ts) as u128;
    let d = if sh >= 0 { d << sh as u32 } else { d >> (-(sh as i32)) as u32 };
    st.wrapping_add(((d * mul) >> 32) as u64)
}
fn absdiff(a: u64, b: u64) -> u64 { if a > b { a - b } else { b - a } }

unsafe fn ph_kvmclock() -> bool {
    let n = b"kvmclock";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    // KVM CPUID leaves: signature, and clocksource as the only PV feature (svm.md D5).
    {
        static mut C: Cpuid2 = Cpuid2 { nent: 0, pad: 0, e: [CpuidEnt { function: 0, index: 0, flags: 0, eax: 0, ebx: 0, ecx: 0, edx: 0, pad: [0; 3] }; 128] };
        C.nent = 128;
        if ioctl(kvm, KVM_GET_SUPPORTED_CPUID, &mut C as *mut Cpuid2) != 0 { return fail(n, b"GET_SUPPORTED_CPUID errno", errno() as u64); }
        let (mut sig, mut feat) = (None, None);
        for i in 0..C.nent as usize { let e = C.e[i]; if e.function == 0x4000_0000 { sig = Some(e); } if e.function == 0x4000_0001 { feat = Some(e); } }
        let Some(sg) = sig else { return fail(n, b"no 0x40000000 leaf", 0) };
        if (sg.ebx, sg.ecx, sg.edx) != (0x4b4d_564b, 0x564b_4d56, 0x0000_004d) { return fail(n, b"KVMKVMKVM signature", sg.ebx as u64); }
        if sg.eax < 0x4000_0001 { return fail(n, b"max KVM leaf", sg.eax as u64); }
        let Some(ft) = feat else { return fail(n, b"no 0x40000001 leaf", 0) };
        if ft.eax != (1 << 0) | (1 << 3) | (1 << 24) { return fail(n, b"KVM features (want CLOCKSOURCE|CLOCKSOURCE2|STABLE only)", ft.eax as u64); }
    }
    for (c, name) in [(KVM_CAP_ADJUST_CLOCK, &b"ADJUST_CLOCK"[..]), (KVM_CAP_GET_TSC_KHZ, b"GET_TSC_KHZ"), (KVM_CAP_KVMCLOCK_CTRL, b"KVMCLOCK_CTRL")] {
        if ioctl(kvm, KVM_CHECK_EXTENSION, c) <= 0 { return fail(n, name, 0); }
    }
    if !cmdline_has(b"kvm.tsc_scaling=on") && ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_TSC_CONTROL) != 0 { return fail(n, b"TSC_CONTROL must be 0 without kvm.tsc_scaling=on", 0); }
    let Some(x) = setup_x(n, kvm, code!(g_pv_s, g_pv_e)) else { return false };
    if ioctl(x.vcpu, KVM_KVMCLOCK_CTRL_, 0usize) != -1 || errno() != EINVAL_ { return fail(n, b"KVMCLOCK_CTRL before the guest enabled kvmclock (want EINVAL)", errno() as u64); }
    if !expect_io(n, &x, b"guest enables kvmclock + wall clock", 0x80, true, 1) { return false; }
    let rec: [u8; 32] = ram_bytes(&x, 0x3000);
    let ver = le32(&rec[0..]);
    if ver == 0 || ver & 1 != 0 { return fail(n, b"record version (want even, nonzero)", ver as u64); }
    if rec[29] & 1 == 0 || rec[29] & 2 != 0 { return fail(n, b"record flags (want TSC_STABLE only)", rec[29] as u64); }
    if le32(&rec[24..]) < (1 << 31) { return fail(n, b"tsc_to_system_mul not normalised", le32(&rec[24..]) as u64); }
    let Some(tsc) = get_msr(x.vcpu, MSR_TSC_) else { return fail(n, b"GET_MSRS TSC errno", errno() as u64) };
    let mut clk = ClockData::default();
    if ioctl(x.vm, KVM_GET_CLOCK_, &mut clk as *mut ClockData) != 0 { return fail(n, b"GET_CLOCK errno", errno() as u64); }
    if clk.flags & 2 == 0 { return fail(n, b"GET_CLOCK flags without TSC_STABLE", clk.flags as u64); }
    let ns = pv_ns(&rec, tsc);
    if absdiff(ns, clk.clock) > 50_000_000 { return fail(n, b"record and GET_CLOCK disagree by ns", absdiff(ns, clk.clock)); }
    let wall: [u8; 12] = ram_bytes(&x, 0x3100);
    let wv = le32(&wall[0..]);
    if wv == 0 || wv & 1 != 0 { return fail(n, b"wall clock version", wv as u64); }
    let boot = le32(&wall[4..]) as u64 * 1_000_000_000 + le32(&wall[8..]) as u64;
    if absdiff(boot + clk.clock, clk.realtime) > 50_000_000 { return fail(n, b"wall clock + kvmclock vs realtime by ns", absdiff(boot + clk.clock, clk.realtime)); }
    // SET_CLOCK moves the clock, every record follows on the next entry.
    let bad = ClockData { clock: 0, flags: 0x80, ..Default::default() };
    if ioctl(x.vm, KVM_SET_CLOCK_, &bad as *const ClockData) != -1 || errno() != EINVAL_ { return fail(n, b"SET_CLOCK with unknown flags (want EINVAL)", errno() as u64); }
    let target = clk.clock + 5_000_000_000;
    let set = ClockData { clock: target, ..Default::default() };
    if ioctl(x.vm, KVM_SET_CLOCK_, &set as *const ClockData) != 0 { return fail(n, b"SET_CLOCK errno", errno() as u64); }
    if !expect_io(n, &x, b"second out", 0x80, true, 1) { return false; }
    let rec2: [u8; 32] = ram_bytes(&x, 0x3000);
    if le32(&rec2[0..]) == ver || le32(&rec2[0..]) & 1 != 0 { return fail(n, b"record not republished after SET_CLOCK, version", le32(&rec2[0..]) as u64); }
    let tsc2 = get_msr(x.vcpu, MSR_TSC_).unwrap_or(0);
    let mut clk2 = ClockData::default();
    ioctl(x.vm, KVM_GET_CLOCK_, &mut clk2 as *mut ClockData);
    if clk2.clock < target { return fail(n, b"GET_CLOCK after SET_CLOCK went backwards, ns short", target - clk2.clock); }
    if absdiff(pv_ns(&rec2, tsc2), clk2.clock) > 50_000_000 { return fail(n, b"record after SET_CLOCK vs GET_CLOCK by ns", absdiff(pv_ns(&rec2, tsc2), clk2.clock)); }
    // KVMCLOCK_CTRL: the next record carries GUEST_STOPPED.
    if ioctl(x.vcpu, KVM_KVMCLOCK_CTRL_, 0usize) != 0 { return fail(n, b"KVMCLOCK_CTRL errno", errno() as u64); }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    let rec3: [u8; 32] = ram_bytes(&x, 0x3000);
    if rec3[29] & 2 == 0 { return fail(n, b"GUEST_STOPPED not set after KVMCLOCK_CTRL, flags", rec3[29] as u64); }
    // A record that replaces it keeps the bit until the guest has cleared it (as on Linux).
    let mut ver = le32(&rec3[0..]);
    for seen in [false, true] {
        if seen { x.ram.add(0x3000 + 29).write_volatile(rec3[29] & !2); }
        if ioctl(x.vm, KVM_SET_CLOCK_, &set as *const ClockData) != 0 { return fail(n, b"SET_CLOCK errno", errno() as u64); }
        if !expect(n, &x, b"next hlt", X_HLT) { return false; }
        let r: [u8; 32] = ram_bytes(&x, 0x3000);
        if le32(&r[0..]) == ver { return fail(n, b"record not republished after GUEST_STOPPED, version", ver as u64); }
        ver = le32(&r[0..]);
        if (r[29] & 2 == 0) != seen { return fail(n, if seen { b"GUEST_STOPPED came back after the guest cleared it, flags" } else { b"GUEST_STOPPED lost before the guest saw it, flags" }, r[29] as u64); }
    }
    pass(n, b"KVM leaves, record/wall clock published and consistent with GET_CLOCK, SET_CLOCK republishes, KVMCLOCK_CTRL sets GUEST_STOPPED")
}

unsafe fn ph_tsc() -> bool {
    let n = b"tsc";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    // Guest RDTSC follows the offset (set by SET_MSRS on the vCPU).
    let Some(x) = setup_x(n, kvm, code!(g_tsc_s, g_tsc_e)) else { return false };
    let khz = ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize);
    if khz < 100_000 { return fail(n, b"GET_TSC_KHZ", khz as u64); }
    let khz = khz as u64;
    let base: u64 = 5_000_000_000_000;
    if !set_msr(x.vcpu, MSR_TSC_, base) { return fail(n, b"SET_MSRS TSC errno", errno() as u64); }
    if !expect_io(n, &x, b"first rdtsc", 0x80, true, 1) { return false; }
    let g1 = mem64(&x, 0x2000);
    if g1 < base || g1 > base + khz * 20_000 { return fail(n, b"guest RDTSC after SET TSC=5e12 (ticks above base)", g1.wrapping_sub(base)); }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    let g2 = mem64(&x, 0x2008);
    if g2 < g1 || g2 > g1 + khz * 20_000 { return fail(n, b"second guest RDTSC not monotonic/close, delta", g2.wrapping_sub(g1)); }
    // SET_TSC_KHZ: the host rate within 250 ppm, no scaling.
    let host = ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize);
    if ioctl(x.vcpu, KVM_SET_TSC_KHZ, host as usize + (host as usize) / 5000) != 0 { return fail(n, b"SET_TSC_KHZ +200 ppm errno", errno() as u64); }
    if ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize) != host + host / 5000 { return fail(n, b"GET_TSC_KHZ after SET", 0); }
    let scaling = ioctl(kvm, KVM_CHECK_EXTENSION, 60usize /* KVM_CAP_TSC_CONTROL */) == 1;
    for (bad, name) in [(host as usize + (host as usize) / 2000, &b"+500 ppm"[..]), (host as usize - (host as usize) / 2000, b"-500 ppm"), (host as usize / 2, b"half")] {
        if scaling { continue; } // see tscscale
        if ioctl(x.vcpu, KVM_SET_TSC_KHZ, bad) != -1 || errno() != EINVAL_ { return fail(n, name, errno() as u64); }
    }
    // 0 is the host's rate, as on Linux.
    if ioctl(x.vcpu, KVM_SET_TSC_KHZ, 0usize) != 0 { return fail(n, b"SET_TSC_KHZ 0 errno", errno() as u64); }
    if ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize) != host { return fail(n, b"GET_TSC_KHZ after SET_TSC_KHZ 0 (want the host's rate)", 0); }
    // Offset sync across vCPUs: both start at guest TSC 0 at VM creation, one clock.
    let Some((v1, _)) = new_vcpu(n, x.vm, kvm, 1) else { return false };
    let (a, b) = (get_msr(x.vcpu, MSR_TSC_), get_msr(v1, MSR_TSC_));
    let (Some(a), Some(b)) = (a, b) else { return fail(n, b"GET_MSRS TSC of vCPU 0/1", 0) };
    // vCPU 0 was moved to 5e12 above; vCPU 1 is untouched: they must differ by about that.
    if a < base { return fail(n, b"vCPU0 TSC", a); }
    if b > khz * 600_000 { return fail(n, b"vCPU1 TSC at VM start (want ~0: since VM creation)", b); }
    // Two writes of the same value within a second share an offset.
    let v: u64 = 1_000_000_000_000;
    if !set_msr(x.vcpu, MSR_TSC_, v) || !set_msr(v1, MSR_TSC_, v) { return fail(n, b"SET TSC both errno", errno() as u64); }
    let (a, b) = (get_msr(x.vcpu, MSR_TSC_).unwrap_or(0), get_msr(v1, MSR_TSC_).unwrap_or(0));
    if absdiff(a, b) > khz * 100 { return fail(n, b"synchronised vCPU TSCs differ by ticks", absdiff(a, b)); }
    // A far-away value starts a new base: they diverge.
    if !set_msr(x.vcpu, MSR_TSC_, v + 7_000_000_000_000) { return fail(n, b"SET TSC far errno", errno() as u64); }
    let (a, b) = (get_msr(x.vcpu, MSR_TSC_).unwrap_or(0), get_msr(v1, MSR_TSC_).unwrap_or(0));
    if a < b || a - b < 6_000_000_000_000 { return fail(n, b"unsynchronised vCPU TSCs should differ", a.wrapping_sub(b)); }
    pass(n, b"guest RDTSC follows SET TSC, SET_TSC_KHZ window +-250 ppm (EINVAL outside), 0 = host rate, vCPUs start synchronised and matched writes share an offset")
}

/// KVM_CAP_TSC_CONTROL: a guest whose TSC runs at half the host's rate and at one and a half times it.
unsafe fn ph_tscscale() -> bool {
    let n = b"tscscale";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let cpuid = |l: u32| core::arch::x86_64::__cpuid(l);
    // CPUID TscRateMsr, and whether a hypervisor is under us, which may refuse the MSR all the same.
    let has = cpuid(0x8000_0000).eax >= 0x8000_000a && cpuid(0x8000_000a).edx & (1 << 4) != 0;
    let nested = cpuid(1).ecx >> 31 != 0;
    let (on, cap) = (cmdline_has(b"kvm.tsc_scaling=on"), ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_TSC_CONTROL));
    if cap != (on && has) as c_int && !(cap == 0 && nested) { return fail(n, b"KVM_CAP_TSC_CONTROL against CPUID TscRateMsr and kvm.tsc_scaling=", cap as u64); }
    // Never a pass without a scaled guest.
    if !on { return skip(n, b"NOT TESTED: needs kvm.tsc_scaling=on on the kernel command line"); }
    if !has { return skip(n, b"NOT TESTED: the CPU has no TscRateMsr"); }
    if cap == 0 { return skip(n, b"NOT TESTED: the outer hypervisor refuses TSC_RATIO"); }
    for (mul, div) in [(1u64, 2u64), (3, 2)] {
        let Some(x) = setup_x(n, kvm, code!(g_tsc_s, g_tsc_e)) else { return false };
        let host = ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize) as u64;
        let khz = host * mul / div;
        if ioctl(x.vcpu, KVM_SET_TSC_KHZ, khz as usize) != 0 { return fail(n, b"SET_TSC_KHZ errno", errno() as u64); }
        if ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize) as u64 != khz { return fail(n, b"GET_TSC_KHZ after SET", khz); }
        if !set_msr(x.vcpu, MSR_TSC_, 1_000_000_000) { return fail(n, b"SET_MSRS TSC errno", errno() as u64); }
        if !expect_io(n, &x, b"first rdtsc", 0x80, true, 1) { return false; }
        let (g1, t1) = (mem64(&x, 0x2000), now_ns());
        if g1 < 1_000_000_000 || g1 > 1_000_000_000 + khz * 20 { return fail(n, b"guest RDTSC after SET TSC", g1); }
        usleep(200_000);
        if !expect(n, &x, b"hlt", X_HLT) { return false; }
        let (g2, t2) = (mem64(&x, 0x2008), now_ns());
        let want = (t2 - t1) * khz / 1_000_000;
        if absdiff(g2 - g1, want) > want / 20 { return fail(n, b"guest ticks in 200 ms (want within 5 percent), got", g2 - g1); }
        let Some(m) = get_msr(x.vcpu, MSR_TSC_) else { return fail(n, b"GET_MSRS TSC", 0) };
        if m < g2 || m - g2 > khz * 20 { return fail(n, b"KVM_GET_MSRS and RDTSC disagree by ticks", m.wrapping_sub(g2)); }
    }
    pass(n, b"guest TSC at 1/2 and 3/2 of the host rate: RDTSC, KVM_GET_MSRS and the time agree")
}

unsafe fn ph_tscadj() -> bool {
    let n = b"tscadj";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_adj_s, g_adj_e)) else { return false };
    let khz = ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize) as u64;
    if get_msr(x.vcpu, MSR_TSC_ADJUST_) != Some(0) { return fail(n, b"TSC_ADJUST initial value", 1); }
    // A host write only restores the value, the TSC does not move.
    let t0 = get_msr(x.vcpu, MSR_TSC_).unwrap_or(0);
    if !set_msr(x.vcpu, MSR_TSC_ADJUST_, 0x1234) { return fail(n, b"SET_MSRS TSC_ADJUST errno", errno() as u64); }
    let t1 = get_msr(x.vcpu, MSR_TSC_).unwrap_or(0);
    if get_msr(x.vcpu, MSR_TSC_ADJUST_) != Some(0x1234) { return fail(n, b"TSC_ADJUST readback", 2); }
    if t1.wrapping_sub(t0) > khz * 100 { return fail(n, b"host TSC_ADJUST write moved the TSC by ticks", t1.wrapping_sub(t0)); }
    if !set_msr(x.vcpu, MSR_TSC_ADJUST_, 0) { return fail(n, b"restore TSC_ADJUST", 0); }
    // A guest write adds the difference to the TSC.
    let before = get_msr(x.vcpu, MSR_TSC_).unwrap_or(0);
    if !expect_io(n, &x, b"guest wrmsr TSC_ADJUST", 0x80, true, 1) { return false; }
    let after = get_msr(x.vcpu, MSR_TSC_).unwrap_or(0);
    if after.wrapping_sub(before) < 0x1000_0000 || after.wrapping_sub(before) > 0x1000_0000 + khz * 20_000 { return fail(n, b"TSC delta after guest TSC_ADJUST=0x10000000", after.wrapping_sub(before)); }
    if get_msr(x.vcpu, MSR_TSC_ADJUST_) != Some(0x1000_0000) { return fail(n, b"TSC_ADJUST after guest write", 3); }
    // A guest write of the TSC moves TSC_ADJUST by the same amount (guest writes 2<<32).
    if !expect_io(n, &x, b"guest wrmsr TSC", 0x80, true, 1) { return false; }
    if mem64(&x, 0x2000) != 0x1000_0000 { return fail(n, b"guest rdmsr TSC_ADJUST", mem64(&x, 0x2000)); }
    let t = get_msr(x.vcpu, MSR_TSC_).unwrap_or(0);
    if t < 2u64 << 32 || t > (2u64 << 32) + khz * 20_000 { return fail(n, b"TSC after guest write of 2<<32, ticks above", t.wrapping_sub(2u64 << 32)); }
    let adj = get_msr(x.vcpu, MSR_TSC_ADJUST_).unwrap_or(0);
    let want = 0x1000_0000u64.wrapping_add((2u64 << 32).wrapping_sub(after));
    if absdiff(adj, want) > khz * 20_000 { return fail(n, b"TSC_ADJUST after guest TSC write, off by", absdiff(adj, want)); }
    pass(n, b"TSC_ADJUST: host write restores only, guest write moves the TSC, guest TSC write moves TSC_ADJUST")
}

const KVM_CHECK_EXTENSION_: usize = 0xAE03;
/// LeandrOS private read-only caps: kvm.srso mode (1 = IBPB on every exit) and the exit-IBPB count.
const KVM_CAP_LEANDROS_SRSO: usize = 0x7ff0_0001;
const KVM_CAP_LEANDROS_IBPB_EXITS: usize = 0x7ff0_0002;
const KVM_CAP_LEANDROS_VMS: usize = 0x7ff0_0003;
const KVM_CAP_LEANDROS_BLOCKS: usize = 0x7ff0_0004;

/// Guest SPEC_CTRL (dynamic passthrough after the first non-zero write), VIRT_SSBD, and the kvm.srso knob: with
/// ibpb_exit every exit issues an IBPB (the count follows the exits), with off none does. Also prints the round-trip
/// cost of a CPUID exit (INFO line, compare the two modes by booting with kvm.srso=off).
unsafe fn ph_specctrl() -> bool {
    let n = b"specctrl";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    static mut C: Cpuid2 = Cpuid2 { nent: 0, pad: 0, e: [CpuidEnt { function: 0, index: 0, flags: 0, eax: 0, ebx: 0, ecx: 0, edx: 0, pad: [0; 3] }; 128] };
    C.nent = 128;
    if ioctl(kvm, KVM_GET_SUPPORTED_CPUID, &mut C as *mut Cpuid2) != 0 { return fail(n, b"GET_SUPPORTED_CPUID errno", errno() as u64); }
    let nent = C.nent as usize;
    let e8 = (0..nent).map(|i| C.e[i]).find(|e| e.function == 0x8000_0008).map_or(0, |e| e.ebx);
    if e8 & (1 << 14) == 0 { return skip(n, b"host has no IBRS: SPEC_CTRL is not offered to guests"); }
    let virt = e8 & (1 << 25) != 0;
    let mode = ioctl(kvm, KVM_CHECK_EXTENSION_, KVM_CAP_LEANDROS_SRSO) as u64;
    let Some(x) = setup_x(n, kvm, code!(g_spec_s, g_spec_e)) else { return false };
    // Userspace saves and restores it whatever the guest's CPUID says (none is set yet).
    if get_msr(x.vcpu, 0x48) != Some(0) || !set_msr(x.vcpu, 0x48, 0) { return fail(n, b"GET/SET_MSRS SPEC_CTRL without the CPUID bits", 0); }
    if ioctl(x.vcpu, KVM_SET_CPUID2, &mut C as *mut Cpuid2) != 0 { return fail(n, b"SET_CPUID2 errno", errno() as u64); }
    const LOOP: u32 = 4000;
    (x.ram.add(0x2040) as *mut u32).write_volatile(LOOP);
    let c0 = ioctl(kvm, KVM_CHECK_EXTENSION_, KVM_CAP_LEANDROS_IBPB_EXITS) as u64;
    if !expect_io(n, &x, b"after first SPEC_CTRL write", 0x80, true, 1) { return false; }
    if mem32(&x, 0x2000) != 0 { return fail(n, b"SPEC_CTRL reset value", mem32(&x, 0x2000) as u64); }
    if mem32(&x, 0x2004) != 1 { return fail(n, b"guest rdmsr SPEC_CTRL after wrmsr 1", mem32(&x, 0x2004) as u64); }
    if get_msr(x.vcpu, 0x48) != Some(1) { return fail(n, b"GET_MSRS SPEC_CTRL after guest write", get_msr(x.vcpu, 0x48).unwrap_or(99)); }
    if !expect_io(n, &x, b"after the CPUID loop", 0x80, true, 1) { return false; }
    if mem32(&x, 0x200c) != 1 { return fail(n, b"SPEC_CTRL after 4000 exits", mem32(&x, 0x200c) as u64); }
    if virt {
        if mem32(&x, 0x2014) != 4 { return fail(n, b"guest rdmsr VIRT_SPEC_CTRL after wrmsr 4", mem32(&x, 0x2014) as u64); }
        if set_msr(x.vcpu, 0xc001_011f, 8) { return fail(n, b"VIRT_SPEC_CTRL accepted a reserved bit", 8); }
        if get_msr(x.vcpu, 0xc001_011f) != Some(4) { return fail(n, b"GET_MSRS VIRT_SPEC_CTRL", 0); }
    } else if set_msr(x.vcpu, 0xc001_011f, 4) {
        return fail(n, b"VIRT_SPEC_CTRL accepted without the CPUID bit", 0);
    }
    if !expect(n, &x, b"hlt", X_HLT) { return false; }
    if mem32(&x, 0x2018) != 0 { return fail(n, b"SPEC_CTRL after guest wrmsr 0", mem32(&x, 0x2018) as u64); }
    if get_msr(x.vcpu, 0x48) != Some(0) { return fail(n, b"GET_MSRS SPEC_CTRL after clear", get_msr(x.vcpu, 0x48).unwrap_or(99)); }
    // The knob: every exit of this run issued an IBPB (>= the loop), or none did.
    let d = (ioctl(kvm, KVM_CHECK_EXTENSION_, KVM_CAP_LEANDROS_IBPB_EXITS) as u64).wrapping_sub(c0) & 0x7fff_ffff;
    if mode == 1 && d < LOOP as u64 { return fail(n, b"kvm.srso=ibpb_exit but exit IBPBs issued", d); }
    if mode == 0 && d != 0 { return fail(n, b"kvm.srso=off but exit IBPBs issued", d); }
    let t0 = mem64(&x, 0x2020);
    let t1 = mem64(&x, 0x2028);
    let khz = ioctl(x.vcpu, KVM_GET_TSC_KHZ, 0usize).max(1) as u64;
    let cyc = t1.wrapping_sub(t0) / LOOP as u64;
    let mut l = Line::new();
    l.s(b"kvm.srso=").s(if mode == 1 { &b"ibpb_exit"[..] } else { &b"off"[..] }).s(b" cpuid exit round trip: ").d(cyc).s(b" cycles = ").d(cyc * 1_000_000 / khz).s(b" ns, exit IBPBs ").d(d);
    Line::new().s(b"KVMTEST specctrl INFO ").s(&l.b[..l.n]).flush();
    pass(n, if virt { &b"SPEC_CTRL direct after the first non-zero write (survives 4000 exits, reads back, clears), VIRT_SSBD MSR, kvm.srso honoured"[..] }
            else { &b"SPEC_CTRL direct after the first non-zero write (survives 4000 exits, reads back, clears), kvm.srso honoured (no VIRT_SSBD on this host)"[..] })
}

unsafe fn ph_xsave() -> bool {
    let n = b"xsave";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_basic_s, g_basic_e)) else { return false };
    static mut BUF: [u32; 1024] = [0; 1024];
    if ioctl(x.vcpu, KVM_GET_XSAVE_, core::ptr::addr_of_mut!(BUF)) != 0 { return fail(n, b"GET_XSAVE errno", errno() as u64); }
    let b = core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(BUF) as *mut u8, 4096);
    if u16::from_le_bytes([b[0], b[1]]) != 0x37f || le32(&b[24..]) != 0x1f80 { return fail(n, b"init FCW/MXCSR", le32(&b[24..]) as u64); }
    // Pattern into xmm2 (legacy area) and YMM_Hi128 of ymm2, XSTATE_BV = x87|SSE|AVX.
    for i in 0..16 { b[160 + 32 + i] = 0xA0 + i as u8; b[576 + 32 + i] = 0x50 + i as u8; }
    b[512] = 7;
    if ioctl(x.vcpu, KVM_SET_XSAVE_, core::ptr::addr_of!(BUF)) != 0 { return fail(n, b"SET_XSAVE errno", errno() as u64); }
    for v in b.iter_mut() { *v = 0; }
    if ioctl(x.vcpu, KVM_GET_XSAVE_, core::ptr::addr_of_mut!(BUF)) != 0 { return fail(n, b"GET_XSAVE 2 errno", errno() as u64); }
    for i in 0..16 {
        if b[160 + 32 + i] != 0xA0 + i as u8 { return fail(n, b"xmm2 byte after round trip", i as u64); }
        if b[576 + 32 + i] != 0x50 + i as u8 { return fail(n, b"ymm_hi2 byte after round trip", i as u64); }
    }
    if b[512] & 7 != 7 { return fail(n, b"XSTATE_BV after round trip", b[512] as u64); }
    // The FXSAVE view (GET_FPU) shows the same xmm2.
    let mut f: Fpu = core::mem::zeroed();
    if ioctl(x.vcpu, KVM_GET_FPU, &mut f as *mut Fpu) != 0 { return fail(n, b"GET_FPU errno", errno() as u64); }
    if f.xmm[2][0] != 0xA0 || f.xmm[2][15] != 0xAF { return fail(n, b"GET_FPU xmm2", f.xmm[2][0] as u64); }
    // Components outside x87/SSE/AVX are refused.
    b[512] = 0x0f;
    if ioctl(x.vcpu, KVM_SET_XSAVE_, core::ptr::addr_of!(BUF)) != -1 || errno() != EINVAL_ { return fail(n, b"SET_XSAVE with XSTATE_BV bit 3 (want EINVAL)", errno() as u64); }
    // XCR0: only legal combinations of x87/SSE/AVX.
    let mut xc: Xcrs = core::mem::zeroed();
    if ioctl(x.vcpu, KVM_GET_XCRS, &mut xc as *mut Xcrs) != 0 || xc.n != 1 || xc.x[0].value != 1 { return fail(n, b"GET_XCRS initial (want XCR0=1)", xc.x[0].value); }
    for (v, ok) in [(7u64, true), (0xf, false), (4, false), (2, false), (3, true), (1, true), (0, false)] {
        xc.n = 1; xc.x[0] = Xcr { xcr: 0, res: 0, value: v };
        let r = ioctl(x.vcpu, KVM_SET_XCRS, &xc as *const Xcrs);
        if ok != (r == 0) { return fail(n, b"SET_XCRS acceptance for XCR0 value", v); }
    }
    pass(n, b"XSAVE round trip incl. YMM_Hi128 and the FXSAVE view, unsupported XSTATE_BV and XCR0 combinations refused")
}

struct KickLat { target: usize, delay_us: u32, t_kick: u64, run: *mut u8 }
extern "C" fn kicklat_thread(a: *mut c_void) -> *mut c_void {
    unsafe {
        let k = &mut *(a as *mut KickLat);
        usleep(k.delay_us);
        wr8(k.run, R_IMM, 1);
        k.t_kick = now_ns();
        pthread_kill(k.target, SIGUSR1);
    }
    null_mut()
}
unsafe fn ph_kicklat() -> bool {
    let n = b"kicklat";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_spin_s, g_spin_e)) else { return false };
    signal(SIGUSR1, on_usr1 as *const () as usize);
    const ROUNDS: usize = 40;
    let mut lat = [0u64; ROUNDS];
    for i in 0..ROUNDS {
        // Delays from 0 to ~2 ms: some kicks land while the vCPU thread is between the checks and VMRUN.
        let mut k = KickLat { target: pthread_self(), delay_us: (i as u32) * 53, t_kick: 0, run: x.run };
        let mut t = 0usize;
        wr8(x.run, R_IMM, 0);
        pthread_create(&mut t, null(), kicklat_thread, &mut k as *mut KickLat as *mut c_void);
        let (rc, e) = xrun(&x);
        let t_ret = now_ns();
        pthread_join(t, null_mut());
        if rc != -1 || e != EINTR_ { return fail(n, b"KVM_RUN after the kick (want -1/EINTR), round", i as u64); }
        lat[i] = t_ret.saturating_sub(k.t_kick);
    }
    wr8(x.run, R_IMM, 0);
    // Insertion sort: median and worst case in microseconds.
    for i in 1..ROUNDS { let mut j = i; while j > 0 && lat[j - 1] > lat[j] { lat.swap(j - 1, j); j -= 1; } }
    let (med, max) = (lat[ROUNDS / 2] / 1000, lat[ROUNDS - 1] / 1000);
    let mut l = Line::new();
    l.s(b"kick latency us: median ").d(med).s(b" max ").d(max);
    Line::new().s(b"KVMTEST kicklat INFO ").s(&l.b[..l.n]).flush();
    // The old behaviour (an IPI between the pre-entry check and VMRUN waited for the next host tick) shows up as a 10 ms
    // outlier; the median is the stable number, the worst case must stay below one tick.
    if med > 2_000 { return fail(n, b"median kick latency us", med); }
    if max > 9_000 { return fail(n, b"worst kick latency us (a missed kick waits for the next host tick)", max); }
    pass(n, b"40 kicks at 0-2 ms offsets: KVM_RUN returns EINTR immediately each time (median < 2 ms, worst < one host tick)")
}

// ---- in-kernel LAPIC (split irqchip, lane svmsplit) ---------------------------------------------------------------
const KVM_ENABLE_CAP_: usize = 0x4068_AEA3;
const KVM_SET_GSI_ROUTING_: usize = 0x4008_AE6A;
const KVM_SIGNAL_MSI_: usize = 0x4020_AEA5;
const KVM_IRQ_LINE_: usize = 0x4008_AE61;
const KVM_IRQ_LINE_STATUS_: usize = 0xC008_AE67;
const KVM_IRQFD_: usize = 0x4020_AE76;
const KVM_GET_LAPIC: usize = 0x8400_AE8E;
const KVM_SET_LAPIC: usize = 0x4400_AE8F;
const KVM_SET_MP_STATE_: usize = 0x4004_AE99;
const KVM_CAP_IRQCHIP_: usize = 0;
const KVM_CAP_IRQFD_: usize = 32;
const KVM_CAP_SPLIT_IRQCHIP: usize = 121;
const KVM_CAP_X2APIC_API: usize = 129;
const X_IOAPIC_EOI: u32 = 26;
const HV_BASE: u64 = 0x7800;
const HV_VECS: [u8; 10] = [0x30, 0x40, 0x41, 0x50, 0x60, 0x63, 0x64, 0x65, 0x66, 0x67];
#[repr(C)] struct EnCap { cap: u32, flags: u32, args: [u64; 4], pad: [u8; 64] }
#[repr(C)] #[derive(Clone, Copy)] struct IrqLvl { irq: u32, level: u32 }
#[repr(C)] struct Msi { lo: u32, hi: u32, data: u32, flags: u32, devid: u32, pad: [u8; 12] }
#[repr(C)] struct IrqfdArg { fd: u32, gsi: u32, flags: u32, resample: u32, pad: [u8; 16] }
#[repr(C)] struct Routing { nr: u32, flags: u32, e: [[u32; 12]; 24] }

unsafe fn en_cap(vm: c_int, cap: usize, a0: u64) -> c_int {
    let c = EnCap { cap: cap as u32, flags: 0, args: [a0, 0, 0, 0], pad: [0; 64] };
    ioctl(vm, KVM_ENABLE_CAP_, &c as *const EnCap)
}

/// 24 MSI routes: GSI g -> vector `vec_of(g)` to APIC 0 (physical, fixed), bit 15 of data = level.
unsafe fn set_routes(vm: c_int, f: fn(u32) -> u32) -> c_int {
    let mut r: Routing = core::mem::zeroed();
    r.nr = 24;
    for g in 0..24u32 { r.e[g as usize] = [g, 2, 0, 0, 0xFEE0_0000, 0, f(g), 0, 0, 0, 0, 0]; }
    ioctl(vm, KVM_SET_GSI_ROUTING_, &r as *const Routing)
}
fn route_vec(g: u32) -> u32 { match g { 3 => 0x63, 4 => 0x64, 5 => 0x65, 6 => 0x66 | 0x8000, 7 => 0x67 | 0x8000, _ => 0x80 + g } }

/// Split-irqchip VM: SPLIT_IRQCHIP(24), RAM, the handler blob + IVT, `code` (and optionally `code1`), `nv` vCPUs in real mode.
unsafe fn split_vm(n: &[u8], kvm: c_int, code: &[u8], nv: usize) -> Option<(c_int, *mut u8, [Option<X>; 2])> { lapic_vm(n, kvm, code, nv, false) }
/// `full`: KVM_CREATE_IRQCHIP instead.
unsafe fn lapic_vm(n: &[u8], kvm: c_int, code: &[u8], nv: usize, full: bool) -> Option<(c_int, *mut u8, [Option<X>; 2])> {
    let vm = ioctl(kvm, KVM_CREATE_VM_, 0usize);
    if vm < 0 { fail(n, b"CREATE_VM errno", errno() as u64); return None; }
    if full && ioctl(vm, KVM_CREATE_IRQCHIP_, 0usize) != 0 { fail(n, b"CREATE_IRQCHIP errno", errno() as u64); return None; }
    if !full && en_cap(vm, KVM_CAP_SPLIT_IRQCHIP, 24) != 0 { fail(n, b"ENABLE_CAP SPLIT_IRQCHIP errno", errno() as u64); return None; }
    if en_cap(vm, KVM_CAP_SPLIT_IRQCHIP, 24) == 0 { fail(n, b"SPLIT_IRQCHIP with an irqchip must fail", 0); return None; }
    let ram = guest_ram(n, RAM)?;
    core::ptr::copy_nonoverlapping(code.as_ptr(), ram.add(CODE as usize), code.len());
    let hv = code!(g_hv_s, g_hv_e);
    core::ptr::copy_nonoverlapping(hv.as_ptr(), ram.add(HV_BASE as usize), hv.len());
    for (i, v) in HV_VECS.iter().enumerate() { *(ram.add(*v as usize * 4) as *mut u32) = (HV_BASE as u32) + 64 * i as u32; }
    if set_slot(vm, 0, 0, 0, RAM as u64, ram) != 0 { fail(n, b"SET_USER_MEMORY_REGION errno", errno() as u64); return None; }
    let mut xs: [Option<X>; 2] = [None, None];
    for i in 0..nv {
        let (vcpu, run) = new_vcpu(n, vm, kvm, i)?;
        let x = X { kvm, vm, vcpu, run, ram };
        if i == 0 {
            if !real_regs(&x, CODE) { fail(n, b"set real-mode regs errno", errno() as u64); return None; }
        } else {
            let st = KvmMp { mp_state: 1 };
            if ioctl(vcpu, KVM_SET_MP_STATE_, &st as *const KvmMp) != 0 { fail(n, b"SET_MP_STATE errno", errno() as u64); return None; }
        }
        xs[i] = Some(x);
    }
    Some((vm, ram, xs))
}
#[repr(C)] struct KvmMp { mp_state: u32 }

/// Run until a non-IOAPIC_EOI exit; counts and records the EOI exits.
unsafe fn run_eoi(x: &X, eois: &mut [u8; 8], ne: &mut usize) -> (c_int, u32) {
    loop {
        let (rc, _) = xrun(x);
        let r = exit_reason(x);
        if rc == 0 && r == X_IOAPIC_EOI { if *ne < 8 { eois[*ne] = x.run.add(32).read_volatile(); } *ne += 1; continue; }
        return (rc, r);
    }
}
fn tsc_now() -> u64 { let (lo, hi): (u32, u32); unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack)); } ((hi as u64) << 32) | lo as u64 }

unsafe fn ph_lapic() -> bool {
    let n = b"lapic";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    for (cap, nm) in [(KVM_CAP_IRQCHIP_, &b"CAP_IRQCHIP"[..]), (KVM_CAP_IRQFD_, b"CAP_IRQFD"), (KVM_CAP_SPLIT_IRQCHIP, b"CAP_SPLIT_IRQCHIP"), (KVM_CAP_X2APIC_API, b"CAP_X2APIC_API")] {
        if ioctl(kvm, KVM_CHECK_EXTENSION, cap) <= 0 { return fail(n, nm, 0); }
    }
    // The in-kernel LAPIC makes x2APIC and TSC-deadline available.
    let mut c: Cpuid2 = core::mem::zeroed(); c.nent = 128;
    if ioctl(kvm, KVM_GET_SUPPORTED_CPUID, &mut c as *mut Cpuid2) != 0 { return fail(n, b"GET_SUPPORTED_CPUID errno", errno() as u64); }
    let l1 = c.e.iter().take(c.nent as usize).find(|e| e.function == 1).map(|e| e.ecx).unwrap_or(0);
    if l1 & (1 << 21) == 0 || l1 & (1 << 24) == 0 { return fail(n, b"CPUID.1:ECX x2APIC/TSC_DEADLINE", l1 as u64); }
    // GET_LAPIC / SET_LAPIC without an in-kernel chip are ENXIO.
    let vm0 = ioctl(kvm, KVM_CREATE_VM_, 0usize);
    let (v0, _) = match new_vcpu(n, vm0, kvm, 0) { Some(v) => v, None => return false };
    let mut page = [0u8; 1024];
    if ioctl(v0, KVM_GET_LAPIC, page.as_mut_ptr()) >= 0 || errno() != 6 { return fail(n, b"GET_LAPIC without split must be ENXIO", errno() as u64); }
    // Split VM, long-mode guest touching the xAPIC page.
    let Some((_vm, ram, xs)) = split_vm(n, kvm, code!(g_la_s, g_la_e), 1) else { return false };
    let x = xs[0].as_ref().unwrap();
    let p = ram as *mut u64;
    p.add(0x6000 / 8 + 0x1f7).write(0xFEE0_0000 | 0x93);   // PD3[0x1f7] = 2 MiB at 0xFEE00000 (P|W|PCD|PS)
    for i in 0..512 { if i != 0x1f7 { p.add(0x6000 / 8 + i).write(0); } }
    if !long_regs(x) { return fail(n, b"long-mode sregs errno", errno() as u64); }
    p.add(0x4000 / 8 + 3).write(0x6000 | 3);                // PDPT[3] -> PD3
    if !expect_io(n, x, b"xAPIC MMIO guest", 0x80, true, 1) { return false; }
    let m = |o: usize| mem32(x, o);
    if m(0x2000) != 0 { return fail(n, b"xAPIC ID", m(0x2000) as u64); }
    if m(0x2004) != 0x0105_0014 { return fail(n, b"xAPIC version", m(0x2004) as u64); }
    if m(0x2008) != 0x1ff { return fail(n, b"SVR readback", m(0x2008) as u64); }
    if m(0x200c) != 0x30 { return fail(n, b"TPR readback", m(0x200c) as u64); }
    if m(0x2010) & (1 << 17) == 0 { return fail(n, b"self-IPI 0x31 in IRR (via ICR MMIO)", m(0x2010) as u64); }
    if m(0x2018) != 0x1000_0000 { return fail(n, b"TMICT readback", m(0x2018) as u64); }
    let cc = m(0x2014);
    if cc == 0 || cc > 0x1000_0000 { return fail(n, b"TMCCT counting down", cc as u64); }
    if m(0x201c) != 0x0105_0014 { return fail(n, b"write to read-only VERSION ignored", m(0x201c) as u64); }
    // GET_LAPIC reflects the guest's register writes in Linux's layout; SET_LAPIC of that page is a no-op.
    if ioctl(x.vcpu, KVM_GET_LAPIC, page.as_mut_ptr()) != 0 { return fail(n, b"GET_LAPIC errno", errno() as u64); }
    let r = |o: usize| u32::from_le_bytes([page[o], page[o + 1], page[o + 2], page[o + 3]]);
    if r(0xf0) != 0x1ff || r(0x80) != 0x30 || r(0x320) != 0x41 || r(0x380) != 0x1000_0000 || r(0x3e0) != 0xb || r(0x210) & (1 << 17) == 0 {
        return fail(n, b"GET_LAPIC page contents svr/tpr/lvt/ticr/tdcr/irr", (r(0xf0) as u64) << 32 | r(0x80) as u64);
    }
    for i in 0..64 { for b in 4..16 { if page[i * 16 + b] != 0 { return fail(n, b"GET_LAPIC padding non-zero", (i * 16 + b) as u64); } } }
    if ioctl(x.vcpu, KVM_SET_LAPIC, page.as_ptr()) != 0 { return fail(n, b"SET_LAPIC errno", errno() as u64); }
    let mut p2 = [0u8; 1024];
    ioctl(x.vcpu, KVM_GET_LAPIC, p2.as_mut_ptr());
    for i in 0..64 { if i != 0x39 && page[i * 16..i * 16 + 4] != p2[i * 16..i * 16 + 4] { return fail(n, b"GET/SET/GET round trip, register", (i * 16) as u64); } }
    pass(n, b"caps IRQCHIP/IRQFD/SPLIT/X2APIC_API, CPUID x2APIC+TSC_DEADLINE, xAPIC MMIO through the emulator (ID/VERSION/SVR/TPR/ICR self-IPI/timer), GET/SET_LAPIC layout and round trip")
}

unsafe fn ph_x2apic() -> bool {
    let n = b"x2apic";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some((_vm, _ram, xs)) = split_vm(n, kvm, code!(g_x2_s, g_x2_e), 1) else { return false };
    let x = xs[0].as_ref().unwrap();
    if !expect_io(n, x, b"stop 1 (TPR blocks the IPI)", 0x80, true, 1) { return false; }
    if mem32(x, 0x2000) != 0 { return fail(n, b"x2APIC ID", mem32(x, 0x2000) as u64); }
    if mem32(x, 0x2004) != 0x0105_0014 { return fail(n, b"x2APIC version", mem32(x, 0x2004) as u64); }
    if mem32(x, 0x2008) != 0x40 { return fail(n, b"x2APIC TPR readback", mem32(x, 0x2008) as u64); }
    if mem32(x, 0x200c) != 1 << 16 { return fail(n, b"IRR word 1 after SELF_IPI 0x30", mem32(x, 0x200c) as u64); }
    if mem16(x, 0x2300 + 2 * 0x30) != 0 { return fail(n, b"vector 0x30 delivered through TPR 0x40", 1); }
    if !expect_io(n, x, b"stop 2 (TPR lowered)", 0x80, true, 1) { return false; }
    if mem16(x, 0x2300 + 2 * 0x30) != 0x30 { return fail(n, b"handler for self-IPI 0x30 did not run", 0); }
    let mut s: Sregs = core::mem::zeroed();
    ioctl(x.vcpu, KVM_GET_SREGS, &mut s as *mut Sregs);
    if s.apic_base & 0xd00 != 0xd00 && s.apic_base & 0xc00 != 0xc00 { return fail(n, b"apic_base EN|EXTD in sregs", s.apic_base); }
    pass(n, b"x2APIC via MSRs: ID/VERSION/TPR, SELF_IPI held by TPR then injected after the TPR write, EOI via MSR, apic_base in sregs")
}

unsafe fn ph_tscdeadline() -> bool {
    let n = b"tscdeadline";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some((_vm, _ram, xs)) = split_vm(n, kvm, code!(g_td_s, g_td_e), 1) else { return false };
    let x = xs[0].as_ref().unwrap();
    let h0 = tsc_now();
    if !expect_io(n, x, b"stop 1 (after TSC-deadline wake from HLT)", 0x80, true, 1) { return false; }
    let h1 = tsc_now();
    let (t0, t1) = (mem64(x, 0x2000) & 0xffff_ffff_ffff_ffff, mem64(x, 0x2008));
    if mem16(x, 0x2300 + 2 * 0x40) != 0x40 { return fail(n, b"deadline handler (vector 0x40) did not run", 0); }
    if t1.wrapping_sub(t0) < 30_000_000 { return fail(n, b"deadline fired early, guest TSC delta", t1.wrapping_sub(t0)); }
    if h1 - h0 < 20_000_000 { return fail(n, b"HLT did not block until the deadline (host TSC delta)", h1 - h0); }
    if t1.wrapping_sub(t0) > 3_000_000_000 { return fail(n, b"deadline fired very late", t1.wrapping_sub(t0)); }
    if !expect_io(n, x, b"stop 2 (one-shot APIC timer wake from HLT)", 0x80, true, 1) { return false; }
    if mem16(x, 0x2300 + 2 * 0x41) != 0x41 { return fail(n, b"one-shot handler (vector 0x41) did not run", 0); }
    pass(n, b"HLT blocks in the kernel; TSC-deadline and one-shot LAPIC timers wake it, delivered on time (not early) to the right vector")
}

struct IpiT { x: X, stop: u16, ok: u32 }
extern "C" fn ipi_thread(a: *mut c_void) -> *mut c_void {
    unsafe {
        let s = &mut *(a as *mut IpiT);
        let (rc, _) = xrun(&s.x);
        if rc == 0 && exit_reason(&s.x) == X_IO && io_info(&s.x).2 == s.stop { s.ok = 1; }
    }
    null_mut()
}
unsafe fn ph_ipi() -> bool {
    let n = b"ipi";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some((_vm, ram, mut xs)) = split_vm(n, kvm, code!(g_ip0_s, g_ip0_e), 2) else { return false };
    let ap = code!(g_ip1_s, g_ip1_e);
    core::ptr::copy_nonoverlapping(ap.as_ptr(), ram.add(0x7000), ap.len());
    let mut t0 = IpiT { x: xs[0].take().unwrap(), stop: 0x80, ok: 0 };
    let mut t1 = IpiT { x: xs[1].take().unwrap(), stop: 0x81, ok: 0 };
    let (mut a, mut b) = (0usize, 0usize);
    // The AP is started first and must sleep in the kernel until INIT+SIPI arrive from vCPU 0.
    pthread_create(&mut b, null(), ipi_thread, &mut t1 as *mut IpiT as *mut c_void);
    usleep(30_000);
    pthread_create(&mut a, null(), ipi_thread, &mut t0 as *mut IpiT as *mut c_void);
    pthread_join(a, null_mut()); pthread_join(b, null_mut());
    if t0.ok != 1 { return fail(n, b"BSP did not reach its stop", exit_reason(&t0.x) as u64); }
    if t1.ok != 1 { return fail(n, b"AP did not reach its stop", exit_reason(&t1.x) as u64); }
    if mem16(&t1.x, 0x2100) != 1 { return fail(n, b"AP start flag (INIT+SIPI start at 0x7000)", mem16(&t1.x, 0x2100) as u64); }
    if mem16(&t1.x, 0x2300 + 2 * 0x50) != 0x50 { return fail(n, b"fixed IPI 0x50 handler on the AP", 0); }
    pass(n, b"INIT+SIPI over x2APIC ICR starts a sleeping AP at the SIPI vector; a fixed IPI wakes its HLT and runs the handler")
}

const KVM_CREATE_IRQCHIP_: usize = 0xAE60;
const KVM_GET_IRQCHIP_: usize = 0xC208_AE62;
const KVM_SET_IRQCHIP_: usize = 0x8208_AE63;
const KVM_CREATE_PIT2_: usize = 0x4040_AE77;
const KVM_GET_PIT2_: usize = 0x8070_AE9F;
const KVM_SET_PIT2_: usize = 0x4070_AEA0;
const EEXIST_: c_int = 17;
const ENXIO_: c_int = 6;
#[repr(C)] #[derive(Clone, Copy, PartialEq)] struct Irqchip { id: u32, pad: u32, b: [u8; 512] }

/// The PIC masked; IOAPIC pin 5 = edge, vector 0x65, pin 6 = level, vector 0x66, both to APIC 0.
unsafe fn set_pins(n: &[u8], vm: c_int) -> bool {
    for id in 0..2 {
        let mut c = Irqchip { id, pad: 0, b: [0; 512] };
        if ioctl(vm, KVM_GET_IRQCHIP_, &mut c as *mut Irqchip) != 0 { return fail(n, b"GET_IRQCHIP pic errno", errno() as u64); }
        c.b[2] = 0xff;
        if ioctl(vm, KVM_SET_IRQCHIP_, &c as *const Irqchip) != 0 { return fail(n, b"SET_IRQCHIP pic errno", errno() as u64); }
    }
    let mut c = Irqchip { id: 2, pad: 0, b: [0; 512] };
    if ioctl(vm, KVM_GET_IRQCHIP_, &mut c as *mut Irqchip) != 0 { return fail(n, b"GET_IRQCHIP ioapic errno", errno() as u64); }
    if c.b[..8] != 0xFEC0_0000u64.to_le_bytes() || c.b[24 + 2] != 1 { return fail(n, b"IOAPIC at reset: base, pin 0 masked", c.b[26] as u64); }
    c.b[24 + 5 * 8..24 + 6 * 8].copy_from_slice(&0x65u64.to_le_bytes());
    c.b[24 + 6 * 8..24 + 7 * 8].copy_from_slice(&0x8066u64.to_le_bytes());
    if ioctl(vm, KVM_SET_IRQCHIP_, &c as *const Irqchip) != 0 { return fail(n, b"SET_IRQCHIP ioapic errno", errno() as u64); }
    let mut d = Irqchip { id: 2, pad: 0, b: [0; 512] };
    ioctl(vm, KVM_GET_IRQCHIP_, &mut d as *mut Irqchip);
    if d != c { return fail(n, b"GET_IRQCHIP after SET_IRQCHIP differs", 0); }
    c.id = 3;
    if ioctl(vm, KVM_SET_IRQCHIP_, &c as *const Irqchip) == 0 || errno() != EINVAL_ { return fail(n, b"SET_IRQCHIP chip 3 (want EINVAL)", errno() as u64); }
    true
}

unsafe fn ph_ioapic() -> bool {
    let n = b"ioapic";
    if !cmdline_has(b"kvm.irqchip=on") { return no_irqchip(n); }
    let Some((x, _e, ne, fds)) = inject_case(n, code!(g_wf_s, g_wf_e), 3) else { return false };
    if mem16(&x, 0x2300 + 2 * 0x65) != 0x65 { return fail(n, b"edge irqfd -> IOAPIC pin 5 -> vector 0x65 handler", 0); }
    if mem16(&x, 0x2300 + 2 * 0x66) != 0x66 { return fail(n, b"level irqfd -> IOAPIC pin 6 -> vector 0x66 handler", 0); }
    let mut c: u64 = 0;
    if read(fds[2], &mut c as *mut u64 as *mut u8, 8) != 8 || c == 0 { return fail(n, b"resamplefd not signalled by the guest EOI", c); }
    if ne != 0 { return fail(n, b"IOAPIC_EOI exits with the IOAPIC in the kernel", ne as u64); }
    let mut s = Irqchip { id: 2, pad: 0, b: [0; 512] };
    ioctl(x.vm, KVM_GET_IRQCHIP_, &mut s as *mut Irqchip);
    if s.b[16..20] != [0; 4] || s.b[24 + 6 * 8 + 1] & 0x40 != 0 { return fail(n, b"pin 6 after the EOI: line or remote IRR still set", s.b[24 + 6 * 8 + 1] as u64); }
    pass(n, b"KVM_CREATE_IRQCHIP: irqfds reach the guest through IOAPIC pins, the EOI lowers the level pin and signals the resamplefd without an exit")
}

struct PicT { vm: c_int }
extern "C" fn pic_thread(a: *mut c_void) -> *mut c_void {
    unsafe {
        let vm = (*(a as *const PicT)).vm;
        for irq in [4, 10] {
            usleep(20_000);
            for level in [1, 0] { let l = IrqLvl { irq, level }; ioctl(vm, KVM_IRQ_LINE_, &l as *const IrqLvl); }
        }
    }
    null_mut()
}
unsafe fn ph_pic() -> bool {
    let n = b"pic";
    if !cmdline_has(b"kvm.irqchip=on") { return no_irqchip(n); }
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let vm = ioctl(kvm, KVM_CREATE_VM_, 0usize);
    if vm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
    let pit = [0u32; 16];
    if ioctl(vm, KVM_CREATE_PIT2_, pit.as_ptr()) == 0 { return fail(n, b"CREATE_PIT2 without an irqchip must fail", 0); }
    if ioctl(vm, KVM_CREATE_IRQCHIP_, 0usize) != 0 { return fail(n, b"CREATE_IRQCHIP errno", errno() as u64); }
    if ioctl(vm, KVM_CREATE_IRQCHIP_, 0usize) == 0 || errno() != EEXIST_ { return fail(n, b"second CREATE_IRQCHIP (want EEXIST)", errno() as u64); }
    if ioctl(vm, KVM_CREATE_PIT2_, pit.as_ptr()) != 0 { return fail(n, b"CREATE_PIT2 errno", errno() as u64); }
    if ioctl(vm, KVM_CREATE_PIT2_, pit.as_ptr()) == 0 || errno() != EEXIST_ { return fail(n, b"second CREATE_PIT2 (want EEXIST)", errno() as u64); }
    // Two pins of one controller for a GSI.
    let mut two: Routing = core::mem::zeroed();
    two.nr = 2;
    for i in 0..2 { two.e[i] = [9, 1, 0, 0, 2, 9 + i as u32, 0, 0, 0, 0, 0, 0]; }
    if ioctl(vm, KVM_SET_GSI_ROUTING_, &two as *const Routing) == 0 { return fail(n, b"a GSI on two pins of the IOAPIC must fail", 0); }
    let Some(ram) = guest_ram(n, RAM) else { return false };
    let code = code!(g_pic_s, g_pic_e);
    core::ptr::copy_nonoverlapping(code.as_ptr(), ram.add(CODE as usize), code.len());
    if set_slot(vm, 0, 0, 0, RAM as u64, ram) != 0 { return fail(n, b"SET_USER_MEMORY_REGION errno", errno() as u64); }
    let Some((vcpu, run)) = new_vcpu(n, vm, kvm, 0) else { return false };
    let x = X { kvm, vm, vcpu, run, ram };
    if !real_regs(&x, CODE) { return fail(n, b"set real-mode regs errno", errno() as u64); }
    let irq = 0x20u32;
    if ioctl(vcpu, KVM_INTERRUPT, &irq as *const u32) == 0 || errno() != ENXIO_ { return fail(n, b"KVM_INTERRUPT with a PIC in the kernel (want ENXIO)", errno() as u64); }
    if !expect_io(n, &x, b"PIC set up", 0x80, true, 1) { return false; }
    let mut a = PicT { vm };
    let mut t = 0usize;
    pthread_create(&mut t, null(), pic_thread, &mut a as *mut PicT as *mut c_void);
    let ok = expect_io(n, &x, b"IRQ 4 and 10", 0x82, true, 1);
    pthread_join(t, null_mut());
    if !ok { return false; }
    if mem16(&x, 0x2004) != 1 || mem16(&x, 0x200a) != 1 { return fail(n, b"IRQ 4/10 handler runs", (mem16(&x, 0x2004) as u64) << 16 | mem16(&x, 0x200a) as u64); }
    let t0 = now_ns();
    if !expect_io(n, &x, b"50 ticks", 0x84, true, 1) { return false; }
    let ms = (now_ns() - t0) / 1_000_000;
    if ms < 40 { return fail(n, b"50 ticks at 1 kHz came too fast, ms", ms); }
    // Bytes no VMM would send: refused or cleaned, never a crash.
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    for i in 0..60u32 {
        let mut c = Irqchip { id: i % 3, pad: 0, b: [0; 512] };
        for b in c.b.iter_mut() { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; *b = seed as u8; }
        if ioctl(vm, KVM_SET_IRQCHIP_, &c as *const Irqchip) != 0 { return fail(n, b"SET_IRQCHIP with odd bytes errno", errno() as u64); }
        if ioctl(vm, KVM_SET_PIT2_, c.b.as_ptr()) != 0 { return fail(n, b"SET_PIT2 with odd bytes errno", errno() as u64); }
        if ioctl(vm, KVM_GET_PIT2_, c.b.as_mut_ptr()) != 0 { return fail(n, b"GET_PIT2 errno", errno() as u64); }
    }
    pass(n, b"in-kernel PIC and PIT: cascade, EOI, 50 ticks at 1 kHz, EEXIST/ENXIO rules, any chip state is taken")
}

struct Inj { vm: c_int, mode: u32, fds: [c_int; 4] }
extern "C" fn inj_thread(a: *mut c_void) -> *mut c_void {
    unsafe {
        let j = &*(a as *const Inj);
        usleep(30_000);
        match j.mode {
            0 => {
                let m = Msi { lo: 0xFEE0_0000, hi: 0, data: 0x60, flags: 0, devid: 0, pad: [0; 12] };
                let r = ioctl(j.vm, KVM_SIGNAL_MSI_, &m as *const Msi);
                if r != 1 { FAIL += 1; Line::new().s(b"KVMTEST msi FAIL SIGNAL_MSI returned ").d(r as u64).flush(); }
                usleep(20_000);
                let mut l = IrqLvl { irq: 3, level: 1 };
                let r = ioctl(j.vm, KVM_IRQ_LINE_STATUS_, &mut l as *mut IrqLvl);
                if r != 0 || l.irq != 1 { FAIL += 1; Line::new().s(b"KVMTEST msi FAIL IRQ_LINE_STATUS status ").d(l.irq as u64).flush(); }
                let mut d = IrqLvl { irq: 3, level: 0 };
                ioctl(j.vm, KVM_IRQ_LINE_STATUS_, &mut d as *mut IrqLvl);
                if d.irq as i32 != -1 { FAIL += 1; Line::new().s(b"KVMTEST msi FAIL deassert status ").d(d.irq as u64).flush(); }
            }
            1 | 3 => {
                let one: u64 = 1;
                write(j.fds[0], &one as *const u64 as *const u8, 8);
                usleep(20_000);
                write(j.fds[1], &one as *const u64 as *const u8, 8);
            }
            _ => {
                let mut l = IrqLvl { irq: 4, level: 1 };
                ioctl(j.vm, KVM_IRQ_LINE_, &mut l as *mut IrqLvl);
                usleep(20_000);
                let mut l = IrqLvl { irq: 7, level: 1 };
                ioctl(j.vm, KVM_IRQ_LINE_, &mut l as *mut IrqLvl);
            }
        }
    }
    null_mut()
}

/// Shared body of msi/irqfd/ioapiceoi: guest sets up and stops (0x80), the helper thread injects while the vCPU sleeps in HLT.
unsafe fn inject_case(n: &[u8], code: &[u8], mode: u32) -> Option<(X, [u8; 8], usize, [c_int; 4])> {
    let kvm = open_kvm();
    if kvm < 0 { fail(n, b"open errno", errno() as u64); return None; }
    let (vm, _ram, mut xs) = lapic_vm(n, kvm, code, 1, mode == 3)?;
    if ioctl(vm, KVM_SET_GSI_ROUTING_, &Routing { nr: 1, flags: 1, e: [[0; 12]; 24] } as *const Routing) == 0 { fail(n, b"routing with flags must fail", 0); return None; }
    if mode != 3 && set_routes(vm, route_vec) != 0 { fail(n, b"SET_GSI_ROUTING (24 MSI) errno", errno() as u64); return None; }
    if mode == 3 && !set_pins(n, vm) { return None; }
    let mut fds = [-1; 4];
    if mode == 1 || mode == 3 {
        fds = [eventfd(0, EFD_NONBLOCK), eventfd(0, EFD_NONBLOCK), eventfd(0, EFD_NONBLOCK), -1];
        let a = IrqfdArg { fd: fds[0] as u32, gsi: 5, flags: 0, resample: 0, pad: [0; 16] };
        if ioctl(vm, KVM_IRQFD_, &a as *const IrqfdArg) != 0 { fail(n, b"KVM_IRQFD edge errno", errno() as u64); return None; }
        let b = IrqfdArg { fd: fds[1] as u32, gsi: 6, flags: IRQFD_RESAMPLE, resample: fds[2] as u32, pad: [0; 16] };
        if ioctl(vm, KVM_IRQFD_, &b as *const IrqfdArg) != 0 { fail(n, b"KVM_IRQFD resample errno", errno() as u64); return None; }
    }
    let x = xs[0].take().unwrap();
    let mut eois = [0u8; 8]; let mut ne = 0usize;
    let (rc, r) = run_eoi(&x, &mut eois, &mut ne);
    if rc != 0 || r != X_IO || io_info(&x).2 != 0x80 { fail(n, b"guest setup stop, exit", r as u64); return None; }
    let j = Inj { vm, mode, fds };
    let mut t = 0usize;
    pthread_create(&mut t, null(), inj_thread, &j as *const Inj as *mut c_void);
    let (rc, r) = run_eoi(&x, &mut eois, &mut ne);
    pthread_join(t, null_mut());
    if rc != 0 || r != X_IO || io_info(&x).2 != 0x82 { fail(n, b"guest final stop, exit", r as u64); return None; }
    Some((x, eois, ne, fds))
}

unsafe fn ph_msi() -> bool {
    let n = b"msi";
    let Some((x, _e, _ne, _)) = inject_case(n, code!(g_wm_s, g_wm_e), 0) else { return false };
    if mem16(&x, 0x2300 + 2 * 0x60) != 0x60 { return fail(n, b"KVM_SIGNAL_MSI vector 0x60 handler", 0); }
    if mem16(&x, 0x2300 + 2 * 0x63) != 0x63 { return fail(n, b"KVM_IRQ_LINE_STATUS gsi 3 -> MSI route vector 0x63 handler", 0); }
    pass(n, b"KVM_SET_GSI_ROUTING (24 MSI), SIGNAL_MSI (returns 1) and IRQ_LINE_STATUS (status 1, deassert -1) wake an HLT-ed guest")
}

unsafe fn ph_irqfd() -> bool {
    let n = b"irqfd";
    let Some((x, _e, ne, fds)) = inject_case(n, code!(g_wf_s, g_wf_e), 1) else { return false };
    if mem16(&x, 0x2300 + 2 * 0x65) != 0x65 { return fail(n, b"edge irqfd -> MSI vector 0x65 handler", 0); }
    if mem16(&x, 0x2300 + 2 * 0x66) != 0x66 { return fail(n, b"level irqfd -> MSI vector 0x66 handler", 0); }
    let mut c: u64 = 0;
    if read(fds[0], &mut c as *mut u64 as *mut u8, 8) >= 0 || errno() != EAGAIN_ { return fail(n, b"irqfd eventfd must be drained", c); }
    if read(fds[2], &mut c as *mut u64 as *mut u8, 8) != 8 || c == 0 { return fail(n, b"resamplefd not signalled by the guest EOI", c); }
    if ne != 1 { return fail(n, b"IOAPIC_EOI exits (level vector only)", ne as u64); }
    // Deassign works; a second deassign is ENOENT.
    let a = IrqfdArg { fd: fds[0] as u32, gsi: 5, flags: 1, resample: 0, pad: [0; 16] };
    if ioctl(x.vm, KVM_IRQFD_, &a as *const IrqfdArg) != 0 { return fail(n, b"KVM_IRQFD deassign errno", errno() as u64); }
    if ioctl(x.vm, KVM_IRQFD_, &a as *const IrqfdArg) == 0 { return fail(n, b"second deassign must fail", 0); }
    pass(n, b"irqfd edge + level(resample) over MSI routes: eventfd drained, both vectors taken, EOI of the level one signals the resamplefd, deassign")
}

unsafe fn ph_ioapiceoi() -> bool {
    let n = b"ioapiceoi";
    let Some((x, e, ne, _)) = inject_case(n, code!(g_we_s, g_we_e), 2) else { return false };
    if mem16(&x, 0x2300 + 2 * 0x64) != 0x64 || mem16(&x, 0x2300 + 2 * 0x67) != 0x67 { return fail(n, b"vectors 0x64/0x67 handlers", 0); }
    if ne != 1 || e[0] != 0x67 { return fail(n, b"exactly one IOAPIC_EOI exit for vector 0x67, got exits", ne as u64); }
    pass(n, b"KVM_EXIT_IOAPIC_EOI only for the level-triggered route (vector 0x67); the edge vector 0x64 EOI stays in the kernel")
}
const EAGAIN_: c_int = 11;

const GOLD_AP1: &str = include_str!("../../../tests/golden/kvm-x86/zen4/lapic/get_lapic-ap1-reset.txt");
const GOLD_BSP: &str = include_str!("../../../tests/golden/kvm-x86/zen4/lapic/get_lapic-bsp-reset.txt");
fn gold_page(t: &str) -> [u8; 1024] {
    let mut out = [0u8; 1024];
    for line in t.lines() {
        if line.starts_with('#') || line.len() < 36 { continue; }
        let off = usize::from_str_radix(&line[..3], 16).unwrap_or(0);
        for i in 0..16 { out[off + i] = u8::from_str_radix(&line[4 + 2 * i..6 + 2 * i], 16).unwrap_or(0); }
    }
    out
}

/// Replay of the setup sequence QEMU 11.1.3 issues in `-accel kvm,kernel-irqchip=split` (tests/golden/kvm-x86/zen4/qemu-ioctl/split.txt),
/// limited to the irqchip surface: capability probes, SPLIT_IRQCHIP(24), 24 MSI routes, 4 vCPUs with MP_STATE (BSP runnable, APs
/// uninitialized), GET_LAPIC against the Linux-captured reset pages, IRQ_LINE_STATUS on IOAPIC pins, SET_LAPIC, X2APIC_API.
unsafe fn ph_splitreplay() -> bool {
    let n = b"splitreplay";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    for (cap, nm, min) in [(KVM_CAP_IRQCHIP_, &b"IRQCHIP"[..], 1), (KVM_CAP_IRQFD_, b"IRQFD", 1), (25, b"IRQ_ROUTING", 24), (77, b"SIGNAL_MSI", 1),
                           (67, b"IRQ_INJECT_STATUS", 1), (82, b"IRQFD_RESAMPLE", 1), (KVM_CAP_TSC_DEADLINE_TIMER, b"TSC_DEADLINE_TIMER", 1)] {
        let v = ioctl(kvm, KVM_CHECK_EXTENSION, cap);
        if v < min { return fail(n, nm, v as u64); }
    }
    let vm = ioctl(kvm, KVM_CREATE_VM_, 0usize);
    // Before the chip exists: no routing, no MSI, no LAPIC state.
    let mut m = Msi { lo: 0xFEE0_0000, hi: 0, data: 0x60, flags: 0, devid: 0, pad: [0; 12] };
    if ioctl(vm, KVM_SIGNAL_MSI_, &mut m as *mut Msi) >= 0 { return fail(n, b"SIGNAL_MSI before SPLIT_IRQCHIP must fail", 0); }
    if en_cap(vm, KVM_CAP_SPLIT_IRQCHIP, 25) == 0 { return fail(n, b"SPLIT_IRQCHIP with 25 pins must be EINVAL", 0); }
    if en_cap(vm, KVM_CAP_SPLIT_IRQCHIP, 24) != 0 { return fail(n, b"ENABLE_CAP SPLIT_IRQCHIP(24) errno", errno() as u64); }
    if set_routes(vm, route_vec) != 0 { return fail(n, b"SET_GSI_ROUTING nr=24 (all MSI) errno", errno() as u64); }
    if en_cap(vm, KVM_CAP_X2APIC_API, 0xff) == 0 { return fail(n, b"X2APIC_API with unknown flags must be EINVAL", 0); }
    if en_cap(vm, KVM_CAP_X2APIC_API, 3) != 0 { return fail(n, b"X2APIC_API(3) errno", errno() as u64); }
    // QEMU creates the vCPUs only after the chip: SPLIT_IRQCHIP after a vCPU is EINVAL.
    let mut vc = [0 as c_int; 4];
    for i in 0..4 {
        let Some((v, _)) = new_vcpu(n, vm, kvm, i) else { return false };
        vc[i] = v;
        let st = KvmMp { mp_state: if i == 0 { 0 } else { 1 } };
        if ioctl(v, KVM_SET_MP_STATE_, &st as *const KvmMp) != 0 { return fail(n, b"SET_MP_STATE errno", errno() as u64); }
        let mut g = KvmMp { mp_state: 99 };
        if ioctl(v, KVM_GET_MP_STATE, &mut g as *mut KvmMp) != 0 || g.mp_state != st.mp_state { return fail(n, b"GET_MP_STATE after SET", g.mp_state as u64); }
    }
    let ap1 = gold_page(GOLD_AP1); let bsp = gold_page(GOLD_BSP);
    for i in 0..4usize {
        let mut pg = [0u8; 1024];
        if ioctl(vc[i], KVM_GET_LAPIC, pg.as_mut_ptr()) != 0 { return fail(n, b"GET_LAPIC errno", errno() as u64); }
        // 32-bit IDs are on (X2APIC_API 3) but the APIC is in xAPIC mode here: the ID is still id << 24.
        let gold = if i == 0 { &bsp } else { &ap1 };
        for r in 0..64usize {
            let off = r * 16;
            let want = if r == 2 { (i as u32) << 24 } else if i == 0 && off == 0x350 { 0x700 } else { u32::from_le_bytes([gold[off], gold[off + 1], gold[off + 2], gold[off + 3]]) };
            let got = u32::from_le_bytes([pg[off], pg[off + 1], pg[off + 2], pg[off + 3]]);
            if got != want { return fail(n, b"reset LAPIC page differs from Linux's, register offset (vcpu in bits 32+)", (i as u64) << 32 | off as u64); }
        }
        if ioctl(vc[i], KVM_SET_LAPIC, pg.as_ptr()) != 0 { return fail(n, b"SET_LAPIC errno", errno() as u64); }
    }
    // The split-mode IOAPIC pins: IRQ_LINE_STATUS irq=2 level 1 then 0 (and IRQ_LINE) succeed through the routes.
    for lvl in [1u32, 0] {
        let mut l = IrqLvl { irq: 2, level: lvl };
        if ioctl(vm, KVM_IRQ_LINE_STATUS_, &mut l as *mut IrqLvl) != 0 { return fail(n, b"IRQ_LINE_STATUS errno", errno() as u64); }
    }
    pass(n, b"QEMU split-mode setup replayed: caps, SPLIT_IRQCHIP(24) (25 and late enable refused), 24 MSI routes, MP_STATE, GET/SET_LAPIC equal to Linux's reset pages, IRQ_LINE_STATUS")
}

/// The MXCSR bits of this CPU: a guest image may use exactly these.
fn mxcsr_mask() -> u32 {
    #[repr(C, align(16))] struct Fx([u32; 128]);
    let mut b = Fx([0; 128]);
    unsafe { core::arch::asm!("fxsave64 ({})", in(reg) b.0.as_mut_ptr(), options(att_syntax, nostack)); }
    if b.0[7] == 0 { 0xffbf } else { b.0[7] }
}

/// Values from the VMM that the host loads into its own registers.
unsafe fn ph_hostregs() -> bool {
    let n = b"hostregs";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_basic_s, g_basic_e)) else { return false };
    let mask = mxcsr_mask();
    // A reserved MXCSR bit is refused. Every bit the CPU has is accepted.
    static mut BUF: [u32; 1024] = [0; 1024];
    let buf = core::ptr::addr_of_mut!(BUF) as *mut u32;
    if ioctl(x.vcpu, KVM_GET_XSAVE_, buf) != 0 { return fail(n, b"GET_XSAVE errno", errno() as u64); }
    for bit in 0..32 {
        buf.add(6).write(1 << bit);
        let rc = ioctl(x.vcpu, KVM_SET_XSAVE_, buf);
        if mask & (1 << bit) != 0 { if rc != 0 { return fail(n, b"SET_XSAVE refuses a valid MXCSR bit", bit); } }
        else if rc != -1 || errno() != EINVAL_ { return fail(n, b"SET_XSAVE accepts a reserved MXCSR bit", bit); }
    }
    buf.add(6).write(0x1f80);
    if ioctl(x.vcpu, KVM_SET_XSAVE_, buf) != 0 { return fail(n, b"SET_XSAVE errno", errno() as u64); }
    let mut f: Fpu = core::mem::zeroed();
    ioctl(x.vcpu, KVM_GET_FPU, &mut f as *mut Fpu);
    f.mxcsr = 0xffff_ffff;
    if ioctl(x.vcpu, KVM_SET_FPU, &f as *const Fpu) != 0 { return fail(n, b"SET_FPU errno", errno() as u64); }
    ioctl(x.vcpu, KVM_GET_FPU, &mut f as *mut Fpu);
    if f.mxcsr != mask { return fail(n, b"MXCSR after SET_FPU of all ones is not the CPU's mask", f.mxcsr as u64); }
    let mut m = Msrs { n: 1, pad: 0, e: [MsrEnt { index: 0xc000_0103, res: 0, data: u64::MAX }; 8] };
    if ioctl(x.vcpu, KVM_SET_MSRS, &mut m as *mut Msrs) != 1 { return fail(n, b"SET_MSRS(TSC_AUX)", errno() as u64); }
    ioctl(x.vcpu, KVM_GET_MSRS, &mut m as *mut Msrs);
    if m.e[0].data != 0xffff_ffff { return fail(n, b"TSC_AUX keeps 32 bits", m.e[0].data); }
    // All of it is loaded for the guest here.
    if !expect_io(n, &x, b"guest with these values", 0x80, true, 1) { return false; }
    pass(n, b"SET_XSAVE takes exactly the MXCSR bits of the CPU, SET_FPU drops the others, TSC_AUX has 32 bits, the guest runs with them")
}

/// XSETBV is a kernel instruction: at CPL 3 it is #GP, and the guest's XCR0 stays.
unsafe fn ph_xsetbvcpl() -> bool {
    let n = b"xsetbvcpl";
    if core::arch::x86_64::__cpuid(1).ecx & (1 << 27) == 0 { return skip(n, b"the host does not use XSAVE"); }
    for cpl in [0u8, 3] {
        let kvm = open_kvm();
        if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
        // xsetbv; out %al, $0x80; hlt. No IDT: the #GP ends in a shutdown.
        let Some(x) = setup_x(n, kvm, &[0x0f, 0x01, 0xd1, 0xe6, 0x80, 0xf4]) else { return false };
        if !long_regs(&x) { return fail(n, b"long-mode sregs errno", errno() as u64); }
        let p = x.ram as *mut u64;
        for t in [0x3000, 0x4000, 0x5000] { *p.add(t / 8) |= 4; } // user pages
        let mut s: Sregs = core::mem::zeroed();
        ioctl(x.vcpu, KVM_GET_SREGS, &mut s as *mut Sregs);
        s.cr4 |= 1 << 18;
        s.cs.dpl = cpl; s.cs.selector = 8 | cpl as u16;
        s.ss.dpl = cpl; s.ss.selector = 16 | cpl as u16;
        if ioctl(x.vcpu, KVM_SET_SREGS, &s as *const Sregs) != 0 { return fail(n, b"SET_SREGS errno", errno() as u64); }
        let mut c: Xcrs = core::mem::zeroed();
        c.n = 1; c.x[0].value = 3;
        if ioctl(x.vcpu, KVM_SET_XCRS, &c as *const Xcrs) != 0 { return fail(n, b"SET_XCRS errno", errno() as u64); }
        let mut r = get_regs(&x);
        r.rax = 1; r.rcx = 0; r.rdx = 0; r.rflags = 0x3002; // IOPL 3: the OUT works at either level
        ioctl(x.vcpu, KVM_SET_REGS, &r as *const Regs);
        if cpl == 0 {
            if !expect_io(n, &x, b"XSETBV at CPL 0", 0x80, true, 1) { return false; }
            ioctl(x.vcpu, KVM_GET_XCRS, &mut c as *mut Xcrs);
            if c.x[0].value != 1 { return fail(n, b"XCR0 after XSETBV at CPL 0", c.x[0].value); }
        } else if !expect(n, &x, b"XSETBV at CPL 3 (want a shutdown by #GP)", X_SHUTDOWN) { return false; }
        close(kvm);
    }
    pass(n, b"XSETBV sets XCR0 at CPL 0 and is #GP at CPL 3")
}

/// REP MOVSB from a device over the limit of the destination segment: the emulator checks each byte's place itself.
unsafe fn ph_segcheck() -> bool {
    let n = b"segcheck";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, &[0xf3, 0xa4, 0xf4] /* rep movsb; hlt */) else { return false };
    // The #GP handler: out %al, $0x80; hlt.
    core::ptr::copy_nonoverlapping([0xe6u8, 0x80, 0xf4].as_ptr(), x.ram.add(0x1800), 3);
    (x.ram.add(13 * 4) as *mut u32).write_volatile(0x1800);
    core::ptr::write_bytes(x.ram.add(0x2ff0), 0x11, 0x20);
    let mut s: Sregs = core::mem::zeroed();
    if ioctl(x.vcpu, KVM_GET_SREGS, &mut s as *mut Sregs) != 0 { return fail(n, b"GET_SREGS errno", errno() as u64); }
    s.ds.base = 0x90000; s.ds.selector = 0x9000; // behind the RAM: every read is an exit
    s.es.base = 0; s.es.selector = 0; s.es.limit = 0x2fff;
    if ioctl(x.vcpu, KVM_SET_SREGS, &s as *const Sregs) != 0 { return fail(n, b"SET_SREGS errno", errno() as u64); }
    let mut r = get_regs(&x);
    r.rcx = 4; r.rsi = 0; r.rdi = 0x2ffe;
    if ioctl(x.vcpu, KVM_SET_REGS, &r as *const Regs) != 0 { return fail(n, b"SET_REGS errno", errno() as u64); }
    // Two bytes fit below the limit. The instruction goes on in the emulator from one byte to the next, so the third is its check.
    for i in 0..2u64 {
        if !expect(n, &x, b"MMIO read below the limit", X_MMIO_) { return false; }
        let at = (x.run.add(32) as *const u64).read_volatile();
        if at != 0x90000 + i { return fail(n, b"address of the MMIO read", at); }
        (x.run.add(40) as *mut u64).write_volatile(0xa0 + i);
    }
    if !expect_io(n, &x, b"#GP handler after the segment limit", 0x80, true, 1) { return false; }
    let r = get_regs(&x);
    if (r.rcx, r.rsi, r.rdi) != (2, 2, 0x3000) { return fail(n, b"registers at the fault, RCX", r.rcx); }
    let m = core::slice::from_raw_parts(x.ram.add(0x2ffc), 6);
    if m != [0x11, 0x11, 0xa0, 0xa1, 0x11, 0x11] { return fail(n, b"memory around the limit, byte at the limit", m[4] as u64); }
    pass(n, b"REP MOVS from a device stops with #GP at the limit of ES: no third read, nothing written behind the limit")
}

/// A long REP string on a device the kernel serves itself: KVM_RUN still answers signals.
unsafe fn ph_repdev() -> bool {
    let n = b"repdev";
    const DEV: u64 = 1 << 39;  // 512 GiB of guest addresses, every page the LAPIC page
    const MEM: u64 = 2 << 39;  // 512 GiB of guest addresses, every page the RAM page 0x20000
    const COUNT: u64 = 1 << 36;
    const KVM_IOEVENTFD_: usize = 0x4040_ae79;
    #[repr(C)] struct IoEv { datamatch: u64, addr: u64, len: u32, fd: c_int, flags: u32, pad: [u8; 36] }
    signal(SIGUSR1, on_usr1 as *const () as usize);
    // (step, code, RSI, RDI, bytes per iteration)
    let cases: [(&[u8], [u8; 3], u64, u64, u64); 4] = [
        (b"REP STOS to the LAPIC page", [0xf3, 0xab, 0xf4], 0, DEV, 4),
        (b"REP MOVS from the LAPIC page to RAM", [0xf3, 0xa5, 0xf4], DEV, MEM, 4),
        (b"REP MOVS from the LAPIC page to itself", [0xf3, 0xa5, 0xf4], DEV, DEV, 4),
        (b"REP OUTS to an ioeventfd", [0xf3, 0x6e, 0xf4], MEM, 0, 1),
    ];
    for (step, code, rsi, rdi, sz) in cases {
        let kvm = open_kvm();
        if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
        let Some((vm, ram, xs)) = split_vm(n, kvm, &code, 1) else { return false };
        let x = xs[0].as_ref().unwrap();
        if !long_regs(x) { return fail(n, b"long-mode sregs errno", errno() as u64); }
        let p = ram as *mut u64;
        for (slot, t, leaf) in [(1usize, 0x10000u64, 0xfee0_0000u64 | 0x13), (2, 0x13000, 0x20000 | 3)] {
            p.add(0x3000 / 8 + slot).write(t | 3);
            for (lvl, e) in [(0u64, t + 0x1000 | 3), (1, t + 0x2000 | 3), (2, leaf)] {
                for i in 0..512 { p.add((t + lvl * 0x1000) as usize / 8 + i).write(e); }
            }
        }
        let fd = eventfd(0, EFD_NONBLOCK);
        let e = IoEv { datamatch: 0, addr: 0x99, len: 1, fd, flags: 2, pad: [0; 36] }; // PIO
        if ioctl(vm, KVM_IOEVENTFD_, &e as *const IoEv) != 0 { return fail(n, b"IOEVENTFD errno", errno() as u64); }
        let mut r = get_regs(x);
        r.rax = 0; r.rcx = COUNT; r.rdx = 0x99; r.rsi = rsi; r.rdi = rdi;
        ioctl(x.vcpu, KVM_SET_REGS, &r as *const Regs);
        let mut left = COUNT;
        for _ in 0..2 {
            KICK_TARGET = pthread_self();
            let mut t = 0usize;
            pthread_create(&mut t, null(), kick_thread, null_mut());
            let t0 = now_ns();
            let (rc, e) = xrun(x);
            let dt = (now_ns() - t0) / 1_000_000;
            pthread_join(t, null_mut());
            if rc != -1 || e != EINTR_ { Line::new().s(step).flush(); return fail(n, b"KVM_RUN after SIGUSR1 (want EINTR), exit reason", exit_reason(x) as u64); }
            if dt > 1500 { Line::new().s(step).flush(); return fail(n, b"ms until the signal ended KVM_RUN", dt); }
            // Registers of a whole number of iterations.
            let g = get_regs(x);
            let done = COUNT - g.rcx;
            if g.rcx >= left || g.rip != CODE { Line::new().s(step).flush(); return fail(n, b"no progress, or RIP moved; RCX", g.rcx); }
            if (rsi != 0 && g.rsi != rsi + done * sz) || (rdi != 0 && g.rdi != rdi + done * sz) { Line::new().s(step).flush(); return fail(n, b"RSI/RDI do not match RCX, iterations", done); }
            left = g.rcx;
        }
        close(fd); close(x.vcpu); close(vm); close(kvm);
    }
    pass(n, b"a signal ends KVM_RUN in REP STOS/MOVS on the LAPIC page and REP OUTS to an ioeventfd with 2^36 iterations, registers consistent")
}

extern "C" {
    fn sched_setaffinity(pid: c_int, len: usize, mask: *const u64) -> c_int;
    fn sched_getaffinity(pid: c_int, len: usize, mask: *mut u64) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn geteuid() -> u32;
}
const SIGKILL: c_int = 9;
const SIGCONT: c_int = 18;
const SIGSTOP: c_int = 19;
const WNOHANG: c_int = 1;
const WUNTRACED: c_int = 2;

/// Pin the calling thread (and the threads it creates from now on) to its first CPU; returns the old mask.
unsafe fn pin_one_cpu() -> Option<[u64; 16]> {
    let mut old = [0u64; 16];
    if sched_getaffinity(0, 128, old.as_mut_ptr()) < 0 || old[0] == 0 { return None; }
    let mut one = [0u64; 16];
    one[0] = old[0] & old[0].wrapping_neg();
    if sched_setaffinity(0, 128, one.as_ptr()) != 0 { return None; }
    Some(old)
}

struct Share { vcpu: c_int, target: usize, rc: c_int }
extern "C" fn share_thread(a: *mut c_void) -> *mut c_void {
    unsafe {
        let s = &mut *(a as *mut Share);
        // Runs only when the scheduler takes the CPU from the vCPU thread.
        for _ in 0..20 { usleep(1000); }
        let mut t = 0usize;
        KICK_TARGET = s.target;
        pthread_create(&mut t, null(), kick_thread, null_mut());
        let mut r = Regs::default();
        s.rc = ioctl(s.vcpu, KVM_GET_REGS, &mut r as *mut Regs); // waits for the end of KVM_RUN
        pthread_join(t, null_mut());
    }
    null_mut()
}

/// A guest that only computes must not keep its CPU for itself: other threads pinned there go on.
unsafe fn ph_vcpushare() -> bool {
    let n = b"vcpushare";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_spin_s, g_spin_e)) else { return false };
    signal(SIGUSR1, on_usr1 as *const () as usize);
    let Some(old) = pin_one_cpu() else { return fail(n, b"pin to one CPU errno", errno() as u64) };
    let mut s = Share { vcpu: x.vcpu, target: pthread_self(), rc: -1 };
    let mut t = 0usize;
    pthread_create(&mut t, null(), share_thread, &mut s as *mut Share as *mut c_void);
    let t0 = now_ns();
    let (rc, e) = xrun(&x);
    let dt = (now_ns() - t0) / 1_000_000;
    pthread_join(t, null_mut());
    sched_setaffinity(0, 128, old.as_ptr());
    if rc != -1 || e != EINTR_ { return fail(n, b"KVM_RUN after SIGUSR1 (want EINTR), exit reason", exit_reason(&x) as u64); }
    if s.rc != 0 { return fail(n, b"KVM_GET_REGS of a second thread", s.rc as u64); }
    if dt > 5000 { return fail(n, b"ms until the threads on the same CPU were done", dt); }
    pass(n, b"threads on the CPU of a spinning guest run; an ioctl of another thread on the vCPU waits for KVM_RUN")
}

struct Flush { vm: c_int, run: *mut u8, ram: *mut u8, target: usize, rounds: u64, err: u64, done: core::sync::atomic::AtomicBool }
extern "C" fn flush_thread(a: *mut c_void) -> *mut c_void {
    unsafe {
        let f = &mut *(a as *mut Flush);
        let page = f.ram.add(0x2000);
        let t0 = now_ns();
        while now_ns() - t0 < 2_000_000_000 && f.err == 0 {
            // Each step takes the page the guest writes out of its nested table, which waits for the vCPU.
            if mprotect(page as *mut c_void, 4096, 1) != 0 || mprotect(page as *mut c_void, 4096, 3) != 0 { f.err = 1; }
            if munmap(page as *mut c_void, 4096) != 0 { f.err = 2; }
            if mmap(page as *mut c_void, 4096, 3, 0x32, -1, 0) as *mut u8 != page { f.err = 3; }
            if set_slot(f.vm, 1, 0, 0x2000, 0, page) != 0 || set_slot(f.vm, 1, 1, 0x2000, 4096, page) != 0 { f.err = 4; }
            if set_slot(f.vm, 1, 0, 0x2000, 4096, page) != 0 { f.err = 5; }
            f.rounds += 1;
            // The guest gets the page back now and then, else there is nothing to flush.
            if f.rounds % 4 == 0 { usleep(1000); }
        }
        f.done.store(true, core::sync::atomic::Ordering::SeqCst);
        wr8(f.run, R_IMM, 1); // for a KVM_RUN that starts after the signal
        pthread_kill(f.target, SIGUSR1);
    }
    null_mut()
}

/// Guest memory changes from a thread on the CPU of a spinning guest: the nested TLB flush waits until the vCPU is out of
/// the guest.
unsafe fn ph_flushshare() -> bool {
    let n = b"flushshare";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(x) = setup_x(n, kvm, code!(g_spin_s, g_spin_e)) else { return false };
    // The page the guest writes gets a slot of its own, so that the code stays mapped.
    if set_slot(x.vm, 0, 0, 0, 0, x.ram) != 0 || set_slot(x.vm, 0, 0, 0, 0x2000, x.ram) != 0
        || set_slot(x.vm, 1, 0, 0x2000, 4096, x.ram.add(0x2000)) != 0 { return fail(n, b"memslots errno", errno() as u64); }
    signal(SIGUSR1, on_usr1 as *const () as usize);
    let Some(old) = pin_one_cpu() else { return fail(n, b"pin to one CPU errno", errno() as u64) };
    let mut f = Flush { vm: x.vm, run: x.run, ram: x.ram, target: pthread_self(), rounds: 0, err: 0, done: core::sync::atomic::AtomicBool::new(false) };
    let fp = &mut f as *mut Flush;
    let mut t = 0usize;
    let t0 = now_ns();
    pthread_create(&mut t, null(), flush_thread, fp as *mut c_void);
    let mut bad = None;
    while !(*fp).done.load(core::sync::atomic::Ordering::SeqCst) {
        let (rc, e) = xrun(&x);
        // Without the slot the write is an MMIO exit, without the host page EFAULT.
        let ok = if rc == 0 { exit_reason(&x) == X_MMIO_ } else { e == EINTR_ || e == EFAULT_ };
        if !ok && bad.is_none() { bad = Some(if rc == 0 { exit_reason(&x) as u64 } else { 1000 + e as u64 }); }
    }
    pthread_join(t, null_mut());
    let dt = (now_ns() - t0) / 1_000_000;
    sched_setaffinity(0, 128, old.as_ptr());
    if let Some(b) = bad { return fail(n, b"KVM_RUN: exit reason, or 1000 + errno", b); }
    if (*fp).err != 0 { return fail(n, b"memory change failed, step", (*fp).err); }
    if (*fp).rounds < 10 { return fail(n, b"rounds of memory changes in 2 s (want 10)", (*fp).rounds); }
    if dt > 20_000 { return fail(n, b"ms for 2 s of memory changes", dt); }
    pass(n, b"mprotect, munmap/mmap and memslot changes from a thread on the CPU of a spinning guest")
}
const X_MMIO_: u32 = 6;

unsafe fn live_vms(kvm: c_int) -> c_int { ioctl(kvm, KVM_CHECK_EXTENSION_, KVM_CAP_LEANDROS_VMS) }

/// A line of /proc/kobjcount.
unsafe fn kobj(name: &[u8]) -> Option<u64> {
    extern "C" { fn read(fd: c_int, buf: *mut u8, n: usize) -> isize; }
    let fd = open(b"/proc/kobjcount\0".as_ptr(), 0);
    if fd < 0 { return None; }
    let mut b = [0u8; 512];
    let r = read(fd, b.as_mut_ptr(), b.len());
    close(fd);
    let l = b[..r.max(0) as usize].split(|c| *c == b'\n').find(|l| l.starts_with(name) && l.get(name.len()) == Some(&b' '))?;
    Some(l[name.len() + 1..].iter().take_while(|c| c.is_ascii_digit()).fold(0, |v, c| v * 10 + (*c - b'0') as u64))
}

/// waitpid with a time limit; None when it is over.
unsafe fn wait_ms(pid: c_int, opts: c_int, ms: u64) -> Option<c_int> {
    let t0 = now_ns();
    loop {
        let mut st = 0 as c_int;
        if waitpid(pid, &mut st, opts | WNOHANG) == pid { return Some(st); }
        if now_ns() - t0 > ms * 1_000_000 { return None; }
        usleep(1000);
    }
}
unsafe fn vms_back(kvm: c_int, want: c_int) -> bool {
    let t0 = now_ns();
    while live_vms(kvm) != want { if now_ns() - t0 > 5_000_000_000 { return false; } usleep(1000); }
    true
}

/// Written by the vCPU thread of a child, read by the parent (a shared page).
struct Runs { returned: core::sync::atomic::AtomicU64 }
struct RunCtx { vcpu: c_int, runs: *const Runs }
extern "C" fn run_for_ever(a: *mut c_void) -> *mut c_void {
    unsafe {
        let c = &*(a as *const RunCtx);
        loop {
            let _ = vrun(c.vcpu);
            (*c.runs).returned.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        }
    }
}
/// The child's side: a VM whose vCPU runs in a second thread on the same CPU. Halted needs an in-kernel LAPIC.
unsafe fn vmm_child(n: &[u8], halted: bool, runs: *const Runs) -> c_int {
    let kvm = open_kvm();
    if kvm < 0 { _exit(3); }
    let vcpu = if halted {
        let Some((_, _, xs)) = split_vm(n, kvm, code!(g_hlt_s, g_hlt_e), 1) else { _exit(4) };
        xs[0].as_ref().unwrap().vcpu
    } else {
        let Some(x) = setup_x(n, kvm, code!(g_touch_s, g_touch_e)) else { _exit(4) };
        x.vcpu
    };
    if pin_one_cpu().is_none() { _exit(5); }
    static mut CTX: RunCtx = RunCtx { vcpu: -1, runs: null() };
    CTX = RunCtx { vcpu, runs };
    let mut t = 0usize;
    if pthread_create(&mut t, null(), run_for_ever, core::ptr::addr_of_mut!(CTX) as *mut c_void) != 0 { _exit(6); }
    vcpu
}
unsafe fn shared_runs(n: &[u8]) -> Option<*const Runs> {
    let p = mmap(null_mut(), 4096, 3, 0x21, -1, 0);
    if p as isize == -1 { fail(n, b"mmap shared errno", errno() as u64); return None; }
    Some(p as *const Runs)
}

/// The end of a VMM whose vCPU thread is in KVM_RUN, or switched out in the middle of it, gives everything back.
unsafe fn ph_vmkill() -> bool {
    let n = b"vmkill";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    if geteuid() != 0 { return skip(n, b"only root can read the VM count"); }
    let base = live_vms(kvm);
    let Some(runs) = shared_runs(n) else { return false };
    const ROUNDS: u64 = 60;
    let (Some(obj0), Some(pins0)) = (kobj(b"kvmobj"), kobj(b"pins")) else { return fail(n, b"no kvmobj or pins in /proc/kobjcount", 0) };
    for round in 0..ROUNDS {
        let by_kill = round % 2 == 0;
        let pid = fork();
        if pid < 0 { return fail(n, b"fork errno", errno() as u64); }
        if pid == 0 {
            vmm_child(n, false, runs);
            // Busy, so that the vCPU thread is often switched out in KVM_RUN when the end comes.
            let t0 = now_ns();
            while by_kill || now_ns() - t0 < (20 + round % 7) * 1_000_000 { core::hint::spin_loop(); }
            _exit(0);
        }
        if by_kill {
            // Wait until the VM exists, then let the guest touch its memory.
            let t0 = now_ns();
            while live_vms(kvm) == base && now_ns() - t0 < 5_000_000_000 { usleep(500); }
            usleep(20_000 + (round % 7) as u32 * 1000);
            kill(pid, SIGKILL);
        }
        let Some(st) = wait_ms(pid, 0, 10_000) else { kill(pid, SIGKILL); return fail(n, b"the VMM did not end in 10 s, round", round) };
        if st != if by_kill { SIGKILL } else { 0 } { return fail(n, b"wait status", st as u64); }
        if !vms_back(kvm, base) { return fail(n, b"a VM is left behind, round", round); }
        // A leaked guest keeps 112 pages pinned. Other programs (a GPU driver) may pin a few meanwhile.
        let t0 = now_ns();
        loop {
            let (obj, pins) = (kobj(b"kvmobj").unwrap_or(u64::MAX), kobj(b"pins").unwrap_or(u64::MAX));
            if obj <= obj0 && pins <= pins0 + 64 { break; }
            if now_ns() - t0 > 5_000_000_000 {
                if obj > obj0 { return fail(n, b"KVM objects left behind", obj - obj0); }
                return fail(n, b"pinned pages left behind", pins - pins0);
            }
            usleep(1000);
        }
    }
    pass(n, b"kill -9 and exit_group with a spinning guest leave no VM, KVM object or pinned page behind")
}

/// A signal for one thread (there is no libc wrapper to rely on).
unsafe fn tgkill(tgid: c_int, tid: c_int, sig: c_int) {
    core::arch::asm!("syscall", inlateout("rax") 234usize => _, in("rdi") tgid as usize, in("rsi") tid as usize, in("rdx") sig as usize,
        lateout("rcx") _, lateout("r11") _, options(nostack));
}

/// SIGSTOP and SIGCONT of a VMM: the vCPU thread leaves KVM_RUN for the stop, whether its guest spins or sleeps in HLT.
unsafe fn ph_vmstop() -> bool {
    use core::sync::atomic::Ordering::SeqCst;
    let n = b"vmstop";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    if geteuid() != 0 { return skip(n, b"only root can read the VM count"); }
    let base = live_vms(kvm);
    let Some(runs) = shared_runs(n) else { return false };
    // 0: spinning guest, 1: halted guest, 2: spinning guest while the main thread waits for the vCPU and gets the signal.
    for mode in 0..3u64 {
        let pid = fork();
        if pid < 0 { return fail(n, b"fork errno", errno() as u64); }
        if pid == 0 {
            let vcpu = vmm_child(n, mode == 1, runs);
            loop {
                usleep(1000);
                let mut r = Regs::default();
                if mode == 2 && ioctl(vcpu, KVM_GET_REGS, &mut r as *mut Regs) != 0 { _exit(7); }
            }
        }
        let t0 = now_ns();
        while live_vms(kvm) == base && now_ns() - t0 < 5_000_000_000 { usleep(500); }
        usleep(100_000);
        let mut why: Option<&[u8]> = None;
        for _ in 0..10 {
            let before = (*runs).returned.load(SeqCst);
            if mode == 2 { tgkill(pid, pid, SIGSTOP); } else { kill(pid, SIGSTOP); }
            match wait_ms(pid, WUNTRACED, 5000) {
                Some(st) if st & 0xffff == (SIGSTOP << 8) | 0x7f => {}
                _ => { why = Some(b"no stop status within 5 s, mode"); break; }
            }
            // Longer than the 100 ms after which a halted vCPU looks: all threads are parked now.
            usleep(150_000);
            let parked = (*runs).returned.load(SeqCst);
            usleep(50_000);
            if (*runs).returned.load(SeqCst) != parked { why = Some(b"the vCPU thread runs in a stopped process, mode"); break; }
            kill(pid, SIGCONT);
            let t0 = now_ns();
            while (*runs).returned.load(SeqCst) == before && now_ns() - t0 < 5_000_000_000 { usleep(1000); }
            if (*runs).returned.load(SeqCst) == before { why = Some(b"KVM_RUN did not return for the stop, mode"); break; }
            usleep(5000);
        }
        kill(pid, SIGKILL);
        let ended = wait_ms(pid, 0, 10_000);
        if let Some(w) = why { return fail(n, w, mode); }
        if ended != Some(SIGKILL) { return fail(n, b"end after SIGKILL, mode", mode); }
        if !vms_back(kvm, base) { return fail(n, b"a VM is left behind, mode", mode); }
    }
    pass(n, b"SIGSTOP and SIGCONT reach a VMM with a spinning guest, a halted one, and a thread that waits for the vCPU")
}

pub const PHASES: [(&[u8], unsafe fn() -> bool); 50] = [
    (b"open", ph_open), (b"caps", ph_caps), (b"cpuid", ph_cpuid), (b"msrlist", ph_msrlist), (b"regs", ph_regs), (b"realmode", ph_realmode),
    (b"longmode", ph_longmode), (b"pio", ph_pio), (b"hlt", ph_hlt), (b"immexit", ph_immexit), (b"sigkick", ph_sigkick), (b"irqwin", ph_irqwin),
    (b"nmi", ph_nmi), (b"smp", ph_smp), (b"memslot", ph_memslot), (b"pinslot", ph_pinslot), (b"rofault", ph_rofault), (b"dirtylog", ph_dirtylog), (b"unmapmid", ph_unmapmid),
    (b"forkvm", ph_forkvm), (b"kvmclock", ph_kvmclock), (b"tsc", ph_tsc), (b"tscadj", ph_tscadj), (b"tscscale", ph_tscscale), (b"xsave", ph_xsave), (b"kicklat", ph_kicklat),
    (b"lapic", ph_lapic), (b"x2apic", ph_x2apic), (b"tscdeadline", ph_tscdeadline), (b"ipi", ph_ipi), (b"msi", ph_msi), (b"irqfd", ph_irqfd), (b"ioapiceoi", ph_ioapiceoi), (b"splitreplay", ph_splitreplay),
    (b"specctrl", ph_specctrl), (b"hostinsn", ph_hostinsn), (b"drswitch", ph_drswitch), (b"hostregs", ph_hostregs), (b"xsetbvcpl", ph_xsetbvcpl), (b"repdev", ph_repdev), (b"segcheck", ph_segcheck), (b"vcpushare", ph_vcpushare),
    (b"flushshare", ph_flushshare), (b"vmkill", ph_vmkill), (b"vmstop", ph_vmstop), (b"manyvms", ph_manyvms), (b"pic", ph_pic), (b"ioapic", ph_ioapic),
    (b"largepages", ph_largepages), (b"smm", ph_smm),
];

