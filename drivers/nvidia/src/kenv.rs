//! Kernel-environment seam. Every path from this crate into kernel internals (`sched`, `mm`,
//! `drivers`) goes through this module, and it is pure `pub use`: the built-in build re-exports
//! the real kernel crates, so the generated code is the same as before the seam existed.
//! Later lanes supply a module backend with the same names over the kmod kapi shim.
pub use ::drivers;
pub use ::mm;
pub use ::sched;
