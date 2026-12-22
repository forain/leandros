//! Intel i801 SMBus host as a loadable module: the SAME hardware source as the built-in
//! (`drivers/src/i2c_i801_hw.rs`), with `kenv` pointing at the kmod-kapi shim. It registers one `protect` adapter with
//! the in-kernel i2c core (`kapi_i2c_adapter_register`), so `/dev/i2c-N` and the write policy gate live in the kernel.
//! Unloadable: `exit` unregisters the adapter (the core drains in-flight transfers; open fds answer ENODEV) and
//! `quiesce` gives the INUSE semaphore and HOSTC back. Autoloads by the PCI alias of every id in `IDS`.
#![no_std]

extern crate alloc;

mod kenv {
    pub use kmod_kapi::kdiag::delay_us;
    pub use kmod_kapi::{pci, serial_raw};
}

#[path = "../../../drivers/src/i2c_i801_hw.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod hw;

use core::sync::atomic::{AtomicU32, Ordering};
use kmod_abi::{sys, KI2cAdapterOps};

kmod_rt::module! {
    name: "i2c_i801",
    init: init,
    exit: exit,
    ids: [
        kmod_rt::pci(0x8086, 0x2930), kmod_rt::pci(0x8086, 0x9d23), kmod_rt::pci(0x8086, 0xa123),
        kmod_rt::pci(0x8086, 0xa2a3), kmod_rt::pci(0x8086, 0x9da3), kmod_rt::pci(0x8086, 0xa323),
        kmod_rt::pci(0x8086, 0x02a3), kmod_rt::pci(0x8086, 0x06a3), kmod_rt::pci(0x8086, 0x34a3),
        kmod_rt::pci(0x8086, 0xa0a3), kmod_rt::pci(0x8086, 0x43a3), kmod_rt::pci(0x8086, 0x7aa3),
        kmod_rt::pci(0x8086, 0x51a3), kmod_rt::pci(0x8086, 0x54a3)
    ]
}

const NO_NR: u32 = u32::MAX;
static NR: AtomicU32 = AtomicU32::new(NO_NR);

extern "C" fn functionality(_: usize) -> u32 { hw::functionality() }

extern "C" fn smbus_xfer(_: usize, addr: u16, _flags: u16, rw: u8, cmd: u8, size: u32, data: *mut u8) -> i32 {
    if data.is_null() { return -22; }
    hw::xfer(addr, rw, cmd, size, unsafe { &mut *(data as *mut [u8; 34]) })
}

extern "C" fn quiesce(_: usize) { hw::quiesce(); }

static OPS: KI2cAdapterOps = KI2cAdapterOps {
    size: core::mem::size_of::<KI2cAdapterOps>() as u32,
    _pad: 0,
    functionality,
    smbus_xfer: Some(smbus_xfer),
    master_xfer: None,
    quiesce: Some(quiesce),
};

extern "C" fn pm_quiesce(_: usize, _buf: *mut u8, _cap: usize) -> i32 { hw::quiesce(); 0 }

fn init() -> i32 {
    if NR.load(Ordering::SeqCst) != NO_NR { return -16; }
    match hw::probe(kmod_kapi::cmdline()) {
        Ok(msg) => kmod_rt::kinfo!("{}", msg),
        Err(e) => return e,
    }
    let name = "SMBus I801 adapter";
    let nr = unsafe { sys::kapi_i2c_adapter_register(kmod_kapi::owner(), &OPS, 0, name.as_ptr(), name.len(), 1) };
    if nr < 0 {
        hw::quiesce();
        kmod_rt::kerr!("adapter registration failed ({})", nr);
        return nr;
    }
    NR.store(nr as u32, Ordering::SeqCst);
    unsafe { sys::kapi_i2c_claim_io(kmod_kapi::owner(), nr as u32, hw::base(), hw::IO_LEN); }
    kmod_rt::kinfo!("registered as i2c-{}", nr);
    let ops = kmod_kapi::pm::KPmOps {
        size: core::mem::size_of::<kmod_kapi::pm::KPmOps>() as u32, phase: kmod_kapi::pm::pm_phase::PCI,
        suspend: None, resume: None, freeze: None, thaw: None, shutdown: Some(pm_quiesce),
        kexec_quiesce: Some(pm_quiesce), resume_check: None, unload_quiesce: None,
    };
    let _ = kmod_kapi::pm::register2(&ops, 0);
    0
}

fn exit() {
    let nr = NR.swap(NO_NR, Ordering::SeqCst);
    if nr != NO_NR { unsafe { sys::kapi_i2c_adapter_unregister(kmod_kapi::owner(), nr); } }
    hw::quiesce();
}
