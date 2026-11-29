//! Kernel-environment seam. Every path from this crate into kernel internals (`sched`, `mm`,
//! `drivers`) goes through this module. Exactly one backend is selected by a crate feature:
//!   `builtin` (default, the =y kernel): pure `pub use` of the real kernel crates, so the generated
//!             code is the same as before the seam existed;
//!   `kmod` (modules/nvidia): the same names over the kmod-kapi / kmod-gpu shims.
#[cfg(all(feature = "builtin", feature = "kmod"))]
compile_error!("nvidia-rm: features `builtin` and `kmod` are mutually exclusive");
#[cfg(not(any(feature = "builtin", feature = "kmod")))]
compile_error!("nvidia-rm: enable exactly one of the features `builtin` or `kmod`");

#[cfg(feature = "builtin")]
pub use ::drivers;
#[cfg(feature = "builtin")]
pub use ::mm;
#[cfg(feature = "builtin")]
pub use ::sched;

#[cfg(feature = "kmod")]
#[path = "kmod/mod.rs"]
mod backend;
#[cfg(feature = "kmod")]
pub use backend::{drivers, mm, sched};
