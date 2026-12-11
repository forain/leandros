//! File systems as loadable modules: the C ABI (`abi`), the module-side export shim (`shim`) and the
//! kernel-side adapter (`adapter`). See docs/design/fs-module-abi.md.
#![cfg_attr(not(test), no_std)]
extern crate alloc;

pub mod abi;
pub mod adapter;
pub mod kstore;
pub mod shim;

pub use abi::*;
pub use adapter::ModFs;
