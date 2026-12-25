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
}
pub(crate) use imp::*;
