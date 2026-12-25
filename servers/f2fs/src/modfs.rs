//! F2FS as a type of the kernel's generic mount path, for the loadable module (`modules/f2fs`). The volume is mounted, unmounted
//! and finished by the same functions as in the built-in version; its "port" is a number of this module (see `kenv::ipc::port`).

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::Ordering;
use fscore::*;

use crate::{fsimpl::{self, F2fsFs}, kenv, mount_dev, remount_by_port, set_discard, unmount_ex, virtio_blk, MountRes, Opts};

/// End of the module, when no volume is mounted.
pub fn module_exit() { kenv::module_exit(); }

pub struct F2fsType;

impl FsType for F2fsType {
    fn name(&self) -> &'static str { "f2fs" }
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(FsTypeFlags::REQUIRES_DEV | FsTypeFlags::RDONLY_ONLY | FsTypeFlags::RW) }
    fn params(&self) -> &'static [FsParam] { fscore::mountapi::F2FS }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        let dev = ctx.dev.ok_or(ENODEV)?;
        // As in the built-in version an option it does not know is no error.
        let mut data = String::new();
        for (k, v) in &ctx.params {
            if !data.is_empty() { data.push(','); }
            data.push_str(k);
            if let Some(v) = v { data.push('='); data.push_str(v); }
        }
        // Before the first read: nobody else changes the volume while it is recovered.
        if !ctx.rdonly && !virtio_blk::fence_take(dev) { return Err(EROFS); }
        let r = mount_dev(dev, "", 0, kenv::vfs_server::MountFlags { rdonly: ctx.rdonly, ..Default::default() }, Opts::of(&data), None);
        let e = match r {
            MountRes::New(port) => {
                let on = data.split(',').rev().find_map(|o| match o { "discard" => Some(true), "nodiscard" => Some(false), _ => None });
                if on == Some(true) { set_discard(port, true); }
                let mut fs = F2fsFs::new(port, ctx.rdonly);
                fs.owns = Some(dev);
                return Ok(Arc::new(fs));
            }
            MountRes::Attached | MountRes::Busy => EBUSY,
            // -1: no f2fs, or one that is damaged (the log says which).
            MountRes::Failed(-1) => EINVAL,
            MountRes::Failed(e) => Errno(-e as i32),
        };
        if !ctx.rdonly { virtio_blk::fence_drop(dev); }
        Err(e)
    }
}

// What the kernel asks of a mounted volume beside the operations of `fsimpl`.
impl F2fsFs {
    /// Nothing may change the volume any more: the last checkpoint, and it is read-only.
    pub(crate) fn mod_finish(&self) -> R<()> {
        match remount_by_port(self.port, true, None) { 0 => Ok(()), e => Err(Errno(-e as i32)) }
    }
    /// Read-write again after `mod_finish`. A volume that was mounted read-only has no write fence and is not told apart from a
    /// type that cannot write: it needs a new mount.
    pub(crate) fn mod_reconfigure(&self, ctx: &FsContext) -> R<()> {
        if ctx.rdonly { return Err(EINVAL); }
        if self.info().features.has(FsFeatures::RDONLY) { return Err(EROFS); }
        match remount_by_port(self.port, false, None) { 0 => Ok(()), e => Err(Errno(-e as i32)) }
    }
    /// The unmount. The kernel has written the pages before it asks for this.
    pub(crate) fn mod_end(&self) {
        let Some(dev) = self.owns.filter(|_| !self.ended.swap(true, Ordering::AcqRel)) else { return };
        fsimpl::flush_to_unmount(self.port);
        unmount_ex("", self.port);
        kenv::serve::unbind(self.port);
        virtio_blk::fence_drop(dev);
    }
}
// A mount that failed after `get_tree` is only dropped, without `shutdown`.
impl Drop for F2fsFs { fn drop(&mut self) { self.mod_end(); } }
