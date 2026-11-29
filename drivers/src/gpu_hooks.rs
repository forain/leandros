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

/// Boot, after init has its pid: run every late-start hook once, in registration order.
pub fn run_late_start() {
    let hooks = LATE.lock().snapshot();
    for f in hooks.iter().flatten() { f(); }
}

/// kexec: run every unload hook; the outputs in registration order.
pub fn run_kexec_unload() -> Vec<KexecOut> {
    let hooks = KEXEC.lock().snapshot();
    hooks.iter().flatten().map(|f| f()).collect()
}
