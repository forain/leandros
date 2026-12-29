//! A call table that a module hands the kernel once and never withdraws, kept with the module's generation.
//! Calls through it can come from inside another module, so they run as the module of the table
//! (`sched::kmodgen::Entered`), as `Gate::call` does for gated callbacks.
use core::sync::atomic::{AtomicPtr, Ordering};
use sched::kmodgen::Entered;

struct Slot<T: 'static> { gen: u16, table: &'static T }

pub struct PermTable<T: 'static>(AtomicPtr<Slot<T>>);

impl<T: 'static> PermTable<T> {
    pub const fn new() -> Self { Self(AtomicPtr::new(core::ptr::null_mut())) }

    /// Publish `table` of the module generation `gen` (0 = built into the kernel). False = one is there already.
    pub fn register(&self, gen: u16, table: &'static T) -> bool {
        let p = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Slot { gen, table }));
        let won = self.0.compare_exchange(core::ptr::null_mut(), p, Ordering::AcqRel, Ordering::Acquire).is_ok();
        // SAFETY: nobody else has seen `p` when the exchange failed.
        if !won { drop(unsafe { alloc::boxed::Box::from_raw(p) }); }
        won
    }

    fn slot(&self) -> Option<&'static Slot<T>> { unsafe { self.0.load(Ordering::Acquire).as_ref() } }

    pub fn present(&self) -> bool { self.slot().is_some() }

    /// The table, for a call that must stay under the caller's generation.
    pub fn as_caller(&self) -> Option<&'static T> { self.slot().map(|s| s.table) }

    /// The table, to be called while the guard lives. A built-in table (generation 0) has no guard: the caller's
    /// generation stays.
    #[inline]
    pub fn enter(&self) -> Option<(&'static T, Option<Entered>)> {
        self.slot().map(|s| (s.table, (s.gen != 0).then(|| Entered::enter(s.gen))))
    }
}
