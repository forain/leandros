//! vDSO: a tiny shared object mapped into every exec'd process (AT_SYSINFO_EHDR)
//! exporting the Linux time entry points, plus the read-only data page ("vvar")
//! the kernel timekeeping publishes for it.
//!
//! The data page sits one page below the vDSO image. It holds a seqlock, the
//! monotonic clock's `(epoch, mult, shift)` — the very triple the kernel's own
//! `monotonic_ns` uses (`sched::clock`), so a vDSO read and a syscall read of one
//! counter value agree bit for bit —, the epoch and mult of CLOCK_MONOTONIC_RAW,
//! and the CLOCK_REALTIME offset. Everything else is derived
//! in user mode from one counter read (RDTSC / CNTVCT_EL0):
//!
//! ```text
//!  0  u32 seq      even = stable; writers make it odd while updating
//!  4  u32 flags    bit 0: the fast path may be used (else every call is a syscall)
//!  8  u64 epoch    counter value of CLOCK_MONOTONIC == 0
//! 16  u64 mult     ns = ((counter - epoch) * mult) >> shift   (128-bit product)
//! 24  u32 shift
//! 32  i64 realtime offset (CLOCK_REALTIME - CLOCK_MONOTONIC), ns
//! 40  u64 resolution, ns
//! 48  u64 epoch of CLOCK_MONOTONIC_RAW
//! 56  u64 mult of CLOCK_MONOTONIC_RAW (same shift)
//! 64  u64 time asleep (CLOCK_BOOTTIME - CLOCK_MONOTONIC), ns
//! ```
//!
//! adjtimex changes epoch and mult, never the code: the clocks it steers cost
//! what they cost without it. MONOTONIC and MONOTONIC_COARSE are the one
//! monotonic reading (as in the syscall); BOOTTIME adds the time asleep, REALTIME the offset. The CPU-time
//! clocks and anything unknown go to the real syscall, as does every call when
//! the fast path is off: `vdso.tsc=0` on the command line, or (x86) a TSC that
//! is neither architecturally invariant nor aligned through the KVM pvclock
//! (`arch_x86_64::pvclock`) unless `vdso.tsc=1` forces it. `vdso=0`
//! leaves the image out of the auxiliary vector entirely.
//!
//! The image is synthesised at boot: an ELF header, one PT_LOAD, PT_DYNAMIC, a
//! SysV hash table, dynsym and dynstr (what musl's and relibc's vDSO lookup
//! walk), then the position-independent code below at `BLOB_OFF`.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// User VA of the data page; the image follows it.
pub use mm::vmm::{VDSO_VA, VVAR_VA};
/// Offset of the code within the image page. The asm below hard-codes
/// `0x1000 + BLOB_OFF` as the distance back to the data page.
const BLOB_OFF: usize = 0x400;

static VVAR_PHYS: AtomicUsize = AtomicUsize::new(0);
static VDSO_PHYS: AtomicUsize = AtomicUsize::new(0);
static WRITER: AtomicBool = AtomicBool::new(false);

extern "C" { fn arch_clock_params(out: *mut u64) -> u32; }

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(r#"
    .pushsection .rodata.vdso,"a"
    .balign 16
    .globl vdso_blob_start
vdso_blob_start:
    .globl vdso_sym_cgt
vdso_sym_cgt:
    lea r8, [rip + vdso_blob_start - 0x1400]
    cmp edi, 7
    ja 9f
    mov eax, 0xE3
    bt eax, edi
    jnc 3f
    test dword ptr [r8 + 4], 1
    jz 9f
    mov eax, 0x21
    bt eax, edi
    sbb rax, rax
    push rax
    call vdso_ns
    add rsp, 8
    cmp edi, 7
    jne 7f
    add rax, [r8 + 64]
7:  mov rcx, rax
    shr rax, 9
    movabs rdx, 0x44B82FA09B5A53
    mul rdx
    shr rdx, 11
    imul rax, rdx, 1000000000
    sub rcx, rax
    mov [rsi], rdx
    mov [rsi + 8], rcx
    xor eax, eax
    ret
    // CLOCK_MONOTONIC_RAW: vdso_ns with the numbers of the counter alone.
3:  cmp edi, 4
    jne 9f
    test dword ptr [r8 + 4], 1
    jz 9f
4:  mov r9d, [r8]
    test r9b, 1
    jz 5f
    pause
    jmp 4b
5:  mov r10, [r8 + 48]
    mov r11, [r8 + 56]
    mov ecx, [r8 + 24]
    lfence
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, r10
    mul r11
    shrd rax, rdx, cl
    cmp r9d, [r8]
    jne 4b
    jmp 7b
9:  mov eax, 228
    syscall
    ret

    .balign 16
    .globl vdso_sym_cgr
vdso_sym_cgr:
    lea r8, [rip + vdso_blob_start - 0x1400]
    cmp edi, 7
    ja 9f
    mov eax, 0xF3
    bt eax, edi
    jnc 9f
    test dword ptr [r8 + 4], 1
    jz 9f
    test rsi, rsi
    jz 8f
    mov qword ptr [rsi], 0
    mov rax, [r8 + 40]
    mov [rsi + 8], rax
8:  xor eax, eax
    ret
9:  mov eax, 229
    syscall
    ret

    .balign 16
    .globl vdso_sym_gtod
vdso_sym_gtod:
    lea r8, [rip + vdso_blob_start - 0x1400]
    test dword ptr [r8 + 4], 1
    jz 9f
    push rsi
    push rdi
    push -1
    call vdso_ns
    add rsp, 8
    pop rdi
    pop rsi
    test rdi, rdi
    jz 5f
    mov rcx, rax
    shr rax, 9
    movabs rdx, 0x44B82FA09B5A53
    mul rdx
    shr rdx, 11
    imul rax, rdx, 1000000000
    sub rcx, rax
    mov [rdi], rdx
    mov eax, ecx
    xor edx, edx
    mov r9d, 1000
    div r9d
    mov [rdi + 8], rax
5:  test rsi, rsi
    jz 6f
    mov qword ptr [rsi], 0
6:  xor eax, eax
    ret
9:  mov eax, 96
    syscall
    ret

    .balign 16
    .globl vdso_sym_time
vdso_sym_time:
    lea r8, [rip + vdso_blob_start - 0x1400]
    test dword ptr [r8 + 4], 1
    jz 9f
    push rdi
    push -1
    call vdso_ns
    add rsp, 8
    pop rdi
    shr rax, 9
    movabs rdx, 0x44B82FA09B5A53
    mul rdx
    mov rax, rdx
    shr rax, 11
    test rdi, rdi
    jz 1f
    mov [rdi], rax
1:  ret
9:  mov eax, 201
    syscall
    ret

    // getcpu: always the syscall. The symbol must be there: rustix panics on a
    // vDSO without it.
    .balign 16
    .globl vdso_sym_getcpu
vdso_sym_getcpu:
    mov eax, 309
    syscall
    ret

    // In: r8 = data page, [rsp + 8] = mask (-1: add the realtime offset).
    // Out: rax = ns. Clobbers rcx, rdx, r9, r10, r11.
    .balign 16
vdso_ns:
1:  mov r9d, [r8]
    test r9b, 1
    jz 2f
    pause
    jmp 1b
2:  mov r10, [r8 + 8]
    mov r11, [r8 + 16]
    mov ecx, [r8 + 24]
    lfence
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, r10
    mul r11
    shrd rax, rdx, cl
    mov rcx, [r8 + 32]
    and rcx, [rsp + 8]
    add rax, rcx
    cmp r9d, [r8]
    jne 1b
    xor edx, edx
    test rax, rax
    cmovs rax, rdx
    ret
    .globl vdso_blob_end
vdso_blob_end:
    .popsection
"#);

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(r#"
    .pushsection .rodata.vdso,"a"
    .balign 16
    .globl vdso_blob_start
vdso_blob_start:

    .macro VDSO_DATA
    adr x8, vdso_blob_start
    sub x8, x8, #0x1000
    sub x8, x8, #0x400
    .endm

    // In: x8 = data page, x9 = mask (-1: add the realtime offset). Out: x16 = ns.
    // The arguments are where epoch and mult are in the page.
    .macro VDSO_NS epoch=8, mult=16
1:  ldar w10, [x8]
    tbnz w10, #0, 1b
    ldr x11, [x8, #\epoch]
    ldr x12, [x8, #\mult]
    ldr w13, [x8, #24]
    ldr x14, [x8, #32]
    isb
    mrs x15, cntvct_el0
    sub x15, x15, x11
    mul x16, x15, x12
    umulh x17, x15, x12
    lsr x16, x16, x13
    mov w2, #64
    sub w2, w2, w13
    lsl x17, x17, x2
    orr x16, x16, x17
    and x14, x14, x9
    add x16, x16, x14
    dmb ishld
    ldr w2, [x8]
    cmp w2, w10
    b.ne 1b
    cmp x16, #0
    csel x16, xzr, x16, lt
    .endm

    // x16 = ns -> x17 = sec, x16 = nsec
    .macro VDSO_SPLIT
    lsr x17, x16, #9
    movz x2, #0x5A53
    movk x2, #0xA09B, lsl #16
    movk x2, #0xB82F, lsl #32
    movk x2, #0x0044, lsl #48
    umulh x17, x17, x2
    lsr x17, x17, #11
    movz x2, #0xCA00
    movk x2, #0x3B9A, lsl #16
    msub x16, x17, x2, x16
    .endm

    .globl vdso_sym_cgt
vdso_sym_cgt:
    VDSO_DATA
    cmp w0, #7
    b.hi 9f
    mov w2, #0xE3
    lsr w2, w2, w0
    tbz w2, #0, 3f
    ldr w2, [x8, #4]
    tbz w2, #0, 9f
    mov w2, #0x21
    lsr w2, w2, w0
    and x9, x2, #1
    neg x9, x9
    VDSO_NS
    cmp w0, #7
    b.ne 7f
    ldr x2, [x8, #64]
    add x16, x16, x2
7:  VDSO_SPLIT
    stp x17, x16, [x1]
    mov x0, #0
    ret
    // CLOCK_MONOTONIC_RAW: the numbers of the counter alone.
3:  cmp w0, #4
    b.ne 9f
    ldr w2, [x8, #4]
    tbz w2, #0, 9f
    mov x9, #0
    VDSO_NS 48, 56
    b 7b
9:  mov x8, #113
    svc #0
    ret

    .balign 16
    .globl vdso_sym_cgr
vdso_sym_cgr:
    VDSO_DATA
    cmp w0, #7
    b.hi 9f
    mov w2, #0xF3
    lsr w2, w2, w0
    tbz w2, #0, 9f
    ldr w2, [x8, #4]
    tbz w2, #0, 9f
    cbz x1, 8f
    str xzr, [x1]
    ldr x2, [x8, #40]
    str x2, [x1, #8]
8:  mov x0, #0
    ret
9:  mov x8, #114
    svc #0
    ret

    .balign 16
    .globl vdso_sym_gtod
vdso_sym_gtod:
    VDSO_DATA
    ldr w2, [x8, #4]
    tbz w2, #0, 9f
    mov x9, #-1
    mov x3, x0
    mov x4, x1
    VDSO_NS
    VDSO_SPLIT
    cbz x3, 5f
    mov x2, #1000
    udiv x16, x16, x2
    stp x17, x16, [x3]
5:  cbz x4, 6f
    str xzr, [x4]
6:  mov x0, #0
    ret
9:  mov x8, #169
    svc #0
    ret
    .globl vdso_blob_end
vdso_blob_end:
    .popsection
"#);

extern "C" {
    static vdso_blob_start: u8;
    static vdso_blob_end: u8;
    static vdso_sym_cgt: u8;
    static vdso_sym_cgr: u8;
    static vdso_sym_gtod: u8;
}
#[cfg(target_arch = "x86_64")]
extern "C" { static vdso_sym_time: u8; static vdso_sym_getcpu: u8; }

fn off_of(sym: *const u8) -> u64 {
    (sym as usize - core::ptr::addr_of!(vdso_blob_start) as usize + BLOB_OFF) as u64
}

fn put16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()); }
fn put32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn put64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }

/// Build the image page.
fn build_image(img: &mut [u8; 4096]) {
    #[cfg(target_arch = "x86_64")]
    let syms: [(&str, u64); 10] = unsafe { [
        ("__vdso_clock_gettime", off_of(&vdso_sym_cgt)), ("__vdso_gettimeofday", off_of(&vdso_sym_gtod)),
        ("__vdso_time", off_of(&vdso_sym_time)), ("__vdso_clock_getres", off_of(&vdso_sym_cgr)),
        ("clock_gettime", off_of(&vdso_sym_cgt)), ("gettimeofday", off_of(&vdso_sym_gtod)),
        ("time", off_of(&vdso_sym_time)), ("clock_getres", off_of(&vdso_sym_cgr)),
        ("__vdso_getcpu", off_of(&vdso_sym_getcpu)), ("getcpu", off_of(&vdso_sym_getcpu)),
    ] };
    #[cfg(target_arch = "aarch64")]
    let syms: [(&str, u64); 3] = unsafe { [
        ("__kernel_clock_gettime", off_of(&vdso_sym_cgt)), ("__kernel_gettimeofday", off_of(&vdso_sym_gtod)),
        ("__kernel_clock_getres", off_of(&vdso_sym_cgr)),
    ] };
    let n = syms.len();
    // Symbol versioning, as in the kernel's own vDSOs: the Go runtime (podman
    // and every other Go program) looks `__vdso_clock_gettime` up by version
    // (LINUX_2.6 on x86_64, LINUX_2.6.39 on arm64) and dereferences versym/verdef.
    #[cfg(target_arch = "x86_64")] const VER: &str = "LINUX_2.6";
    #[cfg(target_arch = "aarch64")] const VER: &str = "LINUX_2.6.39";
    const BASE: &str = "linux-vdso.so.1";
    const DYN: usize = 0x100;
    const HASH: usize = 0x1a0;
    let symtab = (HASH + (2 + 1 + (n + 1)) * 4 + 7) & !7;
    let versym = symtab + (n + 1) * 24;
    let verdef = (versym + (n + 1) * 2 + 7) & !7;
    let strtab = verdef + 2 * 28;
    // dynstr
    let mut so = strtab + 1;
    let mut name_off = [0u32; 16];
    for (i, (name, _)) in syms.iter().enumerate() {
        name_off[i] = (so - strtab) as u32;
        img[so..so + name.len()].copy_from_slice(name.as_bytes());
        so += name.len() + 1;
    }
    let ver_name = (so - strtab) as u32;
    img[so..so + VER.len()].copy_from_slice(VER.as_bytes());
    so += VER.len() + 1;
    let base_name = (so - strtab) as u32;
    img[so..so + BASE.len()].copy_from_slice(BASE.as_bytes());
    so += BASE.len() + 1;
    let strsz = so - strtab;
    assert!(so <= BLOB_OFF);
    fn elf_hash(s: &str) -> u32 {
        let mut h = 0u32;
        for c in s.bytes() {
            h = (h << 4).wrapping_add(c as u32);
            let g = h & 0xf000_0000;
            if g != 0 { h ^= g >> 24; }
            h &= !g;
        }
        h
    }
    // ELF header
    img[0..4].copy_from_slice(b"\x7fELF");
    img[4] = 2; img[5] = 1; img[6] = 1; // 64-bit, LE, version
    put16(img, 16, 3); // ET_DYN
    #[cfg(target_arch = "x86_64")] put16(img, 18, 62);
    #[cfg(target_arch = "aarch64")] put16(img, 18, 183);
    put32(img, 20, 1);
    put64(img, 32, 64);  // e_phoff
    put16(img, 52, 64);  // e_ehsize
    put16(img, 54, 56);  // e_phentsize
    put16(img, 56, 2);   // e_phnum
    put16(img, 58, 64);  // e_shentsize
    // PT_LOAD R+X over the whole page
    let p = 64;
    put32(img, p, 1); put32(img, p + 4, 5);
    put64(img, p + 32, 4096); put64(img, p + 40, 4096); put64(img, p + 48, 4096);
    // PT_DYNAMIC
    let p = 64 + 56;
    put32(img, p, 2); put32(img, p + 4, 4);
    put64(img, p + 8, DYN as u64); put64(img, p + 16, DYN as u64);
    put64(img, p + 32, 144); put64(img, p + 40, 144); put64(img, p + 48, 8);
    // dynamic: HASH STRTAB SYMTAB STRSZ SYMENT VERSYM VERDEF VERDEFNUM NULL
    for (i, (tag, val)) in [(4u64, HASH as u64), (5, strtab as u64), (6, symtab as u64),
                            (10, strsz as u64), (11, 24),
                            (0x6fff_fff0, versym as u64), (0x6fff_fffc, verdef as u64),
                            (0x6fff_fffd, 2), (0, 0)].iter().enumerate() {
        put64(img, DYN + i * 16, *tag); put64(img, DYN + i * 16 + 8, *val);
    }
    // versym: index 0 local, every exported symbol is version 2 (VER).
    for i in 1..=n { put16(img, versym + i * 2, 2); }
    // verdef 1: the file itself (VER_FLG_BASE); verdef 2: VER.
    for (k, (flags, name, nxt)) in [(1u16, base_name, 28u32), (0, ver_name, 0)].iter().enumerate() {
        let d = verdef + k * 28;
        let nm = if k == 0 { BASE } else { VER };
        put16(img, d, 1); put16(img, d + 2, *flags); put16(img, d + 4, (k + 1) as u16);
        put16(img, d + 6, 1); put32(img, d + 8, elf_hash(nm));
        put32(img, d + 12, 20); put32(img, d + 16, *nxt);
        put32(img, d + 20, *name); put32(img, d + 24, 0);
    }
    // SysV hash: one bucket, a single chain through every symbol.
    put32(img, HASH, 1); put32(img, HASH + 4, (n + 1) as u32);
    put32(img, HASH + 8, 1); // bucket[0] -> symbol 1
    for i in 0..=n {
        put32(img, HASH + 12 + i * 4, if i == 0 || i == n { 0 } else { (i + 1) as u32 });
    }
    for (i, (_, off)) in syms.iter().enumerate() {
        let s = symtab + (i + 1) * 24;
        put32(img, s, name_off[i]);
        img[s + 4] = 0x12; // STB_GLOBAL | STT_FUNC
        put16(img, s + 6, 1); // st_shndx: defined
        put64(img, s + 8, *off);
        put64(img, s + 16, 16);
    }
    // code
    let start = core::ptr::addr_of!(vdso_blob_start);
    let len = core::ptr::addr_of!(vdso_blob_end) as usize - start as usize;
    assert!(BLOB_OFF + len <= 4096);
    unsafe { core::ptr::copy_nonoverlapping(start, img.as_mut_ptr().add(BLOB_OFF), len) };
}

fn vvar() -> Option<*mut u8> {
    let p = VVAR_PHYS.load(Ordering::Acquire);
    if p == 0 { None } else { Some(mm::phys_to_virt(p) as *mut u8) }
}

/// Allocate the pages, build the image, hook the realtime publisher and
/// publish the first state. After the timer is running (`time_init`).
pub fn init() {
    if crate::cmdline_knob("vdso") == Some("0") { return; }
    let (Some(vv), Some(im)) = (mm::buddy::alloc(0), mm::buddy::alloc(0)) else { return };
    unsafe {
        core::ptr::write_bytes(mm::phys_to_virt(vv) as *mut u8, 0, 4096);
        let img = &mut *(mm::phys_to_virt(im) as *mut [u8; 4096]);
        *img = [0u8; 4096];
        build_image(img);
    }
    VDSO_PHYS.store(im, Ordering::Release);
    VVAR_PHYS.store(vv, Ordering::Release);
    sched::register_clock_publish(publish_with);
    publish();
}

/// Refresh the data page from the timekeeping state (seqlock writer).
pub fn publish() { publish_with(&mut || {}) }

/// The same, with `change` made while user mode waits: a clock that gets another
/// rate gets it here and in the kernel at one time.
fn publish_with(change: &mut dyn FnMut()) {
    let Some(v) = vvar() else { return change() };
    let forced = match crate::cmdline_knob("vdso.tsc") { Some("0") => Some(false), Some("1") => Some(true), _ => None };
    // The timer interrupt publishes too (pvclock::watch): it must not land on a writer of its own CPU. And every reader waits
    // for the writer.
    let irq = sched::ksync::irq_save();
    while WRITER.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { core::hint::spin_loop(); }
    // Read under the lock: a state from before it could be older than the one the last writer published ("TSC trusted" after
    // the tick found the TSCs apart), and nobody would correct it. But before the readers wait: it asks the CPU for its features.
    let st = unsafe { arch_clock_params([0u64; 3].as_mut_ptr()) };
    let enabled = st & 1 != 0 && forced.unwrap_or(st & 2 != 0);
    unsafe {
        let seq = &*(v as *const core::sync::atomic::AtomicU32);
        let s = seq.load(Ordering::Relaxed);
        seq.store(s.wrapping_add(1), Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::SeqCst);
        change();
        (v.add(4) as *mut u32).write_volatile(enabled as u32);
        if let Some(p) = sched::clock::CLOCK.params() {
            (v.add(8) as *mut u64).write_volatile(p.epoch);
            (v.add(16) as *mut u64).write_volatile(p.mult);
            (v.add(24) as *mut u32).write_volatile(p.shift);
            (v.add(48) as *mut u64).write_volatile(p.raw_epoch);
            (v.add(56) as *mut u64).write_volatile(p.raw_mult);
        }
        (v.add(32) as *mut i64).write_volatile(sched::realtime_offset_ns());
        (v.add(40) as *mut u64).write_volatile(crate::syscall::clock_resolution_ns());
        // Time asleep, for BOOTTIME. It only changes while no user code runs.
        (v.add(64) as *mut u64).write_volatile(sched::slept_ns());
        core::sync::atomic::fence(Ordering::SeqCst);
        seq.store(s.wrapping_add(2), Ordering::Release);
    }
    WRITER.store(false, Ordering::Release);
    sched::ksync::irq_restore(irq);
}

/// Map the data page and the image into a fresh address space; returns the
/// AT_SYSINFO_EHDR value. Every process maps the same two pages: the mappings
/// are read-only for good. None: the process goes without the vDSO.
pub fn map_into(a: &mut mm::vmm::AddressSpace) -> Option<usize> {
    let vv = VVAR_PHYS.load(Ordering::Acquire);
    let im = VDSO_PHYS.load(Ordering::Acquire);
    if vv == 0 || im == 0 { return None; }
    use mm::paging::PageFlags;
    let mut map = |va, phys, flags| a.map_device(va, phys, 4096, PageFlags::PRESENT | PageFlags::USER | flags, false);
    if map(VVAR_VA, vv, PageFlags::empty()) && map(VDSO_VA, im, PageFlags::EXECUTE) {
        return Some(VDSO_VA);
    }
    a.unmap_range(VVAR_VA, 4096);
    a.unmap_range(VDSO_VA, 4096);
    None
}
