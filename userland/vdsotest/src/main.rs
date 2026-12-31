//! vdsotest — the vDSO time fast path (kernel/src/vdso.rs).
//!
//! Finds the vDSO through AT_SYSINFO_EHDR and walks its ELF image itself (so it
//! tests the kernel's image, not a libc's lookup), then checks:
//!   * the image exports the Linux time symbols;
//!   * vDSO time against the raw syscall, for every clock, bracketed in time;
//!   * gettimeofday / time / clock_getres agree with the syscalls;
//!   * getcpu (x86_64) names the CPU the thread is pinned to;
//!   * monotonicity across threads (and so CPUs): a reading taken after another
//!     thread published its own must not be earlier;
//!   * CLOCK_REALTIME follows settimeofday and clock_settime;
//!   * the fallback: CPU-time clocks and bad clock ids go to the syscall;
//!   * fork and exec keep the mapping; the data page is read-only for the process.
//! It prints whether the fast path was active (`vdso.tsc=0` forces the fallback;
//! every check must hold either way) and the cost per call.
//!
//! `vdsotest watch [seconds]` (default 60) does nothing but read CLOCK_MONOTONIC, by turns through the vDSO and
//! the syscall, on one CPU after the other. It is for the time in which something happens to the machine below:
//! a VM saved and restored or moved to another host. Fails if a reading is earlier than the one before it.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;

use core::ffi::c_void;
use core::sync::atomic::{AtomicU64, AtomicI32, Ordering};

#[cfg(target_arch = "x86_64")]
mod nr { pub const CGT: i64 = 228; pub const CGR: i64 = 229;
         pub const CLOCK_SETTIME: i64 = 227; pub const SETTOD: i64 = 164; }
#[cfg(target_arch = "aarch64")]
mod nr { pub const CGT: i64 = 113; pub const CGR: i64 = 114;
         pub const CLOCK_SETTIME: i64 = 112; pub const SETTOD: i64 = 170; }

#[cfg(target_arch = "x86_64")] const WRITE: i64 = 1;
#[cfg(target_arch = "aarch64")] const WRITE: i64 = 64;
#[cfg(target_arch = "x86_64")] const MPROTECT: i64 = 10;
#[cfg(target_arch = "aarch64")] const MPROTECT: i64 = 226;
#[cfg(target_arch = "x86_64")] const MREMAP: i64 = 25;
#[cfg(target_arch = "aarch64")] const MREMAP: i64 = 216;
#[cfg(target_arch = "x86_64")] const NANOSLEEP: i64 = 35;
#[cfg(target_arch = "aarch64")] const NANOSLEEP: i64 = 101;
#[cfg(target_arch = "x86_64")] const SETAFF: i64 = 203;
#[cfg(target_arch = "aarch64")] const SETAFF: i64 = 122;
#[repr(C)] #[derive(Clone, Copy, Default)]
struct Ts { sec: i64, nsec: i64 }
#[repr(C)] #[derive(Clone, Copy, Default)]
struct Tv { sec: i64, usec: i64 }

extern "C" {
    fn getauxval(t: u64) -> u64;
    fn puts(s: *const u8) -> i32;
    fn exit(c: i32) -> !;
    fn _exit(c: i32) -> !;
    fn fork() -> i32;
    fn waitpid(p: i32, st: *mut i32, o: i32) -> i32;
    fn execv(path: *const u8, argv: *const *const u8) -> i32;
    fn pthread_create(t: *mut *mut c_void, a: *const c_void, f: extern "C" fn(*mut c_void) -> *mut c_void, arg: *mut c_void) -> i32;
    fn pthread_join(t: *mut c_void, r: *mut *mut c_void) -> i32;
}

fn out(s: &str) {
    unsafe { rt::raw_syscall(WRITE, [1, s.as_ptr() as i64, s.len() as i64, 0, 0, 0]); }
}
fn num(mut v: u64, buf: &mut [u8; 24]) -> &str {
    let mut i = 24;
    if v == 0 { i -= 1; buf[i] = b'0'; }
    while v > 0 { i -= 1; buf[i] = b'0' + (v % 10) as u8; v /= 10; }
    core::str::from_utf8(&buf[i..]).unwrap()
}
fn outn(label: &str, v: u64) { let mut b = [0u8; 24]; out(label); out(num(v, &mut b)); out("\n"); }
fn check(name: &str, ok: bool) -> bool { out(name); out(if ok { ": PASS\n" } else { ": FAIL\n" }); ok }

type CgtFn = unsafe extern "C" fn(i32, *mut Ts) -> i32;
type GtodFn = unsafe extern "C" fn(*mut Tv, *mut c_void) -> i32;
type TimeFn = unsafe extern "C" fn(*mut i64) -> i64;
type CgrFn = unsafe extern "C" fn(i32, *mut Ts) -> i32;

struct Vdso { base: usize, cgt: CgtFn, gtod: GtodFn, time: Option<TimeFn>, cgr: CgrFn }

unsafe fn rd<T: Copy>(a: usize) -> T { core::ptr::read_unaligned(a as *const T) }

/// Look a symbol up the way a libc does: PT_DYNAMIC -> DT_HASH/SYMTAB/STRTAB.
unsafe fn lookup(base: usize, name: &[u8]) -> Option<usize> {
    let phoff: u64 = rd(base + 32);
    let phnum: u16 = rd(base + 56);
    let mut dynp = 0usize;
    for i in 0..phnum as usize {
        let ph = base + phoff as usize + i * 56;
        if rd::<u32>(ph) == 2 { dynp = base + rd::<u64>(ph + 8) as usize; }
    }
    if dynp == 0 { return None; }
    let (mut hash, mut sym, mut strt) = (0usize, 0usize, 0usize);
    let mut d = dynp;
    loop {
        let tag: u64 = rd(d); let val: u64 = rd(d + 8);
        match tag { 0 => break, 4 => hash = base + val as usize, 5 => strt = base + val as usize, 6 => sym = base + val as usize, _ => {} }
        d += 16;
    }
    if hash == 0 || sym == 0 || strt == 0 { return None; }
    let nbucket: u32 = rd(hash);
    let nchain: u32 = rd(hash + 4);
    let _ = nbucket;
    for i in 1..nchain as usize {
        let s = sym + i * 24;
        let no: u32 = rd(s);
        let p = strt + no as usize;
        let mut k = 0;
        while k < name.len() && rd::<u8>(p + k) == name[k] { k += 1; }
        if k == name.len() && rd::<u8>(p + k) == 0 { return Some(base + rd::<u64>(s + 8) as usize); }
    }
    None
}

unsafe fn load_vdso() -> Option<Vdso> {
    let base = getauxval(33) as usize;
    if base == 0 { return None; }
    if rd::<u32>(base) != 0x464c457f { return None; }
    #[cfg(target_arch = "x86_64")] let (a, b, c, e) = (&b"__vdso_clock_gettime"[..], &b"__vdso_gettimeofday"[..], &b"__vdso_time"[..], &b"__vdso_clock_getres"[..]);
    #[cfg(target_arch = "aarch64")] let (a, b, c, e) = (&b"__kernel_clock_gettime"[..], &b"__kernel_gettimeofday"[..], &b""[..], &b"__kernel_clock_getres"[..]);
    let cgt = lookup(base, a)?; let gtod = lookup(base, b)?; let cgr = lookup(base, e)?;
    let time = if c.is_empty() { None } else { Some(core::mem::transmute::<usize, TimeFn>(lookup(base, c)?)) };
    Some(Vdso { base, cgt: core::mem::transmute(cgt), gtod: core::mem::transmute(gtod), time, cgr: core::mem::transmute(cgr) })
}

unsafe fn sys_cgt(clk: i32, t: &mut Ts) -> i64 { rt::raw_syscall(nr::CGT, [clk as i64, t as *mut Ts as i64, 0, 0, 0, 0]) }
fn ns(t: &Ts) -> i128 { t.sec as i128 * 1_000_000_000 + t.nsec as i128 }

static VD: AtomicU64 = AtomicU64::new(0);
fn vd() -> &'static Vdso { unsafe { &*(VD.load(Ordering::Relaxed) as *const Vdso) } }

unsafe fn test_symbols() -> bool { check("vdso_symbols", VD.load(Ordering::Relaxed) != 0) }

fn elf_hash(s: &[u8]) -> u32 {
    let mut h = 0u32;
    for &c in s { h = (h << 4).wrapping_add(c as u32); let g = h & 0xf000_0000; if g != 0 { h ^= g >> 24; } h &= !g; }
    h
}

/// rustix (cosmic-comp and most Rust programs) panics at its first clock call when the x86_64 vDSO
/// has no `__vdso_getcpu`. arm64 has no such symbol, there or on Linux.
#[cfg(target_arch = "x86_64")]
unsafe fn test_getcpu() -> bool {
    type GetcpuFn = unsafe extern "C" fn(*mut u32, *mut u32, *mut c_void) -> i32;
    let Some(f) = lookup(vd().base, b"__vdso_getcpu") else { return check("vdso_getcpu", false) };
    let f: GetcpuFn = core::mem::transmute(f);
    let mut ok = true;
    for cpu in 0..4u32 {
        let m = 1u64 << cpu;
        if rt::raw_syscall(SETAFF, [0, 8, &m as *const u64 as i64, 0, 0, 0]) != 0 { ok &= cpu != 0; break; }
        let (mut c, mut n) = (99u32, 99u32);
        ok &= f(&mut c, &mut n, core::ptr::null_mut()) == 0 && c == cpu && n == 0;
        ok &= f(core::ptr::null_mut(), core::ptr::null_mut(), core::ptr::null_mut()) == 0;
    }
    let all = !0u64;
    rt::raw_syscall(SETAFF, [0, 8, &all as *const u64 as i64, 0, 0, 0]);
    check("vdso_getcpu", ok)
}

/// The lookup by version, as the Go runtime (runtime/vdso_linux.go) and rustix do it: DT_VERSYM/DT_VERDEF
/// must exist, the version LINUX_2.6 (x86_64) / LINUX_2.6.39 (arm64) must be found in verdef by name and
/// hash, and the symbol's versym must name it. A vDSO without these crashed every Go binary (podman).
unsafe fn test_versions(name: &str, symn: &[u8]) -> bool {
    let base = vd().base;
    #[cfg(target_arch = "x86_64")] let ver = &b"LINUX_2.6"[..];
    #[cfg(target_arch = "aarch64")] let ver = &b"LINUX_2.6.39"[..];
    let phoff: u64 = rd(base + 32);
    let mut dynp = 0usize;
    for i in 0..rd::<u16>(base + 56) as usize {
        let ph = base + phoff as usize + i * 56;
        if rd::<u32>(ph) == 2 { dynp = base + rd::<u64>(ph + 8) as usize; }
    }
    let (mut hash, mut sym, mut strt, mut vsym, mut vdef) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut d = dynp;
    while dynp != 0 {
        let tag: u64 = rd(d); let val: u64 = rd(d + 8);
        match tag { 0 => break, 4 => hash = base + val as usize, 5 => strt = base + val as usize, 6 => sym = base + val as usize,
                    0x6fff_fff0 => vsym = base + val as usize, 0x6fff_fffc => vdef = base + val as usize, _ => {} }
        d += 16;
    }
    let mut ok = hash != 0 && sym != 0 && strt != 0 && vsym != 0 && vdef != 0;
    let mut want = 0u16;
    if ok {
        let mut v = vdef;
        loop {
            let flags: u16 = rd(v + 2); let ndx: u16 = rd(v + 4); let h: u32 = rd(v + 8);
            let aux = v + rd::<u32>(v + 12) as usize;
            let np = strt + rd::<u32>(aux) as usize;
            let mut k = 0; while k < ver.len() && rd::<u8>(np + k) == ver[k] { k += 1; }
            if flags & 1 == 0 && h == elf_hash(ver) && k == ver.len() && rd::<u8>(np + k) == 0 { want = ndx; break; }
            let nx: u32 = rd(v + 16);
            if nx == 0 { break; }
            v += nx as usize;
        }
        ok = want != 0;
    }
    if ok {
        ok = false;
        for i in 1..rd::<u32>(hash + 4) as usize {
            let np = strt + rd::<u32>(sym + i * 24) as usize;
            let mut k = 0; while k < symn.len() && rd::<u8>(np + k) == symn[k] { k += 1; }
            if k == symn.len() && rd::<u8>(np + k) == 0 { ok = rd::<u16>(vsym + i * 2) & 0x7fff == want; break; }
        }
    }
    check(name, ok)
}

unsafe fn fast_path_on() -> bool { rd::<u32>(vd().base - 4096 + 4) & 1 != 0 }

/// vDSO against syscall for each clock: sys-before <= vdso <= sys-after for the
/// monotonic ones (a vDSO reading is the same clock, not a lookalike), and
/// within 50 ms for realtime.
unsafe fn test_crosscheck() -> bool {
    let v = vd();
    let mut ok = true;
    for &clk in &[0i32, 1, 4, 5, 6, 7] {
        for _ in 0..200 {
            let (mut a, mut b, mut c) = (Ts::default(), Ts::default(), Ts::default());
            if sys_cgt(clk, &mut a) != 0 { ok = false; break; }
            if (v.cgt)(clk, &mut b) != 0 { ok = false; break; }
            if sys_cgt(clk, &mut c) != 0 { ok = false; break; }
            if !(ns(&a) <= ns(&b) && ns(&b) <= ns(&c)) { ok = false; }
            if b.nsec < 0 || b.nsec >= 1_000_000_000 { ok = false; }
        }
    }
    check("vdso_vs_syscall_all_clocks", ok)
}

unsafe fn test_gtod_time_getres() -> bool {
    let v = vd();
    let mut ok = true;
    for _ in 0..200 {
        let (mut a, mut c) = (Ts::default(), Ts::default());
        let mut tv = Tv::default();
        sys_cgt(0, &mut a);
        if (v.gtod)(&mut tv, core::ptr::null_mut()) != 0 { ok = false; }
        sys_cgt(0, &mut c);
        let t = tv.sec as i128 * 1_000_000_000 + tv.usec as i128 * 1000;
        // microsecond truncation: allow one us of slack below
        if !(ns(&a) - 1000 <= t && t <= ns(&c)) { ok = false; }
        if tv.usec < 0 || tv.usec >= 1_000_000 { ok = false; }
        if let Some(tf) = v.time {
            let mut slot = 0i64;
            let r = tf(&mut slot);
            if r != slot || r < a.sec - 0 || r > c.sec + 1 { ok = false; }
            if tf(core::ptr::null_mut()) < a.sec { ok = false; }
        }
    }
    // clock_getres through the vDSO equals the syscall's
    let (mut r1, mut r2) = (Ts { sec: 9, nsec: 9 }, Ts { sec: 9, nsec: 9 });
    let a = (v.cgr)(1, &mut r1);
    let b = rt::raw_syscall(nr::CGR, [1, &mut r2 as *mut Ts as i64, 0, 0, 0, 0]);
    if a != 0 || b != 0 || r1.sec != r2.sec || r1.nsec != r2.nsec || r1.nsec < 1 { ok = false; }
    if (v.cgr)(1, core::ptr::null_mut()) != 0 { ok = false; }
    check("vdso_gettimeofday_time_getres", ok)
}

unsafe fn test_fallback_clocks() -> bool {
    let v = vd();
    let mut t = Ts::default();
    let mut ok = true;
    // CPU-time clocks are not vDSO clocks: the call must reach the syscall and succeed.
    if (v.cgt)(2, &mut t) != 0 || t.sec < 0 { ok = false; }
    if (v.cgt)(3, &mut t) != 0 || t.sec < 0 { ok = false; }
    // Unknown ids: -EINVAL straight from the syscall.
    if (v.cgt)(99, &mut t) != -22 { ok = false; }
    if (v.cgt)(-1, &mut t) != -22 { ok = false; }
    check("vdso_fallback_clocks", ok)
}

static LAST: AtomicU64 = AtomicU64::new(0);
static BAD: AtomicI32 = AtomicI32::new(0);
static WORST: AtomicU64 = AtomicU64::new(0);
/// Allowed backwards step between readings on different CPUs: none. Every
/// clock source must be one timeline across CPUs: aligned TSCs (KVM pvclock
/// reference or invariant TSC, smp.rs/pvclock.rs) read from user mode, or the
/// syscall path with its global last-value clamp (timer.rs `MONO_CLAMP`).
const SKEW_TOL: u64 = 0;
static TOL: AtomicU64 = AtomicU64::new(SKEW_TOL);
static PIN: AtomicI32 = AtomicI32::new(0);
static GO: AtomicI32 = AtomicI32::new(0);

extern "C" fn mono_worker(arg: *mut c_void) -> *mut c_void {
    let clk = arg as usize as i32;
    let v = vd();
    while GO.load(Ordering::Acquire) == 0 { core::hint::spin_loop(); }
    let tol = TOL.load(Ordering::Relaxed);
    if PIN.load(Ordering::Relaxed) != 0 { let m = 1u64; unsafe { rt::raw_syscall(SETAFF, [0, 8, &m as *const u64 as i64, 0, 0, 0]); } }
    let mut mine = 0u64;
    for _ in 0..300_000 {
        let seen = LAST.load(Ordering::SeqCst);
        let mut t = Ts::default();
        unsafe { (v.cgt)(clk, &mut t); }
        let n = ns(&t) as u64;
        if n + tol < seen || n + tol < mine { BAD.fetch_add(1, Ordering::Relaxed); WORST.fetch_max(seen.max(mine) - n, Ordering::Relaxed); }
        mine = n;
        LAST.fetch_max(n, Ordering::SeqCst);
    }
    core::ptr::null_mut()
}

unsafe fn test_monotonic_threads(pinned: bool) -> bool {
    let mut ok = true;
    PIN.store(pinned as i32, Ordering::Relaxed);
    TOL.store(SKEW_TOL, Ordering::Relaxed);
    for &clk in &[1usize, 7, 0] {
        BAD.store(0, Ordering::Relaxed); GO.store(0, Ordering::Relaxed); LAST.store(0, Ordering::Relaxed);
        let mut th = [core::ptr::null_mut::<c_void>(); 4];
        for t in th.iter_mut() {
            if pthread_create(t, core::ptr::null(), mono_worker, clk as *mut c_void) != 0 { return check("vdso_monotonic_threads", false); }
        }
        GO.store(1, Ordering::Release);
        for t in th { pthread_join(t, core::ptr::null_mut()); }
        if BAD.load(Ordering::Relaxed) != 0 { ok = false; outn("  backwards readings: ", BAD.load(Ordering::Relaxed) as u64); outn("  worst ns behind: ", WORST.load(Ordering::Relaxed)); }
    }
    check(if pinned { "vdso_monotonic_threads_one_cpu" } else { "vdso_monotonic_threads_cross_cpu" }, ok)
}

#[cfg(target_arch = "x86_64")]
fn raw_clock() -> u64 { unsafe { core::arch::x86_64::_rdtsc() } }
#[cfg(target_arch = "aarch64")]
fn raw_clock() -> u64 { let mut t = Ts::default(); unsafe { (vd().cgt)(1, &mut t); } ns(&t) as u64 }

static PP_REQ: AtomicU64 = AtomicU64::new(0);
static PP_RESP: AtomicU64 = AtomicU64::new(0);
static PP_TB: AtomicU64 = AtomicU64::new(0);

extern "C" fn pp_worker(arg: *mut c_void) -> *mut c_void {
    let cpu = arg as usize as u32;
    let m = 1u64 << cpu;
    unsafe { rt::raw_syscall(SETAFF, [0, 8, &m as *const u64 as i64, 0, 0, 0]); }
    for i in 1..=2000u64 {
        while PP_REQ.load(Ordering::Acquire) != i { core::hint::spin_loop(); }
        PP_TB.store(raw_clock(), Ordering::Relaxed);
        PP_RESP.store(i, Ordering::Release);
    }
    core::ptr::null_mut()
}

/// Offset of each CPU's view of CLOCK_MONOTONIC from CPU 0's, by ping-pong
/// (smallest round trip wins). With synchronised TSCs it is within the round
/// trip's uncertainty (well under a microsecond).
unsafe fn test_cpu_offsets() -> bool {
    let m0 = 1u64;
    rt::raw_syscall(SETAFF, [0, 8, &m0 as *const u64 as i64, 0, 0, 0]);
    let mut ok = true;
    for cpu in 1..4u32 {
        let probe = 1u64 << cpu;
        if rt::raw_syscall(SETAFF, [0, 8, &probe as *const u64 as i64, 0, 0, 0]) != 0 { break; }
        rt::raw_syscall(SETAFF, [0, 8, &m0 as *const u64 as i64, 0, 0, 0]);
        PP_REQ.store(0, Ordering::SeqCst); PP_RESP.store(0, Ordering::SeqCst);
        let mut th = core::ptr::null_mut::<c_void>();
        if pthread_create(&mut th, core::ptr::null(), pp_worker, cpu as usize as *mut c_void) != 0 { ok = false; break; }
        let (mut best, mut off) = (u64::MAX, 0i64);
        for i in 1..=2000u64 {
            let t0 = raw_clock();
            PP_REQ.store(i, Ordering::Release);
            while PP_RESP.load(Ordering::Acquire) != i { core::hint::spin_loop(); }
            let t1 = raw_clock();
            let rtt = t1 - t0;
            if rtt < best { best = rtt; off = PP_TB.load(Ordering::Relaxed) as i64 - ((t0 + t1) / 2) as i64; }
        }
        pthread_join(th, core::ptr::null_mut());
        let mut b = [0u8; 24];
        out("  cpu "); out(num(cpu as u64, &mut b));
        out(if off < 0 { " offset -" } else { " offset +" });
        let mut b = [0u8; 24]; out(num(off.unsigned_abs(), &mut b));
        let mut b = [0u8; 24]; out(" units, best rtt "); out(num(best, &mut b)); out(" units\n");
        if off.unsigned_abs() > best / 2 + 100_000 { ok = false; }
    }
    let all = !0u64;
    rt::raw_syscall(SETAFF, [0, 8, &all as *const u64 as i64, 0, 0, 0]);
    check("vdso_cpu_clock_offsets", ok)
}

unsafe fn test_realtime_step() -> bool {
    let v = vd();
    let mut ok = true;
    let mut save = Ts::default();
    sys_cgt(0, &mut save);
    // settimeofday forward by 1000 s
    let target = Tv { sec: save.sec + 1000, usec: 0 };
    if rt::raw_syscall(nr::SETTOD, [&target as *const Tv as i64, 0, 0, 0, 0, 0]) != 0 {
        out("  settimeofday refused (not root?)\n");
        return check("vdso_realtime_settimeofday", false);
    }
    let mut t = Ts::default();
    (v.cgt)(0, &mut t);
    let d = ns(&t) - target.sec as i128 * 1_000_000_000;
    if !(0..500_000_000).contains(&d) { ok = false; outn("  step error ns: ", d.unsigned_abs() as u64); }
    // and the monotonic clock did not move with it
    let (mut m1, mut m2) = (Ts::default(), Ts::default());
    (v.cgt)(1, &mut m1); sys_cgt(1, &mut m2);
    if ns(&m2) - ns(&m1) > 500_000_000 || ns(&m2) < ns(&m1) { ok = false; }
    // clock_settime backwards by 3000 s from the stepped value
    let back = Ts { sec: save.sec - 2000, nsec: 5 };
    if rt::raw_syscall(nr::CLOCK_SETTIME, [0, &back as *const Ts as i64, 0, 0, 0, 0]) != 0 { ok = false; }
    (v.cgt)(0, &mut t);
    let d = ns(&t) - ns(&back);
    if !(0..500_000_000).contains(&d) { ok = false; }
    let mut tv = Tv::default();
    (v.gtod)(&mut tv, core::ptr::null_mut());
    if (tv.sec - back.sec).abs() > 1 { ok = false; }
    if let Some(tf) = v.time { if (tf(core::ptr::null_mut()) - back.sec).abs() > 1 { ok = false; } }
    // restore (monotonic-elapsed since save is tiny)
    let mut now_m = Ts::default(); sys_cgt(1, &mut now_m);
    let restore = Ts { sec: save.sec + 1, nsec: 0 };
    rt::raw_syscall(nr::CLOCK_SETTIME, [0, &restore as *const Ts as i64, 0, 0, 0, 0]);
    check("vdso_realtime_settimeofday", ok)
}

unsafe fn test_fork_exec() -> bool {
    let v = vd();
    let pid = fork();
    if pid == 0 {
        let (mut a, mut b) = (Ts::default(), Ts::default());
        sys_cgt(1, &mut a);
        let r = (v.cgt)(1, &mut b);
        _exit(if r == 0 && ns(&b) >= ns(&a) { 0 } else { 1 });
    }
    let mut st = 0; waitpid(pid, &mut st, 0);
    let ok_fork = st == 0;
    let pid = fork();
    if pid == 0 {
        let a0 = b"/bin/vdsotest\0".as_ptr();
        let a1 = b"child\0".as_ptr();
        let argv = [a0, a1, core::ptr::null()];
        execv(a0, argv.as_ptr());
        _exit(99);
    }
    let mut st2 = 0; waitpid(pid, &mut st2, 0);
    check("vdso_fork_exec", ok_fork && st2 == 0)
}

unsafe fn test_vvar_readonly() -> bool {
    let v = vd();
    let pid = fork();
    if pid == 0 {
        core::ptr::write_volatile((v.base - 4096 + 16) as *mut u64, 0);
        _exit(0);
    }
    let mut st = 0; waitpid(pid, &mut st, 0);
    let killed = st & 0x7f == 11;
    // the page must be intact for us too
    let mut a = Ts::default();
    let alive = (v.cgt)(1, &mut a) == 0 && a.sec >= 0;
    check("vdso_vvar_readonly", killed && alive)
}

/// Both pages keep their rights, also in a child and after a move.
unsafe fn test_rights() -> bool {
    const EACCES: i64 = -13;
    let v = vd();
    let (data, image) = ((v.base - 4096) as i64, v.base as i64);
    let refused = || [(data, 4096), (image, 4096), (data, 8192)].iter().all(|&(a, n)|
        rt::raw_syscall(MPROTECT, [a, n, 3, 0, 0, 0]) == EACCES && rt::raw_syscall(MPROTECT, [a, n, 2, 0, 0, 0]) == EACCES);
    let mut ok = refused();
    let pid = fork();
    if pid == 0 {
        let kept = refused();
        let to = rt::raw_syscall(MREMAP, [data, 4096, 4096, 1 | 4, 0, 0]); // MAYMOVE|DONTUNMAP: private memory only
        let to = if to < 0 && to > -4096 { rt::raw_syscall(MREMAP, [data, 4096, 4096, 1 | 2, 0x5000_0000, 0]) } else { to };
        let moved = to < 0 && to > -4096 || rt::raw_syscall(MPROTECT, [to, 4096, 3, 0, 0, 0]) == EACCES;
        _exit(if kept && moved { 0 } else { 1 });
    }
    let mut st = 1; waitpid(pid, &mut st, 0);
    ok &= st == 0;
    // Less than the full rights and back again is the process's own affair.
    ok &= rt::raw_syscall(MPROTECT, [image, 4096, 1, 0, 0, 0]) == 0 && rt::raw_syscall(MPROTECT, [image, 4096, 5, 0, 0, 0]) == 0;
    let mut a = Ts::default();
    check("vdso_rights", ok && (v.cgt)(1, &mut a) == 0)
}

/// Cost per clock_gettime in tenths of a nanosecond, best of five runs.
unsafe fn cost(n: u64, get: impl Fn(&mut Ts)) -> u64 {
    let mut best = u64::MAX;
    for _ in 0..5 {
        let (mut a, mut b, mut t) = (Ts::default(), Ts::default(), Ts::default());
        sys_cgt(4, &mut a);
        for _ in 0..n { get(&mut t); }
        sys_cgt(4, &mut b);
        best = best.min((ns(&b) - ns(&a)) as u64 * 10 / n);
    }
    best
}

/// One line with the clocks' cost. The syscalls of MONOTONIC and MONOTONIC_RAW
/// differ in the kernel's reading only: `monotonic_ns` against the raw one.
unsafe fn bench_line() {
    let v = vd();
    let costs = [
        ("vdso_mono=", cost(40_000, |t| { (v.cgt)(1, t); })),
        (" vdso_real=", cost(40_000, |t| { (v.cgt)(0, t); })),
        (" vdso_raw=", cost(40_000, |t| { (v.cgt)(4, t); })),
        (" sys_mono=", cost(10_000, |t| { sys_cgt(1, t); })),
        (" sys_raw=", cost(10_000, |t| { sys_cgt(4, t); })),
    ];
    out("  CLOCKCOST ns:");
    for (i, (name, c)) in costs.iter().enumerate() {
        if i == 0 { out(" "); }
        let mut b = [0u8; 24];
        out(name); out(num(c / 10, &mut b));
        let mut b = [0u8; 24];
        out("."); out(num(c % 10, &mut b));
    }
    out("\n");
}

unsafe fn bench() {
    bench_line();
    let v = vd();
    let mut t = Ts::default();
    let n = 200_000u64;
    let (mut a, mut b) = (Ts::default(), Ts::default());
    sys_cgt(1, &mut a);
    for _ in 0..n { (v.cgt)(1, &mut t); }
    sys_cgt(1, &mut b);
    let vd_ns = (ns(&b) - ns(&a)) as u64 / n;
    sys_cgt(1, &mut a);
    for _ in 0..n / 4 { sys_cgt(1, &mut t); }
    sys_cgt(1, &mut b);
    let sc_ns = (ns(&b) - ns(&a)) as u64 / (n / 4);
    outn("  clock_gettime(MONOTONIC) via vdso, ns/call: ", vd_ns);
    outn("  clock_gettime(MONOTONIC) via syscall, ns/call: ", sc_ns);
}

/// The thread reads both ways into the same clock, so every reading must be at least the one before it, on
/// whatever CPU either was taken. A move of the machine shows as one long gap.
unsafe fn watch(secs: u64) -> i32 {
    let mut allowed = [0u64; 16];
    let len = rt::raw_syscall(SETAFF + 1, [0, 128, allowed.as_mut_ptr() as i64, 0, 0, 0]);
    if len <= 0 { return !check("watch: sched_getaffinity", false) as i32; }
    let has = |c: usize| allowed[c / 64] >> (c % 64) & 1 != 0;
    let ncpu = (0..1024).filter(|&c| has(c)).count();
    outn("watch: CPUs ", ncpu as u64);
    let mut fast = fast_path_on();
    out(if fast { "watch: 0 s: fast path ON\n" } else { "watch: 0 s: fast path OFF\n" });
    let mut t = Ts::default();
    sys_cgt(1, &mut t);
    let start = ns(&t);
    let (mut last, mut back, mut worst, mut gap, mut gap_at, mut reads, mut cpu) = (start, 0u64, 0i128, 0i128, 0i128, 0u64, 0usize);
    while last - start < secs as i128 * 1_000_000_000 {
        cpu = (cpu + 1..cpu + 1025).map(|c| c % 1024).find(|&c| has(c)).unwrap_or(0);
        let mut one = [0u64; 16];
        one[cpu / 64] = 1 << (cpu % 64);
        rt::raw_syscall(SETAFF, [0, 128, one.as_ptr() as i64, 0, 0, 0]);
        for i in 0..64 {
            let r = if i & 1 == 0 { (vd().cgt)(1, &mut t) as i64 } else { sys_cgt(1, &mut t) };
            if r != 0 { check("watch: clock_gettime", false); return 1; }
            let d = ns(&t) - last;
            if d < 0 { back += 1; worst = worst.max(-d); }
            if d > gap { gap = d; gap_at = last - start; }
            last = ns(&t);
            reads += 1;
        }
        if fast_path_on() != fast {
            fast = !fast;
            outn(if fast { "watch: fast path ON after ms " } else { "watch: fast path OFF after ms " }, ((last - start) / 1_000_000) as u64);
        }
    }
    outn("watch: reads ", reads);
    outn("watch: longest gap us ", (gap / 1000) as u64);
    outn("watch: longest gap after ms ", (gap_at / 1_000_000) as u64);
    outn("watch: readings that went back ", back);
    if back != 0 { outn("watch: worst step back ns ", worst as u64); }
    !check("vdso_watch", back == 0) as i32
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let a1 = if argc > 1 { *(*argv.add(1)) } else { 0 };
    let l = load_vdso();
    if let Some(l) = l {
        let b = alloc_vdso(l);
        VD.store(b as u64, Ordering::Relaxed);
    }
    if a1 == b'c' {
        // exec'd child: the image must be mapped and work.
        let ok = VD.load(Ordering::Relaxed) != 0 && { let mut t = Ts::default(); (vd().cgt)(1, &mut t) == 0 };
        return if ok { 0 } else { 1 };
    }
    if a1 == b'w' {
        if VD.load(Ordering::Relaxed) == 0 { return !check("vdso_symbols", false) as i32; }
        let (mut secs, mut p) = (0u64, if argc > 2 { *argv.add(2) as *const u8 } else { b"60\0".as_ptr() });
        while (*p).is_ascii_digit() { secs = secs.saturating_mul(10).saturating_add((*p - b'0') as u64); p = p.add(1); }
        return watch(secs);
    }
    if a1 == b'p' { let m = 1u64; rt::raw_syscall(SETAFF, [0, 8, &m as *const u64 as i64, 0, 0, 0]); out("pinned to cpu0\n"); }
    let mut fails = 0;
    if !test_symbols() { return 1; }
    out(if fast_path_on() { "vdso fast path: ON\n" } else { "vdso fast path: OFF (syscall fallback)\n" });
    #[cfg(target_arch = "x86_64")] {
        if !test_versions("vdso_go_versions", b"__vdso_clock_gettime") { fails += 1; }
        if !test_versions("vdso_getcpu_version", b"__vdso_getcpu") { fails += 1; }
        if !test_getcpu() { fails += 1; }
    }
    #[cfg(target_arch = "aarch64")]
    if !test_versions("vdso_go_versions", b"__kernel_clock_gettime") { fails += 1; }
    if !test_crosscheck() { fails += 1; }
    if !test_gtod_time_getres() { fails += 1; }
    if !test_fallback_clocks() { fails += 1; }
    for _ in 0..3 {
        if !test_cpu_offsets() { fails += 1; }
        let d = Ts { sec: 0, nsec: 400_000_000 };
        rt::raw_syscall(NANOSLEEP, [&d as *const Ts as i64, 0, 0, 0, 0, 0]);
    }
    if !test_monotonic_threads(true) { fails += 1; }
    if !test_monotonic_threads(false) { fails += 1; }
    if !test_realtime_step() { fails += 1; }
    if !test_fork_exec() { fails += 1; }
    if !test_vvar_readonly() { fails += 1; }
    if !test_rights() { fails += 1; }
    bench();
    puts(b"--- vdsotest done ---\0".as_ptr());
    fails
}

static mut STORE: core::mem::MaybeUninit<Vdso> = core::mem::MaybeUninit::uninit();
unsafe fn alloc_vdso(v: Vdso) -> *const Vdso {
    let p = core::ptr::addr_of_mut!(STORE);
    (*p).write(v);
    (*p).as_ptr()
}

#[panic_handler]
fn panic(_i: &core::panic::PanicInfo) -> ! { unsafe { exit(134) } }
