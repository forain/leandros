//! Per-thread loadable-module generation (`kmod_gen`), kept in a per-CPU slot and carried
//! with the task across voluntary switches (same scheme as `spinheld`). 0 = not in module code.
//! Set by the kmod gate around every kernel-to-module call; read by the kmod export layer
//! to attribute registrations to the generation that is running (never to a module-passed id).

use core::sync::atomic::{AtomicU16, Ordering};
use crate::MAX_CPUS;

static GEN: [crate::Pad<AtomicU16>; MAX_CPUS] = [const { crate::Pad(AtomicU16::new(0)) }; MAX_CPUS];

#[inline(always)]
fn cpu() -> usize { (unsafe { crate::cpu_id() }).min(MAX_CPUS - 1) }

// NOTE: get()/set() assume no preemption between cpu_id() and the slot access (callers run with
// the thread pinned to its CPU by the scheduler contract); plain load+store, no LL/SC (no LSE on aarch64).

/// The generation of the module code running on this thread (0 = none).
pub fn get() -> u16 { GEN[cpu()].load(Ordering::Relaxed) }

/// Set the current generation (callers save and restore in stack order).
pub fn set(g: u16) { GEN[cpu()].store(g, Ordering::Relaxed); }

/// Before a context switch: take the outgoing thread's value; the next thread starts at 0.
pub(crate) fn switch_out() -> u16 { { let s = &GEN[cpu()]; let v = s.load(Ordering::Relaxed); s.store(0, Ordering::Relaxed); v } }

/// After resuming: restore this thread's value on the CPU it resumed on.
pub(crate) fn switch_in(g: u16) { GEN[cpu()].store(g, Ordering::Relaxed); }

/// IRQ depth at which the innermost gate on this CPU was entered (0 = task context). Task-level
/// entries always store 0, so the slot is only nonzero inside an IRQ-entered gate call.
static ENTERED: [core::sync::atomic::AtomicU32; MAX_CPUS] = [const { core::sync::atomic::AtomicU32::new(0) }; MAX_CPUS];
pub fn entered_depth() -> u32 { ENTERED[cpu()].load(Ordering::Relaxed) }
pub fn set_entered_depth(d: u32) { ENTERED[cpu()].store(d, Ordering::Relaxed); }

/// The thread runs code of the module generation `gen` while this lives; the values before it come back at the drop
/// (nested ones in stack order). For every call from the kernel into a module: such a call can come from inside another
/// module (a file system's write-back ends in a KVM hook, a line it prints in a flush of the display), and the kernel
/// refuses the calls of the module it enters while the other one's generation stands.
/// It counts no activation: `Gate::call` does, tables that are never withdrawn need none.
#[must_use = "the generation goes back as soon as this is dropped"]
pub struct Entered { gen: u16, depth: u32 }
impl Entered {
    #[inline]
    pub fn enter(gen: u16) -> Self {
        let prev = Entered { gen: get(), depth: entered_depth() };
        set_entered_depth(crate::irqctx::irq_depth());
        set(gen);
        prev
    }
}
impl Drop for Entered {
    #[inline]
    fn drop(&mut self) {
        set(self.gen);
        set_entered_depth(self.depth);
    }
}
