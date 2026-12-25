//! f2fs as a loadable module (`CONFIG_F2FS_FS=m`): the same read-write server crate as the built-in `drv-f2fs-fs`, built over the
//! `kapi_*` groups (`servers/f2fs/src/kenv.rs` chooses). The kernel owns the mount table, the page cache, the name and inode
//! caches; a cache hit never enters this module. docs/design/fs-module-abi.md.
#![no_std]
extern crate alloc;

use f2fs_server::F2fsType;
use kmod_fs::shim;
use kmod_rt::{kerr, kinfo};

// `fs f2fs`: mount(2)/fsopen of "f2fs" autoloads this module.
kmod_rt::module! { name: "f2fs", init: init, exit: exit, alias: ["fs f2fs"] }

static TYPE: F2fsType = F2fsType;
static REG: spin::Mutex<Option<shim::Registration>> = spin::Mutex::new(None);

fn init() -> i32 {
    match shim::register(kmod_rt::owner(), &TYPE) {
        Ok(r) => { *REG.lock() = Some(r); kinfo!("f2fs: type registered"); 0 }
        Err(e) => { kerr!("f2fs: register failed {}", e); e }
    }
}

fn exit() {
    // The type goes first: no volume is mounted any more, and none can be.
    if let Some(r) = REG.lock().take() {
        match shim::unregister(r) {
            Ok(()) => kinfo!("f2fs: type unregistered"),
            Err((e, _)) => kerr!("f2fs: unregister failed {}", e),
        }
    }
    f2fs_server::module_exit();
}
