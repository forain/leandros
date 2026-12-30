//! fscore: the shared filesystem layer below the VFS (see orch/designs/fscommon.md).
//!
//! Lane 1 content: types, errno, the trait set every filesystem implements, the
//! `proto` module (VFS_* wire opcodes), typed `Opened` with a decoder for the
//! legacy negative-reply encodings, and a reference `RamFs` (`testfs`) with a
//! conformance suite. Nothing here changes runtime behaviour yet.
//!
//! `--no-default-features` builds without the kernel (`ipc`) and is host-testable.
#![cfg_attr(not(test), no_std)]
#![feature(allocator_api, btreemap_alloc)] // `Arc::try_new`, `stock`

extern crate alloc;

pub mod acl;
#[cfg(feature = "kernel")]
pub mod detach;
pub mod dio;
pub mod errno;
pub mod fast;
pub mod filemap; // plain data + the PageStore trait: a module builds it too (lane fusekapi)
#[cfg(feature = "kernel")]
pub mod memstore;
pub mod mountapi;
pub mod open;
pub mod proto;
pub mod range;
#[cfg(feature = "kernel")]
pub mod registry;
pub mod room;
pub mod stock;
#[cfg(feature = "kernel")]
pub mod sbid;
pub mod vfast;
#[cfg(feature = "kstore")]
pub mod kstore;
#[cfg(feature = "kernel")]
pub mod serve;
pub mod stack;
#[cfg(feature = "kernel")]
pub mod syncer;
#[cfg(feature = "kernel")]
pub mod textbusy;
pub mod synth;
pub mod text;
pub mod traits;
pub mod types;

pub mod testfs;

pub use errno::*;
pub use open::{decode_open_reply, Opened, SpecialKind};
pub use traits::*;
pub use types::*;
#[cfg(feature = "kernel")]
pub use registry::{DCache, ICache, Mount, Registry, Route};

