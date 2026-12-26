//! xfs as a loadable module (`CONFIG_XFS_FS=m`): the same read-only server crate as the built-in
//! `drv-xfs-fs`, built over the `kapi_fs_*` / `kapi_blk_raw_read` group instead of the kernel crates
//! (`servers/xfs/src/kenv.rs` is the only file that differs). The kernel owns the mount, the write
//! fence (`RDONLY_ONLY`), the page cache, the dcache and the fast path; a cache hit never enters
//! this module. docs/design/fs-module-abi.md.
#![no_std]
extern crate alloc;

use alloc::sync::Arc;
use fscore::*;
use kmod_fs::shim;
use kmod_fs::abi::KFST_RDONLY_ONLY;
use kmod_rt::{kerr, kinfo};

// `fs xfs`: mount(2)/fsopen of "xfs" autoloads this module.
kmod_rt::module! { name: "xfs", init: init, exit: exit, alias: ["fs xfs"] }

struct XfsType;
static TYPE: XfsType = XfsType;

impl FsType for XfsType {
    fn name(&self) -> &'static str { "xfs" }
    // Read-only by construction: the kernel refuses a read-write mount and fences the device.
    // `REQUIRES_DEV`: the kernel resolves the mount source to a block device.
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(KFST_RDONLY_ONLY | FsTypeFlags::REQUIRES_DEV) }
    fn params(&self) -> &'static [FsParam] { mountapi::XFS }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        let dev = ctx.dev.ok_or(ENODEV)?;
        if !xfs_server::probe(dev) { return Err(EINVAL); }
        // The `xfs.mountro=` / `xfs.dirty=` / `xfs.cache_mb=` boot knobs, as for `=y`; mount options fold in below.
        let mut knobs = xfs_server::Knobs::from_cmdline(kmod_kapi::cmdline());
        for (k, _) in &ctx.params {
            match k.as_str() {
                "ro" | "rw" | "nosuid" | "noexec" | "nodev" | "noatime" | "relatime" | "nofail" | "defaults" => {}
                "norecovery" => knobs.norecovery = true,
                _ => return Err(EINVAL),
            }
        }
        xfs_server::get_tree(dev, ctx.rdonly, knobs).map_err(|e| Errno(-e))
    }
}

static REG: spin::Mutex<Option<shim::Registration>> = spin::Mutex::new(None);

fn init() -> i32 {
    match shim::register(kmod_rt::owner(), &TYPE) {
        Ok(r) => { *REG.lock() = Some(r); kinfo!("xfs: type registered"); 0 }
        Err(e) => { kerr!("xfs: register failed {}", e); e }
    }
}

fn exit() {
    if let Some(r) = REG.lock().take() {
        match shim::unregister(r) {
            Ok(()) => kinfo!("xfs: type unregistered"),
            Err((e, _)) => kerr!("xfs: unregister failed {}", e),
        }
    }
}
