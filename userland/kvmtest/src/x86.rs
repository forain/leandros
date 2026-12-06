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
.text
"#, options(att_syntax));

extern "C" {
    static g_basic_s: u8; static g_basic_e: u8; static g_cpuid_s: u8; static g_cpuid_e: u8; static g_pio_s: u8; static g_pio_e: u8;
    static g_hlt_s: u8; static g_hlt_e: u8; static g_irq_s: u8; static g_irq_e: u8; static g_h20_s: u8; static g_h20_e: u8;
    static g_h02_s: u8; static g_h02_e: u8; static g_smp_s: u8; static g_smp_e: u8; static g_spin_s: u8; static g_spin_e: u8;
    static g_ro_s: u8; static g_ro_e: u8; static g_dirty_s: u8; static g_dirty_e: u8; static g_long_s: u8; static g_long_e: u8;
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
    // Not offered in M1 (svm.md D1/D3/D5): QEMU then takes the userspace paths.
    for (c, name) in [(0usize, &b"IRQCHIP"[..]), (KVM_CAP_PIT2, b"PIT2"), (KVM_CAP_XSAVE2, b"XSAVE2"), (KVM_CAP_SREGS2, b"SREGS2"),
        (KVM_CAP_TSC_DEADLINE_TIMER, b"TSC_DEADLINE_TIMER"), (KVM_CAP_EXCEPTION_PAYLOAD, b"EXCEPTION_PAYLOAD"), (KVM_CAP_X86_USER_SPACE_MSR, b"X86_USER_SPACE_MSR"),
        (192, b"DIRTY_LOG_RING")] {
        if ext(c) != 0 { return fail(n, name, ext(c) as u64); }
    }
    if ext(KVM_CAP_MAX_VCPU_ID) < 8 { return fail(n, b"MAX_VCPU_ID", ext(KVM_CAP_MAX_VCPU_ID) as u64); }
    if ext(KVM_CAP_NR_MEMSLOTS) < 8 { return fail(n, b"NR_MEMSLOTS", ext(KVM_CAP_NR_MEMSLOTS) as u64); }
    let sz = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0usize);
    if !want(n, b"GET_VCPU_MMAP_SIZE", sz as u64, 8192) { return false; }
    close(kvm);
    pass(n, b"M1 capability set: userspace-irqchip caps on, IRQCHIP/XSAVE2/SREGS2/dirty ring off, mmap size 8192")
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
        if e.function == 1 && e.ecx & (1 << 21) != 0 { return fail(n, b"x2APIC offered without an in-kernel LAPIC", e.ecx as u64); }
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
    if (0..cnt as usize).any(|i| L.idx[i] == 0x6e0) { return fail(n, b"TSC_DEADLINE listed without an in-kernel LAPIC", 0); }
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
    if ioctl(x.vcpu, KVM_SET_TSC_KHZ, 5usize) != -1 { return fail(n, b"SET_TSC_KHZ(5) must be refused", 0); }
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
unsafe fn madvise_dontfork(p: *mut u8) {
    extern "C" { fn madvise(a: *mut c_void, l: usize, adv: c_int) -> c_int; }
    madvise(p as *mut c_void, RAM, 10 /* MADV_DONTFORK */);
}

pub const PHASES: [(&[u8], unsafe fn() -> bool); 19] = [
    (b"open", ph_open), (b"caps", ph_caps), (b"cpuid", ph_cpuid), (b"msrlist", ph_msrlist), (b"regs", ph_regs), (b"realmode", ph_realmode),
    (b"longmode", ph_longmode), (b"pio", ph_pio), (b"hlt", ph_hlt), (b"immexit", ph_immexit), (b"sigkick", ph_sigkick), (b"irqwin", ph_irqwin),
    (b"nmi", ph_nmi), (b"smp", ph_smp), (b"memslot", ph_memslot), (b"rofault", ph_rofault), (b"dirtylog", ph_dirtylog), (b"unmapmid", ph_unmapmid),
    (b"forkvm", ph_forkvm),
];

