//! FAT12/16/32 and exFAT as one loadable module (`CONFIG_FAT_FS=m`): the same read-only server crate as the built-in
//! `drv-fat-fs`, built over the `kapi_fs_*` / `kapi_blk_raw_read` / `kapi_blk_info` group instead of the kernel crates
//! (`servers/fat/src/kenv.rs` is the only file that differs). It registers two types, `vfat` and `exfat`; `mount -t vfat`
//! and `mount -t exfat` autoload it (aliases `fs vfat`, `fs exfat`). Both types are `RDONLY_ONLY`: the kernel refuses a
//! read-write mount (EROFS, mount(8) falls back to read-only) and fences the device while a volume is mounted.
#![no_std]
extern crate alloc;

use fat_server::FatType;
use kmod_fs::shim;
use kmod_rt::{kerr, kinfo};

kmod_rt::module! { name: "fat", init: init, exit: exit, alias: ["fs vfat", "fs exfat"] }

static VFAT: FatType = FatType::VFAT;
static EXFAT: FatType = FatType::EXFAT;

static REG: spin::Mutex<(Option<shim::Registration>, Option<shim::Registration>)> = spin::Mutex::new((None, None));

fn init() -> i32 {
    let a = match shim::register(kmod_rt::owner(), &VFAT) {
        Ok(r) => r,
        Err(e) => { kerr!("fat: register vfat failed {}", e); return e; }
    };
    let b = match shim::register(kmod_rt::owner(), &EXFAT) {
        Ok(r) => r,
        Err(e) => {
            kerr!("fat: register exfat failed {}", e);
            let _ = shim::unregister(a);
            return e;
        }
    };
    *REG.lock() = (Some(a), Some(b));
    kinfo!("fat: types vfat and exfat registered");
    0
}

fn exit() {
    let (a, b) = core::mem::take(&mut *REG.lock());
    for (n, r) in [("vfat", a), ("exfat", b)] {
        if let Some(r) = r {
            match shim::unregister(r) {
                Ok(()) => kinfo!("fat: type {} unregistered", n),
                Err((e, _)) => kerr!("fat: unregister {} failed {}", n, e),
            }
        }
    }
}
