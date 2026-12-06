//! XFS V5 on-disk format: structures, CRC32c and verifiers, feature gate. no_std, no alloc.
//!
//! Source of truth: the public "XFS Algorithms & Data Structures" book (CC BY-SA), cited in
//! the module headers, plus behaviour observed on images made by the Linux tools (xfs_db as a
//! black-box oracle, see tests/xfs). No Linux or xfsprogs source was consulted.
//!
//! Every parser takes a caller-supplied byte slice, checks the minimum length first, verifies
//! magic, CRC, UUID, location (blkno/owner) and returns plain values; reads are bounds
//! checked so malformed input cannot panic. Numbers are big endian except CRC fields.
#![no_std]
#![forbid(unsafe_code)]

pub mod ag;
pub mod attr;
pub mod btree;
pub mod crc;
pub mod dir;
pub mod error;
pub mod feature;
pub mod inode;
pub mod sb;
pub mod util;

pub use error::{Error, Result};
