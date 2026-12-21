//! MediaTek MT7921K (RZ608) Wi-Fi, operational-mode bring-up (lane `mtup`, orch/designs/mt7921.md).
//!
//! The chip logic is `drivers/src/mt76/{op,dma,mcu,fw,regs}.rs`, shared with the host tests. Two ways in:
//!
//! * `mt7921.sim=1`: the driver probes against `mt76/sim.rs` (a firmware + air mock over a heap-backed DMA
//!   area), so QEMU can run the whole bring-up with no card. It needs the two firmware files in
//!   `/lib/firmware/mediatek/` (patch + RAM, staged by `ports/alpine/firmware.list`) and the mounted root.
//! * PCI 14c3:0608 (and 14c3:7961): the module autoloads for the real card but stays DORMANT. It logs that the
//!   card was found and returns -19, touching nothing. Real-hardware bring-up (BAR0 + below-4 GiB DMA glue) is
//!   the bare-metal windows BM1/BM2 and needs the user's explicit OK (project board, MT7921).
//!
//! On success a `wifi` netif (driver `mt7921`, no radio yet) carries the `mt7921:` line, which the net server
//! appends to `/proc/net/wifi` and `/proc/net/nic`. Unloading, rebooting and kexec run the shutdown order of
//! design 2.1 step 8 (driver-own, DMA cleanup, WFSYS reset, firmware-own).
//!
//! Licensing: the mt76 translation carries BSD-3-Clause-Clear (drivers/src/mt76/LICENSE.mt76).
#![no_std]

extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

#[path = "../../../drivers/src/mt76/mod.rs"]
#[allow(dead_code)]
mod mt76;

use mt76::bus::SharedMem;
use mt76::dma::{Dev, Layout};
use mt76::op::{self, HwInfo};
use mt76::sim::{Sim, SimConfig};

kmod_rt::module! {
    name: "mt7921",
    init: init,
    exit: exit,
    ids: [
        kmod_rt::pci(0x14c3, 0x0608),
        kmod_rt::pci(0x14c3, 0x7961)
    ]
}

const PATCH: &str = "/lib/firmware/mediatek/WIFI_MT7961_patch_mcu_1_2_hdr.bin";
const RAM: &str = "/lib/firmware/mediatek/WIFI_RAM_CODE_MT7961_1.bin";

type SimDev = Dev<Sim<SharedMem>, SharedMem>;

struct Up {
    dev: SimDev,
    info: HwInfo,
}
// SAFETY: the mock's memory is an Rc only this module's state owns; every access is under STATE's lock.
unsafe impl Send for Up {}

static STATE: Mutex<Option<Up>> = Mutex::new(None);
static DONE: AtomicBool = AtomicBool::new(false);

fn knob<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
}

fn read_fw(path: &str) -> Result<Vec<u8>, i32> {
    use kmod_kapi::sys_common::{fw_release, fw_request, fw_root_ready};
    if !fw_root_ready() {
        kmod_rt::kerr!("mt7921: root filesystem not mounted, cannot read {}", path);
        return Err(-11);
    }
    match fw_request(path, 8 << 20) {
        Some((h, p, len)) => {
            let v = unsafe { core::slice::from_raw_parts(p, len) }.to_vec();
            fw_release(h);
            Ok(v)
        }
        None => {
            kmod_rt::kerr!("mt7921: {} not found", path);
            Err(-2)
        }
    }
}

fn init_sim() -> i32 {
    let patch = match read_fw(PATCH) { Ok(v) => v, Err(e) => return e };
    let ram = match read_fw(RAM) { Ok(v) => v, Err(e) => return e };
    let mem = SharedMem::new(0x1000_0000, 4 << 20);
    let sim = match Sim::new(SimConfig::default(), &patch, &ram, mem.clone()) {
        Ok(s) => s,
        Err(e) => { kmod_rt::kerr!("mt7921: sim: firmware rejected: {:?}", e); return -22; }
    };
    let mut dev = Dev::new(sim, mem, Layout::small());
    match op::bring_up(&mut dev, &patch, &ram) {
        Ok(info) => {
            kmod_rt::kinfo!("{}", info.proc_line());
            kmod_rt::kinfo!("mt7921: sim: firmware running");
            *STATE.lock() = Some(Up { dev, info });
            0
        }
        Err(e) => {
            kmod_rt::kerr!("mt7921: sim bring-up failed: {:?}", e);
            let r = op::shutdown(&mut dev);
            kmod_rt::kinfo!("mt7921: shutdown after failed bring-up: {:?}", r);
            -5
        }
    }
}

/// Design 2.1 step 8 on whatever is up; the message names the outcome.
fn do_shutdown() -> Option<String> {
    let mut up = STATE.lock().take()?;
    let r = op::shutdown(&mut up.dev);
    Some(match r {
        Ok(()) => alloc::format!("mt7921: shutdown clean (driver-own, DMA cleanup, WFSYS reset, firmware-own); {}", up.info.proc_line()),
        Err(e) => alloc::format!("mt7921: shutdown FAILED: {:?}", e),
    })
}

fn copy_out(s: &str, buf: *mut u8, cap: usize) -> usize {
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

extern "C" fn send(_: usize, _b: *const u8, _len: usize) -> bool { false }
extern "C" fn tx_ready(_: usize) -> bool { false }
extern "C" fn recv(_: usize, _b: *mut u8, _cap: usize) -> i32 { -1 }
extern "C" fn rx_rearm(_: usize) -> bool { false }
extern "C" fn rx_irq_driven(_: usize) -> bool { false }
extern "C" fn mac(_: usize, out: *mut u8) -> bool {
    match STATE.try_lock().and_then(|g| g.as_ref().map(|u| u.info.mac)) {
        Some(m) => { unsafe { core::ptr::copy_nonoverlapping(m.as_ptr(), out, 6); } true }
        None => false,
    }
}
extern "C" fn link(_: usize, up: *mut bool, mbps: *mut u32, full: *mut bool) {
    unsafe { *up = false; *mbps = 0; *full = true; }
}
extern "C" fn link_gen(_: usize) -> u32 { 0 }
extern "C" fn info(_: usize, buf: *mut u8, cap: usize) -> usize {
    let s = match STATE.try_lock() {
        Some(g) => match g.as_ref() {
            Some(u) => alloc::format!("driver: mt7921\n{}\nmt7921_state: sim, firmware running, no radio registered yet\n", u.info.proc_line()),
            None => String::new(),
        },
        None => String::new(),
    };
    copy_out(&s, buf, cap)
}
extern "C" fn driver_name(_: usize, buf: *mut u8, cap: usize) -> usize { copy_out("mt7921", buf, cap) }

static OPS: kmod_kapi::netdev::KNetifOps = kmod_kapi::netdev::KNetifOps {
    send, tx_ready, recv, rx_rearm, rx_irq_driven, mac, link, link_gen, info, driver_name,
};

extern "C" fn pm_shutdown(_: usize, buf: *mut u8, cap: usize) -> i32 {
    match do_shutdown() { Some(m) => copy_out(&m, buf, cap) as i32, None => 0 }
}

fn init() -> i32 {
    if DONE.swap(true, Ordering::SeqCst) { return -16; }
    let cl = kmod_kapi::cmdline();
    let rc = if knob(cl, "mt7921.sim") == Some("1") {
        let rc = init_sim();
        if rc == 0 {
            match kmod_kapi::netdev::register(kmod_kapi::netdev::Kind::Wifi, "wifi", &OPS, 0) {
                Ok(id) => {
                    kmod_rt::kinfo!("mt7921: registered netif {}", id);
                    let _ = kmod_kapi::pm::register(None, None, Some(pm_shutdown), 0);
                }
                Err(e) => {
                    kmod_rt::kerr!("mt7921: netdev_register failed: {}", e);
                    if let Some(m) = do_shutdown() { kmod_rt::kinfo!("{}", m); }
                    DONE.store(false, Ordering::SeqCst);
                    return e;
                }
            }
        }
        rc
    } else {
        // Dormant: identify the card and leave it alone.
        let real = kmod_kapi::pci::find_device(0x14c3, 0x0608).or_else(|| kmod_kapi::pci::find_device(0x14c3, 0x7961));
        if let Some(d) = real {
            kmod_rt::kwarn!("mt7921: {:04x}:{:04x} at {:02x}:{:02x}.{} found; dormant, the card is not touched (real-hardware bring-up is the BM1/BM2 window lane)",
                d.vendor_id, d.device_id, d.bus, d.dev, d.func);
        }
        -19
    };
    if rc != 0 { DONE.store(false, Ordering::SeqCst); }
    rc
}

fn exit() {
    match do_shutdown() {
        Some(m) => kmod_rt::kinfo!("{}", m),
        None => kmod_rt::kinfo!("mt7921: nothing up"),
    }
}
