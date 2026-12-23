//! NFS 4.2 client. `lib/nfs4` speaks the protocol; this crate makes it a file system: inode numbers, caches, mount options.
#![cfg_attr(not(feature = "hosttest"), no_std)]
extern crate alloc;

mod cache;
mod fs;
pub mod kenv;
mod locks;
mod opts;

pub use fs::NfsFs;
pub use opts::Opts;

use alloc::sync::Arc;
use fscore::*;

/// `mount -t nfs` and `mount -t nfs4`.
pub struct NfsType(pub &'static str);

impl FsType for NfsType {
    fn name(&self) -> &'static str { self.0 }
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(FsTypeFlags::NET) }
    fn params(&self) -> &'static [FsParam] { mountapi::NFS }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        let o = Opts::parse(ctx.source.as_deref().ok_or(EINVAL)?, &ctx.params, ctx.rdonly)?;
        let env = kenv::env(&o);
        Ok(NfsFs::mount(env, o)?)
    }
}
