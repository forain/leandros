//! init_module / finit_module / delete_module and `/proc/modules`.

use alloc::vec::Vec;
use super::load::{load_image_with, KmodErr, Source};
use super::registry::{self, State};

const EPERM: isize = -1;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const EBUSY: isize = -16;
const EAGAIN: isize = -11;
const MAX_IMAGE: usize = 16 << 20;

fn errno(e: KmodErr) -> isize {
    match e {
        KmodErr::Init(rc) if rc < 0 => rc as isize,
        e => -e.errno(),
    }
}

fn check() -> Option<isize> {
    if !sched::caps::host_capable(sched::caps::CAP_SYS_MODULE) || super::disabled() { Some(EPERM) } else { None }
}

/// The parameter string at `ptr`.
fn user_params(ptr: usize) -> Result<alloc::string::String, isize> {
    let mut v: Vec<u8> = Vec::new();
    loop {
        let mut b = 0u8;
        // SAFETY: `b` is one writable byte.
        if ptr.checked_add(v.len()).map_or(true, |p| unsafe { sched::uaccess::copy_from_user(&mut b as *mut u8, p, 1) } != 0) { return Err(EFAULT); }
        if b == 0 { return alloc::string::String::from_utf8(v).map_err(|_| EINVAL); }
        if v.len() == kmod_abi::params::MAX { return Err(EINVAL); }
        v.push(b);
    }
}

pub fn sys_init_module(ptr: usize, len: usize, params: usize) -> isize {
    if let Some(e) = check() { return e; }
    if len == 0 || len > MAX_IMAGE { return EINVAL; }
    let mut buf: Vec<u8> = Vec::new();
    if buf.try_reserve_exact(len).is_err() { return -12; }
    buf.resize(len, 0);
    if unsafe { sched::uaccess::copy_from_user(buf.as_mut_ptr(), ptr, len) } != 0 { return EFAULT; }
    let args = match user_params(params) { Ok(a) => a, Err(e) => return e };
    match load_image_with(&buf, Source::Syscall, &args) { Ok(_) => 0, Err(e) => errno(e) }
}

pub fn sys_finit_module(fd: usize, params: usize, flags: usize) -> isize {
    if let Some(e) = check() { return e; }
    if flags & 0xffff_ffff & !7 != 0 { return EINVAL; }
    let fd = fd as u32 as i32;
    if fd < 0 { return -9; }
    let fd = fd as usize;
    let size = crate::syscall::sys_lseek_pub(fd, 0, 2);
    if size < 0 { return size; }
    if crate::syscall::sys_lseek_pub(fd, 0, 0) < 0 { return -29; }
    let size = size as usize;
    if size == 0 || size > MAX_IMAGE { return EINVAL; }
    let mut buf: Vec<u8> = Vec::new();
    if buf.try_reserve_exact(size).is_err() { return -12; }
    buf.resize(size, 0);
    let n = crate::syscall::read_fd_upto(fd, &mut buf);
    if n < 0 { return n; }
    if n as usize != size { return -5; }
    let args = match user_params(params) { Ok(a) => a, Err(e) => return e };
    match load_image_with(&buf, Source::Syscall, &args) { Ok(_) => 0, Err(e) => errno(e) }
}

const ENOENT: isize = -2;

fn user_name(ptr: usize) -> Result<[u8; 32], isize> {
    let mut n = [0u8; 32];
    for i in 0..31 {
        let mut b = 0u8;
        if unsafe { sched::uaccess::copy_from_user(&mut b as *mut u8, ptr + i, 1) } != 0 { return Err(EFAULT); }
        if b == 0 { return Ok(n); }
        n[i] = b;
    }
    Err(-36)
}

fn zombie(id: kmod_abi::KmodId, nm: &str, why: &str) -> isize {
    registry::unseal_sound();
    registry::set_state(id, State::Zombie);
    drivers::pci::serial_debug(&alloc::format!("[kmod] {} ZOMBIE: {}\n", nm, why));
    EBUSY
}

/// delete_module: U0 busy checks, then Going -> (drain upper, drain lower, exit on a kthread
/// with a timeout, revoke) -> free, or Zombie when anything cannot be proven quiet.
/// As on Linux a module in use is EWOULDBLOCK (= EAGAIN); EBUSY is one that cannot be unloaded, or that is coming or going.
pub fn sys_delete_module(name: usize, _flags: usize) -> isize {
    use super::gate::{self, Class};
    use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    if let Some(e) = check() { return e; }
    let nm = match user_name(name) { Ok(n) => n, Err(e) => return e };
    let m = match registry::find_by_name(&nm) { Some(m) => m, None => return ENOENT };
    let s = super::name_str(&nm);
    if !m.unloadable || m.exit == 0 {
        drivers::pci::serial_debug(&alloc::format!("[kmod] {} busy: not unloadable (unloadable={} exit={})\n", s, m.unloadable, m.exit != 0));
        return EBUSY;
    }
    if let Err(e) = registry::begin_unload(m.id) {
        drivers::pci::serial_debug(&alloc::format!("[kmod] {} busy: begin_unload refused ({:?})\n", s, e));
        return EBUSY;
    }
    let g = match gate::get(m.id) { Some(g) => g, None => return zombie(m.id, s, "no gate") };
    if gate::current().map_or(false, |c| c.id == m.id) { registry::set_state(m.id, State::Live); return -35; }
    let t0 = sched::monotonic_ns();
    // Fast path: judge busy BEFORE the gate closes, so a refused rmmod disrupts nothing (no gated call fails).
    if let Some(why) = registry::busy_reason(m.id) {
        registry::set_state(m.id, State::Live);
        drivers::pci::serial_debug(&alloc::format!("[kmod] {} busy: {}\n", s, why));
        return EAGAIN;
    }
    // D9: close the Upper gate and re-judge against a quiescent upper edge (an open may have raced the check above)., then judge busy rules against a quiescent upper edge.
    if !g.close_and_drain(Class::Upper, 2000) { return zombie(m.id, s, "upper drain timeout"); }
    let sealed = registry::seal_sound(m.id);
    let why = registry::busy_reason(m.id).or(if sealed { None } else { Some("sound open") })
        .or_else(|| if registry::seal_types(m.id) { None } else { Some("filesystem in use") });
    if let Some(why) = why {
        registry::unseal_sound();
        g.reopen(Class::Upper);
        registry::reopened(m.id);
        registry::set_state(m.id, State::Live);
        drivers::pci::serial_debug(&alloc::format!("[kmod] {} busy: {}\n", s, why));
        return EAGAIN;
    }
    registry::unbind_upper(m.id);
    // The driver thread must see should_stop before the hook runs, or it can re-enable RX/TX after the flush.
    g.stopping.store(true, Ordering::SeqCst);
    // Driver-ordered stop while bus mastering is still on (RX/TX off, ring flush, MAC reset).
    super::exports::pm_unload_quiesce(m.id);
    // D3 step 3: the device goes inert (INTx, MSI/MSI-X, bus mastering off) before the lower drain and exit().
    super::lower::quiesce_pci(m.id);
    if !g.close_and_drain(Class::Lower, 5000) { return zombie(m.id, s, "lower drain timeout"); }
    // exit() on its own thread so a hang only costs a Zombie.
    let done = alloc::sync::Arc::new(AtomicBool::new(false));
    let rc = alloc::sync::Arc::new(AtomicI32::new(0));
    let (d2, r2, id, exit) = (done.clone(), rc.clone(), m.id, m.exit);
    let started = sched::kthread::spawn("kmod-exit", move || {
        let (cmdline, cmdline_len) = super::gate::cmdline_of(id);
        let ctx = kmod_abi::KmodCtx {
            ctx_size: core::mem::size_of::<kmod_abi::KmodCtx>() as u32, abi_version: kmod_abi::KMOD_ABI_VERSION, owner: id,
            _pad: 0, _pad2: 0, cmdline, cmdline_len, params: core::ptr::null(), params_len: 0,
        };
        let f: extern "C" fn(*const kmod_abi::KmodCtx) -> i32 = unsafe { core::mem::transmute(exit) };
        sched::kmodgen::set(id.0);
        registry::pre_exit(id);
        r2.store(f(&ctx), Ordering::SeqCst);
        sched::kmodgen::set(0);
        d2.store(true, Ordering::SeqCst);
    });
    if started.is_none() { return zombie(m.id, s, "cannot start exit thread"); }
    let end = sched::monotonic_ns() + 5_000_000_000;
    while !done.load(Ordering::SeqCst) {
        if sched::monotonic_ns() >= end { return zombie(m.id, s, "exit timeout"); }
        sched::kthread::msleep(1);
    }
    // Revoke what the kernel can take back; kinds without a revoke path keep the slot (Zombie).
    registry::release_all(m.id);
    let dma = super::lower::dma_leftover(m.id);
    if dma != 0 { drivers::pci::serial_debug(&alloc::format!("[kmod] {} exit left {} DMA pages owned: logged, not freed\n", s, dma)); }
    let left = registry::ungated_left(m.id);
    if left != 0 { return zombie(m.id, s, "ungated registrations left"); }
    registry::forget_regs(m.id);
    let pages = registry::take_pages(m.id);
    // One range unmap (one shootdown) on every CPU. If a CPU has not acknowledged it yet, the frames and the slot stay
    // parked and are released when it does: nothing is handed back while a stale translation may exist.
    let frames: Vec<usize> = pages.iter().map(|&(_, p)| p).collect();
    if !mm::kmodwin::unmap_and_free(m.base, m.size, &frames) {
        drivers::pci::serial_debug(&alloc::format!("[kmod] {} TLB shootdown unacked: {} frames and the slot parked\n", s, pages.len()));
    }
    registry::remove(m.id);
    gate::remove(m.id);
    drivers::pci::serial_debug(&alloc::format!("[kmod] {} unloaded id {} exit rc {} in {} ms, {} pages freed\n",
        s, m.id.0, rc.load(Ordering::SeqCst), (sched::monotonic_ns() - t0) / 1_000_000, pages.len()));
    0
}

/// `/proc/kmod_buildid`: the kernel's build-id as lowercase hex plus a newline.
#[no_mangle]
pub extern "C" fn arch_kmod_buildid(buf: *mut u8, cap: usize) -> usize {
    if buf.is_null() || cap == 0 { return 0; }
    let s = alloc::format!("{}\n", super::buildid::build_id_hex());
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

/// `/proc/modules`: `<name> <size> <regs> - <Live|Failed|Loading> 0x<base>` per module.
#[no_mangle]
pub extern "C" fn arch_kmod_report(buf: *mut u8, cap: usize) -> usize {
    if buf.is_null() || cap == 0 { return 0; }
    let mut s = alloc::string::String::new();
    registry::for_each(&mut |m| {
        let st = match m.state { State::Live => "Live", State::Failed => "Failed", State::Coming => "Loading", State::Going => "Unloading", State::Zombie => "Zombie" };
        s.push_str(&alloc::format!("{} {} {} - {} {:#x}\n", super::name_str(&m.name), m.size, m.regs, st, m.base));
    });
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

/// `/sys/module/<m>/parameters/<p>` source: one `<module>\t<param>\t<value>\n` line per `module.param=value` token of the
/// kernel command line (what Linux shows for built-in modules and for a module's parameters given at boot; last one wins),
/// those given when a module was loaded, plus the kernel's own built-in parameters. Read-only.
#[no_mangle]
pub extern "C" fn arch_kmod_params(buf: *mut u8, cap: usize) -> usize {
    if buf.is_null() || cap == 0 { return 0; }
    let mut rows: Vec<(alloc::string::String, alloc::string::String, alloc::string::String)> = Vec::new();
    rows.push(("module".into(), "sig_enforce".into(), "N".into()));
    for tok in super::autoload::cmdline().split_ascii_whitespace() {
        let Some((k, v)) = tok.split_once('=') else { continue };
        let Some((m, p)) = k.split_once('.') else { continue };
        if m.is_empty() || p.is_empty() || p.contains('.') || m.contains('/') || v.contains('\t') { continue; }
        let m = m.replace('-', "_");
        match rows.iter_mut().find(|r| r.0 == m && r.1 == p) {
            Some(r) => r.2 = v.into(),
            None => rows.push((m, p.into(), v.into())),
        }
    }
    super::gate::each_param(&mut |id, p, v| {
        let m: alloc::string::String = super::name_str(&registry::name_of(id)).into();
        match rows.iter_mut().find(|r| r.0 == m && kmod_abi::params::same(&r.1, p)) {
            Some(r) => r.2 = v.into(),
            None => rows.push((m, p.into(), v.into())),
        }
    });
    let mut s = alloc::string::String::new();
    for r in rows { s.push_str(&r.0); s.push('\t'); s.push_str(&r.1); s.push('\t'); s.push_str(&r.2); s.push('\n'); }
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}
