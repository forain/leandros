//! kvmtest -- /dev/kvm API, memslot, vCPU and exit-path test (kvm-plan section 5).
//!
//!   /bin/kvmtest [phase...|all]
//!
//! Phases: open caps memslot regs reglist mmio psci wfi sysoff immexit sigkick smp
//!         vgicv2 sigstress unmap forkvm
//! Output: `KVMTEST <phase> START`, `KVMTEST <phase> PASS|FAIL|SKIP detail`, then
//! `KVMTEST summary pass=N fail=N skip=N`. The exit status is the FAIL count.
//! Without /dev/kvm (x86_64, hosts without EL2) it prints `SKIP no /dev/kvm`
//! and exits 0. With `-s` before the phases every SKIP is a FAIL. Guest code: blob.rs (hand-assembled A64, MMU off, GPA 0x4000_0000).

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types, dead_code, static_mut_refs)]

#[path = "../../muslrt/rt.rs"]
mod rt;
mod blob;
#[cfg(target_arch = "x86_64")]
mod x86;

#[cfg(target_arch = "x86_64")]
fn phases() -> &'static [(&'static [u8], unsafe fn() -> bool)] { &x86::PHASES }
#[cfg(not(target_arch = "x86_64"))]
fn phases() -> &'static [(&'static [u8], unsafe fn() -> bool)] { &PHASES }

use core::ffi::c_void;
use core::ptr::{null, null_mut};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

type c_int = i32;

/// Clean+invalidate the host cache line of `p` to the point of coherency. The blobs run with the guest MMU
/// off, so their accesses are Device (non-cacheable) while the host maps the same RAM cacheable: on real
/// hardware (Cortex-A76) a host store is not seen by the guest until it leaves the cache, and a guest store is
/// not seen by a host load that hits a stale line. Linux KVM has the same rule (the VMM does the cache
/// maintenance), QEMU/TCG has no caches and hides it.
#[inline(always)]
unsafe fn coherent(p: *const u8) {
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!("dc civac, {0}", "dsb sy", in(reg) p, options(nostack));
    #[cfg(not(target_arch = "aarch64"))]
    let _ = p;
}

extern "C" {
    fn open(path: *const u8, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn fsync(fd: c_int) -> c_int;
    fn unlink(path: *const u8) -> c_int;
    fn ioctl(fd: c_int, req: usize, ...) -> c_int;
    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn write(fd: c_int, buf: *const u8, n: usize) -> isize;
    fn _exit(status: c_int) -> !;
    fn usleep(us: u32) -> c_int;
    fn alarm(s: u32) -> u32;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn clock_gettime(clk: c_int, ts: *mut [i64; 2]) -> c_int;
    fn pthread_self() -> usize;
    fn pthread_kill(t: usize, sig: c_int) -> c_int;
    fn pthread_create(t: *mut usize, attr: *const c_void, f: extern "C" fn(*mut c_void) -> *mut c_void, arg: *mut c_void) -> c_int;
    fn pthread_join(t: usize, ret: *mut *mut c_void) -> c_int;
    fn __errno_location() -> *mut c_int;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    fn fork() -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, opts: c_int) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn sched_setaffinity(pid: c_int, len: usize, mask: *const u64) -> c_int;
    fn sched_getaffinity(pid: c_int, len: usize, mask: *mut u64) -> c_int;
}

#[panic_handler]
fn panic(_i: &core::panic::PanicInfo) -> ! { unsafe { _exit(134) } }

// ---- KVM UAPI (aarch64) ----------------------------------------------------------------
const KVM_GET_API_VERSION: usize = 0xAE00;
const KVM_CREATE_VM: usize = 0xAE01;
const KVM_CHECK_EXTENSION: usize = 0xAE03;
const KVM_GET_VCPU_MMAP_SIZE: usize = 0xAE04;
const KVM_SET_USER_MEMORY_REGION: usize = 0x4020_AE46;
const KVM_CREATE_VCPU: usize = 0xAE41;
const KVM_ARM_PREFERRED_TARGET: usize = 0x8020_AEAF;
const KVM_ARM_VCPU_INIT: usize = 0x4020_AEAE;
const KVM_GET_ONE_REG: usize = 0x4010_AEAB;
const KVM_SET_ONE_REG: usize = 0x4010_AEAC;
const KVM_GET_REG_LIST: usize = 0xC008_AEB0;
const KVM_RUN: usize = 0xAE80;
const KVM_CREATE_DEVICE: usize = 0xC00C_AEE0;
const KVM_CREATE_DEVICE_TEST: u32 = 1;
const KVM_DEV_TYPE_ARM_VGIC_V2: u32 = 5;
const KVM_DEV_TYPE_ARM_VGIC_ITS: u32 = 8;
const KVM_DEV_TYPE_ARM_VGIC_V3: u32 = 7;
const ENODEV: c_int = 19;

const EXIT_MMIO: u32 = 6;
const EXIT_INTR: u32 = 10;
const EXIT_SYSTEM_EVENT: u32 = 24;
const SYSTEM_EVENT_SHUTDOWN: u32 = 1;

// kvm_run offsets
const R_IMMEDIATE_EXIT: usize = 1;
const R_EXIT_REASON: usize = 8;
const R_MMIO_ADDR: usize = 32;
const R_MMIO_DATA: usize = 40;
const R_MMIO_LEN: usize = 48;
const R_MMIO_IS_WRITE: usize = 52;
const R_SE_TYPE: usize = 32;
const R_DEVICE_IRQ_LEVEL: usize = 304;

// register ids: KVM_REG_ARM64 | size | class | index
const REG_U32: u64 = 0x6020_0000_0000_0000;
const REG_U64: u64 = 0x6030_0000_0000_0000;
const REG_U128: u64 = 0x6040_0000_0000_0000;
const CORE: u64 = 0x0010 << 16;
const fn core_x(n: u64) -> u64 { REG_U64 | CORE | (n * 2) }
const REG_SP: u64 = REG_U64 | CORE | 0x3e;
const REG_PC: u64 = REG_U64 | CORE | 0x40;
const REG_PSTATE: u64 = REG_U64 | CORE | 0x42;
const REG_V0: u64 = REG_U128 | CORE | 0x54;
const REG_FPSR: u64 = REG_U32 | CORE | 0xd4;
const REG_FPCR: u64 = REG_U32 | CORE | 0xd5;
const REG_PSCI_VERSION: u64 = REG_U64 | (0x0014 << 16);
// timer count: (3,3,14,3,2) -- the UAPI swaps CNT and CVAL; volatile, so not compared
const REG_TIMER_CNT: u64 = REG_U64 | (0x0013 << 16) | (3 << 14) | (3 << 11) | (14 << 7) | (3 << 3) | 2;

const RAM_GPA: u64 = 0x4000_0000;
const RAM_SIZE: usize = 0x10000;
const MMIO_GPA: u64 = 0x0900_0000;
const PSTATE_EL1H: u64 = 0x3c5;
const EINTR: c_int = 4;
const E2BIG: c_int = 7;
const KVM_ARM_TAGS_FROM_GUEST: u64 = 1;
const EINVAL: c_int = 22;
const SIGUSR1: c_int = 10;
const SIGALRM: c_int = 14;
const PHASE_TIMEOUT_S: u32 = 120; // TCG-in-TCG is slow

// ---- output ------------------------------------------------------------------------------
static mut PASS: u32 = 0;
static mut FAIL: u32 = 0;
static mut SKIP: u32 = 0;
/// `-s`: everything named has to be tested, so what cannot be tested here is a failure.
static mut STRICT: bool = false;
static mut CUR: &[u8] = b"?";

struct Line { b: [u8; 240], n: usize }
impl Line {
    fn new() -> Line { Line { b: [0; 240], n: 0 } }
    fn s(&mut self, t: &[u8]) -> &mut Line {
        for &c in t { if self.n < 238 { self.b[self.n] = c; self.n += 1; } }
        self
    }
    fn d(&mut self, mut v: u64) -> &mut Line {
        let mut t = [0u8; 20]; let mut i = 20;
        loop { i -= 1; t[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
        self.s(&t[i..])
    }
    fn x(&mut self, v: u64) -> &mut Line {
        let mut t = [0u8; 18]; t[0] = b'0'; t[1] = b'x';
        for i in 0..16 { t[2 + i] = b"0123456789abcdef"[((v >> (60 - 4 * i)) & 15) as usize]; }
        self.s(&t)
    }
    fn flush(&mut self) { self.s(b"\n"); unsafe { write(1, self.b.as_ptr(), self.n); } }
}

unsafe fn pass(name: &[u8], detail: &[u8]) -> bool {
    PASS += 1;
    Line::new().s(b"KVMTEST ").s(name).s(b" PASS ").s(detail).flush();
    true
}
unsafe fn fail(name: &[u8], what: &[u8], v: u64) -> bool {
    FAIL += 1;
    Line::new().s(b"KVMTEST ").s(name).s(b" FAIL ").s(what).s(b"=").d(v).s(b" (").x(v).s(b")").flush();
    false
}
unsafe fn skip(name: &[u8], why: &[u8]) -> bool {
    if STRICT { return fail(name, why, 0); }
    SKIP += 1;
    Line::new().s(b"KVMTEST ").s(name).s(b" SKIP ").s(why).flush();
    true
}

extern "C" fn on_alarm(_s: c_int) {
    unsafe {
        Line::new().s(b"KVMTEST ").s(CUR).s(b" FAIL timeout (guest or kernel hung)").flush();
        _exit(3);
    }
}
extern "C" fn on_usr1(_s: c_int) {}

unsafe fn errno() -> c_int { *__errno_location() }

// ---- raw accessors -----------------------------------------------------------------------
unsafe fn rd32(run: *mut u8, off: usize) -> u32 { (run.add(off) as *const u32).read_volatile() }
unsafe fn rd64(run: *mut u8, off: usize) -> u64 { (run.add(off) as *const u64).read_volatile() }
unsafe fn wr64(run: *mut u8, off: usize, v: u64) { (run.add(off) as *mut u64).write_volatile(v) }
unsafe fn rd8(run: *mut u8, off: usize) -> u8 { run.add(off).read_volatile() }
unsafe fn wr8(run: *mut u8, off: usize, v: u8) { run.add(off).write_volatile(v) }

#[repr(C)]
struct OneReg { id: u64, addr: u64 }
#[repr(C)]
struct MemRegion { slot: u32, flags: u32, gpa: u64, size: u64, hva: u64 }
#[repr(C)]
struct VcpuInit { target: u32, features: [u32; 7] }

unsafe fn get_one(vcpu: c_int, id: u64, buf: *mut u8) -> c_int {
    let r = OneReg { id, addr: buf as u64 };
    ioctl(vcpu, KVM_GET_ONE_REG, &r as *const OneReg)
}
unsafe fn set_one(vcpu: c_int, id: u64, buf: *const u8) -> c_int {
    let r = OneReg { id, addr: buf as u64 };
    ioctl(vcpu, KVM_SET_ONE_REG, &r as *const OneReg)
}
unsafe fn get_u64(vcpu: c_int, id: u64) -> Option<u64> {
    let mut v = 0u64;
    if get_one(vcpu, id, &mut v as *mut u64 as *mut u8) == 0 { Some(v) } else { None }
}
unsafe fn set_u64(vcpu: c_int, id: u64, v: u64) -> bool {
    set_one(vcpu, id, &v as *const u64 as *const u8) == 0
}
unsafe fn now_ns() -> u64 {
    let mut ts = [0i64; 2];
    clock_gettime(1, &mut ts);
    ts[0] as u64 * 1_000_000_000 + ts[1] as u64
}

// ---- VM construction -----------------------------------------------------------------------
struct Ctx { kvm: c_int, vm: c_int, vcpu: c_int, run: *mut u8, ram: *mut u8, run_len: usize, ring: *mut u8 }

unsafe fn open_kvm() -> c_int { open(b"/dev/kvm\0".as_ptr(), 2 /* O_RDWR */) }

unsafe fn vcpu_create(vm: c_int, id: usize, run_len: usize, power_off: bool) -> Option<(c_int, *mut u8)> {
    let vcpu = ioctl(vm, KVM_CREATE_VCPU, id);
    if vcpu < 0 { return None; }
    let mut init = VcpuInit { target: 0, features: [0; 7] };
    if ioctl(vm, KVM_ARM_PREFERRED_TARGET, &mut init as *mut VcpuInit) != 0 { return None; }
    init.features[0] |= 1 << 2; // KVM_ARM_VCPU_PSCI_0_2
    if power_off { init.features[0] |= 1 << 0; } // KVM_ARM_VCPU_POWER_OFF
    if ioctl(vcpu, KVM_ARM_VCPU_INIT, &init as *const VcpuInit) != 0 { return None; }
    let run = mmap(null_mut(), run_len, 3, 1 /* MAP_SHARED */, vcpu, 0);
    if run as isize == -1 { return None; }
    Some((vcpu, run as *mut u8))
}

/// VM with 64 KiB of RAM at RAM_GPA (slot 0) holding `code`, vCPU 0 at pc=RAM_GPA, PSTATE=EL1h.
unsafe fn setup(name: &[u8], kvm: c_int, code: &[u32]) -> Option<Ctx> { setup_ring(name, kvm, code, 0, false) }

/// `setup_ring` enables KVM_CAP_ARM_MTE right after KVM_CREATE_VM while this is set (excmte).
static mut WANT_MTE: bool = false;
const CAP_ARM_MTE: usize = 205;

/// `setup` with a dirty ring of `ring_bytes` per vCPU (0 = none) and, with `bitmap`, WITH_BITMAP.
unsafe fn setup_ring(name: &[u8], kvm: c_int, code: &[u32], ring_bytes: u64, bitmap: bool) -> Option<Ctx> {
    let vm = ioctl(kvm, KVM_CREATE_VM, 0usize);
    if vm < 0 { fail(name, b"CREATE_VM errno", errno() as u64); return None; }
    if WANT_MTE {
        let cap = EnableCap { cap: CAP_ARM_MTE as u32, flags: 0, args: [0; 4], pad: [0; 64] };
        if ioctl(vm, KVM_ENABLE_CAP, &cap as *const EnableCap) != 0 { fail(name, b"ENABLE_CAP(ARM_MTE) errno", errno() as u64); return None; }
    }
    if ring_bytes != 0 {
        let cap = EnableCap { cap: CAP_DIRTY_LOG_RING_ACQ_REL as u32, flags: 0, args: [ring_bytes, 0, 0, 0], pad: [0; 64] };
        if ioctl(vm, KVM_ENABLE_CAP, &cap as *const EnableCap) != 0 { fail(name, b"ENABLE_CAP(DIRTY_LOG_RING_ACQ_REL) errno", errno() as u64); return None; }
    }
    if bitmap {
        let cap = EnableCap { cap: CAP_DIRTY_LOG_RING_WITH_BITMAP as u32, flags: 0, args: [0; 4], pad: [0; 64] };
        if ioctl(vm, KVM_ENABLE_CAP, &cap as *const EnableCap) != 0 { fail(name, b"ENABLE_CAP(DIRTY_LOG_RING_WITH_BITMAP) errno", errno() as u64); return None; }
    }
    let ram = mmap(null_mut(), RAM_SIZE, 3, 0x22 /* MAP_PRIVATE|MAP_ANONYMOUS */, -1, 0);
    if ram as isize == -1 { fail(name, b"mmap ram errno", errno() as u64); return None; }
    let ram = ram as *mut u8;
    for (i, w) in code.iter().enumerate() { (ram as *mut u32).add(i).write_volatile(*w); }
    let rg = MemRegion { slot: 0, flags: 0, gpa: RAM_GPA, size: RAM_SIZE as u64, hva: ram as u64 };
    if ioctl(vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != 0 {
        fail(name, b"SET_USER_MEMORY_REGION errno", errno() as u64); return None;
    }
    let run_len = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0usize);
    if run_len < 4096 { fail(name, b"GET_VCPU_MMAP_SIZE", run_len as u64); return None; }
    let Some((vcpu, run)) = vcpu_create(vm, 0, run_len as usize, false) else {
        fail(name, b"vcpu create/init/mmap errno", errno() as u64); return None;
    };
    if !set_u64(vcpu, REG_PC, RAM_GPA) || !set_u64(vcpu, REG_PSTATE, PSTATE_EL1H) {
        fail(name, b"set pc/pstate errno", errno() as u64); return None;
    }
    let mut ring = null_mut();
    if ring_bytes != 0 {
        let r = mmap(null_mut(), ring_bytes as usize, 3, 1 /* MAP_SHARED */, vcpu, (64 * 4096) as i64);
        if r as isize == -1 { fail(name, b"mmap(dirty ring at KVM_DIRTY_LOG_PAGE_OFFSET) errno", errno() as u64); return None; }
        ring = r as *mut u8;
    }
    Some(Ctx { kvm, vm, vcpu, run, ram, run_len: run_len as usize, ring })
}

/// KVM_RUN; returns (rc, errno).
unsafe fn vrun(vcpu: c_int) -> (c_int, c_int) {
    let rc = ioctl(vcpu, KVM_RUN, 0usize);
    (rc, if rc < 0 { errno() } else { 0 })
}

/// Run until an exit; checks it is an MMIO exit at `addr`. Returns the written value (write) or 0.
unsafe fn expect_mmio(name: &[u8], c: &Ctx, step: &[u8], addr: u64, write_: bool, len: u32) -> Option<u64> {
    let (rc, e) = vrun(c.vcpu);
    let r = rd32(c.run, R_EXIT_REASON);
    let mut l = Line::new();
    if rc != 0 { l.s(step).s(b": KVM_RUN rc=").d(rc as u64).s(b" errno=").d(e as u64).s(b" exit_reason=").d(r as u64);
        FAIL += 1; Line::new().s(b"KVMTEST ").s(name).s(b" FAIL ").s(&l.b[..l.n]).flush(); return None; }
    if r != EXIT_MMIO { fail(name, b"exit_reason (want 6=MMIO)", r as u64); return None; }
    if rd64(c.run, R_MMIO_ADDR) != addr { fail(name, b"mmio phys_addr", rd64(c.run, R_MMIO_ADDR)); return None; }
    if rd32(c.run, R_MMIO_LEN) != len { fail(name, b"mmio len", rd32(c.run, R_MMIO_LEN) as u64); return None; }
    if (rd8(c.run, R_MMIO_IS_WRITE) != 0) != write_ { fail(name, b"mmio is_write", rd8(c.run, R_MMIO_IS_WRITE) as u64); return None; }
    let mask = if len >= 8 { !0u64 } else { (1u64 << (len * 8)) - 1 };
    Some(if write_ { rd64(c.run, R_MMIO_DATA) & mask } else { 0 })
}

unsafe fn want(name: &[u8], what: &[u8], got: u64, expect: u64) -> bool {
    if got == expect { true } else { fail(name, what, got); false }
}

// ---- phases ----------------------------------------------------------------------------------
unsafe fn ph_open() -> bool {
    let n = b"open";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open /dev/kvm errno", errno() as u64); }
    let v = ioctl(kvm, KVM_GET_API_VERSION, 0usize);
    if !want(n, b"KVM_GET_API_VERSION", v as u64, 12) { return false; }
    let sz = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0usize);
    if !want(n, b"KVM_GET_VCPU_MMAP_SIZE", sz as u64, 4096) { return false; }
    // IPA size: bits 7:0 of the arg; 0 = default (40); below 32 is invalid
    let bad = ioctl(kvm, KVM_CREATE_VM, 31usize);
    if bad >= 0 || errno() != EINVAL { return fail(n, b"CREATE_VM(ipa=31) must be EINVAL, rc", bad as u64); }
    let vm = ioctl(kvm, KVM_CREATE_VM, 0usize);
    if vm < 0 { return fail(n, b"CREATE_VM(0) errno", errno() as u64); }
    // KVM_CHECK_EXTENSION works on the VM fd too
    if ioctl(vm, KVM_CHECK_EXTENSION, 3usize) <= 0 { return fail(n, b"vm-fd CHECK_EXTENSION(USER_MEMORY)", 0); }
    close(vm); close(kvm);
    pass(n, b"api=12 mmap_size=4096 create_vm ok")
}

unsafe fn ph_caps() -> bool {
    let n = b"caps";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    // [R] = QEMU hard-requires it; the rest are advertised by the plan (section 2)
    let nonzero: [(usize, &[u8]); 20] = [
        (3, b"USER_MEMORY"), (21, b"DESTROY_MEMORY_REGION_WORKS"), (30, b"JOIN_MEMORY_REGIONS_WORKS"),
        (40, b"INTERNAL_ERROR_DATA"), (36, b"IOEVENTFD"), (122, b"IOEVENTFD_ANY_LENGTH"), (89, b"DEVICE_CTRL"),
        (25, b"IRQ_ROUTING"), (77, b"SIGNAL_MSI"), (131, b"MSI_DEVID"), (165, b"ARM_VM_IPA_SIZE"), (9, b"NR_VCPUS"), (66, b"MAX_VCPUS"), (10, b"NR_MEMSLOTS"),
        (136, b"IMMEDIATE_EXIT"), (70, b"ONE_REG"), (87, b"ARM_PSCI"), (102, b"ARM_PSCI_0_2"), (144, b"ARM_USER_IRQ"), (81, b"READONLY_MEM"),
    ];
    let mut ok = true;
    for (id, nm) in nonzero.iter() {
        let v = ioctl(kvm, KVM_CHECK_EXTENSION, *id);
        if v <= 0 { Line::new().s(b"KVMTEST caps FAIL ").s(nm).s(b" (").d(*id as u64).s(b") = ").d(v as u64).flush(); FAIL += 1; ok = false; }
    }
    let routes = ioctl(kvm, KVM_CHECK_EXTENSION, 25usize);
    if routes != 4096 { ok = fail(n, b"IRQ_ROUTING (gsi count 4096)", routes as u64) && ok; }
    let ipa = ioctl(kvm, KVM_CHECK_EXTENSION, 165usize);
    if !(32..=48).contains(&ipa) { ok = fail(n, b"ARM_VM_IPA_SIZE out of range", ipa as u64) && ok; }
    let slots = ioctl(kvm, KVM_CHECK_EXTENSION, 10usize);
    if slots != 32 { ok = fail(n, b"NR_MEMSLOTS (plan: 32)", slots as u64) && ok; }
    // reported as 0 on purpose: no sync-mmu (RAM discard stays off), no SVE/PMU/MTE/... (irq routing + MSI are on since the ITS)
    let zero: [(usize, &[u8]); 7] = [
        (16, b"SYNC_MMU"), (15, b"COALESCED_MMIO"), (126, b"ARM_PMU_V3"),
        (170, b"ARM_SVE"), (205, b"ARM_MTE"), (231, b"USER_MEMORY2"), (234, b"GUEST_MEMFD"),
    ];
    for (id, nm) in zero.iter() {
        let v = ioctl(kvm, KVM_CHECK_EXTENSION, *id);
        // ARM_MTE is 1 exactly when the host has MTE (Linux: system_supports_mte()); the excmte phase covers it
        if *id == 205 && (v == 0 || v == 1) { continue; }
        if v != 0 { Line::new().s(b"KVMTEST caps FAIL ").s(nm).s(b" must be 0, got ").d(v as u64).flush(); FAIL += 1; ok = false; }
    }
    if ioctl(kvm, KVM_CHECK_EXTENSION, 9999usize) != 0 { ok = fail(n, b"unknown cap 9999 must be 0", 0) && ok; }
    // informational: IRQCHIP(0) and IRQFD(32) appear with the in-kernel vGIC
    let (ic, irqfd) = (ioctl(kvm, KVM_CHECK_EXTENSION, 0usize), ioctl(kvm, KVM_CHECK_EXTENSION, 32usize));
    close(kvm);
    if ok { Line::new().s(b"KVMTEST caps PASS ipa_bits=").d(ipa as u64).s(b" irqchip=").d(ic as u64).s(b" irqfd=").d(irqfd as u64).flush(); PASS += 1; }
    ok
}

unsafe fn ph_memslot() -> bool {
    let n = b"memslot";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::MEMSLOT) else { return false; };
    // slot validation: bad slot id, unaligned gpa, unaligned hva
    let bad_slot = MemRegion { slot: 32, flags: 0, gpa: 0x8000_0000, size: 0x1000, hva: c.ram as u64 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &bad_slot as *const MemRegion) >= 0 { return fail(n, b"slot 32 accepted", 32); }
    let bad_gpa = MemRegion { slot: 1, flags: 0, gpa: 0x8000_0800, size: 0x1000, hva: c.ram as u64 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &bad_gpa as *const MemRegion) >= 0 { return fail(n, b"unaligned gpa accepted", 0); }
    let bad_hva = MemRegion { slot: 1, flags: 0, gpa: 0x8000_0000, size: 0x1000, hva: c.ram as u64 + 0x800 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &bad_hva as *const MemRegion) >= 0 { return fail(n, b"unaligned hva accepted", 0); }
    // a second, valid slot and its deletion (size 0)
    let s1 = MemRegion { slot: 1, flags: 0, gpa: 0x8000_0000, size: 0x1000, hva: c.ram as u64 + 0x2000 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &s1 as *const MemRegion) != 0 { return fail(n, b"slot 1 create errno", errno() as u64); }
    let s1d = MemRegion { slot: 1, flags: 0, gpa: 0x8000_0000, size: 0, hva: 0 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &s1d as *const MemRegion) != 0 { return fail(n, b"slot 1 delete errno", errno() as u64); }
    // the guest stores to RAM; the host reads it back through the HVA
    let (rc, e) = vrun(c.vcpu);
    if rc != 0 { return fail(n, b"KVM_RUN errno", e as u64); }
    if !want(n, b"exit_reason (want 24=SYSTEM_EVENT)", rd32(c.run, R_EXIT_REASON) as u64, EXIT_SYSTEM_EVENT as u64) { return false; }
    let v = (c.ram.add(0x1000) as *const u32).read_volatile();
    if !want(n, b"guest store visible at hva+0x1000", v as u64, 0xbabe_cafe) { return false; }
    // TODO(open): munmap of the RAM while the VM lives, then re-enter: the next guest access must exit or
    // fault, never read a stale frame. Needs a second blob run; left for kvm-dev.
    pass(n, b"slot checks ok, guest store 0xbabecafe seen through hva")
}

unsafe fn ph_regs() -> bool {
    let n = b"regs";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::SPIN) else { return false; };
    let pat = 0x1122_3344_5566_7788u64;
    for id in [core_x(0), core_x(5), core_x(30), REG_SP] {
        if !set_u64(c.vcpu, id, pat ^ id) { return fail(n, b"set x/sp errno", errno() as u64); }
        match get_u64(c.vcpu, id) { Some(v) if v == pat ^ id => {} Some(v) => return fail(n, b"x/sp readback", v), None => return fail(n, b"get x/sp errno", errno() as u64) }
    }
    if get_u64(c.vcpu, REG_PC) != Some(RAM_GPA) { return fail(n, b"pc readback", get_u64(c.vcpu, REG_PC).unwrap_or(0)); }
    if get_u64(c.vcpu, REG_PSTATE) != Some(PSTATE_EL1H) { return fail(n, b"pstate readback", get_u64(c.vcpu, REG_PSTATE).unwrap_or(0)); }
    if !set_u64(c.vcpu, REG_PC, RAM_GPA + 4) || get_u64(c.vcpu, REG_PC) != Some(RAM_GPA + 4) { return fail(n, b"pc set/get", 0); }
    // 128-bit vector register
    let mut v = [0u8; 16]; let mut w = [0u8; 16];
    for i in 0..16 { v[i] = (0xa0 + i) as u8; }
    if set_one(c.vcpu, REG_V0, v.as_ptr()) != 0 { return fail(n, b"set v0 errno", errno() as u64); }
    if get_one(c.vcpu, REG_V0, w.as_mut_ptr()) != 0 || v != w { return fail(n, b"v0 readback", w[0] as u64); }
    // 32-bit fpsr / fpcr (only the low 32 bits of the buffer are defined)
    for id in [REG_FPSR, REG_FPCR] {
        let mut a = 0x0800_0000u32; let mut b = 0u32;
        if id == REG_FPSR { a = 0x0800_0010; }
        if set_one(c.vcpu, id, &a as *const u32 as *const u8) != 0 { return fail(n, b"set fpsr/fpcr errno", errno() as u64); }
        if get_one(c.vcpu, id, &mut b as *mut u32 as *mut u8) != 0 || a != b { return fail(n, b"fpsr/fpcr readback", b as u64); }
    }
    // firmware pseudo-register: PSCI 1.0
    if get_u64(c.vcpu, REG_PSCI_VERSION) != Some(0x10000) { return fail(n, b"PSCI_VERSION fw reg", get_u64(c.vcpu, REG_PSCI_VERSION).unwrap_or(0)); }
    // an id nobody implements must fail
    if get_u64(c.vcpu, REG_U64 | CORE | 0x9999).is_some() { return fail(n, b"bogus reg id accepted", 0); }
    pass(n, b"x0/x5/x30/sp/pc/pstate/v0/fpsr/fpcr/PSCI_VERSION round trip")
}

static mut REGBUF: [u64; 520] = [0; 520];
unsafe fn ph_reglist() -> bool {
    let n = b"reglist";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::SPIN) else { return false; };
    // too small: -E2BIG and the count in .n
    REGBUF[0] = 0;
    let rc = ioctl(c.vcpu, KVM_GET_REG_LIST, REGBUF.as_mut_ptr());
    if rc >= 0 || errno() != E2BIG { return fail(n, b"REG_LIST(n=0) must be E2BIG, rc", rc as u64); }
    let count = REGBUF[0] as usize;
    if count < 20 || count > 512 { return fail(n, b"reg count (want 20..=512)", count as u64); }
    if ioctl(c.vcpu, KVM_GET_REG_LIST, REGBUF.as_mut_ptr()) != 0 { return fail(n, b"REG_LIST errno", errno() as u64); }
    let mut have_fw = false;
    let mut a = [0u64; 32]; let mut b = [0u64; 32]; // 256 bytes each
    for i in 0..count {
        let id = REGBUF[1 + i];
        if id == REG_PSCI_VERSION { have_fw = true; }
        let bytes = 1usize << ((id >> 52) & 0xf);
        if bytes > 256 { return fail(n, b"reg size > 256, id", id); }
        if get_one(c.vcpu, id, a.as_mut_ptr() as *mut u8) != 0 { return fail(n, b"GET_ONE_REG errno, id", id); }
        if set_one(c.vcpu, id, a.as_ptr() as *const u8) != 0 { return fail(n, b"SET_ONE_REG errno, id", id); }
        if id == REG_TIMER_CNT { continue; } // volatile
        if get_one(c.vcpu, id, b.as_mut_ptr() as *mut u8) != 0 { return fail(n, b"re-GET errno, id", id); }
        let (pa, pb) = (a.as_ptr() as *const u8, b.as_ptr() as *const u8);
        for k in 0..bytes { if *pa.add(k) != *pb.add(k) { return fail(n, b"round trip differs, id", id); } }
    }
    if !have_fw { return fail(n, b"PSCI_VERSION missing from list", 0); }
    Line::new().s(b"KVMTEST reglist PASS regs=").d(count as u64).flush(); PASS += 1;
    true
}

unsafe fn ph_mmio() -> bool {
    let n = b"mmio";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::MMIO) else { return false; };
    let Some(v) = expect_mmio(n, &c, b"write", MMIO_GPA, true, 4) else { return false; };
    if !want(n, b"write data (want 0x42)", v, 0x42) { return false; }
    if expect_mmio(n, &c, b"read", MMIO_GPA + 4, false, 4).is_none() { return false; }
    wr64(c.run, R_MMIO_DATA, 0x1234); // read completion: lands in x3 of the guest
    let Some(v) = expect_mmio(n, &c, b"echo", MMIO_GPA + 8, true, 4) else { return false; };
    if !want(n, b"read completion not delivered to x3 (got)", v, 0x1234) { return false; }
    pass(n, b"write 0x42, read -> 0x1234 completed into x3")
}

/// Exit round-trip microbenchmark (modsplit2 K3 gate): median of 5 of ns per in-kernel HVC exit and per
/// userspace MMIO exit. Always passes; the numbers are in the detail for A/B runs.
unsafe fn ph_exitbench() -> bool {
    let n = b"exitbench";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let mut hv = [0u64; 5];
    let mut mm = [0u64; 5];
    for r in 0..5 {
        let Some(c) = setup(n, kvm, &blob::HVCBENCH) else { return false; };
        let t0 = now_ns();
        if expect_mmio(n, &c, b"hvc loop end", MMIO_GPA, true, 4).is_none() { return false; }
        hv[r] = (now_ns() - t0) / 100_000;
        let Some(c) = setup(n, kvm, &blob::MMIOBENCH) else { return false; };
        let t0 = now_ns();
        for _ in 0..20_000 { if expect_mmio(n, &c, b"mmio loop", MMIO_GPA, true, 4).is_none() { return false; } }
        mm[r] = (now_ns() - t0) / 20_000;
    }
    hv.sort_unstable();
    mm.sort_unstable();
    let mut l = Line::new();
    l.s(b"hvc exit ns=").d(hv[2]).s(b" mmio exit ns=").d(mm[2]).s(b" (median of 5)");
    pass(n, &l.b[..l.n])
}

unsafe fn ph_psci() -> bool {
    let n = b"psci";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::PSCI) else { return false; };
    let Some(v) = expect_mmio(n, &c, b"version", MMIO_GPA + 8, true, 4) else { return false; };
    if !want(n, b"PSCI_VERSION (want 0x10000)", v, 0x10000) { return false; }
    let Some(v) = expect_mmio(n, &c, b"unknown", MMIO_GPA + 12, true, 4) else { return false; };
    if !want(n, b"unknown PSCI call (want 0xffffffff NOT_SUPPORTED)", v, 0xffff_ffff) { return false; }
    pass(n, b"PSCI_VERSION=1.0 in-kernel over HVC, unknown call -1")
}

unsafe fn ph_wfi() -> bool {
    let n = b"wfi";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::WFI) else { return false; };
    let t0 = now_ns();
    let mut irq_seen = false;
    for _ in 0..1000 {
        let (rc, e) = vrun(c.vcpu);
        let r = rd32(c.run, R_EXIT_REASON);
        if (rc < 0 && e == EINTR) || (rc == 0 && r == EXIT_INTR) {
            // kernel-irqchip=off: the vtimer line goes to userspace in device_irq_level bit 0
            if rd64(c.run, R_DEVICE_IRQ_LEVEL) & 1 != 0 { irq_seen = true; }
            continue;
        }
        if rc != 0 { return fail(n, b"KVM_RUN errno", e as u64); }
        if r != EXIT_MMIO { return fail(n, b"exit_reason (want 6=MMIO)", r as u64); }
        if rd64(c.run, R_MMIO_ADDR) != MMIO_GPA + 12 || rd8(c.run, R_MMIO_IS_WRITE) == 0 { return fail(n, b"mmio addr", rd64(c.run, R_MMIO_ADDR)); }
        if !want(n, b"post-WFI marker (want 0x57)", rd64(c.run, R_MMIO_DATA) & 0xffff_ffff, 0x57) { return false; }
        if !irq_seen { return fail(n, b"no EXIT_INTR with device_irq_level bit0 (vtimer)", 0); }
        let ms = (now_ns() - t0) / 1_000_000;
        Line::new().s(b"KVMTEST wfi PASS vtimer level seen, woke after ").d(ms).s(b" ms").flush(); PASS += 1;
        return true;
    }
    fail(n, b"guest never woke from WFI after 1000 runs", 0)
}

/// The vtimer output is ISTATUS && !IMASK. A masked, expired timer must not assert the
/// line (device_irq_level bit 0) while the guest sees ISTATUS; unmasking it must assert it.
unsafe fn ph_vtimerimask() -> bool {
    let n = b"vtimerimask";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::VTIMER_IMASK) else { return false; };
    let mut stage = 0u32; // 1 = ISTATUS seen while masked (0x11), 2 = unmasked (0x22)
    for _ in 0..2000 {
        let (rc, e) = vrun(c.vcpu);
        let r = rd32(c.run, R_EXIT_REASON);
        if (rc < 0 && e == EINTR) || (rc == 0 && r == EXIT_INTR) {
            let lvl = rd64(c.run, R_DEVICE_IRQ_LEVEL) & 1 != 0;
            if lvl && stage < 2 { return fail(n, b"vtimer line asserted while IMASK set, stage", stage as u64); }
            if lvl { return pass(n, b"masked+expired: line low; unmasked: line high"); }
            continue;
        }
        if rc != 0 { return fail(n, b"KVM_RUN errno", e as u64); }
        if r != EXIT_MMIO { return fail(n, b"exit_reason (want 6=MMIO)", r as u64); }
        if rd64(c.run, R_MMIO_ADDR) == MMIO_GPA + 16 && rd8(c.run, R_MMIO_IS_WRITE) == 0 {
            // gate: the guest unmasks only after this exit, so the line was low until here
            if stage != 1 { return fail(n, b"gate read order", stage as u64); }
            stage = 2; continue;
        }
        match rd64(c.run, R_MMIO_DATA) & 0xffff_ffff {
            0x11 => stage = 1,
            0x22 => { if stage < 2 { return fail(n, b"marker order", stage as u64); } stage = 3; }
            v => return fail(n, b"unexpected mmio marker", v),
        }
    }
    fail(n, b"line never asserted after unmask, stage", stage as u64)
}

/// A vtimer that expires mid-run, while the previous expiry was already delivered (PPI 27
/// off), must still cause an exit soon: the host re-samples the timer about every 1 ms.
/// Guest: expiry #1 (0x11), re-arm 1 ms out, spin 5 ms without touching the timer (0x22).
/// Without a bound only a 100 Hz host tick (at most 1 in 6 ms) leaves the guest.
unsafe fn ph_vtimerrun() -> bool {
    let n = b"vtimerrun";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::VTIMER_RUN) else { return false; };
    let mut first = u64::MAX;
    for _ in 0..4000 {
        let (rc, e) = vrun(c.vcpu);
        let r = rd32(c.run, R_EXIT_REASON);
        if (rc < 0 && e == EINTR) || (rc == 0 && r == EXIT_INTR) { continue; }
        if rc != 0 { return fail(n, b"KVM_RUN errno", e as u64); }
        if r != EXIT_MMIO { return fail(n, b"exit_reason (want 6=MMIO)", r as u64); }
        let mut total = 0u64;
        if ioctl(c.vcpu, KVM_LEANDROS_VCPU_EXITS, &mut total as *mut u64) != 0 { return fail(n, b"VCPU_EXITS errno", errno() as u64); }
        match rd64(c.run, R_MMIO_DATA) & 0xffff_ffff {
            0x11 => first = total,
            0x22 => {
                if first == u64::MAX { return fail(n, b"marker order", 0); }
                // exits between the two markers, not counting the 0x22 exit itself
                let mid = total - first - 1;
                if mid < 3 { return fail(n, b"exits in the 5 ms window after a delivered expiry (want >= 3)", mid); }
                return pass(n, b"timer expiry after a delivered one leaves the guest within ~1 ms");
            }
            v => return fail(n, b"unexpected mmio marker", v),
        }
    }
    fail(n, b"markers never seen", 0)
}

/// More VMs than VMIDs (8-bit VMID space = 255): Linux never fails CREATE_VM for it, it
/// allocates a VMID per run with generations and flushes the TLBs on rollover. Runs every
/// VM twice (second pass re-adopts or re-allocates a VMID of the new generation).
unsafe fn ph_vmid() -> bool {
    let n = b"vmid";
    const N: usize = 270;
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let mut vcpus = [-1 as c_int; N];
    let mut runs = [null_mut::<u8>(); N];
    let mut first_vm = -1;
    for i in 0..N {
        let Some(c) = setup(n, kvm, &blob::SYSOFF) else { return fail(n, b"VM index that failed", i as u64) };
        if i == 0 { first_vm = c.vm; }
        vcpus[i] = c.vcpu; runs[i] = c.run;
    }
    let mut init = VcpuInit { target: 0, features: [0; 7] };
    if ioctl(first_vm, KVM_ARM_PREFERRED_TARGET, &mut init as *mut VcpuInit) != 0 { return fail(n, b"preferred target errno", errno() as u64); }
    init.features[0] |= 1 << 2;
    for pass_no in 0..2u64 {
        for i in 0..N {
            if pass_no == 1 {
                if ioctl(vcpus[i], KVM_ARM_VCPU_INIT, &init as *const VcpuInit) != 0
                    || !set_u64(vcpus[i], REG_PC, RAM_GPA) || !set_u64(vcpus[i], REG_PSTATE, PSTATE_EL1H) {
                    return fail(n, b"reinit errno", errno() as u64);
                }
            }
            let (rc, e) = vrun(vcpus[i]);
            if rc != 0 { return fail(n, b"KVM_RUN errno (VM index in vmid*1000+i)", pass_no * 1000 + i as u64 + (e as u64) * 100000); }
            if rd32(runs[i], R_EXIT_REASON) != EXIT_SYSTEM_EVENT { return fail(n, b"exit_reason, VM index", i as u64); }
        }
    }
    pass(n, b"270 VMs created and run twice (VMID generations)")
}

/// A guest write to ICC_SGI1R_EL1 must trap to the host (HCR_EL2.IMO; ICH_HCR_EL2.TC is
/// not needed for it) and raise the SGI on the target vCPU's redistributor.
unsafe fn ph_sgi1r() -> bool {
    let n = b"sgi1r";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::SGI1R) else { return false; };
    let (r3, _) = create_dev(c.vm, KVM_DEV_TYPE_ARM_VGIC_V3, KVM_CREATE_DEVICE_TEST);
    if r3 < 0 { return skip(n, b"no GICv3 vGIC on this host"); }
    if vcpu_create(c.vm, 1, c.run_len, true).is_none() { return fail(n, b"vcpu1 create errno", errno() as u64); }
    let mut cd = CreateDev { ty: KVM_DEV_TYPE_ARM_VGIC_V3, fd: 0, flags: 0 };
    if ioctl(c.vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev) != 0 { return fail(n, b"create vGIC errno", errno() as u64); }
    let g = cd.fd as c_int;
    if !dev_attr(g, 0, 2, 0x0800_0000, 8) || !dev_attr(g, 0, 3, 0x080a_0000, 8) { return fail(n, b"vGIC address errno", errno() as u64); }
    if !dev_attr(g, 4, 0, 0, 0) { return fail(n, b"vGIC CTRL_INIT errno", errno() as u64); }
    if !dev_attr(g, 1, 0x0, 0x12, 4) { return fail(n, b"GICD_CTLR errno", errno() as u64); }
    let Some(v) = expect_mmio(n, &c, b"sgi write", MMIO_GPA + 12, true, 4) else { return false; };
    if !want(n, b"guest marker after ICC_SGI1R_EL1 write", v, 0x5a) { return false; }
    // GICR_ISPENDR0 of vCPU 1 (attr: mpidr<<32 | SGI frame 0x10000 + 0x200): SGI 3 pending
    let Some(p) = dev_get(g, 5, (1u64 << 32) | 0x10200) else { return fail(n, b"read vcpu1 GICR_ISPENDR0 errno", errno() as u64); };
    if !want(n, b"vcpu1 GICR_ISPENDR0 (SGI 3)", p & 0xff, 1 << 3) { return false; }
    pass(n, b"ICC_SGI1R_EL1 write trapped, SGI 3 pending on vcpu1")
}

unsafe fn ph_sysoff() -> bool {
    let n = b"sysoff";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::SYSOFF) else { return false; };
    let (rc, e) = vrun(c.vcpu);
    if rc != 0 { return fail(n, b"KVM_RUN errno", e as u64); }
    if !want(n, b"exit_reason (want 24=SYSTEM_EVENT)", rd32(c.run, R_EXIT_REASON) as u64, EXIT_SYSTEM_EVENT as u64) { return false; }
    if !want(n, b"system_event type (want 1=SHUTDOWN)", rd32(c.run, R_SE_TYPE) as u64, SYSTEM_EVENT_SHUTDOWN as u64) { return false; }
    pass(n, b"PSCI SYSTEM_OFF -> SYSTEM_EVENT SHUTDOWN")
}

unsafe fn ph_immexit() -> bool {
    let n = b"immexit";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::SPIN) else { return false; };
    wr8(c.run, R_IMMEDIATE_EXIT, 1);
    let (rc, e) = vrun(c.vcpu);
    if rc != -1 || e != EINTR { return fail(n, b"KVM_RUN with immediate_exit must be -1/EINTR, errno", e as u64); }
    if !want(n, b"exit_reason (want 10=INTR)", rd32(c.run, R_EXIT_REASON) as u64, EXIT_INTR as u64) { return false; }
    if get_u64(c.vcpu, REG_PC) != Some(RAM_GPA) { return fail(n, b"guest ran: pc moved", get_u64(c.vcpu, REG_PC).unwrap_or(0)); }
    pass(n, b"immediate_exit=1 returned EINTR without entering the guest")
}

static mut KICK_TARGET: usize = 0;
static KICK_AT: AtomicU64 = AtomicU64::new(0);
extern "C" fn kicker(_a: *mut c_void) -> *mut c_void {
    unsafe {
        usleep(20_000);
        KICK_AT.store(now_ns(), SeqCst);
        pthread_kill(KICK_TARGET, SIGUSR1);
    }
    null_mut()
}
const KICK_LIMIT_MS: u64 = 50;

unsafe fn ph_sigkick() -> bool {
    let n = b"sigkick";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::SPIN) else { return false; };
    signal(SIGUSR1, on_usr1 as *const () as usize);
    KICK_TARGET = pthread_self();
    let mut th = 0usize;
    if pthread_create(&mut th, null(), kicker, null_mut()) != 0 { return fail(n, b"pthread_create", 0); }
    let (rc, e) = vrun(c.vcpu); // the guest spins on `b .`
    let back = now_ns();
    pthread_join(th, null_mut());
    if !((rc < 0 && e == EINTR) || (rc == 0 && rd32(c.run, R_EXIT_REASON) == EXIT_INTR)) {
        return fail(n, b"KVM_RUN must return EINTR after pthread_kill, rc", rc as u64);
    }
    let lat_ms = back.saturating_sub(KICK_AT.load(SeqCst)) / 1_000_000;
    if lat_ms > KICK_LIMIT_MS { return fail(n, b"kick latency ms (limit 50)", lat_ms); }
    Line::new().s(b"KVMTEST sigkick PASS SIGUSR1 kick returned EINTR in ").d(lat_ms).s(b" ms").flush(); PASS += 1;
    true
}

static V1_FLAG: AtomicU64 = AtomicU64::new(0);
static V1_ADDR: AtomicU64 = AtomicU64::new(0);
static V1_DATA: AtomicU64 = AtomicU64::new(0);
static V1_ERR: AtomicU64 = AtomicU64::new(0);
static mut V1_VCPU: c_int = -1;
static mut V1_RUN: *mut u8 = null_mut();
extern "C" fn vcpu1_thread(_a: *mut c_void) -> *mut c_void {
    unsafe {
        // blocks inside KVM_RUN while the vCPU is powered off; PSCI CPU_ON from vCPU 0 starts it
        let (rc, e) = vrun(V1_VCPU);
        if rc != 0 { V1_ERR.store(100 + e as u64, SeqCst); }
        else if rd32(V1_RUN, R_EXIT_REASON) != EXIT_MMIO { V1_ERR.store(200 + rd32(V1_RUN, R_EXIT_REASON) as u64, SeqCst); }
        else {
            V1_ADDR.store(rd64(V1_RUN, R_MMIO_ADDR), SeqCst);
            V1_DATA.store(rd64(V1_RUN, R_MMIO_DATA) & 0xffff_ffff, SeqCst);
        }
        V1_FLAG.store(1, SeqCst);
    }
    null_mut()
}

unsafe fn ph_smp() -> bool {
    let n = b"smp";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::SMP0) else { return false; };
    for (i, w) in blob::SMP1.iter().enumerate() { (c.ram as *mut u32).add(64 + i).write_volatile(*w); } // entry RAM+0x100
    let Some((v1, r1)) = vcpu_create(c.vm, 1, c.run_len, true) else { return fail(n, b"create vcpu1 (POWER_OFF) errno", errno() as u64); };
    V1_VCPU = v1; V1_RUN = r1;
    let mut th = 0usize;
    if pthread_create(&mut th, null(), vcpu1_thread, null_mut()) != 0 { return fail(n, b"pthread_create", 0); }
    let Some(res) = expect_mmio(n, &c, b"cpu_on result", MMIO_GPA + 12, true, 4) else { return false; };
    if !want(n, b"PSCI CPU_ON result (want 0=SUCCESS)", res, 0) { return false; }
    pthread_join(th, null_mut()); // vcpu1 exits on its first MMIO write
    if V1_ERR.load(SeqCst) != 0 { return fail(n, b"vcpu1 KVM_RUN (100+errno / 200+exit_reason)", V1_ERR.load(SeqCst)); }
    if !want(n, b"vcpu1 mmio addr", V1_ADDR.load(SeqCst), MMIO_GPA + 16) { return false; }
    if !want(n, b"vcpu1 context id (want 0x77 in x0)", V1_DATA.load(SeqCst), 0x77) { return false; }
    pass(n, b"vcpu1 POWER_OFF -> PSCI CPU_ON -> ran at RAM+0x100 with x0=ctx")
}

// ---- no-v2-vGIC claim + plan step 6 stress ------------------------------------------------------
#[repr(C)]
struct CreateDev { ty: u32, fd: u32, flags: u32 }

unsafe fn create_dev(vm: c_int, ty: u32, flags: u32) -> (c_int, c_int) {
    let mut cd = CreateDev { ty, fd: 0, flags };
    let rc = ioctl(vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev);
    (rc, if rc < 0 { errno() } else { 0 })
}

/// The host GIC decides which vGIC exists: v3 host -> only the v3 device (v2 refused, ENODEV);
/// v2 host -> v3 refused (ENODEV) and v2 refused (ENODEV) while GICH_VA is not set.
unsafe fn ph_vgicv2() -> bool {
    let n = b"vgicv2";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let vm = ioctl(kvm, KVM_CREATE_VM, 0usize);
    if vm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
    let (r3, e3) = create_dev(vm, KVM_DEV_TYPE_ARM_VGIC_V3, KVM_CREATE_DEVICE_TEST);
    let (r2, e2) = create_dev(vm, KVM_DEV_TYPE_ARM_VGIC_V2, KVM_CREATE_DEVICE_TEST);
    let (rb, eb) = create_dev(vm, 99, 0);
    if rb >= 0 || eb != ENODEV { return fail(n, b"unknown device type must be ENODEV, errno", eb as u64); }
    if r3 == 0 {
        // GICv3 host
        if r2 >= 0 || e2 != ENODEV { return fail(n, b"v3 host: v2 vGIC must be ENODEV, rc", r2 as u64); }
        return pass(n, b"GICv3 host: v3 vGIC offered, v2 refused with ENODEV");
    }
    if e3 != ENODEV { return fail(n, b"v2 host: v3 vGIC must be ENODEV, errno", e3 as u64); }
    // real (non-TEST) creates must fail the same way, and leave the VM without an irqchip
    let (r3b, e3b) = create_dev(vm, KVM_DEV_TYPE_ARM_VGIC_V3, 0);
    if r3b >= 0 || e3b != ENODEV { return fail(n, b"v2 host: v3 create must be ENODEV, errno", e3b as u64); }
    if r2 >= 0 { // GICH_VA present: a v2 vGIC is legitimately offered
        close(vm); close(kvm);
        return pass(n, b"GICv2 host with GICH_VA: v2 vGIC offered, v3 refused with ENODEV");
    }
    if e2 != ENODEV { return fail(n, b"v2 host, no GICH_VA: v2 vGIC must be ENODEV, errno", e2 as u64); }
    let (r2b, e2b) = create_dev(vm, KVM_DEV_TYPE_ARM_VGIC_V2, 0);
    if r2b >= 0 || e2b != ENODEV { return fail(n, b"v2 host, no GICH_VA: v2 create must be ENODEV, errno", e2b as u64); }
    pass(n, b"GICv2 host, no GICH_VA: v2 and v3 vGIC both refused with ENODEV")
}

static STOP: AtomicU64 = AtomicU64::new(0);
extern "C" fn spammer(_a: *mut c_void) -> *mut c_void {
    unsafe { while STOP.load(SeqCst) == 0 { pthread_kill(KICK_TARGET, SIGUSR1); usleep(300); } }
    null_mut()
}

unsafe fn ph_sigstress() -> bool {
    let n = b"sigstress";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::SPIN) else { return false; };
    signal(SIGUSR1, on_usr1 as *const () as usize);
    KICK_TARGET = pthread_self();
    let probe0 = open_kvm(); close(probe0); // lowest free fd before the loop
    STOP.store(0, SeqCst);
    let mut th = 0usize;
    if pthread_create(&mut th, null(), spammer, null_mut()) != 0 { return fail(n, b"pthread_create", 0); }
    let (mut by_sig, mut by_imm) = (0u32, 0u32);
    let mut i = 0u32;
    while i < 1000 {
        if i & 1 == 1 {
            wr8(c.run, R_IMMEDIATE_EXIT, 1);
            let (rc, e) = vrun(c.vcpu);
            wr8(c.run, R_IMMEDIATE_EXIT, 0);
            if rc != -1 || e != EINTR { STOP.store(1, SeqCst); pthread_join(th, null_mut()); return fail(n, b"immediate_exit KVM_RUN errno", e as u64); }
            by_imm += 1;
        } else {
            let (rc, e) = vrun(c.vcpu);
            if !((rc < 0 && e == EINTR) || (rc == 0 && rd32(c.run, R_EXIT_REASON) == EXIT_INTR)) {
                STOP.store(1, SeqCst); pthread_join(th, null_mut());
                return fail(n, b"signalled KVM_RUN must be EINTR, errno", e as u64);
            }
            by_sig += 1;
        }
        i += 1;
    }
    STOP.store(1, SeqCst);
    pthread_join(th, null_mut());
    if get_u64(c.vcpu, REG_PC) != Some(RAM_GPA) { return fail(n, b"spin guest pc moved", get_u64(c.vcpu, REG_PC).unwrap_or(0)); }
    let probe1 = open_kvm(); close(probe1);
    if probe0 != probe1 { return fail(n, b"fd leak: lowest free fd changed to", probe1 as u64); }
    Line::new().s(b"KVMTEST sigstress PASS 1000 KVM_RUN returns (").d(by_sig as u64).s(b" signal, ").d(by_imm as u64).s(b" immediate_exit), no hang, no fd leak").flush(); PASS += 1;
    true
}

static RUN_VCPU: AtomicU64 = AtomicU64::new(0);
static RUN_RC: AtomicU64 = AtomicU64::new(0xdead);
static RUN_ERRNO: AtomicU64 = AtomicU64::new(0);
static RUN_EXIT: AtomicU64 = AtomicU64::new(0);
static RUN_DONE: AtomicU64 = AtomicU64::new(0);
static RUN_PTR: AtomicU64 = AtomicU64::new(0);
extern "C" fn run_thread(_a: *mut c_void) -> *mut c_void {
    unsafe {
        let (rc, e) = vrun(RUN_VCPU.load(SeqCst) as c_int);
        RUN_RC.store(rc as i64 as u64, SeqCst);
        RUN_ERRNO.store(e as u64, SeqCst);
        RUN_EXIT.store(rd32(RUN_PTR.load(SeqCst) as *mut u8, R_EXIT_REASON) as u64, SeqCst);
        RUN_DONE.store(1, SeqCst);
    }
    null_mut()
}

/// Starts the COUNTER guest in a thread; returns the thread id once the counter moves.
unsafe fn start_counter(n: &[u8], c: &Ctx) -> Option<usize> {
    for (i, w) in blob::COUNTER.iter().enumerate() { (c.ram as *mut u32).add(i).write_volatile(*w); }
    RUN_VCPU.store(c.vcpu as u64, SeqCst); RUN_PTR.store(c.run as u64, SeqCst);
    RUN_DONE.store(0, SeqCst); RUN_RC.store(0xdead, SeqCst);
    let mut th = 0usize;
    if pthread_create(&mut th, null(), run_thread, null_mut()) != 0 { fail(n, b"pthread_create", 0); return None; }
    let ctr = c.ram.add(0x1000) as *const u32;
    let mut t = 0;
    while ctr.read_volatile() == 0 && t < 2000 { usleep(5_000); t += 1; }
    if ctr.read_volatile() == 0 { fail(n, b"counter guest never ran", 0); return None; }
    Some(th)
}

/// Waits up to `ms` for the run thread to finish.
unsafe fn wait_run(ms: u32) -> bool {
    let mut t = 0;
    while RUN_DONE.load(SeqCst) == 0 && t < ms { usleep(1000); t += 1; }
    RUN_DONE.load(SeqCst) != 0
}

unsafe fn ph_unmap_one(n: &[u8], protect: bool) -> bool {
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::COUNTER) else { return false; };
    let Some(th) = start_counter(n, &c) else { return false; };
    signal(SIGUSR1, on_usr1 as *const () as usize);
    usleep(20_000);
    // another thread (here: main) pulls the guest RAM out from under the running vCPU
    let r = if protect { mprotect(c.ram as *mut c_void, RAM_SIZE, 0) } else { munmap(c.ram as *mut c_void, RAM_SIZE) };
    if r != 0 { return fail(n, b"munmap/mprotect errno", errno() as u64); }
    // the guest's next access must be refused (stage-2 torn down): KVM_RUN must come back by itself
    let self_exit = wait_run(3000);
    if !self_exit {
        pthread_kill(th, SIGUSR1); // unblock so the test can report instead of hanging
        wait_run(3000);
        return fail(n, b"guest kept running on unmapped/protected RAM (stage-2 not invalidated), kick needed", 1);
    }
    pthread_join(th, null_mut());
    let rc = RUN_RC.load(SeqCst) as i64; let e = RUN_ERRNO.load(SeqCst); let ex = RUN_EXIT.load(SeqCst);
    let ok = (rc < 0 && e != EINTR as u64) || (rc == 0 && ex != EXIT_INTR as u64);
    if !ok { return fail(n, b"KVM_RUN after RAM removal: rc/errno/exit unexpected, errno", e); }
    Line::new().s(b"KVMTEST ").s(n).s(b" PASS KVM_RUN returned by itself: rc=").d(rc as u64).s(b" errno=").d(e).s(b" exit_reason=").d(ex).flush(); PASS += 1;
    if protect { mprotect(c.ram as *mut c_void, RAM_SIZE, 3); }
    true
}
unsafe fn ph_unmap() -> bool {
    let a = ph_unmap_one(b"unmap", false);
    CUR = b"mprotect";
    let b = ph_unmap_one(b"mprotect", true);
    a && b
}

/// fork() while a vCPU runs: the child must not drive the VM or see guest stores; the parent's VM lives on.
unsafe fn ph_forkvm() -> bool {
    let n = b"forkvm";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::COUNTER) else { return false; };
    let Some(th) = start_counter(n, &c) else { return false; };
    signal(SIGUSR1, on_usr1 as *const () as usize);
    let ctr = c.ram.add(0x1000) as *const u32;
    let pid = fork();
    if pid < 0 { return fail(n, b"fork errno", errno() as u64); }
    if pid == 0 {
        // child: no vCPU thread, no usable guest mapping
        let mut bad = 0;
        let (rc, _) = vrun(c.vcpu);
        if rc >= 0 { bad |= 1; }
        let nv = ioctl(c.vm, KVM_CREATE_VCPU, 5usize);
        if nv >= 0 { bad |= 2; }
        coherent(ctr as *const u8); let a = ctr.read_volatile();
        usleep(100_000);
        coherent(ctr as *const u8); let b = ctr.read_volatile();
        if a != b { bad |= 4; } // the child's RAM copy must be frozen: guest stores go to the parent's pages
        _exit(bad);
    }
    let mut st: c_int = 0;
    if waitpid(pid, &mut st, 0) != pid { return fail(n, b"waitpid errno", errno() as u64); }
    let code = (st >> 8) & 0xff;
    if st & 0x7f != 0 { return fail(n, b"child killed by signal", (st & 0x7f) as u64); }
    if code & 1 != 0 { return fail(n, b"child KVM_RUN on the inherited vcpu fd succeeded", 1); }
    if code & 2 != 0 { return fail(n, b"child KVM_CREATE_VCPU on the inherited vm fd succeeded", 2); }
    if code & 4 != 0 { return fail(n, b"child sees guest stores (stale stage-2 shares COW page)", 4); }
    // parent's VM keeps working: the counter still advances and KVM_RUN is still interruptible
    coherent(ctr as *const u8); let a = ctr.read_volatile();
    usleep(100_000);
    coherent(ctr as *const u8); let b = ctr.read_volatile();
    if a == b { return fail(n, b"parent guest stalled after fork, counter", a as u64); }
    pthread_kill(th, SIGUSR1);
    if !wait_run(3000) { return fail(n, b"parent KVM_RUN not interruptible after fork", 0); }
    pthread_join(th, null_mut());
    if RUN_RC.load(SeqCst) as i64 != -1 || RUN_ERRNO.load(SeqCst) != EINTR as u64 { return fail(n, b"parent KVM_RUN after kick, errno", RUN_ERRNO.load(SeqCst)); }
    pass(n, b"child could not run/see the VM; parent guest kept running and stayed interruptible")
}


// ---- irqfd (plan step 7a): eventfd write -> SPI in the guest; level resample -------------------------
extern "C" {
    fn eventfd(init: u32, flags: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut u8, n: usize) -> isize;
}
const KVM_IRQFD: usize = 0x4020_AE76;
const KVM_SET_DEVICE_ATTR: usize = 0x4018_AEE1;
const EFD_NONBLOCK: c_int = 0x800;
const IRQFD_DEASSIGN: u32 = 1;
const IRQFD_RESAMPLE: u32 = 2;
const EAGAIN: c_int = 11;
const IRQ_VECTORS: usize = 0x800;
const IRQ_HANDLER: usize = IRQ_VECTORS + 0x280;
#[repr(C)]
struct IrqfdArg { fd: u32, gsi: u32, flags: u32, resamplefd: u32, pad: [u8; 16] }
#[repr(C)]
struct DevAttr { flags: u32, group: u32, attr: u64, addr: u64 }

/// GICv3 guest at EL1: enable the sysreg interface, VBAR = RAM+0x800, unmask IRQs, WFI. The IRQ
/// vector (VBAR+0x280) reads IAR1, reports the INTID at MMIO+4, writes EOIR1 and ERETs. After the
/// handler the main line reports "done" at MMIO+8. MMIO+0 = "ready" (before the first WFI).
const fn irq_blob() -> [u32; IRQ_HANDLER / 4 + 5] {
    let mut b = [0u32; IRQ_HANDLER / 4 + 5];
    let main: [u32; 19] = [
        0xd28000e0, // movz x0, #7
        0xd518cca0, // msr ICC_SRE_EL1, x0
        0xd5033fdf, // isb
        0xd2801fe0, // movz x0, #0xff
        0xd5184600, // msr ICC_PMR_EL1, x0
        0xd2800020, // movz x0, #1
        0xd518cce0, // msr ICC_IGRPEN1_EL1, x0
        0xd5033fdf, // isb
        0xd2a80000, // movz x0, #0x4000, lsl #16
        0xf2810000, // movk x0, #0x800
        0xd518c000, // msr vbar_el1, x0
        0xd5033fdf, // isb
        0xd2a12001, // movz x1, #0x900, lsl #16
        0x52800022, // movz w2, #1
        0xb9000022, // str w2, [x1]
        0xd50342ff, // msr daifclr, #2
        0xd5033fdf, // isb
        0xd503201f, // nop (the pending SPI is taken at the daifclr/isb, before this)
        0xb9000822, // str w2, [x1, #8]
    ];
    let h: [u32; 5] = [
        0xd538cc00, // mrs x0, ICC_IAR1_EL1
        0xd2a12001, // movz x1, #0x900, lsl #16
        0xb9000420, // str w0, [x1, #4]
        0xd518cc20, // msr ICC_EOIR1_EL1, x0
        0xd69f03e0, // eret
    ];
    let mut i = 0;
    while i < 19 { b[i] = main[i]; i += 1; }
    b[19] = 0x14000000; // b .
    let mut j = 0;
    while j < 5 { b[IRQ_HANDLER / 4 + j] = h[j]; j += 1; }
    b
}
static IRQ_BLOB: [u32; IRQ_HANDLER / 4 + 5] = irq_blob();

/// GICv2 guest at EL1: GICC (guest IPA 0x0801_0000 = the host's GICV frame) PMR=0xff, CTLR=1, then the
/// same ready / WFI-less irq-window / done protocol as `irq_blob`; the handler reads GICC_IAR (+0xc),
/// reports the INTID at MMIO+4, writes GICC_EOIR (+0x10) and ERETs.
const fn irq_blob_v2() -> [u32; IRQ_HANDLER / 4 + 6] {
    let mut b = [0u32; IRQ_HANDLER / 4 + 6];
    let main: [u32; 17] = [
        0xd2a80000, // movz x0, #0x4000, lsl #16
        0xf2810000, // movk x0, #0x800
        0xd518c000, // msr vbar_el1, x0
        0xd5033fdf, // isb
        0xd2a10023, // movz x3, #0x801, lsl #16   (GICC)
        0x52801fe0, // movz w0, #0xff
        0xb9000460, // str w0, [x3, #4]           (GICC_PMR)
        0x52800020, // movz w0, #1
        0xb9000060, // str w0, [x3]               (GICC_CTLR)
        0xd2a12001, // movz x1, #0x900, lsl #16
        0x52800022, // movz w2, #1
        0xb9000022, // str w2, [x1]               (ready)
        0xd50342ff, // msr daifclr, #2
        0xd5033fdf, // isb
        0xd503201f, // nop
        0xb9000822, // str w2, [x1, #8]           (done)
        0x14000000, // b .
    ];
    let h: [u32; 6] = [
        0xd2a10023, // movz x3, #0x801, lsl #16
        0xb9400c60, // ldr w0, [x3, #0xc]         (GICC_IAR)
        0xd2a12001, // movz x1, #0x900, lsl #16
        0xb9000420, // str w0, [x1, #4]
        0xb9001060, // str w0, [x3, #0x10]        (GICC_EOIR)
        0xd69f03e0, // eret
    ];
    let mut i = 0;
    while i < 17 { b[i] = main[i]; i += 1; }
    let mut j = 0;
    while j < 6 { b[IRQ_HANDLER / 4 + j] = h[j]; j += 1; }
    b
}
static IRQ_BLOB_V2: [u32; IRQ_HANDLER / 4 + 6] = irq_blob_v2();

unsafe fn dev_attr(dev: c_int, group: u32, attr: u64, val: u64, len: usize) -> bool {
    let mut v = val;
    let a = DevAttr { flags: 0, group, attr, addr: &mut v as *mut u64 as u64 };
    let _ = len;
    ioctl(dev, KVM_SET_DEVICE_ATTR, &a as *const DevAttr) == 0
}

/// One guest run. `resample`: level SPI + resamplefd; else an edge SPI with no resamplefd.
unsafe fn irq_case(n: &[u8], kvm: c_int, resample: bool, v2: bool) -> bool {
    let Some(c) = setup(n, kvm, if v2 { &IRQ_BLOB_V2 } else { &IRQ_BLOB }) else { return false; };
    let probe = IrqfdArg { fd: 0, gsi: 1, flags: 0, resamplefd: 0, pad: [0; 16] };
    // irqfd needs the in-kernel irqchip
    if ioctl(c.vm, KVM_IRQFD, &probe as *const IrqfdArg) >= 0 || errno() != EINVAL { return fail(n, b"irqfd without a vGIC must be EINVAL", errno() as u64); }
    let mut cd = CreateDev { ty: if v2 { KVM_DEV_TYPE_ARM_VGIC_V2 } else { KVM_DEV_TYPE_ARM_VGIC_V3 }, fd: 0, flags: 0 };
    if ioctl(c.vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev) != 0 { return fail(n, b"create vGIC errno", errno() as u64); }
    let g = cd.fd as c_int;
    if v2 {
        // QEMU's order: INIT first, then the addresses (CPU = the GICV frame mapped at 0x0801_0000).
        if !dev_attr(g, 4, 0, 0, 0) { return fail(n, b"vGICv2 CTRL_INIT errno", errno() as u64); }
        if !dev_attr(g, 0, 0, 0x0800_0000, 8) || !dev_attr(g, 0, 1, 0x0801_0000, 8) { return fail(n, b"vGICv2 dist/cpu address errno", errno() as u64); }
        if !dev_attr(g, 1, 0x0, 0x1, 4) { return fail(n, b"GICD_CTLR errno", errno() as u64); }
    } else {
    if !dev_attr(g, 0, 2, 0x0800_0000, 8) || !dev_attr(g, 0, 3, 0x080a_0000, 8) { return fail(n, b"vGIC dist/redist address errno", errno() as u64); }
    if !dev_attr(g, 4, 0, 0, 0) { return fail(n, b"vGIC CTRL_INIT errno", errno() as u64); }
    // GICD_CTLR = ARE|EnableGrp1, IGROUPR1 bit 1 (INTID 33 = group 1), ISENABLER1 bit 1, ICFGR2 bit 3 = edge
    if !dev_attr(g, 1, 0x0, 0x12, 4) { return fail(n, b"GICD_CTLR errno", errno() as u64); }
    if !dev_attr(g, 1, 0x84, 0x2, 4) { return fail(n, b"GICD_IGROUPR1 errno", errno() as u64); }
    }
    if !resample && !dev_attr(g, 1, 0xc08, 0x8, 4) { return fail(n, b"GICD_ICFGR2 errno", errno() as u64); }
    if !dev_attr(g, 1, 0x104, 0x2, 4) { return fail(n, b"GICD_ISENABLER1 errno", errno() as u64); }
    let e = eventfd(0, EFD_NONBLOCK);
    let r = eventfd(0, EFD_NONBLOCK);
    if e < 0 || r < 0 { return fail(n, b"eventfd errno", errno() as u64); }
    let bad = IrqfdArg { fd: e as u32, gsi: 1, flags: 0x80, resamplefd: 0, pad: [0; 16] };
    if ioctl(c.vm, KVM_IRQFD, &bad as *const IrqfdArg) >= 0 || errno() != EINVAL { return fail(n, b"irqfd unknown flag must be EINVAL", errno() as u64); }
    let nofd = IrqfdArg { fd: 999, gsi: 1, flags: 0, resamplefd: 0, pad: [0; 16] };
    if ioctl(c.vm, KVM_IRQFD, &nofd as *const IrqfdArg) >= 0 || errno() != 9 { return fail(n, b"irqfd bad fd must be EBADF", errno() as u64); }
    let big = IrqfdArg { fd: e as u32, gsi: 5000, flags: 0, resamplefd: 0, pad: [0; 16] };
    if ioctl(c.vm, KVM_IRQFD, &big as *const IrqfdArg) >= 0 || errno() != EINVAL { return fail(n, b"irqfd gsi out of range must be EINVAL", errno() as u64); }
    let a = IrqfdArg { fd: e as u32, gsi: 1, flags: if resample { IRQFD_RESAMPLE } else { 0 }, resamplefd: r as u32, pad: [0; 16] };
    if ioctl(c.vm, KVM_IRQFD, &a as *const IrqfdArg) != 0 { return fail(n, b"KVM_IRQFD assign errno", errno() as u64); }
    if ioctl(c.vm, KVM_IRQFD, &a as *const IrqfdArg) >= 0 || errno() != 16 { return fail(n, b"duplicate irqfd must be EBUSY", errno() as u64); }
    let Some(v) = expect_mmio(n, &c, b"ready", MMIO_GPA, true, 4) else { return false; };
    if !want(n, b"guest ready marker", v, 1) { return false; }
    let one = 1u64;
    if write(e, &one as *const u64 as *const u8, 8) != 8 { return fail(n, b"eventfd write errno", errno() as u64); }
    let mut reports = 0u64;
    loop {
        let (rc, e2) = vrun(c.vcpu);
        if rc != 0 { return fail(n, b"KVM_RUN after eventfd write, errno", e2 as u64); }
        if rd32(c.run, R_EXIT_REASON) != EXIT_MMIO { return fail(n, b"exit_reason (want MMIO)", rd32(c.run, R_EXIT_REASON) as u64); }
        let (addr, val) = (rd64(c.run, R_MMIO_ADDR), rd64(c.run, R_MMIO_DATA) & 0xffff_ffff);
        if addr == MMIO_GPA + 4 {
            reports += 1;
            if val & 0x3ff != 33 { return fail(n, b"guest IAR INTID (eventfd write -> SPI 33)", val); }
            if reports > 3 { return fail(n, b"interrupt storm: SPI 33 delivered more than 3 times", reports); }
        } else if addr == MMIO_GPA + 8 { break; } else { return fail(n, b"unexpected mmio addr", addr); }
    }
    if !want(n, b"SPI 33 deliveries to the guest", reports, 1) { return false; }
    let mut cnt = 0u64;
    if read(e, &mut cnt as *mut u64 as *mut u8, 8) >= 0 || errno() != EAGAIN { return fail(n, b"irqfd eventfd must be drained (EAGAIN)", cnt); }
    if resample {
        if read(r, &mut cnt as *mut u64 as *mut u8, 8) != 8 { return fail(n, b"resamplefd not signalled after the guest EOI, errno", errno() as u64); }
        if !want(n, b"resamplefd count", cnt, 1) { return false; }
    } else if read(r, &mut cnt as *mut u64 as *mut u8, 8) >= 0 {
        return fail(n, b"resamplefd signalled without RESAMPLE", cnt);
    }
    let d = IrqfdArg { fd: e as u32, gsi: 1, flags: IRQFD_DEASSIGN, resamplefd: 0, pad: [0; 16] };
    if ioctl(c.vm, KVM_IRQFD, &d as *const IrqfdArg) != 0 { return fail(n, b"KVM_IRQFD deassign errno", errno() as u64); }
    if ioctl(c.vm, KVM_IRQFD, &d as *const IrqfdArg) >= 0 || errno() != 2 { return fail(n, b"second deassign must be ENOENT", errno() as u64); }
    close(e); close(r);
    true
}

unsafe fn ph_irqfd() -> bool {
    let n = b"irqfd";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    // The test drives a GICv3 guest: a GICv2 host (kvmv2) has no v3 vGIC.
    let pvm = ioctl(kvm, KVM_CREATE_VM, 0usize);
    if pvm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
    let (r3, _) = create_dev(pvm, KVM_DEV_TYPE_ARM_VGIC_V3, KVM_CREATE_DEVICE_TEST);
    close(pvm);
    if r3 < 0 {
        let pvm = ioctl(kvm, KVM_CREATE_VM, 0usize);
        let (r2, _) = if pvm >= 0 { create_dev(pvm, KVM_DEV_TYPE_ARM_VGIC_V2, KVM_CREATE_DEVICE_TEST) } else { (-1, 0) };
        if pvm >= 0 { close(pvm); }
        if r2 < 0 { close(kvm); return skip(n, b"no vGIC (v3 or v2) on this host"); }
        if !irq_case(n, kvm, false, true) { return false; }
        if !irq_case(n, kvm, true, true) { return false; }
        return pass(n, b"GICv2 guest via GICV: edge irqfd -> SPI 33 through GICC_IAR/EOIR (eventfd drained); level irqfd: EOI signalled the resamplefd; deassign ok");
    }
    if !irq_case(n, kvm, false, false) { return false; }
    if !irq_case(n, kvm, true, false) { return false; }
    pass(n, b"edge irqfd: eventfd write -> guest took SPI 33 (eventfd drained); level irqfd: EOI signalled the resamplefd; deassign ok")
}


// ---- ITS: device, registers, MSI routing, KVM_SIGNAL_MSI (no guest run) --------------------------
const KVM_GET_DEVICE_ATTR: usize = 0x4018_AEE2;
const KVM_SET_GSI_ROUTING: usize = 0x4008_AE6A;
const KVM_SIGNAL_MSI: usize = 0x4020_AEA5;

unsafe fn dev_get(dev: c_int, group: u32, attr: u64) -> Option<u64> {
    let mut v = 0u64;
    let a = DevAttr { flags: 0, group, attr, addr: &mut v as *mut u64 as u64 };
    if ioctl(dev, KVM_GET_DEVICE_ATTR, &a as *const DevAttr) == 0 { Some(v) } else { None }
}

#[repr(C)]
struct RouteBuf { nr: u32, flags: u32, e: [[u32; 12]; 2] }
#[repr(C)]
struct MsiArg { lo: u32, hi: u32, data: u32, flags: u32, devid: u32, pad: [u8; 12] }

unsafe fn ph_its() -> bool {
    let n = b"its";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let vm = ioctl(kvm, KVM_CREATE_VM, 0usize);
    if vm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
    let (r3, _) = create_dev(vm, KVM_DEV_TYPE_ARM_VGIC_V3, KVM_CREATE_DEVICE_TEST);
    if r3 < 0 { close(vm); close(kvm); return skip(n, b"no GICv3 vGIC on this host"); }
    let (rt, e) = create_dev(vm, KVM_DEV_TYPE_ARM_VGIC_ITS, KVM_CREATE_DEVICE_TEST);
    if rt < 0 { return fail(n, b"ITS test create errno", e as u64); }
    let (r, e) = create_dev(vm, KVM_DEV_TYPE_ARM_VGIC_ITS, 0);
    if r >= 0 || e != 19 { return fail(n, b"ITS before the GICv3 must be ENODEV", e as u64); }
    let mut cd = CreateDev { ty: KVM_DEV_TYPE_ARM_VGIC_V3, fd: 0, flags: 0 };
    if ioctl(vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev) != 0 { return fail(n, b"create vGICv3 errno", errno() as u64); }
    let g = cd.fd as c_int;
    if !dev_attr(g, 0, 2, 0x0800_0000, 8) || !dev_attr(g, 0, 3, 0x080a_0000, 8) || !dev_attr(g, 4, 0, 0, 0) {
        return fail(n, b"vGICv3 setup errno", errno() as u64);
    }
    let mut cd = CreateDev { ty: KVM_DEV_TYPE_ARM_VGIC_ITS, fd: 0, flags: 0 };
    if ioctl(vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev) != 0 { return fail(n, b"create ITS errno", errno() as u64); }
    let its = cd.fd as c_int;
    let (r, e) = create_dev(vm, KVM_DEV_TYPE_ARM_VGIC_ITS, 0);
    if r >= 0 || e != 17 { return fail(n, b"a second ITS must be EEXIST", e as u64); }
    if !dev_attr(its, 0, 4, 0x0808_0000, 8) { return fail(n, b"ITS address errno", errno() as u64); }
    if dev_attr(its, 0, 4, 0x0808_0000, 8) { return fail(n, b"ITS address twice must fail", 0); }
    if !dev_attr(its, 4, 0, 0, 0) { return fail(n, b"ITS CTRL_INIT errno", errno() as u64); }
    match dev_get(its, 8, 0x8) { Some(t) if t & 1 == 1 => {} Some(t) => return fail(n, b"GITS_TYPER.PLPIS clear", t), None => return fail(n, b"GITS_TYPER errno", errno() as u64) }
    match dev_get(its, 8, 0x4) { Some(v) if v & 0xfff == 0x43b => {} Some(v) => return fail(n, b"GITS_IIDR implementer", v), None => return fail(n, b"GITS_IIDR errno", errno() as u64) }
    match dev_get(its, 8, 0x100) { Some(b) if b >> 56 & 7 == 1 => {} Some(b) => return fail(n, b"GITS_BASER0 type != device", b), None => return fail(n, b"GITS_BASER0 errno", errno() as u64) }
    if !dev_attr(its, 8, 0x80, 0x4000_0000 | 1 << 63, 8) { return fail(n, b"GITS_CBASER set errno", errno() as u64); }
    match dev_get(its, 8, 0x80) { Some(v) if v == 0x4000_0000 | 1 << 63 => {} Some(v) => return fail(n, b"GITS_CBASER readback", v), None => return fail(n, b"GITS_CBASER errno", errno() as u64) }
    if !dev_attr(its, 4, 4, 0, 0) { return fail(n, b"ITS_CTRL_RESET errno", errno() as u64); }
    if ioctl(its, 0x4018_AEE3usize, &DevAttr { flags: 0, group: 8, attr: 0x84, addr: 0 } as *const DevAttr) == 0 { return fail(n, b"HAS_ATTR on a non-register must fail", 0); }
    // Routing: one IRQCHIP entry (gsi 5 -> pin 40) and one MSI entry (gsi 6, devid 0x10, event 3).
    let mut rb = RouteBuf { nr: 2, flags: 0, e: [[0; 12]; 2] };
    rb.e[0][0] = 5; rb.e[0][1] = 1; rb.e[0][4] = 0; rb.e[0][5] = 40;
    rb.e[1][0] = 6; rb.e[1][1] = 2; rb.e[1][2] = 1; rb.e[1][4] = 0x0808_0000 + 0x10040; rb.e[1][6] = 3; rb.e[1][7] = 0x10;
    if ioctl(vm, KVM_SET_GSI_ROUTING, &rb as *const RouteBuf) != 0 { return fail(n, b"SET_GSI_ROUTING errno", errno() as u64); }
    rb.e[0][1] = 9;
    if ioctl(vm, KVM_SET_GSI_ROUTING, &rb as *const RouteBuf) == 0 || errno() != EINVAL { return fail(n, b"bad route type must be EINVAL", errno() as u64); }
    // KVM_SIGNAL_MSI: devid is mandatory; an unmapped (devid, event) is dropped (0).
    let mut m = MsiArg { lo: 0x0808_0000 + 0x10040, hi: 0, data: 3, flags: 0, devid: 0x10, pad: [0; 12] };
    if ioctl(vm, KVM_SIGNAL_MSI, &m as *const MsiArg) >= 0 || errno() != EINVAL { return fail(n, b"MSI without VALID_DEVID must be EINVAL", errno() as u64); }
    m.flags = 1;
    // The ITS is not enabled here (GITS_CTLR.Enabled = 0): -EBUSY as in Linux (an unmapped event on an enabled ITS gives 0: itsinv).
    let r = ioctl(vm, KVM_SIGNAL_MSI, &m as *const MsiArg);
    if r != -1 || errno() != 16 { return fail(n, b"MSI with the ITS disabled must be EBUSY, rc", r as u64); }
    close(its); close(g); close(vm); close(kvm);
    pass(n, b"ITS device + GITS_* registers + reset, MSI/IRQCHIP routing, KVM_SIGNAL_MSI (EBUSY while the ITS is disabled)")
}


// ---- itssave: ITS SAVE/RESTORE_TABLES + SAVE_PENDING_TABLES round trip through a reset -------------
/// Guest-memory layout (a second memslot at TB, only the VMM and the ITS touch it).
const TB: u64 = 0x5000_0000;
const TB_SIZE: usize = 0x10_0000;
const T_CMDQ: u64 = TB;
const T_PROP: u64 = TB + 0x1_0000;
const T_PEND: u64 = TB + 0x3_0000;
const T_DEVTAB: u64 = TB + 0x4_0000;
const T_COLTAB: u64 = TB + 0x5_0000;
const T_ITT: u64 = TB + 0x6_0000;
const ITS_BASE: u64 = 0x0808_0000;

unsafe fn tq(t: *mut u8, gpa: u64) -> u64 { (t.add((gpa - TB) as usize) as *const u64).read_volatile() }
unsafe fn tw(t: *mut u8, gpa: u64, v: u64) { (t.add((gpa - TB) as usize) as *mut u64).write_volatile(v) }
unsafe fn msi(vm: c_int, devid: u32, ev: u32) -> c_int {
    let m = MsiArg { lo: (ITS_BASE + 0x10040) as u32, hi: 0, data: ev, flags: 1, devid, pad: [0; 12] };
    ioctl(vm, KVM_SIGNAL_MSI, &m as *const MsiArg)
}

/// ITS registers as QEMU programs them: queue, device + collection tables, enable.
unsafe fn its_up(its: c_int) -> bool {
    dev_attr(its, 8, 0x80, T_CMDQ | 1 << 63, 8) && dev_attr(its, 8, 0x100, 1 << 63 | T_DEVTAB | 2 << 8, 8)
        && dev_attr(its, 8, 0x108, 1 << 63 | T_COLTAB | 2 << 8, 8) && dev_attr(its, 8, 0x0, 1, 4)
}

unsafe fn ph_itssave() -> bool {
    let n = b"itssave";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let pvm = ioctl(kvm, KVM_CREATE_VM, 0usize);
    if pvm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
    let (r3, _) = create_dev(pvm, KVM_DEV_TYPE_ARM_VGIC_V3, KVM_CREATE_DEVICE_TEST);
    close(pvm);
    if r3 < 0 { close(kvm); return skip(n, b"no GICv3 vGIC on this host"); }
    let Some(c) = setup(n, kvm, &IRQ_BLOB) else { return false; };
    let t = mmap(null_mut(), TB_SIZE, 3, 0x22, -1, 0);
    if t as isize == -1 { return fail(n, b"mmap tables errno", errno() as u64); }
    let t = t as *mut u8;
    let mut o = 0;
    while o < TB_SIZE { t.add(o).write_volatile(0); o += 4096; }
    let rg = MemRegion { slot: 1, flags: MEM_LOG_DIRTY_PAGES, gpa: TB, size: TB_SIZE as u64, hva: t as u64 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != 0 { return fail(n, b"table memslot errno", errno() as u64); }
    let mut cd = CreateDev { ty: KVM_DEV_TYPE_ARM_VGIC_V3, fd: 0, flags: 0 };
    if ioctl(c.vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev) != 0 { return fail(n, b"create vGICv3 errno", errno() as u64); }
    let g = cd.fd as c_int;
    if !dev_attr(g, 0, 2, 0x0800_0000, 8) || !dev_attr(g, 0, 3, 0x080a_0000, 8) || !dev_attr(g, 4, 0, 0, 0) { return fail(n, b"vGICv3 setup errno", errno() as u64); }
    let mut cd = CreateDev { ty: KVM_DEV_TYPE_ARM_VGIC_ITS, fd: 0, flags: 0 };
    if ioctl(c.vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev) != 0 { return fail(n, b"create ITS errno", errno() as u64); }
    let its = cd.fd as c_int;
    if !dev_attr(its, 0, 4, ITS_BASE, 8) || !dev_attr(its, 4, 0, 0, 0) { return fail(n, b"ITS setup errno", errno() as u64); }
    if !dev_attr(g, 1, 0x0, 0x12, 4) { return fail(n, b"GICD_CTLR errno", errno() as u64); }
    let Some(v) = expect_mmio(n, &c, b"ready", MMIO_GPA, true, 4) else { return false; };
    if !want(n, b"guest ready marker", v, 1) { return false; }

    // Two LPIs from device 0x10: event 3 -> 8200, event 4 -> 8201, both in collection 1 (vCPU 0).
    t.add((T_PROP - TB) as usize + 8).write_volatile(0xa1);
    t.add((T_PROP - TB) as usize + 9).write_volatile(0xa1);
    if !dev_attr(g, 5, 0x70, T_PROP | 15, 4) || !dev_attr(g, 5, 0x78, T_PEND, 4) { return fail(n, b"GICR_PROPBASER/PENDBASER errno", errno() as u64); }
    if !its_up(its) { return fail(n, b"ITS table registers errno", errno() as u64); }
    let cmds: [[u64; 4]; 5] = [
        [0x08 | 0x10 << 32, 3, 1 << 63 | T_ITT, 0],      // MAPD dev 0x10, 16 events
        [0x09, 0, 1 << 63 | 1, 0],                         // MAPC icid 1 -> vCPU 0
        [0x0a | 0x10 << 32, 3 | 8200 << 32, 1, 0],         // MAPTI ev 3 -> 8200
        [0x0a | 0x10 << 32, 4 | 8201 << 32, 1, 0],         // MAPTI ev 4 -> 8201
        [0x05, 0, 0, 0],                                   // SYNC
    ];
    for (i, cm) in cmds.iter().enumerate() { for (j, q) in cm.iter().enumerate() { tw(t, T_CMDQ + (i * 32 + j * 8) as u64, *q); } }
    if !dev_attr(its, 8, 0x88, 5 * 32, 8) { return fail(n, b"GITS_CWRITER errno", errno() as u64); }
    match dev_get(its, 8, 0x90) { Some(v) if v == 5 * 32 => {} Some(v) => return fail(n, b"GITS_CREADR after 5 commands", v), None => return fail(n, b"GITS_CREADR errno", errno() as u64) }
    if !dev_attr(g, 5, 0x0, 1, 4) { return fail(n, b"GICR_CTLR EnableLPIs errno", errno() as u64); }
    let r = msi(c.vm, 0x10, 4);
    if r != 1 { return fail(n, b"MSI dev 0x10 ev 4 (LPI 8201) must be delivered", r as u64); }

    // Save, then check the guest-memory image against Linux's ABI rev 0 encodings.
    if !dev_attr(its, 4, 1, 0, 0) { return fail(n, b"ITS_SAVE_TABLES errno", errno() as u64); }
    if !dev_attr(g, 4, 3, 0, 0) { return fail(n, b"SAVE_PENDING_TABLES errno", errno() as u64); }
    // The kernel's own writes into the logged table slot must be in the dirty bitmap (Linux mark_page_dirty).
    let mut bm = [0u64; 4];
    let dl = DirtyLog { slot: 1, pad: 0, bitmap: bm.as_mut_ptr() as u64 };
    if ioctl(c.vm, KVM_GET_DIRTY_LOG, &dl as *const DirtyLog) != 0 { return fail(n, b"GET_DIRTY_LOG(table slot) errno", errno() as u64); }
    for (what, pg) in [(&b"pending table page not logged dirty"[..], (T_PEND - TB) >> 12), (&b"device table page not logged dirty"[..], (T_DEVTAB - TB) >> 12),
                       (&b"collection table page not logged dirty"[..], (T_COLTAB - TB) >> 12), (&b"ITT page not logged dirty"[..], (T_ITT - TB) >> 12)] {
        if (bm[(pg / 64) as usize] >> (pg % 64)) & 1 == 0 { return fail(n, what, pg); }
    }
    if !want(n, b"DTE dev 0x10", tq(t, T_DEVTAB + 0x10 * 8), 1 << 63 | (T_ITT >> 8) << 5 | 3) { return false; }
    if !want(n, b"ITE event 3", tq(t, T_ITT + 3 * 8), 1 << 48 | 8200 << 16 | 1) { return false; }
    if !want(n, b"ITE event 4", tq(t, T_ITT + 4 * 8), 8201 << 16 | 1) { return false; }
    if !want(n, b"CTE icid 1", tq(t, T_COLTAB), 1 << 63 | 1) { return false; }
    if !want(n, b"CTE after the last collection", tq(t, T_COLTAB + 8), 0) { return false; }
    if !want(n, b"pending table byte of LPI 8201 (bit 1)", t.add((T_PEND - TB) as usize + 8201 / 8).read_volatile() as u64, 2) { return false; }

    // Reset the ITS and LPIs: the model forgets everything, the same MSI is now dropped.
    if !dev_attr(g, 5, 0x0, 0, 4) { return fail(n, b"GICR_CTLR disable errno", errno() as u64); }
    if !dev_attr(its, 4, 4, 0, 0) { return fail(n, b"ITS_CTRL_RESET errno", errno() as u64); }
    // QEMU writes GITS_IIDR first; it must not alias GITS_CTLR (which would enable the ITS and make the
    // table registers read-only).
    if !dev_attr(its, 8, 0x4, 0x0200_143b, 4) { return fail(n, b"GITS_IIDR restore write errno", errno() as u64); }
    match dev_get(its, 8, 0x0) { Some(v) if v & 1 == 0 => {} Some(v) => return fail(n, b"GITS_IIDR write enabled the ITS, CTLR", v), None => return fail(n, b"GITS_CTLR errno", errno() as u64) }
    if !its_up(its) { return fail(n, b"ITS table registers after reset errno", errno() as u64); }
    let r = msi(c.vm, 0x10, 3);
    if r != 0 { return fail(n, b"MSI after reset must be dropped, got", r as u64); }

    // QEMU's order: the GICv3 comes back first (EnableLPIs=1 while no LPI exists), then the ITS tables.
    // The LPIs RESTORE_TABLES creates must read their pending bit from PENDBASER themselves.
    if !dev_attr(g, 5, 0x0, 1, 4) { return fail(n, b"GICR_CTLR re-enable errno", errno() as u64); }
    if !dev_attr(its, 4, 2, 0, 0) { return fail(n, b"ITS_RESTORE_TABLES errno", errno() as u64); }
    // The restored map must route the same MSI to the same LPI.
    let r = msi(c.vm, 0x10, 3);
    if r != 1 { return fail(n, b"MSI dev 0x10 ev 3 after restore must be delivered", r as u64); }

    // The guest now sees both: the restored pending LPI 8201 and the new MSI's LPI 8200.
    let mut seen = [0u64; 4];
    let mut reports = 0usize;
    loop {
        let (rc, e2) = vrun(c.vcpu);
        if rc != 0 { return fail(n, b"KVM_RUN after restore, errno", e2 as u64); }
        if rd32(c.run, R_EXIT_REASON) != EXIT_MMIO { return fail(n, b"exit_reason (want MMIO)", rd32(c.run, R_EXIT_REASON) as u64); }
        let (addr, val) = (rd64(c.run, R_MMIO_ADDR), rd64(c.run, R_MMIO_DATA) & 0xffff_ffff);
        if addr == MMIO_GPA + 4 {
            if reports >= 4 { return fail(n, b"interrupt storm after restore", val & 0xff_ffff); }
            seen[reports] = val & 0xff_ffff;
            reports += 1;
        } else if addr == MMIO_GPA + 8 { break; } else { return fail(n, b"unexpected mmio addr", addr); }
    }
    if !want(n, b"LPI deliveries (8200 and the saved-pending 8201)", reports as u64, 2) { return false; }
    let (a, b) = (seen[0].min(seen[1]), seen[0].max(seen[1]));
    if !want(n, b"first delivered LPI", a, 8200) { return false; }
    if !want(n, b"second delivered LPI", b, 8201) { return false; }
    close(its); close(g); close(c.vm); close(kvm);
    pass(n, b"ITS tables saved in Linux ABI rev 0, ITS reset, restored: the same MSI hits the same LPI and the saved pending LPI (PENDBASER) is delivered")
}

/// Guest takes an injected exception (VBAR = RAM+0x800, handler at +0x200 reports SPSR/ESR/ELR/FAR).
/// Returns (pstate in the handler, spsr, esr, elr, far).
unsafe fn exc_case(n: &[u8], kvm: c_int, code: &[u32]) -> Option<(u64, u64, u64, u64, u64)> {
    let c = setup(n, kvm, code)?;
    for (i, w) in blob::EXC_HANDLER.iter().enumerate() { (c.ram as *mut u32).add(0xa00 / 4 + i).write_volatile(*w); }
    let spsr = expect_mmio(n, &c, b"spsr", MMIO_GPA, true, 4)?;
    let Some(ps) = get_u64(c.vcpu, REG_PSTATE) else { fail(n, b"GET PSTATE errno", errno() as u64); return None; };
    let esr = expect_mmio(n, &c, b"esr", MMIO_GPA + 4, true, 4)?;
    let elr = expect_mmio(n, &c, b"elr", MMIO_GPA + 8, true, 4)?;
    let far = expect_mmio(n, &c, b"far", MMIO_GPA + 12, true, 4)?;
    Some((ps, spsr, esr, elr, far))
}

unsafe fn ph_excundef() -> bool {
    let n = b"excundef";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    // SCTLR.SPAN = 1 (reset), DSSBS = 0: no PAN, no SSBS
    let Some((ps, spsr, esr, elr, _)) = exc_case(n, kvm, &blob::EXC_UNDEF) else { return false; };
    if !want(n, b"SPSR_EL1 (want the guest's 0x3c5)", spsr, 0x3c5) { return false; }
    if !want(n, b"ESR_EL1 (want EC=0 IL=1)", esr, 0x0200_0000) { return false; }
    if !want(n, b"ELR_EL1 (want the mrs at RAM+0x10)", elr, RAM_GPA + 0x10) { return false; }
    if !want(n, b"PSTATE in the handler, SPAN=1 DSSBS=0 (want EL1h+DAIF)", ps, 0x3c5) { return false; }
    // SPAN = 0, DSSBS = 1: PAN (bit 22) and SSBS (bit 12) set
    let Some((ps, _, esr, _, _)) = exc_case(n, kvm, &blob::EXC_UNDEF2) else { return false; };
    if !want(n, b"ESR_EL1 (2nd)", esr, 0x0200_0000) { return false; }
    if !want(n, b"PSTATE in the handler, SPAN=0 DSSBS=1 (want PAN|SSBS|EL1h+DAIF)", ps, 0x3c5 | (1 << 22) | (1 << 12)) { return false; }
    pass(n, b"injected UNDEF: PAN from SPAN, SSBS from DSSBS, ESR/ELR/SPSR as Linux")
}

unsafe fn ph_excifetch() -> bool {
    let n = b"excifetch";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some((ps, spsr, esr, elr, far)) = exc_case(n, kvm, &blob::EXC_IFETCH) else { return false; };
    // the guest's `br` leaves PSTATE.BTYPE (SPSR bits 11:10) nonzero on a BTI host and the abort saves it, as on hardware;
    // the handler's own PSTATE below has BTYPE cleared
    if !want(n, b"SPSR_EL1 (want the guest's 0x3c5, BTYPE aside)", spsr & !0xc00, 0x3c5) { return false; }
    if !want(n, b"ESR_EL1 (want EC=0x21 IL=1 IFSC=0x10 external abort)", esr, 0x8600_0010) { return false; }
    if !want(n, b"ELR_EL1 (want the faulting fetch address)", elr, MMIO_GPA) { return false; }
    if !want(n, b"FAR_EL1 (want the faulting fetch address)", far, MMIO_GPA) { return false; }
    if !want(n, b"PSTATE in the handler (want EL1h+DAIF)", ps, 0x3c5) { return false; }
    pass(n, b"fetch outside any memslot: prefetch abort (EC 0x21, external abort) injected, no KVM_RUN error")
}


// ---- dirty logging ---------------------------------------------------------------------------
const KVM_GET_DIRTY_LOG: usize = 0x4010_AE42;
const KVM_CLEAR_DIRTY_LOG: usize = 0xC018_AEC0;
const KVM_ENABLE_CAP: usize = 0x4068_AEA3;
const KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2: usize = 168;
const MEM_LOG_DIRTY_PAGES: u32 = 1;
const ENOENT: c_int = 2;

#[repr(C)]
struct DirtyLog { slot: u32, pad: u32, bitmap: u64 }
#[repr(C)]
struct ClearLog { slot: u32, num: u32, first: u64, bitmap: u64 }
#[repr(C)]
struct EnableCap { cap: u32, flags: u32, args: [u64; 4], pad: [u8; 64] }

/// Pages `pg` (1..15) as a bitmask.
const fn pages(pg: &[u32]) -> u64 {
    let mut m = 0u64; let mut i = 0;
    while i < pg.len() { m |= 1u64 << pg[i]; i += 1; }
    m
}

/// The guest writes the pages in `mask` (bit i = page i of the 16-page slot) and reports by MMIO.
unsafe fn dirty_round(n: &[u8], c: &Ctx, mask: u64) -> bool {
    (c.ram.add(0x800) as *mut u32).write_volatile(mask as u32);
    coherent(c.ram.add(0x800));
    if expect_mmio(n, c, b"round", MMIO_GPA, true, 4).is_none() { return false; }
    for i in 1..16usize {
        coherent(c.ram.add(i * 0x1000));
        let v = (c.ram.add(i * 0x1000) as *const u32).read_volatile();
        if (mask >> i) & 1 != 0 && v != 0xaa { return fail(n, b"guest did not write page", i as u64); }
    }
    true
}

unsafe fn dirty_get(c: &Ctx, slot: u32) -> Result<u64, c_int> {
    let mut bm = [u64::MAX; 2]; // garbage: the kernel must overwrite exactly the 8 bytes of 16 pages
    let l = DirtyLog { slot, pad: 0, bitmap: bm.as_mut_ptr() as u64 };
    if ioctl(c.vm, KVM_GET_DIRTY_LOG, &l as *const DirtyLog) != 0 { return Err(errno()); }
    if bm[1] != u64::MAX { return Err(1000); } // wrote past ALIGN(npages, 64) / 8
    Ok(bm[0])
}

unsafe fn want_dirty(n: &[u8], c: &Ctx, what: &[u8], expect: u64) -> bool {
    match dirty_get(c, 0) {
        Ok(b) if b == expect => true,
        Ok(b) => { Line::new().s(b"KVMTEST ").s(n).s(b" FAIL ").s(what).s(b": bitmap=").x(b).s(b" want=").x(expect).flush(); FAIL += 1; false }
        Err(e) => fail(n, b"GET_DIRTY_LOG errno", e as u64),
    }
}

unsafe fn set_log(c: &Ctx, on: bool) -> c_int {
    let rg = MemRegion { slot: 0, flags: if on { MEM_LOG_DIRTY_PAGES } else { 0 }, gpa: RAM_GPA, size: RAM_SIZE as u64, hva: c.ram as u64 };
    ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion)
}

unsafe fn ph_dirtylog_one(n: &[u8], manual: bool) -> bool {
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    if ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2) != 1 { return fail(n, b"CAP_MANUAL_DIRTY_LOG_PROTECT2 must be 1", 0); }
    let Some(c) = setup(n, kvm, &blob::DIRTY) else { return false; };
    let a = pages(&[1, 3, 4, 9]);
    let b = pages(&[3, 5, 15]);
    // no logging yet: no bitmap
    if let Err(e) = dirty_get(&c, 0) { if e != ENOENT { return fail(n, b"GET_DIRTY_LOG without logging, errno (want ENOENT)", e as u64); } }
    else { return fail(n, b"GET_DIRTY_LOG without logging succeeded", 0); }
    // no memslot at all: ENOENT (Linux); an address-space id or slot id out of range: EINVAL
    match dirty_get(&c, 5) { Err(e) if e == ENOENT => {} _ => return fail(n, b"GET_DIRTY_LOG on a missing memslot must be ENOENT", 0) }
    match dirty_get(&c, 0x10000) { Err(e) if e == 22 => {} _ => return fail(n, b"GET_DIRTY_LOG with as_id != 0 must be EINVAL", 0) }
    match dirty_get(&c, 0xffff) { Err(e) if e == 22 => {} _ => return fail(n, b"GET_DIRTY_LOG with slot id out of range must be EINVAL", 0) }
    if manual {
        let cap = EnableCap { cap: KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 as u32, flags: 0, args: [1, 0, 0, 0], pad: [0; 64] };
        if ioctl(c.vm, KVM_ENABLE_CAP, &cap as *const EnableCap) != 0 { return fail(n, b"ENABLE_CAP(MANUAL_PROTECT2) errno", errno() as u64); }
    } else {
        let cl = ClearLog { slot: 0, num: 16, first: 0, bitmap: 0 };
        if ioctl(c.vm, KVM_CLEAR_DIRTY_LOG, &cl as *const ClearLog) >= 0 || errno() != EINVAL { return fail(n, b"CLEAR_DIRTY_LOG without manual protect must be EINVAL, errno", errno() as u64); }
    }
    // pages 2 and 6 are mapped writable before logging starts: enabling it must write-protect them
    if !dirty_round(n, &c, pages(&[2, 6])) { return false; }
    if set_log(&c, true) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(LOG_DIRTY_PAGES) errno", errno() as u64); }
    match dirty_get(&c, 9) { Err(e) if e == ENOENT => {} _ => return fail(n, b"GET_DIRTY_LOG(slot 9) must be ENOENT (no memslot)", 0) }
    if !want_dirty(n, &c, b"fresh log", 0) { return false; }
    if !dirty_round(n, &c, pages(&[2])) { return false; }
    if !want_dirty(n, &c, b"write to a page mapped before logging", pages(&[2])) { return false; }
    if manual {
        // GET does not reset in manual mode: clear page 2 explicitly
        if !want_dirty(n, &c, b"GET must not clear in manual mode", pages(&[2])) { return false; }
        let bm = [pages(&[2])];
        let cl = ClearLog { slot: 0, num: 16, first: 0, bitmap: bm.as_ptr() as u64 };
        if ioctl(c.vm, KVM_CLEAR_DIRTY_LOG, &cl as *const ClearLog) != 0 { return fail(n, b"CLEAR_DIRTY_LOG errno", errno() as u64); }
        if !want_dirty(n, &c, b"after CLEAR of page 2", 0) { return false; }
        let bad = ClearLog { slot: 0, num: 16, first: 1, bitmap: bm.as_ptr() as u64 };
        if ioctl(c.vm, KVM_CLEAR_DIRTY_LOG, &bad as *const ClearLog) >= 0 || errno() != EINVAL { return fail(n, b"CLEAR_DIRTY_LOG(first_page=1) must be EINVAL", 0); }
        // round A, GET twice (idempotent), clear {1,3}, remainder stays
        if !dirty_round(n, &c, a) { return false; }
        if !want_dirty(n, &c, b"round A", a) || !want_dirty(n, &c, b"round A again", a) { return false; }
        let bm = [pages(&[1, 3])];
        let cl = ClearLog { slot: 0, num: 16, first: 0, bitmap: bm.as_ptr() as u64 };
        if ioctl(c.vm, KVM_CLEAR_DIRTY_LOG, &cl as *const ClearLog) != 0 { return fail(n, b"CLEAR_DIRTY_LOG(2) errno", errno() as u64); }
        if !want_dirty(n, &c, b"A minus the cleared pages", pages(&[4, 9])) { return false; }
        // a cleared page is protected again: writing it re-dirties it
        if !dirty_round(n, &c, pages(&[1])) { return false; }
        if !want_dirty(n, &c, b"cleared page written again", pages(&[1, 4, 9])) { return false; }
    } else {
        if !dirty_round(n, &c, a) { return false; }
        if !want_dirty(n, &c, b"round A", a) { return false; }
        // overlap on page 3: the GET re-protected it, so the write faults again
        if !dirty_round(n, &c, b) { return false; }
        if !want_dirty(n, &c, b"round B (only the new set)", b) { return false; }
        if !dirty_round(n, &c, 0) { return false; }
        if !want_dirty(n, &c, b"round without writes", 0) { return false; }
    }
    // logging off: the bitmap goes away, the guest keeps running
    if set_log(&c, false) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(no log) errno", errno() as u64); }
    match dirty_get(&c, 0) { Err(e) if e == ENOENT => {} _ => return fail(n, b"GET_DIRTY_LOG after logging off must be ENOENT", 0) }
    if !dirty_round(n, &c, pages(&[7])) { return false; }
    close(c.vm); close(kvm);
    if manual { pass(n, b"MANUAL_PROTECT2: GET keeps bits, CLEAR resets+protects the chosen pages") }
    else { pass(n, b"bitmap == written set; round B reports only the new set; enabling logging protects mapped pages") }
}

unsafe fn ph_dirtylog() -> bool {
    let a = ph_dirtylog_one(b"dirtylog", false);
    CUR = b"dirtylog-manual";
    let b = ph_dirtylog_one(b"dirtylog-manual", true);
    a && b
}

// ---- ITS parity phases: itsinv / itstrans / itsstress (lane kvmits2) -------------------------------
const T_PEND2: u64 = TB + 0x7_0000;
struct ItsW { c: Ctx, t: *mut u8, g: c_int, its: c_int, q: u64 }

/// VM + 2 vCPUs + vGICv3 + ITS (bases, INIT), table slot at TB, LPI properties 8192..8448 enabled
/// (priority 0xa0), command queue/device/collection tables programmed, ITS enabled. `None` = failed or skipped.
unsafe fn its_world(n: &[u8], kvm: c_int, code: &[u32]) -> Option<ItsW> { its_world_ring(n, kvm, code, 0, false) }
/// `its_world` with a per-vCPU dirty ring of `ring_bytes` (0 = none) and, with `bitmap`, WITH_BITMAP.
unsafe fn its_world_ring(n: &[u8], kvm: c_int, code: &[u32], ring_bytes: u64, bitmap: bool) -> Option<ItsW> {
    let pvm = ioctl(kvm, KVM_CREATE_VM, 0usize);
    if pvm < 0 { fail(n, b"CREATE_VM errno", errno() as u64); return None; }
    let (r3, _) = create_dev(pvm, KVM_DEV_TYPE_ARM_VGIC_V3, KVM_CREATE_DEVICE_TEST);
    close(pvm);
    if r3 < 0 { close(kvm); skip(n, b"no GICv3 vGIC on this host"); return None; }
    let c = setup_ring(n, kvm, code, ring_bytes, bitmap)?;
    let t = mmap(null_mut(), TB_SIZE, 3, 0x22, -1, 0);
    if t as isize == -1 { fail(n, b"mmap tables errno", errno() as u64); return None; }
    let t = t as *mut u8;
    let mut o = 0;
    while o < TB_SIZE { t.add(o).write_volatile(0); o += 4096; }
    let rg = MemRegion { slot: 1, flags: 0, gpa: TB, size: TB_SIZE as u64, hva: t as u64 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != 0 { fail(n, b"table memslot errno", errno() as u64); return None; }
    if vcpu_create(c.vm, 1, c.run_len, true).is_none() { fail(n, b"vcpu 1 create errno", errno() as u64); return None; }
    let mut cd = CreateDev { ty: KVM_DEV_TYPE_ARM_VGIC_V3, fd: 0, flags: 0 };
    if ioctl(c.vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev) != 0 { fail(n, b"create vGICv3 errno", errno() as u64); return None; }
    let g = cd.fd as c_int;
    if !dev_attr(g, 0, 2, 0x0800_0000, 8) || !dev_attr(g, 0, 3, 0x080a_0000, 8) || !dev_attr(g, 4, 0, 0, 0) { fail(n, b"vGICv3 setup errno", errno() as u64); return None; }
    let mut cd = CreateDev { ty: KVM_DEV_TYPE_ARM_VGIC_ITS, fd: 0, flags: 0 };
    if ioctl(c.vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev) != 0 { fail(n, b"create ITS errno", errno() as u64); return None; }
    let its = cd.fd as c_int;
    if !dev_attr(its, 0, 4, ITS_BASE, 8) || !dev_attr(its, 4, 0, 0, 0) { fail(n, b"ITS setup errno", errno() as u64); return None; }
    if !dev_attr(g, 1, 0x0, 0x12, 4) { fail(n, b"GICD_CTLR errno", errno() as u64); return None; }
    for i in 0..256usize { t.add((T_PROP - TB) as usize + 8 + i).write_volatile(0xa1); }
    for cpu in 0..2u64 {
        let pend = if cpu == 0 { T_PEND } else { T_PEND2 };
        if !dev_attr(g, 5, cpu << 32 | 0x70, T_PROP | 15, 4) || !dev_attr(g, 5, cpu << 32 | 0x78, pend, 4) { fail(n, b"GICR_PROPBASER/PENDBASER errno", errno() as u64); return None; }
    }
    if !its_up(its) { fail(n, b"ITS table registers errno", errno() as u64); return None; }
    Some(ItsW { c, t, g, its, q: 0 })
}

/// Queue `cmds` (the queue wraps at 128 entries) and move GITS_CWRITER; true when CREADR caught up.
unsafe fn qcmds(w: &mut ItsW, cmds: &[[u64; 4]]) -> bool {
    for cm in cmds {
        for (j, q) in cm.iter().enumerate() { tw(w.t, T_CMDQ + w.q * 32 + (j * 8) as u64, *q); }
        w.q = (w.q + 1) % 128;
    }
    dev_attr(w.its, 8, 0x88, w.q * 32, 8) && matches!(dev_get(w.its, 8, 0x90), Some(r) if r == w.q * 32)
}
const ITS_DEV: u64 = 0x10;
const fn c_mapd(valid: bool) -> [u64; 4] { [0x08 | ITS_DEV << 32, 5, if valid { 1 << 63 | T_ITT } else { 0 }, 0] } // 64 events
const fn c_mapc(icid: u64, vcpu: u64, valid: bool) -> [u64; 4] { [0x09, 0, (valid as u64) << 63 | vcpu << 16 | icid, 0] }
const fn c_mapti(ev: u64, lpi: u64, icid: u64) -> [u64; 4] { [0x0a | ITS_DEV << 32, ev | lpi << 32, icid, 0] }
const fn c_ev(op: u64, ev: u64, icid: u64) -> [u64; 4] { [op | ITS_DEV << 32, ev, icid, 0] } // CLEAR 4, INT 3, DISCARD 0xf, MOVI 1
const C_SYNC: [u64; 4] = [0x05, 0, 0, 0];

/// 1 / 0 = the LPI is / is not pending in vCPU `vcpu`'s saved pending table; -1 = save failed.
unsafe fn pv(w: &ItsW, vcpu: usize, intid: u64) -> i64 {
    let base = (if vcpu == 0 { T_PEND } else { T_PEND2 } - TB) as usize;
    let mut o = 0;
    while o < 0x1000 { (w.t.add(base + o) as *mut u64).write_volatile(0); o += 8; }
    if !dev_attr(w.g, 4, 3, 0, 0) { return -1; }
    ((w.t.add(base + (intid / 8) as usize).read_volatile() >> (intid % 8)) & 1) as i64
}
/// The same MSI twice (the second one is a translation "hit"): its rc, -errno, or -1000 when they differ.
unsafe fn msi2(vm: c_int, ev: u32) -> i64 {
    let a = msi(vm, ITS_DEV as u32, ev); let ea = errno();
    let b = msi(vm, ITS_DEV as u32, ev);
    if a != b { -1000 } else if a < 0 { -(ea as i64) } else { a as i64 }
}

unsafe fn ph_itsinv() -> bool {
    let n = b"itsinv";
    macro_rules! ck { ($what:expr, $got:expr, $exp:expr) => { if !want(n, $what, ($got) as i64 as u64, ($exp) as i64 as u64) { return false; } } }
    macro_rules! q { ($w:expr, $($c:expr),+) => { if !qcmds(&mut $w, &[$($c),+]) { return fail(n, b"command queue not consumed", 0); } } }
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(mut w) = its_world(n, kvm, &IRQ_BLOB) else { return false; };
    let vm = w.c.vm;
    q!(w, c_mapd(true), c_mapc(1, 0, true), c_mapc(2, 1, true), c_mapti(0, 8200, 1), C_SYNC);
    if !dev_attr(w.g, 5, 0, 1, 4) || !dev_attr(w.g, 5, 1 << 32, 1, 4) { return fail(n, b"GICR_CTLR EnableLPIs errno", errno() as u64); }
    // 1. mapped: delivered (twice), pending on vCPU 0 only; an unmapped event is dropped
    ck!(b"1: MSI rc", msi2(vm, 0), 1); ck!(b"1: pending v0", pv(&w, 0, 8200), 1); ck!(b"1: pending v1", pv(&w, 1, 8200), 0);
    ck!(b"1: unmapped event rc", msi2(vm, 5), 0);
    q!(w, c_ev(4, 0, 0), C_SYNC); ck!(b"1: CLEAR", pv(&w, 0, 8200), 0);
    // 2. DISCARD
    q!(w, c_ev(0xf, 0, 0), C_SYNC); ck!(b"2: MSI after DISCARD", msi2(vm, 0), 0); ck!(b"2: pending", pv(&w, 0, 8200), 0);
    // 3. MAPTI to a new LPI: only the new one pends
    q!(w, c_mapti(0, 8201, 1), C_SYNC);
    ck!(b"3: MSI rc", msi2(vm, 0), 1); ck!(b"3: new LPI", pv(&w, 0, 8201), 1); ck!(b"3: old LPI", pv(&w, 0, 8200), 0);
    q!(w, c_ev(4, 0, 0), C_SYNC);
    // 4. MOVI to collection 2 (vCPU 1)
    q!(w, c_ev(1, 0, 2), C_SYNC);
    ck!(b"4: MSI rc", msi2(vm, 0), 1); ck!(b"4: pending v1", pv(&w, 1, 8201), 1); ck!(b"4: pending v0", pv(&w, 0, 8201), 0);
    q!(w, c_ev(4, 0, 0), C_SYNC);
    // 5. unmapped collection: no latch, and a later MAPC must not deliver it
    q!(w, c_mapc(2, 1, false), C_SYNC);
    ck!(b"5: MSI to an unmapped collection", msi2(vm, 0), 0);
    ck!(b"5: latched v0", pv(&w, 0, 8201), 0); ck!(b"5: latched v1", pv(&w, 1, 8201), 0);
    q!(w, c_mapc(2, 1, true), C_SYNC);
    ck!(b"5: delivered by the later MAPC (v1)", pv(&w, 1, 8201), 0); ck!(b"5: delivered by the later MAPC (v0)", pv(&w, 0, 8201), 0);
    ck!(b"5: MSI after the re-MAPC", msi2(vm, 0), 1); ck!(b"5: pending v1", pv(&w, 1, 8201), 1);
    q!(w, c_ev(4, 0, 0), C_SYNC);
    // 6. MAPD V=0
    q!(w, c_mapd(false), C_SYNC); ck!(b"6: MSI after MAPD V=0", msi2(vm, 0), 0);
    // 7. GITS_CTLR.Enabled = 0 -> EBUSY
    q!(w, c_mapd(true), c_mapti(0, 8201, 2), C_SYNC);
    if !dev_attr(w.its, 8, 0, 0, 4) { return fail(n, b"GITS_CTLR off errno", errno() as u64); }
    ck!(b"7: MSI with the ITS disabled (-EBUSY)", msi2(vm, 0), -16i64);
    if !dev_attr(w.its, 8, 0, 1, 4) { return fail(n, b"GITS_CTLR on errno", errno() as u64); }
    ck!(b"7: MSI with the ITS re-enabled", msi2(vm, 0), 1);
    q!(w, c_ev(4, 0, 0), C_SYNC);
    // 8. EnableLPIs = 0 at the target redistributor -> EBUSY
    if !dev_attr(w.g, 5, 1 << 32, 0, 4) { return fail(n, b"GICR_CTLR clear errno", errno() as u64); }
    ck!(b"8: MSI with LPIs disabled (-EBUSY)", msi2(vm, 0), -16i64);
    if !dev_attr(w.g, 5, 1 << 32, 1, 4) { return fail(n, b"GICR_CTLR set errno", errno() as u64); }
    ck!(b"8: MSI with LPIs re-enabled", msi2(vm, 0), 1);
    close(w.its); close(w.g); close(vm); close(kvm);
    pass(n, b"invalidation/remap: DISCARD, MAPTI, MOVI, unmapped collection (no latch), MAPD V=0, ITS off and EnableLPIs=0 give EBUSY")
}

/// Guest: store 3 to GITS_TRANSLATER (ITS+0x10040), load it back (preloaded 0x55), report the loaded value at MMIO_GPA.
static ITS_TRANS_BLOB: [u32; 9] = [
    0xd2a10120, // movz x0, #0x809, lsl #16
    0xf2800800, // movk x0, #0x40
    0x52800061, // movz w1, #3
    0xb9000001, // str w1, [x0]
    0x52800aa2, // movz w2, #0x55
    0xb9400002, // ldr w2, [x0]
    0xd2a12003, // movz x3, #0x900, lsl #16
    0xb9000062, // str w2, [x3]
    0x14000000, // b .
];

unsafe fn ph_itstrans() -> bool {
    let n = b"itstrans";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(mut w) = its_world(n, kvm, &ITS_TRANS_BLOB) else { return false; };
    if !qcmds(&mut w, &[c_mapd(true), c_mapc(1, 0, true), c_mapti(3, 8200, 1), C_SYNC]) { return fail(n, b"command queue not consumed", 0); }
    if !dev_attr(w.g, 5, 0, 1, 4) || !dev_attr(w.g, 5, 1 << 32, 1, 4) { return fail(n, b"GICR_CTLR EnableLPIs errno", errno() as u64); }
    // The first KVM_EXIT_MMIO must be the report, not the GITS_TRANSLATER store or load.
    let Some(v) = expect_mmio(n, &w.c, b"report", MMIO_GPA, true, 4) else { return false; };
    if !want(n, b"load from GITS_TRANSLATER (RAZ)", v, 0) { return false; }
    if !want(n, b"LPI pending after a CPU write to GITS_TRANSLATER", (pv(&w, 0, 8200) | pv(&w, 1, 8200) << 1) as u64, 0) { return false; }
    if !qcmds(&mut w, &[c_ev(3, 3, 0), C_SYNC]) { return fail(n, b"INT queue not consumed", 0); }
    if !want(n, b"LPI pending after the VMM-queued INT", pv(&w, 0, 8200) as u64, 1) { return false; }
    close(w.its); close(w.g); close(w.c.vm); close(kvm);
    pass(n, b"GITS_TRANSLATER: CPU write ignored (no MMIO exit, no LPI), load reads 0; a VMM-queued INT pends the LPI")
}

static S_VM: AtomicU64 = AtomicU64::new(0);
static S_N: AtomicU64 = AtomicU64::new(0);
static S_SPAN: AtomicU64 = AtomicU64::new(32);
static S_DONE: AtomicU64 = AtomicU64::new(0);
static S_SENT: AtomicU64 = AtomicU64::new(0);
static S_OK: AtomicU64 = AtomicU64::new(0);
static S_BAD: AtomicU64 = AtomicU64::new(0);
const STORM_BUDGET_NS: u64 = 25_000_000_000;

/// Sends `S_N` MSIs round-robin over events 0..S_SPAN. Events 0..31 are stable (rc must be 1); 32..63 are
/// being churned by the main thread (rc 0 or 1).
extern "C" fn msi_sender(_a: *mut c_void) -> *mut c_void {
    unsafe {
        let vm = S_VM.load(SeqCst) as c_int;
        let (n, span) = (S_N.load(SeqCst), S_SPAN.load(SeqCst));
        let t0 = now_ns();
        let (mut ok, mut bad, mut i) = (0u64, 0u64, 0u64);
        while i < n {
            if i & 1023 == 0 && now_ns() - t0 > STORM_BUDGET_NS { break; }
            let ev = (i * 7 % span) as u32;
            let r = msi(vm, ITS_DEV as u32, ev);
            if ev < 32 { if r == 1 { ok += 1 } else { bad += 1 } } else if r != 0 && r != 1 { bad += 1 }
            i += 1;
        }
        S_SENT.store(i, SeqCst); S_OK.store(ok, SeqCst); S_BAD.store(bad, SeqCst);
        S_DONE.store(1, SeqCst);
    }
    null_mut()
}

/// Run the sender (and, with `churn`, remap events 32..63 from this thread meanwhile).
/// Returns (sent, stable delivered, bad rc, elapsed ns, churn batches).
unsafe fn storm(vm: c_int, n: u64, span: u64, churn: Option<&mut ItsW>) -> Option<(u64, u64, u64, u64, u64)> {
    S_VM.store(vm as u64, SeqCst); S_N.store(n, SeqCst); S_SPAN.store(span, SeqCst); S_DONE.store(0, SeqCst);
    let t0 = now_ns();
    let mut th = 0usize;
    if pthread_create(&mut th, null(), msi_sender, null_mut()) != 0 { return None; }
    let mut churned = 0u64;
    if let Some(w) = churn {
        while S_DONE.load(SeqCst) == 0 {
            let ev = 32 + churned % 32;
            let icid = 1 + (churned & 1);
            let ok = if churned % 3 == 2 { qcmds(w, &[c_ev(0xf, ev, 0), c_mapti(ev, 8200 + ev, icid), C_SYNC]) } else { qcmds(w, &[c_ev(1, ev, icid), C_SYNC]) };
            if !ok { pthread_join(th, null_mut()); return None; }
            churned += 1;
        }
    }
    pthread_join(th, null_mut());
    Some((S_SENT.load(SeqCst), S_OK.load(SeqCst), S_BAD.load(SeqCst), now_ns() - t0, churned))
}

unsafe fn time_ns(iters: u64, mut f: impl FnMut()) -> u64 {
    let t0 = now_ns();
    for _ in 0..iters { f(); }
    (now_ns() - t0) / iters
}

unsafe fn ph_itsstress() -> bool {
    let n = b"itsstress";
    macro_rules! ck { ($what:expr, $got:expr, $exp:expr) => { if !want(n, $what, ($got) as i64 as u64, ($exp) as i64 as u64) { return false; } } }
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(mut w) = its_world(n, kvm, &IRQ_BLOB) else { return false; };
    let vm = w.c.vm;
    let mut ok = qcmds(&mut w, &[c_mapd(true), c_mapc(1, 0, true), c_mapc(2, 1, true)]);
    let mut k = 0u64;
    while k < 64 { ok &= qcmds(&mut w, &[c_mapti(k, 8200 + k, 1)]); k += 1; }
    ok &= qcmds(&mut w, &[C_SYNC]);
    if !ok { return fail(n, b"mapping commands not consumed", 0); }
    if !dev_attr(w.g, 5, 0, 1, 4) || !dev_attr(w.g, 5, 1 << 32, 1, 4) { return fail(n, b"GICR_CTLR EnableLPIs errno", errno() as u64); }

    // A. storm over the 32 stable events, no churn: MSI/s baseline, every MSI delivered, exactly those LPIs pend.
    let Some((sent, okc, bad, ns, _)) = storm(vm, 200_000, 32, None) else { return fail(n, b"storm A failed", 0); };
    ck!(b"A: MSIs delivered (rc==1)", okc, sent); ck!(b"A: bad rc", bad, 0);
    let mut wrong = 0u64;
    for ev in 0..64u64 { let p = pv(&w, 0, 8200 + ev) | pv(&w, 1, 8200 + ev); if (p == 1) != (ev < 32) { wrong += 1; } }
    ck!(b"A: LPIs with wrong pending state (lost or extra)", wrong, 0);
    let rate = sent * 1_000_000_000 / ns.max(1);
    // B. per-MSI cost: ioctl floor, device-table miss, event-table miss (both lookups, nothing latched), full MSI.
    let it = 20_000u64;
    let floor = time_ns(it, || { ioctl(vm, KVM_CHECK_EXTENSION, 0usize); });
    let devmiss = time_ns(it, || { msi(vm, 0x99, 0); });
    let evmiss = time_ns(it, || { msi(vm, ITS_DEV as u32, 100); });
    let full = time_ns(it, || { msi(vm, ITS_DEV as u32, 0); });
    let share = if full > 0 { evmiss.saturating_sub(floor) * 100 / full } else { 0 };
    // C. irqfd: two MSI-routed GSIs (6 -> event 1 with a resamplefd, 7 -> event 2), 2000 writes each.
    let mut qq = true;
    for ev in 0..32u64 { qq &= qcmds(&mut w, &[c_ev(4, ev, 0)]); }
    qq &= qcmds(&mut w, &[C_SYNC]);
    if !qq { return fail(n, b"CLEAR commands not consumed", 0); }
    let mut rb = RouteBuf { nr: 2, flags: 0, e: [[0; 12]; 2] };
    rb.e[0][0] = 6; rb.e[0][1] = 2; rb.e[0][2] = 1; rb.e[0][4] = (ITS_BASE + 0x10040) as u32; rb.e[0][6] = 1; rb.e[0][7] = ITS_DEV as u32;
    rb.e[1][0] = 7; rb.e[1][1] = 2; rb.e[1][2] = 1; rb.e[1][4] = (ITS_BASE + 0x10040) as u32; rb.e[1][6] = 2; rb.e[1][7] = ITS_DEV as u32;
    if ioctl(vm, KVM_SET_GSI_ROUTING, &rb as *const RouteBuf) != 0 { return fail(n, b"SET_GSI_ROUTING errno", errno() as u64); }
    let (e1, e2, rs) = (eventfd(0, EFD_NONBLOCK), eventfd(0, EFD_NONBLOCK), eventfd(0, EFD_NONBLOCK));
    let a1 = IrqfdArg { fd: e1 as u32, gsi: 6, flags: IRQFD_RESAMPLE, resamplefd: rs as u32, pad: [0; 16] };
    let a2 = IrqfdArg { fd: e2 as u32, gsi: 7, flags: 0, resamplefd: 0, pad: [0; 16] };
    if ioctl(vm, KVM_IRQFD, &a1 as *const IrqfdArg) != 0 || ioctl(vm, KVM_IRQFD, &a2 as *const IrqfdArg) != 0 { return fail(n, b"KVM_IRQFD on an MSI GSI errno", errno() as u64); }
    let one = 1u64;
    for _ in 0..2000 { write(e1, &one as *const u64 as *const u8, 8); write(e2, &one as *const u64 as *const u8, 8); }
    ck!(b"C: irqfd (resample) MSI pends event 1", pv(&w, 0, 8201), 1); ck!(b"C: irqfd MSI pends event 2", pv(&w, 0, 8202), 1);
    ck!(b"C: neighbour event 0 stays clear", pv(&w, 0, 8200), 0); ck!(b"C: neighbour event 3 stays clear", pv(&w, 0, 8203), 0);
    let mut buf = [0u8; 8];
    ck!(b"C: MSI GSI resamplefd must stay quiet (read rc)", read(rs, buf.as_mut_ptr(), 8), -1i64);
    let d1 = IrqfdArg { fd: e1 as u32, gsi: 6, flags: IRQFD_DEASSIGN, resamplefd: 0, pad: [0; 16] };
    let d2 = IrqfdArg { fd: e2 as u32, gsi: 7, flags: IRQFD_DEASSIGN, resamplefd: 0, pad: [0; 16] };
    if ioctl(vm, KVM_IRQFD, &d1 as *const IrqfdArg) != 0 || ioctl(vm, KVM_IRQFD, &d2 as *const IrqfdArg) != 0 { return fail(n, b"irqfd deassign errno", errno() as u64); }
    // D. storm over all 64 events while this thread churns events 32..63 (MOVI, DISCARD + MAPTI).
    let mut qq = true;
    for ev in 0..32u64 { qq &= qcmds(&mut w, &[c_ev(4, ev, 0)]); }
    if !qq { return fail(n, b"CLEAR commands not consumed", 0); }
    let Some((sent2, ok2, bad2, ns2, churned)) = storm(vm, 200_000, 64, Some(&mut w)) else { return fail(n, b"storm D: queue stalled or thread failed", 0); };
    if !qcmds(&mut w, &[C_SYNC]) { return fail(n, b"final SYNC not consumed", 0); }
    ck!(b"D: bad rc (lost stable MSI, or an error on a churned event)", bad2, 0);
    let _ = ok2;
    let mut lost = 0u64;
    for ev in 0..32u64 { if pv(&w, 0, 8200 + ev) != 1 { lost += 1; } }
    ck!(b"D: stable LPIs not pending after the storm", lost, 0);
    Line::new().s(b"KVMTEST itsstress PASS ").d(sent).s(b" MSIs in ").d(ns / 1_000_000).s(b" ms = ").d(rate).s(b" MSI/s, none lost or extra").flush();
    Line::new().s(b"KVMTEST itsstress cost ns/call: ioctl floor ").d(floor).s(b", dev miss ").d(devmiss).s(b", event miss ").d(evmiss).s(b", full MSI ").d(full)
        .s(b" => ITS lookup <= ").d(share).s(b"% of an MSI").flush();
    Line::new().s(b"KVMTEST itsstress churn ").d(churned).s(b" batches vs ").d(sent2).s(b" MSIs in ").d(ns2 / 1_000_000).s(b" ms; irqfd 2x2000 ok, MSI-GSI resamplefd quiet").flush();
    PASS += 1;
    close(w.its); close(w.g); close(vm); close(kvm);
    true
}


// ---- dirty logging: in-place write upgrade, batching, dirty ring ----------------------------------
const KVM_RESET_DIRTY_RINGS: usize = 0xAEC7;
const KVM_LEANDROS_DIRTY_STATS: usize = 0x8030_AEF8;
const KVM_LEANDROS_VCPU_EXITS: usize = 0x8008_AEF9;
const CAP_DIRTY_LOG_RING: usize = 192;
const CAP_DIRTY_LOG_RING_ACQ_REL: usize = 223;
const CAP_DIRTY_LOG_RING_WITH_BITMAP: usize = 225;
const EXIT_DIRTY_RING_FULL: u32 = 31;
const EINVAL_: c_int = 22;
const ENXIO_: c_int = 6;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DStats { wp_upgrades: u64, repins: u64, ring_pushes: u64, ring_resets: u64, wp_pages: u64, wp_batches: u64 }

unsafe fn dstats(c: &Ctx) -> DStats {
    let mut s = DStats::default();
    if ioctl(c.vm, KVM_LEANDROS_DIRTY_STATS, &mut s as *mut DStats) != 0 { FAIL += 1; Line::new().s(b"KVMTEST ").s(CUR).s(b" FAIL KVM_LEANDROS_DIRTY_STATS errno ").d(errno() as u64).flush(); }
    s
}

unsafe fn enable_cap(vm: c_int, cap: usize, a0: u64) -> c_int {
    let c = EnableCap { cap: cap as u32, flags: 0, args: [a0, 0, 0, 0], pad: [0; 64] };
    if ioctl(vm, KVM_ENABLE_CAP, &c as *const EnableCap) != 0 { errno() } else { 0 }
}

unsafe fn ph_dirtyupg() -> bool {
    let n = b"dirtyupg";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::DIRTY) else { return false; };
    let all = pages(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
    // every page mapped writable before logging starts
    if !dirty_round(n, &c, all) { return false; }
    if set_log(&c, true) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(LOG_DIRTY_PAGES) errno", errno() as u64); }
    let s0 = dstats(&c);
    // first write after logging starts: the leaf was writable, so write is restored in place (no unmap, no re-pin)
    if !dirty_round(n, &c, all) { return false; }
    let s1 = dstats(&c);
    if !want(n, b"write-fault upgrades after enabling logging (want 15)", s1.wp_upgrades - s0.wp_upgrades, 15) { return false; }
    if !want(n, b"re-pins after enabling logging (want 0)", s1.repins - s0.repins, 0) { return false; }
    if !want_dirty(n, &c, b"all 15 pages dirty", all) { return false; }
    // GET_DIRTY_LOG protected the whole slot in ONE stage-2 walk (not page by page)
    let s2 = dstats(&c);
    if !want(n, b"GET_DIRTY_LOG write-protect batches (want 1)", s2.wp_batches - s1.wp_batches, 1) { return false; }
    if !want(n, b"GET_DIRTY_LOG write-protected pages (want 15)", s2.wp_pages - s1.wp_pages, 15) { return false; }
    // a protected page written again is upgraded again; untouched ones stay protected
    if !dirty_round(n, &c, pages(&[2, 5])) { return false; }
    let s3 = dstats(&c);
    if !want(n, b"second round upgrades (want 2)", s3.wp_upgrades - s2.wp_upgrades, 2) { return false; }
    if !want(n, b"second round re-pins (want 0)", s3.repins - s2.repins, 0) { return false; }
    if !want_dirty(n, &c, b"pages 2 and 5 only", pages(&[2, 5])) { return false; }
    close(c.vm); close(kvm);

    // manual protect: CLEAR_DIRTY_LOG of {1..5, 9} is two runs, two batches, six pages
    let kvm = open_kvm();
    let Some(c) = setup(n, kvm, &blob::DIRTY) else { return false; };
    if enable_cap(c.vm, KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2, 1) != 0 { return fail(n, b"ENABLE_CAP(MANUAL_PROTECT2) errno", errno() as u64); }
    if !dirty_round(n, &c, all) { return false; }
    if set_log(&c, true) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(LOG_DIRTY_PAGES) errno", errno() as u64); }
    if !dirty_round(n, &c, all) { return false; }
    let b0 = dstats(&c);
    let bm = [pages(&[1, 2, 3, 4, 5, 9])];
    let cl = ClearLog { slot: 0, num: 16, first: 0, bitmap: bm.as_ptr() as u64 };
    if ioctl(c.vm, KVM_CLEAR_DIRTY_LOG, &cl as *const ClearLog) != 0 { return fail(n, b"CLEAR_DIRTY_LOG errno", errno() as u64); }
    let b1 = dstats(&c);
    if !want(n, b"CLEAR_DIRTY_LOG batches (two runs)", b1.wp_batches - b0.wp_batches, 2) { return false; }
    if !want(n, b"CLEAR_DIRTY_LOG protected pages", b1.wp_pages - b0.wp_pages, 6) { return false; }
    if !dirty_round(n, &c, pages(&[1, 9, 12])) { return false; }
    let b2 = dstats(&c);
    // 1 and 9 were protected by the CLEAR (upgrade); 12 was not (no fault at all)
    if !want(n, b"upgrades after CLEAR (pages 1, 9)", b2.wp_upgrades - b1.wp_upgrades, 2) { return false; }
    if !want(n, b"re-pins after CLEAR", b2.repins - b1.repins, 0) { return false; }
    close(c.vm); close(kvm);
    pass(n, b"write fault on a logged page restores write in place (0 re-pins); GET/CLEAR protect in range batches")
}

/// Harvest the ring from `*tail`: collect (slot, offset) of every DIRTY entry, mark each RESET. Returns the count.
unsafe fn ring_harvest(c: &Ctx, entries: u32, tail: &mut u32, out: &mut [(u32, u64); 512]) -> usize {
    let mut n = 0;
    loop {
        let e = c.ring.add(((*tail & (entries - 1)) as usize) * 16);
        let flags = AtomicU32::from_ptr(e as *mut u32);
        if flags.load(SeqCst) & 1 == 0 || n >= out.len() { break; }
        out[n] = ((e.add(4) as *const u32).read_volatile(), (e.add(8) as *const u64).read_volatile());
        flags.store(2, SeqCst); // KVM_DIRTY_GFN_F_RESET
        *tail = tail.wrapping_add(1);
        n += 1;
    }
    n
}

unsafe fn ring_set(out: &[(u32, u64)], n: usize) -> u64 {
    let mut m = 0u64;
    for &(slot, off) in &out[..n] { if slot != 0 { return u64::MAX; } m |= 1u64 << off; }
    m
}

unsafe fn ph_dirtyring() -> bool {
    let n = b"dirtyring";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    if ioctl(kvm, KVM_CHECK_EXTENSION, CAP_DIRTY_LOG_RING_ACQ_REL) != 1 << 20 { return fail(n, b"CAP_DIRTY_LOG_RING_ACQ_REL must be the max ring bytes (1 MiB)", ioctl(kvm, KVM_CHECK_EXTENSION, CAP_DIRTY_LOG_RING_ACQ_REL) as u64); }
    if ioctl(kvm, KVM_CHECK_EXTENSION, CAP_DIRTY_LOG_RING) != 1 << 20 { return fail(n, b"CAP_DIRTY_LOG_RING must be the max ring bytes", 0); }
    if ioctl(kvm, KVM_CHECK_EXTENSION, CAP_DIRTY_LOG_RING_WITH_BITMAP) != 1 { return fail(n, b"CAP_DIRTY_LOG_RING_WITH_BITMAP must be 1", 0); }
    // enable-time rules (Linux kvm_vm_ioctl_enable_dirty_log_ring)
    {
        let vm = ioctl(kvm, KVM_CREATE_VM, 0usize);
        if vm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
        if ioctl(vm, KVM_RESET_DIRTY_RINGS, 0usize) >= 0 || errno() != ENXIO_ { return fail(n, b"RESET_DIRTY_RINGS without a ring must be ENXIO", errno() as u64); }
        for bad in [0u64, 1024, 4095, 12288, 2 << 20] {
            if enable_cap(vm, CAP_DIRTY_LOG_RING_ACQ_REL, bad) != EINVAL_ { return fail(n, b"ENABLE_CAP(ring) with a bad size must be EINVAL, size", bad); }
        }
        if enable_cap(vm, CAP_DIRTY_LOG_RING_ACQ_REL, 4096) != 0 { return fail(n, b"ENABLE_CAP(ring, 4096) errno", errno() as u64); }
        if enable_cap(vm, CAP_DIRTY_LOG_RING_ACQ_REL, 4096) != EINVAL_ { return fail(n, b"a second ENABLE_CAP(ring) must be EINVAL", 0); }
        close(vm);
        let vm = ioctl(kvm, KVM_CREATE_VM, 0usize);
        if vcpu_create(vm, 0, 4096, false).is_none() { return fail(n, b"vcpu create errno", errno() as u64); }
        if enable_cap(vm, CAP_DIRTY_LOG_RING_ACQ_REL, 4096) != EINVAL_ { return fail(n, b"ENABLE_CAP(ring) after a vCPU exists must be EINVAL", 0); }
        close(vm);
        let vm = ioctl(kvm, KVM_CREATE_VM, 0usize);
        let ram = mmap(null_mut(), RAM_SIZE, 3, 0x22, -1, 0);
        let rg = MemRegion { slot: 0, flags: 0, gpa: RAM_GPA, size: RAM_SIZE as u64, hva: ram as u64 };
        if ioctl(vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != 0 { return fail(n, b"SET_USER_MEMORY_REGION errno", errno() as u64); }
        if enable_cap(vm, CAP_DIRTY_LOG_RING_WITH_BITMAP, 0) != EINVAL_ { return fail(n, b"ENABLE_CAP(WITH_BITMAP) with a memslot present must be EINVAL", 0); }
        close(vm);
    }
    // without WITH_BITMAP the bitmap ioctls are unavailable next to a ring (Linux: ENXIO)
    {
        let Some(c) = setup_ring(n, kvm, &blob::DIRTY, 4096, false) else { return false; };
        if set_log(&c, true) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(LOG_DIRTY_PAGES) errno", errno() as u64); }
        match dirty_get(&c, 0) { Err(e) if e == ENXIO_ => {} _ => return fail(n, b"GET_DIRTY_LOG with a ring and no WITH_BITMAP must be ENXIO", 0) }
        close(c.vm);
    }
    const ENTRIES: u32 = 256; // 4096 bytes
    let Some(c) = setup_ring(n, kvm, &blob::DIRTY, 4096, true) else { return false; };
    if set_log(&c, true) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(LOG_DIRTY_PAGES) errno", errno() as u64); }
    let mut tail = 0u32;
    let mut out = [(0u32, 0u64); 512];
    let s0 = dstats(&c);
    // round 1: pages mapped for the first time under logging
    if !dirty_round(n, &c, pages(&[1, 3, 4, 9])) { return false; }
    let k = ring_harvest(&c, ENTRIES, &mut tail, &mut out);
    if !want(n, b"entries after round 1", k as u64, 4) { return false; }
    if !want(n, b"round 1 pages (bitmap of entry offsets)", ring_set(&out, k), pages(&[1, 3, 4, 9])) { return false; }
    // vCPU writes went to the ring, not to the bitmap
    if !want_dirty(n, &c, b"bitmap stays empty in ring mode", 0) { return false; }
    // GET_DIRTY_LOG protected the pages: rewrite them and consume with RESET instead
    let r = ioctl(c.vm, KVM_RESET_DIRTY_RINGS, 0usize);
    if !want(n, b"RESET_DIRTY_RINGS returns the consumed entries", r as u64, 4) { return false; }
    // a page written again before any reset... pages 3 and 5: 3 was protected by GET/RESET (upgrade), 5 is new
    if !dirty_round(n, &c, pages(&[3, 5])) { return false; }
    let k = ring_harvest(&c, ENTRIES, &mut tail, &mut out);
    if !want(n, b"round 2 pages", ring_set(&out, k), pages(&[3, 5])) || !want(n, b"round 2 entries", k as u64, 2) { return false; }
    if ioctl(c.vm, KVM_RESET_DIRTY_RINGS, 0usize) != 2 { return fail(n, b"RESET_DIRTY_RINGS (2) return", 0); }
    // RESET protected exactly the harvested pages: writing them faults again, untouched ones do not
    // (page 3 written twice before a reset yields one entry)
    if !dirty_round(n, &c, pages(&[3])) { return false; }
    if !dirty_round(n, &c, pages(&[3])) { return false; }
    let k = ring_harvest(&c, ENTRIES, &mut tail, &mut out);
    if !want(n, b"entries for a page written twice before RESET", k as u64, 1) { return false; }
    if ioctl(c.vm, KVM_RESET_DIRTY_RINGS, 0usize) != 1 { return fail(n, b"RESET_DIRTY_RINGS (1) return", 0); }
    // an entry userspace did not mark RESET is not consumed
    if !dirty_round(n, &c, pages(&[7, 8])) { return false; }
    if ioctl(c.vm, KVM_RESET_DIRTY_RINGS, 0usize) != 0 { return fail(n, b"RESET_DIRTY_RINGS without RESET flags must consume nothing", 0); }
    let k = ring_harvest(&c, ENTRIES, &mut tail, &mut out);
    if !want(n, b"round 4 pages", ring_set(&out, k), pages(&[7, 8])) { return false; }
    if ioctl(c.vm, KVM_RESET_DIRTY_RINGS, 0usize) != 2 { return fail(n, b"RESET_DIRTY_RINGS (2) return", 0); }
    // 40 rounds of pseudo-random write sets: every round's entries are exactly its write set
    let mut x = 0x2545_f491u32;
    for round in 0..40u64 {
        x ^= x << 13; x ^= x >> 17; x ^= x << 5;
        let m = (x as u64 & 0xfffe) | (1 << (1 + (round % 15)));
        if !dirty_round(n, &c, m) { return false; }
        let k = ring_harvest(&c, ENTRIES, &mut tail, &mut out);
        if ring_set(&out, k) != m || k as u32 != m.count_ones() { return fail(n, b"random round: ring entries != written pages, round", round); }
        if ioctl(c.vm, KVM_RESET_DIRTY_RINGS, 0usize) != k as c_int { return fail(n, b"random round: RESET count", round); }
    }
    let s1 = dstats(&c);
    if !want(n, b"stats: entries reset == entries pushed", s1.ring_resets - s0.ring_resets, s1.ring_pushes - s0.ring_pushes) { return false; }
    // soft limit: 256 - 64 = 192 entries. GET_DIRTY_LOG re-protects without consuming, so 15-page rounds pile up entries.
    let all = pages(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
    let mut used = 0u32;
    while used + 15 <= ENTRIES - 64 {
        if !dirty_round(n, &c, all) { return false; }
        used += 15;
        if dirty_get(&c, 0).is_err() { return fail(n, b"GET_DIRTY_LOG (re-protect) errno", errno() as u64); }
    }
    // the next round crosses the soft limit part-way: KVM_RUN leaves with KVM_EXIT_DIRTY_RING_FULL before it ends
    (c.ram.add(0x800) as *mut u32).write_volatile(all as u32);
    coherent(c.ram.add(0x800));
    let (rc, e) = vrun(c.vcpu);
    if rc != 0 { return fail(n, b"KVM_RUN crossing the soft limit: errno", e as u64); }
    if !want(n, b"exit_reason (want 31 = DIRTY_RING_FULL)", rd32(c.run, R_EXIT_REASON) as u64, EXIT_DIRTY_RING_FULL as u64) { return false; }
    let (rc, _) = vrun(c.vcpu);
    if rc != 0 || rd32(c.run, R_EXIT_REASON) != EXIT_DIRTY_RING_FULL { return fail(n, b"a second KVM_RUN must exit DIRTY_RING_FULL again", rd32(c.run, R_EXIT_REASON) as u64); }
    let k = ring_harvest(&c, ENTRIES, &mut tail, &mut out);
    if !want(n, b"entries when the ring went soft-full (256 - 64)", k as u64, (ENTRIES - 64) as u64) { return false; }
    if ioctl(c.vm, KVM_RESET_DIRTY_RINGS, 0usize) != k as c_int { return fail(n, b"RESET after full: count", 0); }
    // the ring is drained: the interrupted round runs to its MMIO exit
    if expect_mmio(n, &c, b"after reset", MMIO_GPA, true, 4).is_none() { return false; }
    close(c.vm); close(kvm);
    pass(n, b"vCPU writes land in the mmapped ring, RESET consumes+re-protects, soft limit exits KVM_RUN with DIRTY_RING_FULL")
}


/// Guest: store 5 * 32 to GITS_CWRITER (ITS+0x88) from the vCPU, so the ITS processes the queued commands in
/// vCPU context, then report at MMIO_GPA.
static ITS_CWRITER_BLOB: [u32; 7] = [
    0xd2a10100, // movz x0, #0x808, lsl #16
    0xd2801401, // movz x1, #0xa0
    0xf9004401, // str x1, [x0, #0x88]
    0xd2a12003, // movz x3, #0x900, lsl #16
    0x52800022, // movz w2, #1
    0xb9000062, // str w2, [x3]
    0x14000000, // b .
];

/// Kernel writes made while a vCPU runs the ITS (command queue processing: DTE and ITE clears) push to THAT
/// vCPU's dirty ring (Linux kvm_write_guest from vcpu context -> kvm_vcpu_mark_page_dirty), not the bitmap.
unsafe fn ph_dirtyringits() -> bool {
    let n = b"dirtyringits";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(mut w) = its_world_ring(n, kvm, &ITS_CWRITER_BLOB, 4096, true) else { return false; };
    if !qcmds(&mut w, &[c_mapd(true), c_mapc(1, 0, true), c_mapti(3, 8200, 1), C_SYNC]) { return fail(n, b"setup commands not consumed", 0); }
    if w.q != 4 { return fail(n, b"queue position", w.q); }
    // MAPD (invalid) clears the DTE and the mapped ITE; the guest rings the doorbell. CREADR must not move yet.
    let cmd = c_mapd(false);
    for (j, q) in cmd.iter().enumerate() { tw(w.t, T_CMDQ + 4 * 32 + (j * 8) as u64, *q); }
    let rg = MemRegion { slot: 1, flags: MEM_LOG_DIRTY_PAGES, gpa: TB, size: TB_SIZE as u64, hva: w.t as u64 };
    if ioctl(w.c.vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != 0 { return fail(n, b"table slot LOG_DIRTY_PAGES errno", errno() as u64); }
    if expect_mmio(n, &w.c, b"report", MMIO_GPA, true, 4).is_none() { return false; }
    match dev_get(w.its, 8, 0x90) { Some(r) if r == 5 * 32 => {} Some(r) => return fail(n, b"CREADR after the vCPU doorbell", r), None => return fail(n, b"CREADR errno", errno() as u64) }
    if !want(n, b"DTE cleared", tq(w.t, T_DEVTAB + ITS_DEV * 8), 0) { return false; }
    if !want(n, b"ITE cleared", tq(w.t, T_ITT + 3 * 8), 0) { return false; }
    let mut tail = 0u32;
    let mut out = [(0u32, 0u64); 512];
    let k = ring_harvest(&w.c, 256, &mut tail, &mut out);
    let (mut dt, mut it, mut other) = (0u64, 0u64, 0u64);
    for &(sl, pg) in &out[..k] {
        if sl == 1 && pg == (T_DEVTAB - TB) >> 12 { dt += 1 } else if sl == 1 && pg == (T_ITT - TB) >> 12 { it += 1 } else { other += 1 }
    }
    if !want(n, b"ring entries for the device table page", dt, 1) { return false; }
    if !want(n, b"ring entries for the ITT page", it, 1) { return false; }
    if !want(n, b"other ring entries", other, 0) { return false; }
    let mut bm = [0u64; 8];
    let l = DirtyLog { slot: 1, pad: 0, bitmap: bm.as_mut_ptr() as u64 };
    if ioctl(w.c.vm, KVM_GET_DIRTY_LOG, &l as *const DirtyLog) != 0 { return fail(n, b"GET_DIRTY_LOG(table slot) errno", errno() as u64); }
    if !want(n, b"table slot bitmap (the vCPU's writes belong in the ring)", bm.iter().fold(0, |a, b| a | b), 0) { return false; }
    close(w.its); close(w.g); close(w.c.vm); close(kvm);
    pass(n, b"ITS command-queue writes made on a vCPU's doorbell land in that vCPU's dirty ring, not the bitmap")
}


// ---- s1ptwaf: stage-2 abort during the guest's stage-1 walk needs write access for the hardware AF update ------
const TABLE_OFF: usize = 0x8000; // L1 at +0x8000, L2a +0x9000, L2b +0xa000, L3 +0xb000, data page +0xc000, stub +0x100
const S1_CODE_VA: u64 = 0x4020_0000;
const REG_MAIR_EL1: u64 = REG_U64 | (0x0013 << 16) | (3 << 14) | (0 << 11) | (10 << 7) | (2 << 3) | 0;
const REG_TCR_EL1: u64 = REG_U64 | (0x0013 << 16) | (3 << 14) | (0 << 11) | (2 << 7) | (0 << 3) | 2;
const REG_TTBR0_EL1: u64 = REG_U64 | (0x0013 << 16) | (3 << 14) | (0 << 11) | (2 << 7) | (0 << 3) | 0;

unsafe fn put_words(dst: *mut u8, w: &[u32]) {
    for (i, x) in w.iter().enumerate() { (dst as *mut u32).add(i).write_volatile(*x); }
    coherent(dst);
}
unsafe fn put_desc(c: &Ctx, off: usize, idx: usize, d: u64) {
    let p = c.ram.add(off + idx * 8);
    (p as *mut u64).write_volatile(d);
    coherent(p);
}

/// Guest with the stage-1 MMU on (TCR.HA=1) running through an AF=0 L3 entry that maps `target` at S1_CODE_VA.
/// `data`: load from it after `set_log(true)` (data abort path); else execute from it (instruction abort path).
unsafe fn ph_s1ptwaf_one(n: &[u8], data: bool) -> bool {
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::S1PTW_PRE) else { return false; };
    let dpa = RAM_GPA + 0xc000;
    let target = if data { dpa } else { S1_CODE_VA };
    let attr_ram = (1u64 << 2) | (3 << 8);
    put_desc(&c, TABLE_OFF, 0, (RAM_GPA + 0x9000) | 3);
    put_desc(&c, TABLE_OFF, 1, (RAM_GPA + 0xa000) | 3);
    put_desc(&c, 0x9000, 0x48, MMIO_GPA | 1 | (2 << 8) | (1 << 10) | (1 << 53) | (1 << 54)); // device block, AF=1
    put_desc(&c, 0xa000, 0, RAM_GPA | 1 | attr_ram | (1 << 10)); // RAM block (code, tables, stub), AF=1
    put_desc(&c, 0xa000, 1, (RAM_GPA + 0xb000) | 3);
    put_desc(&c, 0xb000, 0, target | 3 | attr_ram); // L3 page, AF=0
    let l3 = c.ram.add(0xb000);
    if data {
        put_words(c.ram.add(0x100), &blob::S1PTW_LOAD);
        (c.ram.add(0xc000) as *mut u32).write_volatile(0x5a);
        coherent(c.ram.add(0xc000));
        if set_log(&c, true) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(LOG_DIRTY_PAGES) errno", errno() as u64); }
    } else {
        let code = mmap(null_mut(), 0x1000, 3, 0x22, -1, 0);
        if code as isize == -1 { return fail(n, b"mmap code errno", errno() as u64); }
        put_words(code as *mut u8, &blob::S1PTW_EXEC);
        let rg = MemRegion { slot: 1, flags: 0, gpa: S1_CODE_VA, size: 0x1000, hva: code as u64 };
        if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(code) errno", errno() as u64); }
    }
    let tcr: u64 = 25 | (1 << 8) | (1 << 10) | (3 << 12) | (1 << 23) | (2u64 << 32) | (1u64 << 39);
    let (x5, x7) = if data { (RAM_GPA + 0x100, S1_CODE_VA) } else { (S1_CODE_VA, 0) };
    for (r, v) in [(core_x(1), 0xff00u64), (core_x(2), tcr), (core_x(3), RAM_GPA + TABLE_OFF as u64), (core_x(5), x5), (core_x(7), x7)] {
        if !set_u64(c.vcpu, r, v) { return fail(n, b"set x1..x7 errno", errno() as u64); }
    }
    let Some(h) = expect_mmio(n, &c, b"HAFDBS report", MMIO_GPA, true, 4) else { return false; };
    if h == 0 { return skip(n, b"ID_AA64MMFR1.HAFDBS == 0, guest has no hardware AF update"); }
    let Some(v) = expect_mmio(n, &c, b"walk through AF=0 entry", MMIO_GPA, true, 4) else { return false; };
    if !want(n, b"guest report (want 0x5a)", v, 0x5a) { return false; }
    coherent(l3);
    let d = (l3 as *const u64).read_volatile();
    if !want(n, b"L3 descriptor AF (want 1)", (d >> 10) & 1, 1) { return false; }
    pass(n, if data { b"load through an AF=0 entry under dirty logging completed, AF set by the walker" }
            else { b"fetch through an AF=0 entry completed, AF set by the walker" })
}
unsafe fn ph_s1ptwaf() -> bool {
    let a = ph_s1ptwaf_one(b"s1ptwaf", false);
    let b = ph_s1ptwaf_one(b"s1ptwaf", true);
    a && b
}

// ---- s1ptwhd: hardware dirty state (TCR_EL1.HD) of the guest's stage 1 under dirty logging ---------------------
/// The store finds a writable-clean L3 entry (AP[2] = 1, DBM = 1): the walker clears AP[2] in the table page, which
/// stage 2 has write-protected. Both the table page and the data page must show up in the dirty log.
unsafe fn ph_s1ptwhd() -> bool {
    let n = b"s1ptwhd";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::S1PTW_PRE) else { return false; };
    let attr_ram = (1u64 << 2) | (3 << 8);
    put_desc(&c, TABLE_OFF, 0, (RAM_GPA + 0x9000) | 3);
    put_desc(&c, TABLE_OFF, 1, (RAM_GPA + 0xa000) | 3);
    put_desc(&c, 0x9000, 0x48, MMIO_GPA | 1 | (2 << 8) | (1 << 10) | (1 << 53) | (1 << 54));
    put_desc(&c, 0xa000, 0, RAM_GPA | 1 | attr_ram | (1 << 10));
    put_desc(&c, 0xa000, 1, (RAM_GPA + 0xb000) | 3);
    put_desc(&c, 0xb000, 0, (RAM_GPA + 0xc000) | 3 | attr_ram | (1 << 10) | (1 << 7) | (1 << 51)); // AF=1, AP[2]=1, DBM=1
    put_words(c.ram.add(0x100), &blob::S1PTW_STORE);
    let tcr: u64 = 25 | (1 << 8) | (1 << 10) | (3 << 12) | (1 << 23) | (2u64 << 32) | (1u64 << 39) | (1u64 << 40);
    for (r, v) in [(core_x(1), 0xff00u64), (core_x(2), tcr), (core_x(3), RAM_GPA + TABLE_OFF as u64), (core_x(5), RAM_GPA + 0x100), (core_x(7), S1_CODE_VA)] {
        if !set_u64(c.vcpu, r, v) { return fail(n, b"set x1..x7 errno", errno() as u64); }
    }
    let Some(h) = expect_mmio(n, &c, b"HAFDBS report", MMIO_GPA, true, 4) else { return false; };
    if h < 2 { return skip(n, b"ID_AA64MMFR1.HAFDBS < 2, guest has no hardware dirty state"); }
    if set_log(&c, true) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(LOG_DIRTY_PAGES) errno", errno() as u64); }
    let Some(v) = expect_mmio(n, &c, b"store through a clean entry", MMIO_GPA, true, 4) else { return false; };
    if !want(n, b"guest report (want 0x5a)", v, 0x5a) { return false; }
    let l3 = c.ram.add(0xb000);
    coherent(l3);
    let d = (l3 as *const u64).read_volatile();
    if !want(n, b"L3 descriptor AP[2] (want 0, dirty)", (d >> 7) & 1, 0) { return false; }
    let m = match dirty_get(&c, 0) { Ok(m) => m, Err(e) => return fail(n, b"GET_DIRTY_LOG errno", e as u64) };
    if !want(n, b"dirty log: table page 0xb and data page 0xc", m & pages(&[0xb, 0xc]), pages(&[0xb, 0xc])) { return false; }
    pass(n, b"store through a writable-clean entry under dirty logging: the walker set the entry dirty, both pages logged")
}

// ---- asidvcpu: two vCPUs use one ASID for different mappings on the same CPU -------------------------------------
unsafe fn ph_asidvcpu() -> bool {
    let n = b"asidvcpu";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::S1PTW_PRE) else { return false; };
    let Some((v1, run1)) = vcpu_create(c.vm, 1, c.run_len, false) else { return fail(n, b"vcpu 1 create errno", errno() as u64); };
    if !set_u64(v1, REG_PC, RAM_GPA) || !set_u64(v1, REG_PSTATE, PSTATE_EL1H) { return fail(n, b"vcpu 1 pc errno", errno() as u64); }
    let c1 = Ctx { kvm, vm: c.vm, vcpu: v1, run: run1, ram: c.ram, run_len: c.run_len, ring: null_mut() };
    let attr_ram = (1u64 << 2) | (3 << 8);
    put_desc(&c, 0x9000, 0x48, MMIO_GPA | 1 | (2 << 8) | (1 << 10) | (1 << 53) | (1 << 54));
    // (L1, L2, L3, data page, value) of each vCPU: the same VA and ASID 0, global entries, different pages
    let sets = [(TABLE_OFF, 0xa000usize, 0xb000usize, 0xc000usize, 0x11u32), (0xd000, 0xe000, 0xf000, 0x7000, 0x22)];
    for (cx, (l1, l2, l3, data, val)) in [&c, &c1].into_iter().zip(sets) {
        put_desc(&c, l1, 0, (RAM_GPA + 0x9000) | 3);
        put_desc(&c, l1, 1, (RAM_GPA + l2 as u64) | 3);
        put_desc(&c, l2, 0, RAM_GPA | 1 | attr_ram | (1 << 10));
        put_desc(&c, l2, 1, (RAM_GPA + l3 as u64) | 3);
        put_desc(&c, l3, 0, (RAM_GPA + data as u64) | 3 | attr_ram | (1 << 10));
        (c.ram.add(data) as *mut u32).write_volatile(val);
        coherent(c.ram.add(data));
        let tcr: u64 = 25 | (1 << 8) | (1 << 10) | (3 << 12) | (1 << 23) | (2u64 << 32);
        for (r, v) in [(core_x(1), 0xff00u64), (core_x(2), tcr), (core_x(3), RAM_GPA + l1 as u64), (core_x(5), RAM_GPA + 0x100), (core_x(7), S1_CODE_VA)] {
            if !set_u64(cx.vcpu, r, v) { return fail(n, b"set x1..x7 errno", errno() as u64); }
        }
    }
    put_words(c.ram.add(0x100), &blob::LOAD_LOOP);
    let mut old = [0u64; 16];
    let have = sched_getaffinity(0, 128, old.as_mut_ptr()) >= 0;
    let one = [1u64, 0];
    if sched_setaffinity(0, 16, one.as_ptr()) != 0 { return fail(n, b"sched_setaffinity(cpu 0) errno", errno() as u64); }
    let ok = (|| {
        for cx in [&c, &c1] { if expect_mmio(n, cx, b"prologue", MMIO_GPA, true, 4).is_none() { return false; } }
        for _ in 0..64 {
            for (cx, val) in [(&c, 0x11u64), (&c1, 0x22)] {
                let Some(v) = expect_mmio(n, cx, b"load", MMIO_GPA, true, 4) else { return false; };
                if !want(n, b"the vCPU reads through its own page table", v, val) { return false; }
            }
        }
        true
    })();
    if have { sched_setaffinity(0, 128, old.as_ptr()); }
    if !ok { return false; }
    pass(n, b"two vCPUs alternating on one CPU with the same VA and ASID each see their own mapping (a TCG host has no VMID-tagged TLB: the check bites on hardware)")
}

// ---- hostregs: registers and instructions that belong to the host are UNDEFINED in the guest ----------------------
const fn mrs_x5(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 { 0xd520_0005 | op0 << 19 | op1 << 16 | crn << 12 | crm << 8 | op2 << 5 }
unsafe fn ph_hostregs() -> bool {
    let n = b"hostregs";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let cases: [(&[u8], u32); 14] = [
        (b"PMCR_EL0", mrs_x5(3, 3, 9, 12, 0)), (b"PMCCNTR_EL0", mrs_x5(3, 3, 9, 13, 0)), (b"PMEVCNTR0_EL0", mrs_x5(3, 3, 14, 8, 0)),
        (b"PMSCR_EL1 (SPE)", mrs_x5(3, 0, 9, 9, 0)), (b"TRFCR_EL1", mrs_x5(3, 0, 1, 2, 1)), (b"TRCPRGCTLR", mrs_x5(2, 1, 0, 1, 0)),
        (b"AMCR_EL0", mrs_x5(3, 3, 13, 2, 0)), (b"ERRSELR_EL1 (RAS)", mrs_x5(3, 0, 5, 3, 1)), (b"ERXCTLR_EL1 (RAS)", mrs_x5(3, 0, 5, 4, 1)),
        (b"LORSA_EL1", mrs_x5(3, 0, 10, 4, 0)), (b"APIAKeyLo_EL1", mrs_x5(3, 0, 2, 1, 0)), (b"SCXTNUM_EL1", mrs_x5(3, 0, 13, 0, 7)),
        (b"cntb x0 (SVE)", 0x0420_e3e0), (b"ZCR_EL1 (SVE)", mrs_x5(3, 0, 1, 2, 0)),
    ];
    for (what, insn) in cases {
        let mut code = blob::EXC_HOSTREG;
        code[6] = insn;
        // The guest gets the exception, KVM_RUN goes on.
        let Some((_, _, esr, elr, _)) = exc_case(n, kvm, &code) else { Line::new().s(b"KVMTEST hostregs at ").s(what).flush(); return false; };
        if !want(n, what, esr, 0x0200_0000) || !want(n, what, elr, RAM_GPA + 0x18) { return false; }
    }
    pass(n, b"PMU, SPE, trace, AMU, RAS, LORegion, PAuth key and SVE accesses are UNDEFINED in the guest")
}

// ---- setway: data cache maintenance by set and way ----------------------------------------------------------------
unsafe fn ph_setway() -> bool {
    let n = b"setway";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::SETWAY) else { return false; };
    // An UNDEF would send the guest to its empty vector and no report would come.
    let Some(v) = expect_mmio(n, &c, b"report after DC CSW, CISW, ISW", MMIO_GPA, true, 4) else { return false; };
    if !want(n, b"memory after the cache operations", v, 0x5a) { return false; }
    pass(n, b"DC CSW, CISW and ISW run in the guest and its memory keeps its content")
}

// ---- vcpulate: vCPU ids the vGIC was not sized for ----------------------------------------------------------------
unsafe fn ph_vcpulate() -> bool {
    let n = b"vcpulate";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::MMIO) else { return false; };
    let v2 = create_dev(c.vm, KVM_DEV_TYPE_ARM_VGIC_V3, KVM_CREATE_DEVICE_TEST).0 < 0;
    // ids 0 and 5: two vCPUs, but the vGIC must cover id 5
    let Some((v5, run5)) = vcpu_create(c.vm, 5, c.run_len, false) else { return fail(n, b"vcpu 5 create errno", errno() as u64); };
    if !set_u64(v5, REG_PC, RAM_GPA) || !set_u64(v5, REG_PSTATE, PSTATE_EL1H) { return fail(n, b"vcpu 5 pc errno", errno() as u64); }
    let mut cd = CreateDev { ty: if v2 { KVM_DEV_TYPE_ARM_VGIC_V2 } else { KVM_DEV_TYPE_ARM_VGIC_V3 }, fd: 0, flags: 0 };
    if ioctl(c.vm, KVM_CREATE_DEVICE, &mut cd as *mut CreateDev) != 0 { return skip(n, b"no in-kernel vGIC on this host"); }
    let g = cd.fd as c_int;
    let ok = if v2 { dev_attr(g, 0, 0, 0x0800_0000, 8) && dev_attr(g, 0, 1, 0x0801_0000, 8) } else { dev_attr(g, 0, 2, 0x0800_0000, 8) && dev_attr(g, 0, 3, 0x080a_0000, 8) };
    if !ok || !dev_attr(g, 4, 0, 0, 0) { return fail(n, b"vGIC setup errno", errno() as u64); }
    let r = ioctl(c.vm, KVM_CREATE_VCPU, 1usize);
    if r >= 0 || errno() != 16 { return fail(n, b"KVM_CREATE_VCPU after the vGIC INIT must be EBUSY, errno", if r >= 0 { 0 } else { errno() as u64 }); }
    let c5 = Ctx { kvm, vm: c.vm, vcpu: v5, run: run5, ram: c.ram, run_len: c.run_len, ring: null_mut() };
    if expect_mmio(n, &c5, b"vcpu 5", MMIO_GPA, true, 4).is_none() { return false; }
    close(g); close(c.vm); close(kvm);
    pass(n, b"vCPU 5 of a VM with vCPUs 0 and 5 runs with an in-kernel vGIC; a vCPU after the vGIC INIT is EBUSY")
}

// ---- s1ptwro: the guest's page tables live in a KVM_MEM_READONLY slot ---------------------------------------
const MEM_READONLY: u32 = 2;

/// `ha` = false: the walk only reads, so the stage-2 translation fault maps the table page read-only and the guest
/// runs. `ha` = true with an AF=0 entry: the walker's AF write-back is a stage-2 permission fault on a read-only
/// page, which Linux turns into a data abort in the guest (synchronous external abort, ESR_EL1 EC 0x25 FSC 0x10).
unsafe fn ph_s1ptwro_one(n: &[u8], ha: bool) -> bool {
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::S1PTWRO_PRE) else { return false; };
    let attr_ram = (1u64 << 2) | (3 << 8);
    let af = if ha { 0 } else { 1u64 << 10 };
    put_desc(&c, TABLE_OFF, 0, (RAM_GPA + 0x9000) | 3);
    put_desc(&c, TABLE_OFF, 1, (RAM_GPA + 0xa000) | 3);
    put_desc(&c, 0x9000, 0x48, MMIO_GPA | 1 | (2 << 8) | (1 << 10) | (1 << 53) | (1 << 54));
    put_desc(&c, 0xa000, 0, RAM_GPA | 1 | attr_ram | (1 << 10));
    put_desc(&c, 0xa000, 1, (RAM_GPA + 0xb000) | 3);
    put_desc(&c, 0xb000, 0, S1_CODE_VA | 3 | attr_ram | af);
    put_words(c.ram.add(0x1200), &blob::S1PTWRO_VEC);
    let code = mmap(null_mut(), 0x1000, 3, 0x22, -1, 0);
    if code as isize == -1 { return fail(n, b"mmap code errno", errno() as u64); }
    put_words(code as *mut u8, &blob::S1PTW_EXEC);
    let rg = MemRegion { slot: 1, flags: 0, gpa: S1_CODE_VA, size: 0x1000, hva: code as u64 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(code) errno", errno() as u64); }
    // Linux: READONLY cannot change on an existing slot, so delete slot 0 and create it again.
    let del = MemRegion { slot: 0, flags: 0, gpa: RAM_GPA, size: 0, hva: c.ram as u64 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &del as *const MemRegion) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(delete) errno", errno() as u64); }
    let ro = MemRegion { slot: 0, flags: MEM_READONLY, gpa: RAM_GPA, size: RAM_SIZE as u64, hva: c.ram as u64 };
    if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &ro as *const MemRegion) != 0 { return fail(n, b"SET_USER_MEMORY_REGION(READONLY) errno", errno() as u64); }
    let tcr: u64 = 25 | (1 << 8) | (1 << 10) | (3 << 12) | (1 << 23) | (2u64 << 32) | if ha { 1u64 << 39 } else { 0 };
    for (r, v) in [(core_x(1), 0xff00u64), (core_x(2), tcr), (core_x(3), RAM_GPA + TABLE_OFF as u64), (core_x(5), S1_CODE_VA), (core_x(6), RAM_GPA + 0x1000)] {
        if !set_u64(c.vcpu, r, v) { return fail(n, b"set x1..x6 errno", errno() as u64); }
    }
    let Some(v) = expect_mmio(n, &c, b"guest report", MMIO_GPA, true, 4) else { return false; };
    if ha {
        if !want(n, b"ESR_EL1 EC (want 0x25 data abort, same EL)", (v >> 26) & 0x3f, 0x25) { return false; }
        if !want(n, b"ESR_EL1 FSC (want 0x10 external abort)", v & 0x3f, 0x10) { return false; }
        pass(n, b"AF write-back into a read-only table injected a data abort into the guest")
    } else {
        if !want(n, b"guest report (want 0x5a)", v, 0x5a) { return false; }
        pass(n, b"walk through page tables in a read-only slot completed")
    }
}
unsafe fn ph_s1ptwro() -> bool {
    let a = ph_s1ptwro_one(b"s1ptwro", false);
    let b = ph_s1ptwro_one(b"s1ptwro", true);
    a && b
}

// ---- mteslots: KVM_CAP_ARM_MTE while another thread unmaps slot memory -------------------------------------
static mut SLOT_MEM: *mut c_void = null_mut();
const SLOT_MEM_LEN: usize = 0x10_0000;
extern "C" fn unmapper(_a: *mut c_void) -> *mut c_void {
    unsafe {
        while STOP.load(SeqCst) == 0 {
            for off in (0..SLOT_MEM_LEN).step_by(0x4000) {
                let p = SLOT_MEM.cast::<u8>().add(off);
                p.write_volatile(1);
                munmap(p.cast(), 0x1000);
                mmap(p.cast(), 0x1000, 3, 0x32 /* PRIVATE | ANONYMOUS | FIXED */, -1, 0);
            }
        }
    }
    null_mut()
}
/// The unmap takes the address space, then the slot table; the capability check must not take them the other way round.
/// A kernel with the wrong order hangs here (two CPUs).
unsafe fn ph_mteslots() -> bool {
    let n = b"mteslots";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    if ioctl(kvm, KVM_CHECK_EXTENSION, CAP_ARM_MTE) <= 0 { return skip(n, b"host has no MTE"); }
    SLOT_MEM = mmap(null_mut(), SLOT_MEM_LEN, 3, 0x22, -1, 0);
    if SLOT_MEM as isize == -1 { return fail(n, b"mmap errno", errno() as u64); }
    STOP.store(0, SeqCst);
    let mut th = 0usize;
    if pthread_create(&mut th, null(), unmapper, null_mut()) != 0 { return fail(n, b"pthread_create", 0); }
    let ok = (|| {
        for _ in 0..200 {
            let vm = ioctl(kvm, KVM_CREATE_VM, 0usize);
            if vm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
            for slot in 0..16u32 {
                let rg = MemRegion { slot, flags: 0, gpa: 0x4000_0000 + slot as u64 * 0x1_0000, size: 0x1_0000, hva: SLOT_MEM as u64 + slot as u64 * 0x1_0000 };
                if ioctl(vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != 0 { return fail(n, b"SET_USER_MEMORY_REGION errno", errno() as u64); }
            }
            let cap = EnableCap { cap: CAP_ARM_MTE as u32, flags: 0, args: [0; 4], pad: [0; 64] };
            if ioctl(vm, KVM_ENABLE_CAP, &cap as *const EnableCap) != 0 { return fail(n, b"ENABLE_CAP(ARM_MTE) errno", errno() as u64); }
            close(vm);
        }
        true
    })();
    STOP.store(1, SeqCst);
    pthread_join(th, null_mut());
    munmap(SLOT_MEM, SLOT_MEM_LEN);
    close(kvm);
    ok && pass(n, b"KVM_CAP_ARM_MTE enabled 200 times while a thread unmaps and maps slot memory")
}

// ---- excmte: guest MTE (KVM_CAP_ARM_MTE) -------------------------------------------------------------------
const REG_GCR_EL1: u64 = REG_U64 | (0x0013 << 16) | (3 << 14) | (0 << 11) | (1 << 7) | (0 << 3) | 6;
#[repr(C)]
struct CopyTags { guest_ipa: u64, length: u64, addr: u64, flags: u64, reserved: [u64; 2] }
const KVM_ARM_MTE_COPY_TAGS: usize = 0x8030_AEB4;
const EFAULT: c_int = 14;
const REG_RGSR_EL1: u64 = REG_U64 | (0x0013 << 16) | (3 << 14) | (0 << 11) | (1 << 7) | (0 << 3) | 5;
const REG_TFSR_EL1: u64 = REG_U64 | (0x0013 << 16) | (3 << 14) | (0 << 11) | (5 << 7) | (6 << 3) | 0;
const REG_TFSRE0_EL1: u64 = REG_U64 | (0x0013 << 16) | (3 << 14) | (0 << 11) | (5 << 7) | (6 << 3) | 1;
const REG_ID_AA64PFR1: u64 = REG_U64 | (0x0013 << 16) | (3 << 14) | (0 << 11) | (0 << 7) | (4 << 3) | 1;

unsafe fn ph_excmte() -> bool {
    let n = b"excmte";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    if ioctl(kvm, KVM_CHECK_EXTENSION, CAP_ARM_MTE) <= 0 {
        return skip(n, b"host has no MTE (needs QEMU -machine virt,mte=on and -cpu max: runtests --suite kvmmte)");
    }
    let capc = |flags: u32| EnableCap { cap: CAP_ARM_MTE as u32, flags, args: [0; 4], pad: [0; 64] };
    // (1) Linux rules: flags must be 0; once a vCPU exists the cap is EINVAL. A VM without the cap hides MTE and
    // has no MTE registers.
    let vm = ioctl(kvm, KVM_CREATE_VM, 0usize);
    if vm < 0 { return fail(n, b"CREATE_VM errno", errno() as u64); }
    if ioctl(vm, KVM_ENABLE_CAP, &capc(1) as *const EnableCap) != -1 || errno() != EINVAL { return fail(n, b"ENABLE_CAP(ARM_MTE, flags=1) (want EINVAL)", errno() as u64); }
    let run_len = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0usize);
    let Some((vcpu, _)) = vcpu_create(vm, 0, run_len as usize, true) else { return fail(n, b"vcpu create errno", errno() as u64); };
    if ioctl(vm, KVM_ENABLE_CAP, &capc(0) as *const EnableCap) != -1 || errno() != EINVAL { return fail(n, b"ENABLE_CAP(ARM_MTE) after vCPU creation (want EINVAL)", errno() as u64); }
    let Some(pfr1) = get_u64(vcpu, REG_ID_AA64PFR1) else { return fail(n, b"GET ID_AA64PFR1 errno", errno() as u64); };
    if !want(n, b"ID_AA64PFR1.MTE without the cap (want 0)", (pfr1 >> 8) & 0xf, 0) { return false; }
    let mut v = 0u64;
    if get_one(vcpu, REG_GCR_EL1, &mut v as *mut u64 as *mut u8) != -1 || errno() != ENOENT { return fail(n, b"GET GCR_EL1 without the cap (want ENOENT)", errno() as u64); }
    let mut tb = [0u8; 256];
    let nc = CopyTags { guest_ipa: 0, length: 0, addr: tb.as_mut_ptr() as u64, flags: 0, reserved: [0; 2] };
    if ioctl(vm, KVM_ARM_MTE_COPY_TAGS, &nc as *const CopyTags) != -1 || errno() != EINVAL { return fail(n, b"COPY_TAGS without the cap (want EINVAL)", errno() as u64); }
    REGBUF[0] = 512;
    if ioctl(vcpu, KVM_GET_REG_LIST, REGBUF.as_mut_ptr()) != 0 { return fail(n, b"REG_LIST (no cap) errno", errno() as u64); }
    for i in 0..REGBUF[0] as usize {
        let id = REGBUF[1 + i];
        if id == REG_GCR_EL1 || id == REG_RGSR_EL1 || id == REG_TFSR_EL1 || id == REG_TFSRE0_EL1 { return fail(n, b"MTE register listed without the cap, id", id); }
    }
    close(vcpu); close(vm);
    // (2) With the cap: a file-backed memslot is refused (Linux: not VM_MTE_ALLOWED).
    WANT_MTE = true;
    let c = setup(n, kvm, &blob::S1PTWRO_PRE);
    WANT_MTE = false;
    let Some(c) = c else { return false; };
    let Some(pfr1) = get_u64(c.vcpu, REG_ID_AA64PFR1) else { return fail(n, b"GET ID_AA64PFR1 (MTE VM) errno", errno() as u64); };
    if (pfr1 >> 8) & 0xf < 2 { return fail(n, b"ID_AA64PFR1.MTE with the cap (want >= 2)", (pfr1 >> 8) & 0xf); }
    let fd = open(b"/bin/kvmtest\0".as_ptr(), 0);
    if fd >= 0 {
        let f = mmap(null_mut(), 0x1000, 3, 2 /* MAP_PRIVATE */, fd, 0);
        if f as isize != -1 {
            let rg = MemRegion { slot: 5, flags: 0, gpa: 0x5000_0000, size: 0x1000, hva: f as u64 };
            if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != -1 || errno() != EINVAL {
                return fail(n, b"file-backed memslot on an MTE VM (want EINVAL)", errno() as u64);
            }
        }
    }
    // (3) The guest: tag a granule, matching access, tag check fault, TCO suppression, injected UNDEF sets TCO.
    let attr_ram = (1u64 << 2) | (3 << 8);
    put_desc(&c, TABLE_OFF, 0, (RAM_GPA + 0x9000) | 3);
    put_desc(&c, TABLE_OFF, 1, (RAM_GPA + 0xa000) | 3);
    put_desc(&c, 0x9000, 0x48, MMIO_GPA | 1 | (2 << 8) | (1 << 10) | (1 << 53) | (1 << 54));
    put_desc(&c, 0xa000, 0, RAM_GPA | 1 | attr_ram | (1 << 10));
    put_words(c.ram.add(0x1200), &blob::EXCMTE_VEC);
    put_words(c.ram.add(0x2000), &blob::EXCMTE);
    let tcr: u64 = 25 | (1 << 8) | (1 << 10) | (3 << 12) | (1 << 23) | (2u64 << 32) | (1u64 << 37); // 39-bit VA, TBI0
    // MAIR attr 1 = 0xf0 (Normal, Tagged); attr 0 = Device-nGnRnE
    for (r, val) in [(core_x(1), 0xf000u64), (core_x(2), tcr), (core_x(3), RAM_GPA + TABLE_OFF as u64), (core_x(5), RAM_GPA + 0x2000), (core_x(6), RAM_GPA + 0x1000)] {
        if !set_u64(c.vcpu, r, val) { return fail(n, b"set x1..x6 errno", errno() as u64); }
    }
    let Some(v) = expect_mmio(n, &c, b"ID_AA64PFR1.MTE seen by the guest", MMIO_GPA, true, 4) else { return false; };
    if v < 2 { return fail(n, b"guest ID_AA64PFR1.MTE (want >= 2)", v); }
    let Some(v) = expect_mmio(n, &c, b"matching tag access", MMIO_GPA + 4, true, 4) else { return false; };
    if !want(n, b"match report", v, 0x11) { return false; }
    let Some(v) = expect_mmio(n, &c, b"tag check fault ESR", MMIO_GPA + 8, true, 4) else { return false; };
    if !want(n, b"ESR_EL1 EC (want 0x25 data abort, same EL)", (v >> 26) & 0x3f, 0x25) { return false; }
    if !want(n, b"ESR_EL1 DFSC (want 0x11 synchronous tag check fault)", v & 0x3f, 0x11) { return false; }
    let Some(v) = expect_mmio(n, &c, b"PSTATE.TCO in the tag fault handler", MMIO_GPA + 16, true, 4) else { return false; };
    if !want(n, b"PSTATE.TCO after the tag check fault (want 1)", v, 1) { return false; }
    let Some(v) = expect_mmio(n, &c, b"TCO-suppressed mismatch", MMIO_GPA + 12, true, 4) else { return false; };
    if !want(n, b"suppressed report (a mismatched access under TCO must not fault)", v, 0x22) { return false; }
    let Some(v) = expect_mmio(n, &c, b"injected UNDEF ESR", MMIO_GPA + 8, true, 4) else { return false; };
    if !want(n, b"ESR_EL1 of the injected UNDEF (want EC=0 IL=1)", v, 0x0200_0000) { return false; }
    let Some(v) = expect_mmio(n, &c, b"PSTATE.TCO in the UNDEF handler", MMIO_GPA + 16, true, 4) else { return false; };
    if !want(n, b"PSTATE.TCO on a hypervisor-injected exception (want 1)", v, 1) { return false; }
    let Some(v) = expect_mmio(n, &c, b"done", MMIO_GPA + 20, true, 4) else { return false; };
    if !want(n, b"done report", v, 0x5a) { return false; }
    let Some(g) = get_u64(c.vcpu, REG_GCR_EL1) else { return fail(n, b"GET GCR_EL1 errno", errno() as u64); };
    if !want(n, b"GCR_EL1 written by the guest, read back through ONE_REG", g, 0x102) { return false; }
    // (4) Tags belong to the frame: unmap the tagged page from stage 2 (mm invalidate hook through mprotect)
    // and let the guest fault it back in on the SAME host frame; its tag must survive (no re-clear).
    let Some(_) = expect_mmio(n, &c, b"re-pin sync", MMIO_GPA + 24, true, 4) else { return false; };
    for prot in [1, 3] {
        if mprotect(c.ram.add(0xc000) as *mut c_void, 0x1000, prot) != 0 { return fail(n, b"mprotect errno", errno() as u64); }
    }
    let Some(v) = expect_mmio(n, &c, b"matching access after a same-frame re-pin (a tag check fault would exit at +8)", MMIO_GPA + 28, true, 4) else { return false; };
    if !want(n, b"re-pin report", v, 0x66) { return false; }
    // (4b) Tags follow a frame the host replaces: fork a child that keeps the tagged page CoW-shared, let the guest
    // write it (stage-2 write fault -> CoW break onto a new frame; Linux copy_highpage copies the tags) and access it
    // with the matching tag again. Fork-based path (not the re-pin path). The child must still see the old data.
    let mut pfd = [0 as c_int; 2];
    if pipe(pfd.as_mut_ptr()) != 0 { return fail(n, b"pipe errno", errno() as u64); }
    let Some(_) = expect_mmio(n, &c, b"CoW sync", MMIO_GPA + 32, true, 4) else { return false; };
    let pid = fork();
    if pid < 0 { return fail(n, b"fork errno", errno() as u64); }
    if pid == 0 {
        let mut b = 0u8;
        read(pfd[0], &mut b as *mut u8, 1);
        coherent(c.ram.add(0xc000));
        let v = core::ptr::read_volatile(c.ram.add(0xc000) as *const u32);
        _exit(if v == 0x77 { 0 } else { 1 });
    }
    let r = expect_mmio(n, &c, b"matching access after a host CoW break (a tag check fault would exit at +8)", MMIO_GPA + 36, true, 4);
    let b = 1u8;
    write(pfd[1], &b as *const u8, 1);
    let mut st = 0 as c_int;
    let w = waitpid(pid, &mut st, 0);
    let Some(v) = r else { return false; };
    if !want(n, b"CoW report", v, 0x88) { return false; }
    if w != pid || st != 0 { return fail(n, b"CoW child saw the guest's write (no CoW break), status", st as u64); }
    // (5) KVM_GET_REG_LIST lists the four MTE registers and they round-trip.
    REGBUF[0] = 512;
    if ioctl(c.vcpu, KVM_GET_REG_LIST, REGBUF.as_mut_ptr()) != 0 { return fail(n, b"REG_LIST (MTE VM) errno", errno() as u64); }
    let cnt = REGBUF[0] as usize;
    for r in [REG_GCR_EL1, REG_RGSR_EL1, REG_TFSR_EL1, REG_TFSRE0_EL1] {
        if !(0..cnt).any(|i| REGBUF[1 + i] == r) { return fail(n, b"MTE register missing from REG_LIST, id", r); }
        let want_v = 0x1234_0000u64 | (r & 0xff);
        if !set_u64(c.vcpu, r, want_v) { return fail(n, b"SET_ONE_REG MTE reg errno, id", r); }
        let Some(g) = get_u64(c.vcpu, r) else { return fail(n, b"GET_ONE_REG MTE reg errno, id", r); };
        if !want(n, b"MTE register round trip", g, want_v) { return false; }
    }
    // (6) KVM_ARM_MTE_COPY_TAGS: validation, round trip, partial copy, no memslot.
    let ipa = RAM_GPA + 0xe000;
    let mut tin = [0u8; 256];
    for i in 0..256 { tin[i] = ((i * 7 + 1) & 0xf) as u8; }
    let mut tout = [0xffu8; 512];
    let ct = |ipa: u64, length: u64, buf: *mut u8, flags: u64, r0: u64| CopyTags { guest_ipa: ipa, length, addr: buf as u64, flags, reserved: [r0, 0] };
    for (what, arg) in [
        (&b"flags=2 (want EINVAL)"[..], ct(ipa, 0x1000, tin.as_mut_ptr(), 2, 0)),
        (&b"reserved != 0 (want EINVAL)"[..], ct(ipa, 0x1000, tin.as_mut_ptr(), 0, 1)),
        (&b"unaligned length (want EINVAL)"[..], ct(ipa, 0x800, tin.as_mut_ptr(), 0, 0)),
        (&b"unaligned ipa (want EINVAL)"[..], ct(ipa + 16, 0x1000, tin.as_mut_ptr(), 0, 0)),
    ] {
        if ioctl(c.vm, KVM_ARM_MTE_COPY_TAGS, &arg as *const CopyTags) != -1 || errno() != EINVAL { return fail(n, what, errno() as u64); }
    }
    let a = ct(0x7000_0000, 0x1000, tin.as_mut_ptr(), 0, 0);
    if ioctl(c.vm, KVM_ARM_MTE_COPY_TAGS, &a as *const CopyTags) != -1 || errno() != EFAULT { return fail(n, b"COPY_TAGS outside a memslot (want EFAULT)", errno() as u64); }
    // never-tagged frame reads back as zeros
    let a = ct(ipa, 0x1000, tout.as_mut_ptr(), KVM_ARM_TAGS_FROM_GUEST, 0);
    let rc = ioctl(c.vm, KVM_ARM_MTE_COPY_TAGS, &a as *const CopyTags);
    if rc != 0x1000 { return fail(n, b"COPY_TAGS FROM_GUEST of an untouched page rc (want 4096)", rc as u64); }
    if tout[..256].iter().any(|&b| b != 0) { return fail(n, b"untouched page tags not zero", tout[0] as u64); }
    let a = ct(ipa, 0x1000, tin.as_mut_ptr(), 0, 0);
    let rc = ioctl(c.vm, KVM_ARM_MTE_COPY_TAGS, &a as *const CopyTags);
    if rc != 0x1000 { return fail(n, b"COPY_TAGS TO_GUEST rc (want 4096)", if rc < 0 { errno() as u64 } else { rc as u64 }); }
    tout = [0xffu8; 512];
    let a = ct(ipa, 0x1000, tout.as_mut_ptr(), KVM_ARM_TAGS_FROM_GUEST, 0);
    let rc = ioctl(c.vm, KVM_ARM_MTE_COPY_TAGS, &a as *const CopyTags);
    if rc != 0x1000 { return fail(n, b"COPY_TAGS FROM_GUEST rc (want 4096)", if rc < 0 { errno() as u64 } else { rc as u64 }); }
    for i in 0..256 { if tout[i] != tin[i] { return fail(n, b"tag round trip differs at granule", i as u64); } }
    if tout[256] != 0xff { return fail(n, b"COPY_TAGS wrote past one page of tags", tout[256] as u64); }
    // second page past the end of the 64 KiB slot: first page copied, then EFAULT -> partial count
    let mut two = [0xffu8; 512];
    let a = ct(RAM_GPA + 0xf000, 0x2000, two.as_mut_ptr(), KVM_ARM_TAGS_FROM_GUEST, 0);
    let rc = ioctl(c.vm, KVM_ARM_MTE_COPY_TAGS, &a as *const CopyTags);
    if rc != 0x1000 { return fail(n, b"COPY_TAGS across the end of the slot (want 4096 bytes done)", if rc < 0 { errno() as u64 } else { rc as u64 }); }
    pass(n, b"MTE guest: ID shows MTE, STG + matching access ok, mismatch = tag check fault (TCO set on entry), TCO suppresses, injected UNDEF sets TCO, GCR_EL1 switched, tags survive a same-frame re-pin and a host CoW break after fork; file-backed slot EINVAL; no-cap VM hides MTE; REG_LIST lists GCR/RGSR/TFSR/TFSRE0 and they round-trip; KVM_ARM_MTE_COPY_TAGS validates, round-trips and copies partially")
}

// ---- a memslot goes away while a vCPU waits for one of its pages (both architectures) -----------
static PS_STOP: AtomicU64 = AtomicU64::new(0);
static PS_BAD: AtomicU64 = AtomicU64::new(0);
/// Run the vCPU until told to stop. Without a slot the guest's access is an MMIO exit: just run on.
extern "C" fn pinslot_thread(_a: *mut c_void) -> *mut c_void {
    unsafe {
        while PS_STOP.load(SeqCst) == 0 {
            let (rc, e) = vrun(RUN_VCPU.load(SeqCst) as c_int);
            let ex = rd32(RUN_PTR.load(SeqCst) as *mut u8, 8 /* exit_reason */);
            if !(rc == 0 && ex == 6 /* KVM_EXIT_MMIO */ || rc < 0 && e == EINTR) { PS_BAD.store(1 << 32 | (e as u64) << 16 | ex as u64, SeqCst); break; }
        }
        RUN_DONE.store(1, SeqCst);
    }
    null_mut()
}
unsafe fn ps_read(p: *const u8) -> u32 { coherent(p); (p as *const u32).read_volatile() }

/// Every round gives the guest a page of a file that is not in memory, at guest address `gpa` in slot 1, and after 0 to 390 us
/// another page instead. The guest stores to `gpa` all the time, so its vCPU often is asleep until the file page has been
/// read. When the new slot is there, the stores must go to the new page, and none may reach the old one any more.
unsafe fn pin_slot(n: &[u8], vm: c_int, vcpu: c_int, run: *mut u8, gpa: u64) -> bool {
    const PASSES: usize = 5;
    const SPOTS: usize = 8;
    const STRIDE: usize = 64 * 4096; // further than the read-ahead
    let fd = open(b"/root/kvmtest.pin\0".as_ptr(), 0x242 /* O_RDWR|O_CREAT|O_TRUNC */, 0o600 as c_int);
    if fd < 0 { return skip(n, b"no file in /root"); }
    unlink(b"/root/kvmtest.pin\0".as_ptr());
    let zero = [0u8; 4096];
    for _ in 0..SPOTS * STRIDE / 4096 { if write(fd, zero.as_ptr(), 4096) != 4096 { close(fd); return skip(n, b"no room for a file of 2 MiB in /root"); } }
    let slot = |hva: *mut c_void, size: u64| ioctl(vm, KVM_SET_USER_MEMORY_REGION, &MemRegion { slot: 1, flags: 0, gpa, size, hva: hva as u64 } as *const MemRegion);
    signal(SIGUSR1, on_usr1 as *const () as usize);
    RUN_VCPU.store(vcpu as u64, SeqCst); RUN_PTR.store(run as u64, SeqCst);
    RUN_DONE.store(0, SeqCst); PS_STOP.store(0, SeqCst); PS_BAD.store(0, SeqCst);
    let mut th = 0usize;
    if pthread_create(&mut th, null(), pinslot_thread, null_mut()) != 0 { return fail(n, b"pthread_create", 0); }
    let mut why: Option<(&[u8], u64)> = None;
    let mut early = 0u64;
    'all: for pass in 0..PASSES {
        // Clean page cache out: the file's pages come from the disk again.
        fsync(fd);
        let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), 1);
        if d >= 0 { write(d, b"1".as_ptr(), 1); close(d); }
        for spot in 0..SPOTS {
            let old = mmap(null_mut(), 4096, 3, 2 /* MAP_PRIVATE */, fd, (spot * STRIDE) as i64);
            let new = mmap(null_mut(), 4096, 3, 0x22, -1, 0);
            if old as isize == -1 || new as isize == -1 { why = Some((b"mmap errno", errno() as u64)); break 'all; }
            if slot(old, 4096) != 0 { why = Some((b"slot on the file page, errno", errno() as u64)); break 'all; }
            let end = now_ns() + (pass * SPOTS + spot) as u64 * 10_000;
            while now_ns() < end { core::hint::spin_loop(); }
            if slot(old, 0) != 0 || slot(new, 4096) != 0 { why = Some((b"slot change errno", errno() as u64)); break 'all; }
            // The guest arrives at the new page and goes on storing there.
            let first = ps_read(new as *const u8);
            let t0 = now_ns();
            while ps_read(new as *const u8) == first && PS_BAD.load(SeqCst) == 0 && now_ns() - t0 < 5_000_000_000 { usleep(100); }
            if PS_BAD.load(SeqCst) != 0 { why = Some((b"KVM_RUN, errno << 16 | exit reason", PS_BAD.load(SeqCst) & 0xffff_ffff)); break 'all; }
            if ps_read(new as *const u8) == first { why = Some((b"the guest does not store to the new page, round", (pass * SPOTS + spot) as u64)); break 'all; }
            let a = ps_read(old as *const u8);
            if a == 0 { early += 1; }
            usleep(2000);
            if ps_read(old as *const u8) != a { why = Some((b"the guest still stores to the page of the old slot, round", (pass * SPOTS + spot) as u64)); break 'all; }
            if slot(new, 0) != 0 { why = Some((b"slot delete errno", errno() as u64)); break 'all; }
            munmap(old, 4096); munmap(new, 4096);
        }
    }
    PS_STOP.store(1, SeqCst);
    let mut t = 0;
    while RUN_DONE.load(SeqCst) == 0 && t < 3000 { pthread_kill(th, SIGUSR1); usleep(1000); t += 1; }
    if RUN_DONE.load(SeqCst) == 0 { return fail(n, b"KVM_RUN does not come back", 0); }
    pthread_join(th, null_mut());
    close(fd);
    if let Some((w, v)) = why { return fail(n, w, v); }
    // The change after 0 us is always the first: at least that one.
    if early == 0 { return fail(n, b"the guest had the file page before every change: nothing was tested", 0); }
    Line::new().s(b"KVMTEST ").s(n).s(b" PASS 40 slot changes while a vCPU faults, in ").d(early).s(b" of them the old page had not come yet").flush(); PASS += 1;
    true
}

unsafe fn ph_pinslot() -> bool {
    let n = b"pinslot";
    let kvm = open_kvm();
    if kvm < 0 { return fail(n, b"open errno", errno() as u64); }
    let Some(c) = setup(n, kvm, &blob::COUNTER) else { return false; };
    // Slot 0 ends before the page the guest counts in: that one is slot 1's.
    for size in [0, 0x1000] {
        let rg = MemRegion { slot: 0, flags: 0, gpa: RAM_GPA, size, hva: c.ram as u64 };
        if ioctl(c.vm, KVM_SET_USER_MEMORY_REGION, &rg as *const MemRegion) != 0 { return fail(n, b"slot 0 errno", errno() as u64); }
    }
    pin_slot(n, c.vm, c.vcpu, c.run, RAM_GPA + 0x1000)
}

// ---- driver -----------------------------------------------------------------------------------
const PHASES: [(&[u8], unsafe fn() -> bool); 43] = [
    (b"open", ph_open), (b"caps", ph_caps), (b"memslot", ph_memslot), (b"pinslot", ph_pinslot), (b"regs", ph_regs), (b"reglist", ph_reglist),
    (b"mmio", ph_mmio), (b"psci", ph_psci), (b"wfi", ph_wfi), (b"sysoff", ph_sysoff),
    (b"immexit", ph_immexit), (b"sigkick", ph_sigkick), (b"smp", ph_smp),
    (b"vgicv2", ph_vgicv2), (b"sigstress", ph_sigstress), (b"unmap", ph_unmap), (b"forkvm", ph_forkvm), (b"irqfd", ph_irqfd), (b"its", ph_its), (b"itssave", ph_itssave), (b"itsinv", ph_itsinv), (b"itstrans", ph_itstrans), (b"itsstress", ph_itsstress),
    (b"excundef", ph_excundef), (b"excifetch", ph_excifetch),
    (b"dirtylog", ph_dirtylog), (b"dirtyupg", ph_dirtyupg), (b"dirtyring", ph_dirtyring), (b"dirtyringits", ph_dirtyringits),
    (b"vtimerimask", ph_vtimerimask), (b"vtimerrun", ph_vtimerrun), (b"vmid", ph_vmid), (b"sgi1r", ph_sgi1r), (b"s1ptwaf", ph_s1ptwaf), (b"s1ptwro", ph_s1ptwro),
    (b"s1ptwhd", ph_s1ptwhd), (b"asidvcpu", ph_asidvcpu), (b"hostregs", ph_hostregs), (b"vcpulate", ph_vcpulate), (b"setway", ph_setway),
    (b"excmte", ph_excmte), (b"mteslots", ph_mteslots),
    (b"exitbench", ph_exitbench),
];

unsafe fn cstr_eq(p: *const u8, s: &[u8]) -> bool {
    for (i, &c) in s.iter().enumerate() { if *p.add(i) != c { return false; } }
    *p.add(s.len()) == 0
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let summary = |code: i32| -> i32 {
        Line::new().s(b"KVMTEST summary pass=").d(PASS as u64).s(b" fail=").d(FAIL as u64).s(b" skip=").d(SKIP as u64).flush();
        code
    };
    let first = if argc > 1 && cstr_eq(*argv.add(1), b"-s") { 2 } else { 1 };
    STRICT = first == 2;
    let probe = open_kvm();
    if cfg!(not(any(target_arch = "aarch64", target_arch = "x86_64"))) || probe < 0 {
        skip(b"all", if probe < 0 { b"no /dev/kvm" } else { b"unsupported architecture" });
        return summary((FAIL != 0) as i32);
    }
    close(probe);
    signal(SIGALRM, on_alarm as *const () as usize);
    let all = argc <= first || cstr_eq(*argv.add(first as usize), b"all");
    let mut ran = false;
    for (name, f) in phases().iter() {
        let selected = all || (first as usize..argc as usize).any(|i| cstr_eq(*argv.add(i), name));
        if !selected { continue; }
        ran = true;
        CUR = name;
        // Named before it starts: a phase that takes the kernel down says which one it was.
        Line::new().s(b"KVMTEST ").s(name).s(b" START").flush();
        alarm(PHASE_TIMEOUT_S);
        f();
        alarm(0);
    }
    if !ran { fail(b"args", b"no known phase selected", 0); }
    summary(if FAIL == 0 { 0 } else { 1 })
}
