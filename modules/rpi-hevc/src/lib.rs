//! Pi 5 HEVC decoder core as a loadable module: the SAME driver source as the built-in
//! (`drivers/src/rpi_hevc`) with `kenv::hevc` pointing at the kmod-kapi shim. The V4L2 glue, the m2m
//! framework and the /dev/video19-20 nodes stay in the kernel and reach the core through `KHevcOps`.
//! The module is permanent: no `exit`, the table is never withdrawn.
#![no_std]

extern crate alloc;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, Ordering};

mod kenv;

#[path = "../../../drivers/src/rpi_hevc/mod.rs"]
#[allow(dead_code, unused_imports)] // shared source: the kernel build checks it
mod rpi_hevc;
#[path = "../../../drivers/src/hevc_ops_abi.rs"]
mod hevc_ops_abi;

use hevc_ops_abi::KHevcOps;
use rpi_hevc::api::{Core, FrameIn, Out, PicBufs, RunError};
use rpi_hevc::job::Plan;
use rpi_hevc::{hw, stateless};

kmod_rt::module! {
    name: "rpi_hevc",
    init: init,
    of: ["leandros,rpi5-hevc-dec"]
}

fn serror() -> Option<u64> { kmod_kapi::plat::serror_checkpoint() }

extern "C" fn stateless_init() -> bool { stateless::init(serror) }
extern "C" fn sess_new() -> u64 { Box::into_raw(Box::new(stateless::Session::new())) as u64 }
extern "C" fn sess_drop(h: u64) { if h != 0 { drop(unsafe { Box::from_raw(h as *mut stateless::Session) }); } }
extern "C" fn sess_decode(h: u64, f: *const FrameIn, out: *mut Out) -> i32 {
    if h == 0 || f.is_null() || out.is_null() { return -22; }
    let (s, f, out) = unsafe { (&mut *(h as *mut stateless::Session), &*f, core::ptr::read(out)) };
    match stateless::decode(s, f, out) {
        Ok(()) => 0,
        Err(e) => { kmod_kapi::pci::serial_debug(&alloc::format!("[hevc] v4l2: decode failed: {}\n", e)); -5 }
    }
}
extern "C" fn hw_bring_up(out: *mut Core) -> bool {
    match hw::bring_up(serror) { Some(c) => { unsafe { out.write(c) }; true } None => false }
}
extern "C" fn hw_run(core: *const Core, plan: *const Plan, b: *const PicBufs, err: *mut RunError) -> bool {
    match unsafe { (&*core).run(&*plan, &*b, serror) } { Ok(()) => true, Err(e) => { unsafe { err.write(e) }; false } }
}

static OPS: KHevcOps = KHevcOps {
    size: core::mem::size_of::<KHevcOps>(),
    stateless_init, sess_new, sess_drop, sess_decode, hw_bring_up, hw_run,
};

static STARTED: AtomicBool = AtomicBool::new(false);

fn init() -> i32 {
    // Fixed BCM2712 addresses (decoder, IOMMU, mailbox): nothing is mapped or touched on another board.
    if !kmod_kapi::plat::board_is(kmod_kapi::plat::board_soc::BCM2712) { return -19; }
    if STARTED.swap(true, Ordering::SeqCst) { return -16; }
    // A checkpoint left by an earlier boot stage is not ours.
    let _ = serror();
    let r = kmod_kapi::hevc::register(&OPS as *const KHevcOps as *const u8, core::mem::size_of::<KHevcOps>());
    if r != 0 { return r; }
    // `hevc.probe=1` / `hevc.test=N`, exactly as the built-in runs them at boot.
    hw::probe_boot(kmod_kapi::cmdline(), 0, serror);
    0
}
