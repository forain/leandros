//! ext4, ext3 and ext2 as one loadable module (`CONFIG_EXT4_FS=m`): the same read-only server crate as the built-in
//! `drv-ext4-fs`, built over the `kapi_fs_*` / `kapi_blk_raw_read` / `kapi_blk_info` group instead of the kernel crates
//! (`servers/ext4/src/kenv.rs` is the only file that differs). It registers three types; `mount -t ext4|ext3|ext2` autoloads
//! it (aliases `fs ext4`, `fs ext3`, `fs ext2`). All are `RDONLY_ONLY`: the kernel refuses a read-write mount (EROFS, mount(8)
//! falls back to read-only) and fences the device while a volume is mounted.
#![no_std]
extern crate alloc;

use alloc::vec::Vec;
use ext4_server::ExtType;
use kmod_fs::shim;
use kmod_rt::{kerr, kinfo};

kmod_rt::module! { name: "ext4", init: init, exit: exit, alias: ["fs ext4", "fs ext3", "fs ext2"] }

static TYPES: [(&str, &ExtType); 3] = [("ext4", &ExtType::EXT4), ("ext3", &ExtType::EXT3), ("ext2", &ExtType::EXT2)];

static REG: spin::Mutex<Vec<(&str, shim::Registration)>> = spin::Mutex::new(Vec::new());

fn init() -> i32 {
    let mut done = Vec::new();
    for (name, ty) in TYPES {
        match shim::register(kmod_rt::owner(), ty) {
            Ok(r) => done.push((name, r)),
            Err(e) => {
                kerr!("ext4: register {} failed {}", name, e);
                for (_, r) in done {
                    let _ = shim::unregister(r);
                }
                return e;
            }
        }
    }
    *REG.lock() = done;
    kinfo!("ext4: types ext4, ext3 and ext2 registered");
    0
}

fn exit() {
    let regs = core::mem::take(&mut *REG.lock());
    for (name, r) in regs {
        match shim::unregister(r) {
            Ok(()) => kinfo!("ext4: type {} unregistered", name),
            Err((e, _)) => kerr!("ext4: unregister {} failed {}", name, e),
        }
    }
}
