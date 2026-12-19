//! kapi exports: read-only access to the ACPI namespace for provider modules (lane acpitz, orch/designs/lapthermal.md 3.3).
//! Everything runs through `acpi_power::with_ns` (one interpreter, serialised) and answers -EAGAIN while the interpreter is
//! paused for S3 or not loaded. A handle is the namespace node index + 1 (always > 0); errors are negative errnos.
//! Notify() callbacks run on the kacpid / caller thread after the interpreter lock is released.
use super::*;
use alloc::vec::Vec;
use spin::Mutex;

const ENOENT: i32 = -2;
const EIO: i32 = -5;
const EAGAIN: i32 = -11;
const EINVAL: i32 = -22;
const MAX_NOTIFY: usize = 32;

/// `kapi_acpi_find_kind` kinds.
pub const ACPI_KIND_THERMAL: u32 = 0;

struct NotifyReg { id: u64, owner: KmodId, node: usize, cb: extern "C" fn(ctx: usize, code: u32), ctx: usize }
static NOTIFY: Mutex<Vec<NotifyReg>> = Mutex::new(Vec::new());
static NOTIFY_SEQ: AtomicU64 = AtomicU64::new(1);

/// The `idx`-th object of `kind` (0 = ThermalZone, namespace order): handle > 0, -ENOENT past the end, -EAGAIN not usable now.
#[no_mangle]
pub extern "C" fn kapi_acpi_find_kind(kind: u32, idx: u32) -> i64 {
    if kind != ACPI_KIND_THERMAL { return EINVAL as i64; }
    match drivers::acpi_power::with_ns(|ns, _| ns.nth_thermal(idx as usize)) {
        None => EAGAIN as i64,
        Some(None) => ENOENT as i64,
        Some(Some(n)) => n as i64 + 1,
    }
}

/// Namespace path of `handle` (`\_TZ_.TZ00`) into `buf`; returns the length (truncated to `cap`) or -errno.
#[no_mangle]
pub extern "C" fn kapi_acpi_path(handle: i64, buf: *mut u8, cap: usize) -> isize {
    if handle <= 0 || buf.is_null() { return EINVAL as isize; }
    let n = (handle - 1) as usize;
    match drivers::acpi_power::with_ns(|ns, _| if n < ns.node_count() { Some(ns.path(n)) } else { None }) {
        None => EAGAIN as isize,
        Some(None) => ENOENT as isize,
        Some(Some(p)) => {
            let l = p.len().min(cap);
            unsafe { core::ptr::copy_nonoverlapping(p.as_ptr(), buf, l) };
            l as isize
        }
    }
}

/// Evaluate the integer method `name4` (4 bytes, e.g. `_TMP`) of `handle`: 0 and `*out`, -ENOENT no such method,
/// -EIO evaluation failed or the result is not an integer, -EAGAIN interpreter paused.
#[no_mangle]
pub extern "C" fn kapi_acpi_eval_int(handle: i64, name4: *const u8, out: *mut u64) -> i32 {
    if handle <= 0 || name4.is_null() || out.is_null() { return EINVAL; }
    let nm = unsafe { core::slice::from_raw_parts(name4, 4) };
    let Ok(nm) = core::str::from_utf8(nm) else { return EINVAL };
    let n = (handle - 1) as usize;
    let r = drivers::acpi_power::with_ns(|ns, h| {
        if n >= ns.node_count() { return Err(ENOENT); }
        if ns.child(n, nm).is_none() { return Err(ENOENT); }
        match ns.eval_child(h, n, nm, &[]) {
            Some(v) => match ns.int_of(h, &v) { Some(i) => Ok(i), None => Err(EIO) },
            None => Err(EIO),
        }
    });
    match r {
        None => EAGAIN,
        Some(Err(e)) => e,
        Some(Ok(v)) => { unsafe { *out = v }; 0 }
    }
}

/// Call `cb(ctx, code)` for every Notify() on `handle`. Returns a registration id > 0 or -errno. The callback must not block;
/// it may call `kapi_acpi_*` and `kapi_thermal_update`. Dropped on unload.
#[no_mangle]
pub extern "C" fn kapi_acpi_notify_register(owner: KmodId, handle: i64, cb: extern "C" fn(usize, u32), ctx: usize) -> i64 {
    if handle <= 0 { return EINVAL as i64; }
    let owner = crate::kmod::gate::owner(owner);
    let mut l = NOTIFY.lock();
    if l.len() >= MAX_NOTIFY { return -12; }
    let id = NOTIFY_SEQ.fetch_add(1, Ordering::Relaxed);
    l.push(NotifyReg { id, owner, node: (handle - 1) as usize, cb, ctx });
    drop(l);
    crate::kmod::registry::note_registration(owner, RegKind::ACPI_NOTIFY, id);
    drivers::acpi_power::set_notify_hook(notify_dispatch);
    id as i64
}

#[no_mangle]
pub extern "C" fn kapi_acpi_notify_unregister(owner: KmodId, id: i64) -> i32 {
    let owner = crate::kmod::gate::owner(owner);
    if id <= 0 || !crate::kmod::registry::owns(owner, RegKind::ACPI_NOTIFY, id as u64) { return EINVAL; }
    acpi_notify_release(id as u64);
    crate::kmod::registry::drop_registration(owner, RegKind::ACPI_NOTIFY, id as u64);
    0
}

/// Unload / failed-init release of one notify registration.
pub fn acpi_notify_release(id: u64) -> bool { NOTIFY.lock().retain(|r| r.id != id); true }

fn notify_dispatch(node: usize, code: u64) {
    let regs: Vec<(KmodId, extern "C" fn(usize, u32), usize)> =
        NOTIFY.lock().iter().filter(|r| r.node == node).map(|r| (r.owner, r.cb, r.ctx)).collect();
    for (o, cb, ctx) in regs {
        if let Some(g) = crate::kmod::gate::get(o) { let _ = g.call(crate::kmod::gate::Class::Upper, || cb(ctx, code as u32)); }
    }
}
