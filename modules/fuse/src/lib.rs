//! FUSE as a loadable module (`CONFIG_FUSE_FS=m`): the same server crate as the built-in `drv-fuse-fs`,
//! built over the generic `kapi_*` file-system group instead of the kernel crates
//! (`servers/fuse/src/kenv.rs` is the only file that differs). The module owns `/dev/fuse` (a
//! `kapi_chrdev_*` device, char 10:229) and the `fuse` and `fuseblk` file-system types; the kernel owns the mount
//! (`mount_module`, which claims the block device of a `fuseblk` mount), the dcache/icache (`fscore::serve`) and the page cache (`ModKStore`).
//! `mount(2)` takes the daemon's descriptor as `fd=N` and turns it into the connection with
//! `kapi_fd_chrdev`. docs/design/fs-module-abi.md.
#![no_std]
extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicI64, Ordering};
use fscore::*;
use kmod_fs::abi::{sys_fsk, KChrFd, KChrOps};
use kmod_fs::shim;
use kmod_rt::{kerr, kinfo};

// `fs fuse`, `fs fuseblk`: mount(2) of "fuse"/"fuse.<sub>" and "fuseblk" autoloads this module; `char 10 229`: so does opening /dev/fuse; `devnode`: boot creates the static /dev/fuse node (0666) so the open can happen before the first load.
kmod_rt::module! { name: "fuse", init: init, exit: exit, alias: ["fs fuse", "fs fuseblk", "char 10 229", "devnode fuse 10 229 0666"] }

const CHR_CTX: usize = 0x4655_5345; // "FUSE"
static CHR: AtomicI64 = AtomicI64::new(0);

/// `blk`: the source is a block device, which the kernel claims for the mount; the daemon does the I/O itself.
struct FuseType { blk: bool }
static TYPES: [FuseType; 2] = [FuseType { blk: false }, FuseType { blk: true }];

impl FsType for FuseType {
    fn name(&self) -> &'static str { if self.blk { "fuseblk" } else { "fuse" } }
    // Without a block device the "source" is whatever the daemon calls it.
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(if self.blk { FsTypeFlags::REQUIRES_DEV } else { FsTypeFlags::USERNS_MOUNT }) }
    fn params(&self) -> &'static [FsParam] { mountapi::FUSE }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        // The kernel hands the data string over as words; the server parses the same string the built-in does.
        let mut data = String::new();
        for (k, v) in &ctx.params {
            if k == "fscore" && v.as_deref() == Some("0") { return Err(EINVAL); } // the legacy path walker is not in the module
            if !data.is_empty() { data.push(','); }
            data.push_str(k);
            if let Some(v) = v { data.push('='); data.push_str(v); }
        }
        let o = fuse_server::parse_opts(&data).ok_or(EINVAL)?;
        let mut cf = KChrFd::default();
        let r = unsafe { sys_fsk::kapi_fd_chrdev(o.fd, CHR.load(Ordering::SeqCst), &mut cf) };
        if r != 0 || cf.open_id == 0 || cf.ctx != CHR_CTX { return Err(Errno(if r < 0 { -r } else { 9 })); } // EBADF: not a /dev/fuse descriptor
        let fs = fuse_server::mod_mount(cf.open_id, &o, ctx.rdonly, self.blk).map_err(|e| Errno(-e))?;
        Ok(fs)
    }
}

extern "C" fn c_open(_ctx: usize, id: u32, _pid: u32) -> i32 { fuse_server::dev_open(id); 0 }
extern "C" fn c_close(_ctx: usize, id: u32) { fuse_server::dev_close(id) }
extern "C" fn c_read(_ctx: usize, id: u32, buf: *mut u8, count: usize) -> i64 { fuse_server::dev_read(id, buf, count) }
extern "C" fn c_write(_ctx: usize, id: u32, buf: *const u8, count: usize, _pid: u32) -> i64 { fuse_server::dev_write(id, buf, count) }
extern "C" fn c_poll(_ctx: usize, id: u32, seq: *mut u64) -> u32 {
    let (ev, s) = fuse_server::dev_poll(id);
    unsafe { *seq = s; }
    ev
}
static CHR_OPS: KChrOps = KChrOps {
    size: core::mem::size_of::<KChrOps>() as u32, flags: 0, ioctl: None,
    open: Some(c_open), read: Some(c_read), write: Some(c_write), poll: Some(c_poll), close: Some(c_close),
};

static REG: spin::Mutex<[Option<shim::Registration>; 2]> = spin::Mutex::new([None, None]);

fn init() -> i32 {
    let name = b"fuse";
    let h = unsafe { sys_fsk::kapi_chrdev_register(kmod_rt::owner(), 10, 229, name.as_ptr(), name.len(), &CHR_OPS, CHR_CTX) };
    if h <= 0 { kerr!("fuse: /dev/fuse register failed {}", h); return if h < 0 { h as i32 } else { -5 }; }
    CHR.store(h, Ordering::SeqCst);
    for (i, ty) in TYPES.iter().enumerate() {
        match shim::register(kmod_rt::owner(), ty) {
            Ok(r) => REG.lock()[i] = Some(r),
            Err(e) => {
                kerr!("fuse: register of {} failed {}", ty.name(), e);
                unregister_types();
                let _ = unsafe { sys_fsk::kapi_chrdev_unregister(CHR.swap(0, Ordering::SeqCst)) };
                return e;
            }
        }
    }
    kinfo!("fuse: types registered, /dev/fuse handle {}", h);
    0
}

fn unregister_types() {
    let regs = core::mem::take(&mut *REG.lock());
    for r in regs.into_iter().flatten() {
        if let Err((e, _)) = shim::unregister(r) { kerr!("fuse: unregister failed {}", e); }
    }
}

fn exit() {
    unregister_types();
    let h = CHR.swap(0, Ordering::SeqCst);
    if h > 0 { let r = unsafe { sys_fsk::kapi_chrdev_unregister(h) }; if r != 0 { kerr!("fuse: /dev/fuse unregister failed {}", r); } }
    fuse_server::mod_reset();
}
