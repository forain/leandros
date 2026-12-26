//! Settings of loadable modules that can be changed while the system runs (`/sys/module/<module>/parameters`, `sysfs_server::params`).
use super::*;
use crate::kmod::{gate, registry};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use kmod_abi::{KParamGetFn, KParamSetFn};

struct Row { id: u64, owner: KmodId, module: String, name: String, max: u64, get: KParamGetFn, set: KParamSetFn, ctx: usize, gate: Arc<gate::Gate> }
static ROWS: spin::Mutex<Vec<Arc<Row>>> = spin::Mutex::new(Vec::new());
static NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// See `kmod_abi::sys::kapi_param_register`.
#[no_mangle]
pub extern "C" fn kapi_param_register(owner: KmodId, name: *const u8, len: usize, max: u64, get: KParamGetFn, set: KParamSetFn, ctx: usize) -> i32 {
    let owner = gate::owner(owner);
    if name.is_null() || len == 0 || len > 64 { return -22; }
    // SAFETY: the module passes `len` readable bytes.
    let Ok(name) = core::str::from_utf8(unsafe { bytes(name, len) }) else { return -22 };
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') { return -22; }
    let Some(gate) = gate::get(owner) else { return -19 };
    // A value given at the load is set now, as a change later is (its range was checked before the load).
    if let Some(v) = gate.params().and_then(|p| p.list.iter().find(|(n, _)| kmod_abi::params::same(n, name))).and_then(|(_, v)| v.parse::<u64>().ok()) {
        if v > max { return -22; }
        match gate.call(gate::Class::Upper, || set(ctx, v)) { Some(0) => {} Some(e) => return e, None => return -19 }
    }
    let id = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let row = Arc::new(Row { id, owner, module: crate::kmod::name_str(&registry::name_of(owner)).into(), name: name.into(), max, get, set, ctx, gate });
    {
        let mut g = ROWS.lock();
        if g.iter().any(|r| r.owner == owner && r.name == row.name) { return -17; }
        if g.try_reserve(1).is_err() { return -12; }
        g.push(row);
    }
    registry::note_registration(owner, RegKind::PARAM, id);
    0
}

/// The module is going: its code is not called again (its gate is closed), and the files are gone.
pub fn param_release(id: u64) {
    let mut g = ROWS.lock();
    let row = g.iter().position(|r| r.id == id).map(|i| g.swap_remove(i));
    drop(g);
    drop(row);
}

/// Every setting: module, name, value.
pub fn params(f: &mut dyn FnMut(&str, &str, u64)) {
    // The memory is taken before the lock, for as many as there are; without it there is nothing to show.
    let mut rows: Vec<Arc<Row>> = Vec::new();
    loop {
        let n = ROWS.lock().len();
        if rows.try_reserve_exact(n).is_err() { return; }
        let g = ROWS.lock();
        if g.len() <= rows.capacity() { rows.extend(g.iter().cloned()); break; }
    }
    for r in &rows {
        if let Some(v) = r.gate.call(gate::Class::Upper, || (r.get)(r.ctx)) { f(&r.module, &r.name, v); }
    }
}

/// Change one. None: there is no such setting; the errno is positive.
pub fn param_store(module: &str, name: &str, v: u64) -> Option<Result<(), i32>> {
    let r = ROWS.lock().iter().find(|r| r.module == module && r.name == name).cloned()?;
    if v > r.max { return Some(Err(22)); }
    Some(match r.gate.call(gate::Class::Upper, || (r.set)(r.ctx, v)) { Some(0) => Ok(()), Some(e) => Err(e.saturating_neg().max(1)), None => Err(19) })
}
