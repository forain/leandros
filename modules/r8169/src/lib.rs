//! Realtek RTL8168/8111/8101/8169 (r8169) as a loadable module: the SAME driver source as the built-in
//! (`drivers/src/r8169.rs` + `r8169_hw.rs`), with `kenv` pointing at the kmod-kapi shim.
//! Autoloads by PCI alias for every id the built-in table matches. It registers its netif (`eth`) and the
//! shutdown / kexec / unload pm hooks from `init`. With no device, `init` returns -19 before it registers
//! anything, so the module unloads cleanly.
#![no_std]

extern crate alloc;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, Ordering};

mod kenv {
    pub use kmod_kapi::{irq, mm, netdev, pci, sched, serial_raw};
    pub mod firmware {
        use alloc::vec::Vec;
        #[derive(Debug)]
        #[allow(dead_code)] // the kernel's variants; the driver only prints it
        pub enum FwError { NoRoot, TooBig, Fs(i32) }
        pub fn root_ready() -> bool { kmod_kapi::sys_common::fw_root_ready() }
        pub struct Firmware { h: usize, p: *const u8, len: usize }
        unsafe impl Send for Firmware {}
        pub fn request_firmware(path: &str, max_len: usize) -> Result<Firmware, FwError> {
            if !root_ready() { return Err(FwError::NoRoot); }
            match kmod_kapi::sys_common::fw_request(path, max_len) {
                Some((h, p, len)) => Ok(Firmware { h, p, len }),
                None => Err(FwError::Fs(-2)),
            }
        }
        #[allow(dead_code)] // the kernel's interface
        impl Firmware {
            pub fn len(&self) -> usize { self.len }
            pub fn map(&mut self) -> Option<usize> { Some(self.p as usize) }
            pub fn crc32(&self) -> u32 {
                let d = unsafe { core::slice::from_raw_parts(self.p, self.len) };
                let mut c = 0xffff_ffffu32;
                for &b in d { c ^= b as u32; for _ in 0..8 { c = if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 }; } }
                !c
            }
            pub fn to_vec(&self) -> Option<Vec<u8>> { Some(unsafe { core::slice::from_raw_parts(self.p, self.len) }.to_vec()) }
        }
        impl Drop for Firmware { fn drop(&mut self) { kmod_kapi::sys_common::fw_release(self.h); } }
    }
}

#[path = "../../../drivers/src/r8169_hw.rs"]
mod r8169_hw;
#[path = "../../../drivers/src/r8169.rs"]
mod r8169;

kmod_rt::module! {
    name: "r8169",
    init: init,
    exit: exit,
    ids: [
        kmod_rt::pci(0x10ec, 0x8168),
        kmod_rt::pci(0x10ec, 0x8161),
        kmod_rt::pci(0x10ec, 0x8136),
        kmod_rt::pci(0x10ec, 0x8169),
        kmod_rt::pci(0x10ec, 0x8167),
        kmod_rt::pci(0x10ec, 0x8125)
    ]
}

fn copy_out(s: &str, buf: *mut u8, cap: usize) -> usize {
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

extern "C" fn send(_: usize, b: *const u8, len: usize) -> bool {
    r8169::send_packet(unsafe { core::slice::from_raw_parts(b, len) })
}
extern "C" fn tx_ready(_: usize) -> bool { true }
extern "C" fn recv(_: usize, b: *mut u8, cap: usize) -> i32 {
    match r8169::poll_receive(unsafe { core::slice::from_raw_parts_mut(b, cap) }) {
        Some(n) => n as i32,
        None => -1,
    }
}
extern "C" fn rx_rearm(_: usize) -> bool { r8169::rx_rearm() }
extern "C" fn rx_irq_driven(_: usize) -> bool { r8169::rx_irq_driven() }
extern "C" fn mac(_: usize, out: *mut u8) -> bool {
    match r8169::mac_address() {
        Some(m) => { unsafe { core::ptr::copy_nonoverlapping(m.as_ptr(), out, 6); } true }
        None => false,
    }
}
extern "C" fn link(_: usize, up: *mut bool, mbps: *mut u32, full: *mut bool) {
    let (u, m, f) = r8169::link();
    unsafe { *up = u; *mbps = m; *full = f; }
}
extern "C" fn link_gen(_: usize) -> u32 { r8169::link_generation() }
extern "C" fn info(_: usize, buf: *mut u8, cap: usize) -> usize {
    let mut s = String::new();
    r8169::info_lines(&mut s);
    copy_out(&s, buf, cap)
}
extern "C" fn rx_all(_: usize, on: bool) -> bool { r8169::rx_all(on) }
extern "C" fn driver_name(_: usize, buf: *mut u8, cap: usize) -> usize { copy_out("r8169", buf, cap) }

static OPS: kmod_kapi::netdev::KNetifOps = kmod_kapi::netdev::KNetifOps {
    send, tx_ready, recv, rx_rearm, rx_irq_driven, mac, link, link_gen, info, driver_name,
};

extern "C" fn pm_shutdown(_: usize, buf: *mut u8, cap: usize) -> i32 {
    match r8169::shutdown() { Some(m) => copy_out(&m, buf, cap) as i32, None => 0 }
}

extern "C" fn pm_unload(_: usize, buf: *mut u8, cap: usize) -> i32 {
    match r8169::unload_quiesce() { Some(m) => copy_out(&m, buf, cap) as i32, None => 0 }
}

static DONE: AtomicBool = AtomicBool::new(false);

fn init() -> i32 {
    if DONE.swap(true, Ordering::SeqCst) { return -16; }
    r8169::init(kmod_kapi::cmdline());
    if !r8169::present() { return -19; }
    match kmod_kapi::netdev::register(kmod_kapi::netdev::Kind::Wired, "eth", &OPS, 0) {
        Ok(id) => {
            kmod_kapi::netdev::set_rx_all(id, rx_all);
            kmod_rt::kinfo!("registered netif {}", id);
        }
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
    let n = r8169::free_rings();
    kmod_rt::kinfo!("freed {} DMA pages", n);
}
