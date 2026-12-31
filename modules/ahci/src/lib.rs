//! AHCI as a loadable module: the SAME driver source as the built-in (`drivers/src/ahci.rs`), with
//! `kenv` pointing at the kmod-kapi shim. Disks go through `kapi_blk_register`; the stop on power-off
//! and the kexec quiesce run from the BLOCK pm phase. Autoloads by PCI class 01:06:01 (and is listed
//! in modules/BOOT, so a root on a SATA disk is up before init).
#![no_std]

extern crate alloc;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, Ordering};

mod kenv {
    pub use kmod_kapi::blk::env::*;
}

#[path = "../../../drivers/src/blockdev.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod blockdev;
#[path = "../../../drivers/src/blkmod.rs"]
#[allow(dead_code, unused_imports)] // shared source: the kernel build checks it
mod blkdev;
#[path = "../../../drivers/src/ahci.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod ahci;

kmod_rt::module! {
    name: "ahci",
    init: init,
    exit: exit,
    ids: [kmod_rt::pci_class(0x010601, 0xffffff)]
}

fn copy_out(s: &str, buf: *mut u8, cap: usize) -> usize {
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

extern "C" fn pm_shutdown(_: usize, _buf: *mut u8, _cap: usize) -> i32 { ahci::shutdown_all(); 0 }
/// rmmod: park the drives and stop the ports while bus mastering is still on; exit() then only frees.
extern "C" fn pm_unload(_: usize, _buf: *mut u8, _cap: usize) -> i32 { ahci::shutdown_all(); 0 }
extern "C" fn pm_kexec(_: usize, buf: *mut u8, cap: usize) -> i32 {
    let mut s = String::new();
    for l in ahci::kexec_disable() { s.push_str(&l); s.push('\n'); }
    copy_out(&s, buf, cap) as i32
}

static PM: kmod_kapi::pm::KPmOps = kmod_kapi::pm::KPmOps {
    size: core::mem::size_of::<kmod_kapi::pm::KPmOps>() as u32,
    phase: kmod_kapi::pm::pm_phase::BLOCK,
    suspend: None, resume: None, freeze: None, thaw: None,
    shutdown: Some(pm_shutdown), kexec_quiesce: Some(pm_kexec), resume_check: None, unload_quiesce: Some(pm_unload),
};

static DONE: AtomicBool = AtomicBool::new(false);

fn init() -> i32 {
    if DONE.swap(true, Ordering::SeqCst) { return -16; }
    if ahci::init(kmod_kapi::cmdline()) == 0 { DONE.store(false, Ordering::SeqCst); return -19; }
    // An HBA without a usable disk keeps the module: nothing else would stop its ports at kexec.
    let _ = kmod_kapi::pm::register2(&PM, 0);
    0
}

fn exit() {
    ahci::unload();
    DONE.store(false, Ordering::SeqCst);
}
