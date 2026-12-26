//! `kenv`: the only file of this crate that names a kernel crate (`sched`, `mm`, `drivers`, `vfs-server`, `ipc`). Every other
//! file takes these names from here, so the same sources can build as a loadable module over the `kapi_*` groups.
//!
//! Built into the kernel the names are the crates themselves: nothing in between, the same code as before.
//! (`fscore`, `xattr` and `fscrc` build either way and are not part of the seam.)

#[cfg(feature = "kernel")]
mod imp {
    pub use {::drivers, ::ipc, ::mm, ::sched, ::vfs_server};
    /// The registry of block devices, under the name this server has always had for it.
    pub use ::drivers::blkdev as virtio_blk;
    /// The kernel's file-system core, which a module reaches only through handles.
    pub use fscore::{detach, fast};
    pub mod serve {
        pub use fscore::serve::*;
        pub type Handle = alloc::sync::Arc<Serve>;
    }
    #[inline(always)]
    pub fn page_store() -> &'static fscore::kstore::KStore { &fscore::kstore::KSTORE }

    /// A background thread: `loop` for ever here; in a module until the module goes.
    macro_rules! thread_fn {
        ($(#[$m:meta])* fn $n:ident() { $(let mut $v:ident = $i:expr;)? loop $b:block }) => {
            $(#[$m])* fn $n() -> ! { $(let mut $v = $i;)? loop $b }
        };
        (extern "C" fn $n:ident($a:ident: usize) $b:block) => { extern "C" fn $n($a: usize) -> ! { $b; $crate::kenv::sched::kthread_exit() } };
    }
    pub(crate) use thread_fn;
    #[inline(always)]
    pub fn start_thread(f: fn() -> !, name: &'static [u8]) -> bool { ::sched::spawn(f, 0).map(|p| ::sched::set_comm(p, name)).is_some() }
}
#[cfg(all(feature = "module", not(feature = "kernel")))]
#[path = "kenv_mod.rs"]
mod imp;
pub(crate) use imp::*;
