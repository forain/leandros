//! Two small registries a GPU driver fills from its init, so the kernel's boot and kexec paths
//! call it without naming it (a built-in driver and a loadable module register the same way).
//!
//! - late start: run once, after userspace init has been spawned (so a driver thread does not
//!   shift init's pid) and after the system work queue and the request_firmware backend exist.
//! - kexec unload: run in task context with interrupts and the scheduler on and bus mastering
//!   still on, after the filesystems are synced and before phase 1 clears bus mastering. A hook
//!   returns `[KEXEC]` log lines and, if its device cannot be unloaded cleanly, a PCI function
//!   (bus, dev, fn) that devreset must reset even if it owns the boot framebuffer.
//!
//! Hooks run in registration order. Registering is boot-time and rare; the tables are fixed.
use alloc::string::String;
use alloc::vec::Vec;

pub struct KexecOut {
    pub lines: Vec<String>,
    pub force_reset: Option<(u8, u8, u8)>,
}

const MAX: usize = 8;

struct Table<F: Copy> { n: usize, f: [Option<F>; MAX] }
impl<F: Copy> Table<F> {
    const fn new() -> Self { Table { n: 0, f: [None; MAX] } }
    fn add(&mut self, f: F) -> bool { if self.n == MAX { return false; } self.f[self.n] = Some(f); self.n += 1; true }
    /// Copy of the registered hooks, so none runs with the lock held.
    fn snapshot(&self) -> [Option<F>; MAX] { self.f }
}

static LATE: spin::Mutex<Table<fn()>> = spin::Mutex::new(Table::new());
static KEXEC: spin::Mutex<Table<fn() -> KexecOut>> = spin::Mutex::new(Table::new());

/// Register a hook for `run_late_start`. False when the table is full.
pub fn register_late_start(f: fn()) -> bool { LATE.lock().add(f) }

/// Register a hook for `run_kexec_unload`. False when the table is full.
pub fn register_kexec_unload(f: fn() -> KexecOut) -> bool { KEXEC.lock().add(f) }

// Loadable-module hooks. A module registers closures keyed by its owner id: late-start is one per
// owner (run once; at once when the boot run already happened), kexec-unload is a single slot. A
// module's teardown clears both through `unregister_owner`.
type LateBox = alloc::boxed::Box<dyn Fn() + Send + Sync>;
type KexecBox = alloc::boxed::Box<dyn Fn() -> KexecOut + Send + Sync>;
static LATE_RAN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static LATE_OWNED: spin::Mutex<Vec<(u16, alloc::sync::Arc<LateBox>)>> = spin::Mutex::new(Vec::new());
static KEXEC_OWNED: spin::Mutex<Option<(u16, alloc::sync::Arc<KexecBox>)>> = spin::Mutex::new(None);

/// Register a module late-start hook. 0 ok (already run if the boot run is past), -16 owner already has one.
pub fn register_late_start_owned(owner: u16, f: LateBox) -> i32 {
    let f = alloc::sync::Arc::new(f);
    {
        let mut l = LATE_OWNED.lock();
        if l.iter().any(|e| e.0 == owner) { return -16; }
        l.push((owner, f.clone()));
    }
    if LATE_RAN.load(core::sync::atomic::Ordering::Acquire) { f(); }
    0
}

/// Register the module kexec-unload hook. 0 ok, -16 the single slot is taken.
pub fn register_kexec_owned(owner: u16, f: KexecBox) -> i32 {
    let mut k = KEXEC_OWNED.lock();
    if k.is_some() { return -16; }
    *k = Some((owner, alloc::sync::Arc::new(f)));
    0
}

/// Drop every hook `owner` registered.
pub fn unregister_owner(owner: u16) {
    LATE_OWNED.lock().retain(|e| e.0 != owner);
    let mut k = KEXEC_OWNED.lock();
    if k.as_ref().map_or(false, |e| e.0 == owner) { *k = None; }
}

/// True when `owner` has a late-start / kexec hook (ktest).
pub fn owned_counts(owner: u16) -> (usize, usize) {
    (LATE_OWNED.lock().iter().filter(|e| e.0 == owner).count(),
     KEXEC_OWNED.lock().as_ref().map_or(0, |e| (e.0 == owner) as usize))
}

/// Boot, after init has its pid: run every late-start hook once, in registration order.
pub fn run_late_start() {
    let hooks = LATE.lock().snapshot();
    for f in hooks.iter().flatten() { f(); }
    LATE_RAN.store(true, core::sync::atomic::Ordering::Release);
    let owned: Vec<_> = LATE_OWNED.lock().iter().map(|e| e.1.clone()).collect();
    for f in owned { f(); }
}

/// kexec: run every unload hook; the outputs in registration order.
pub fn run_kexec_unload() -> Vec<KexecOut> {
    let hooks = KEXEC.lock().snapshot();
    let mut v: Vec<KexecOut> = hooks.iter().flatten().map(|f| f()).collect();
    let m = KEXEC_OWNED.lock().as_ref().map(|e| e.1.clone());
    if let Some(f) = m { v.push(f()); }
    v
}
