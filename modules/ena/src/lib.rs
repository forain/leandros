//! Amazon ENA (AWS EC2 Nitro Ethernet) as a loadable module: the SAME driver source as the built-in
//! (`drivers/src/ena.rs` + `ena_hw.rs`), with `kenv` pointing at the kmod-kapi shim.
//! Autoloads by PCI alias for every id the built-in table matches. It registers its netif (`eth`) and the
//! shutdown / kexec / unload pm hooks from `init`. With no device, `init` returns -19 before it registers
//! anything, so the module unloads cleanly.
#![no_std]

extern crate alloc;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, Ordering};

mod kenv {
    pub use kmod_kapi::{irq, mm, netdev, pci, sched, serial_raw};
}

#[path = "../../../drivers/src/ena_hw.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod ena_hw;
#[path = "../../../drivers/src/ena.rs"]
mod ena;

kmod_rt::module! {
    name: "ena",
    init: init,
    exit: exit,
    ids: [
        kmod_rt::pci(0x1d0f, 0xec20),
        kmod_rt::pci(0x1d0f, 0xec21),
        kmod_rt::pci(0x1d0f, 0x0ec2),
        kmod_rt::pci(0x1d0f, 0x1ec2)
    ]
}

fn copy_out(s: &str, buf: *mut u8, cap: usize) -> usize {
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

extern "C" fn send(_: usize, b: *const u8, len: usize) -> bool {
    ena::send_packet(unsafe { core::slice::from_raw_parts(b, len) })
}
extern "C" fn tx_ready(_: usize) -> bool { ena::tx_ready() }
extern "C" fn recv(_: usize, b: *mut u8, cap: usize) -> i32 {
    match ena::poll_receive(unsafe { core::slice::from_raw_parts_mut(b, cap) }) {
        Some(n) => n as i32,
        None => -1,
    }
}
extern "C" fn rx_rearm(_: usize) -> bool { ena::rx_rearm() }
extern "C" fn rx_irq_driven(_: usize) -> bool { ena::rx_irq_driven() }
extern "C" fn mac(_: usize, out: *mut u8) -> bool {
    match ena::mac_address() {
        Some(m) => { unsafe { core::ptr::copy_nonoverlapping(m.as_ptr(), out, 6); } true }
        None => false,
    }
}
extern "C" fn link(_: usize, up: *mut bool, mbps: *mut u32, full: *mut bool) {
    let (u, m, f) = ena::link();
    unsafe { *up = u; *mbps = m; *full = f; }
}
extern "C" fn link_gen(_: usize) -> u32 { ena::link_generation() }
extern "C" fn info(_: usize, buf: *mut u8, cap: usize) -> usize {
    let mut s = String::new();
    ena::info_lines(&mut s);
    copy_out(&s, buf, cap)
}
extern "C" fn driver_name(_: usize, buf: *mut u8, cap: usize) -> usize { copy_out("ena", buf, cap) }

static OPS: kmod_kapi::netdev::KNetifOps = kmod_kapi::netdev::KNetifOps {
    send, tx_ready, recv, rx_rearm, rx_irq_driven, mac, link, link_gen, info, driver_name,
};

extern "C" fn pm_shutdown(_: usize, buf: *mut u8, cap: usize) -> i32 {
    match ena::shutdown() { Some(m) => copy_out(&m, buf, cap) as i32, None => 0 }
}

extern "C" fn pm_unload(_: usize, buf: *mut u8, cap: usize) -> i32 {
    match ena::unload_quiesce() { Some(m) => copy_out(&m, buf, cap) as i32, None => 0 }
}

static DONE: AtomicBool = AtomicBool::new(false);

fn init() -> i32 {
    if DONE.swap(true, Ordering::SeqCst) { return -16; }
    ena::init(kmod_kapi::cmdline());
    if !ena::present() { return -19; }
    match kmod_kapi::netdev::register(kmod_kapi::netdev::Kind::Wired, "eth", &OPS, 0) {
        Ok(id) => kmod_rt::kinfo!("registered netif {}", id),
        Err(e) => { kmod_rt::kerr!("netdev_register failed: {}", e); return e; }
    }
    let ops = kmod_kapi::pm::KPmOps {
        size: core::mem::size_of::<kmod_kapi::pm::KPmOps>() as u32, phase: kmod_kapi::pm::pm_phase::NET,
        suspend: None, resume: None, freeze: None, thaw: None, shutdown: Some(pm_shutdown),
        kexec_quiesce: Some(pm_shutdown), resume_check: None, unload_quiesce: Some(pm_unload),
    };
    let _ = kmod_kapi::pm::register2(&ops, 0);
    0
}

fn exit() {
    let n = ena::free_dma();
    kmod_rt::kinfo!("freed {} DMA pages", n);
}
