//! NFS 4.2 client protocol engine, see Cargo.toml and docs/servers/nfs.md.
//!
//! Everything a server sends is untrusted: every length, count, enum and echoed identifier is checked, no allocation is sized by a
//! received number without a cap, and malformed data is an error value, never a panic.
#![cfg_attr(not(any(test, feature = "mock")), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod attr;
pub mod client;
pub mod env;
pub mod lockmap;
#[cfg(feature = "mock")]
pub mod mock;
pub mod ops;
pub mod proto;
pub mod rpc;
pub mod xdr;

pub use attr::{Attrs, SetAttrs};
pub use client::{Client, Config, Locks, Open, Stats};
pub use env::{Conn, Env, Event};
pub use proto::{Error, FileHandle, Res, Stateid};
pub use rpc::Cred;
