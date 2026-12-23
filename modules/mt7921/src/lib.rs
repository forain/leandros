//! MediaTek MT7921K (RZ608) Wi-Fi (orch/designs/mt7921.md).
//!
//! The chip logic is `drivers/src/mt76/{op,dma,mcu,fw,regs}.rs`, shared with the host tests. Two ways in:
//!
//! * `mt7921.sim=1`: the driver probes against `mt76/sim.rs` (a firmware + air mock over a heap-backed DMA
//!   area), so QEMU can run the whole bring-up with no card. It needs the two firmware files in
//!   `/lib/firmware/mediatek/` (patch + RAM, staged by `ports/alpine/firmware.list`) and the mounted root.
//! * PCI 14c3:0608 (and 14c3:7961): the module autoloads for the real card but stays DORMANT. It logs that the
//!   card was found and returns -19, touching nothing. `mt7921=1 mt7921.test=bm1|bm2|bm3` runs one bare-metal
//!   trial (src/pci.rs), hands the card back and returns -19 as well.
//! * `mt7921=1 mt7921.net=1`: the real card becomes a Wi-Fi interface (src/net.rs, x86_64). Off by default until
//!   the trials passed on a real card. With `mt7921.sim=1`, `mt7921.net=1` registers the mock's radio the same way.
//!
//! On success a `wifi` netif (driver `mt7921`; without `mt7921.net=1` it has no radio) carries the `mt7921:` line, which the net server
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
mod net;
mod pci;

/// What the shared Wi-Fi files expect of the kernel.
pub mod kenv {
    pub use kmod_kapi::{mm, sched, serial_raw};
    pub fn wifi_register(ops: &crate::wifi_radio::KWifiRadioOps, ctx: usize, legacy: *const crate::wifi_radio::KLegacy) -> i32 {
        kmod_kapi::wifi::register(ops as *const _ as *const u8, ctx, legacy as *const u8)
    }
}
#[path = "../../../drivers/src/wifi_pure.rs"]
#[allow(dead_code)]
pub mod wifi_pure;
#[path = "../../../drivers/src/wifi_radio.rs"]
#[allow(dead_code)]
pub mod wifi_radio;
#[path = "../../../drivers/src/wifi_frame.rs"]
#[allow(dead_code)]
pub mod wifi_frame;
#[path = "../../../drivers/src/wifi_ht.rs"]
#[allow(dead_code)]
pub mod wifi_ht;
#[path = "../../../drivers/src/wifi_crypto.rs"]
#[allow(dead_code)]
pub mod wifi_crypto;
#[path = "../../../drivers/src/wifi_sae.rs"]
#[allow(dead_code)]
pub mod wifi_sae;
#[path = "../../../drivers/src/iwl_sae.rs"]
#[allow(dead_code)]
pub mod iwl_sae;
#[path = "../../../drivers/src/wifi_sta.rs"]
#[allow(dead_code)]
pub mod wifi_sta;

use mt76::bus::SharedMem;
use mt76::dma::{Dev, Layout};
use mt76::op::{self, HwInfo};
use mt76::mcu::ScanReq;
use mt76::sim::{Sec, Sim, SimAp, SimConfig, StaticAir};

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
    /// Networks the bring-up scan heard.
    nets: usize,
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

/// Two networks for the mock's radio, one per band.
fn sim_air() -> StaticAir {
    let ap = |ssid: &str, last, band, chan, sec| SimAp {
        ssid: ssid.as_bytes().to_vec(), bssid: [0x02, 0x57, 0x53, 0, 0, last], band, chan, rssi: -50, sec, hidden: false,
    };
    StaticAir::new(alloc::vec![ap("sim-24", 1, 1, 6, Sec::Wpa2Psk), ap("sim-5", 2, 2, 149, Sec::Sae)])
}

/// `radio` registers the radio; the netif follows. What fails is undone.
fn register_with_radio<F: FnOnce() -> Result<(), i32>>(radio: F) -> i32 {
    if let Err(e) = radio() {
        kmod_rt::kerr!("mt7921: the radio was not registered: {}", e);
        return e;
    }
    match kmod_kapi::netdev::register(kmod_kapi::netdev::Kind::Wifi, "wifi", &OPS, 0) {
        Ok(id) => {
            kmod_rt::kinfo!("mt7921: registered netif {}", id);
            let _ = kmod_kapi::pm::register(None, None, Some(pm_shutdown), 0);
            0
        }
        Err(e) => {
            kmod_rt::kerr!("mt7921: netdev_register failed: {}", e);
            if let Some(m) = net::stop() { kmod_rt::kinfo!("{}", m); }
            net::wait_manager();
            e
        }
    }
}

fn init_sim(radio: bool) -> i32 {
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
            dev.r.bus.set_air(alloc::boxed::Box::new(sim_air()));
            if radio {
                return register_with_radio(move || net::start(dev, info, patch, ram, || {}));
            }
            let req = ScanReq { active: true, chans: op::world_channels(), ..Default::default() };
            let nets = match op::hw_scan(&mut dev, &mut 0, &req, 10_000) {
                Ok(l) => l.len(),
                Err(e) => { kmod_rt::kerr!("mt7921: sim: scan failed: {:?}", e); 0 }
            };
            *STATE.lock() = Some(Up { dev, info, nets });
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
    let Some(mut up) = STATE.lock().take() else { return net::stop() };
    let r = op::shutdown(&mut up.dev);
    Some(shutdown_line(&r, &up.info))
}

fn shutdown_line(r: &Result<(), op::OpErr>, info: &HwInfo) -> String {
    match r {
        Ok(()) => alloc::format!("mt7921: shutdown clean (driver-own, DMA cleanup, WFSYS reset, firmware-own); {}", info.proc_line()),
        Err(e) => alloc::format!("mt7921: shutdown FAILED: {:?}", e),
    }
}

fn copy_out(s: &str, buf: *mut u8, cap: usize) -> usize {
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

extern "C" fn send(_: usize, b: *const u8, len: usize) -> bool { net::send(unsafe { core::slice::from_raw_parts(b, len) }) }
extern "C" fn tx_ready(_: usize) -> bool { net::tx_ready() }
extern "C" fn recv(_: usize, b: *mut u8, cap: usize) -> i32 {
    match net::recv(unsafe { core::slice::from_raw_parts_mut(b, cap) }) { Some(n) => n as i32, None => -1 }
}
extern "C" fn rx_rearm(_: usize) -> bool { net::rx_pending() }
/// The radio thread kicks the net daemon for every frame.
extern "C" fn rx_irq_driven(_: usize) -> bool { true }
extern "C" fn mac(_: usize, out: *mut u8) -> bool {
    match STATE.try_lock().and_then(|g| g.as_ref().map(|u| u.info.mac)).or_else(net::mac) {
        Some(m) => { unsafe { core::ptr::copy_nonoverlapping(m.as_ptr(), out, 6); } true }
        None => false,
    }
}
extern "C" fn link(_: usize, up: *mut bool, mbps: *mut u32, full: *mut bool) {
    unsafe { *up = net::link_up(); *mbps = 0; *full = true; }
}
extern "C" fn link_gen(_: usize) -> u32 { net::link_gen() }
extern "C" fn info(_: usize, buf: *mut u8, cap: usize) -> usize {
    let s = match STATE.try_lock() {
        Some(g) => match g.as_ref() {
            Some(u) => alloc::format!("driver: mt7921\n{}\nmt7921_state: sim, firmware running, no radio registered yet\nmt7921_scan: {} networks\n", u.info.proc_line(), u.nets),
            None => net::info_lines().unwrap_or_default(),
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

/// Reads the firmware the stage needs before the card is touched.
fn trial(d: &kmod_kapi::pci::PciDevice, name: &str, stage: pci::Stage) {
    let (mut patch, mut ram) = (Vec::new(), Vec::new());
    if stage > pci::Stage::Identify {
        let (Ok(p), Ok(r)) = (read_fw(PATCH), read_fw(RAM)) else {
            kmod_rt::kerr!("mt7921: {}: FAIL: firmware files missing, card not touched", name);
            return;
        };
        (patch, ram) = (p, r);
    }
    pci::trial(d, stage, name, patch, ram);
}

/// The real card as a network interface.
fn init_card(d: &kmod_kapi::pci::PciDevice) -> i32 {
    let patch = match read_fw(PATCH) { Ok(v) => v, Err(e) => return e };
    let ram = match read_fw(RAM) { Ok(v) => v, Err(e) => return e };
    match pci::bring_up(d, &patch, &ram) {
        Some((dev, info)) => register_with_radio(move || net::start(dev, info, patch, ram, pci::off)),
        None => -5,
    }
}

fn init() -> i32 {
    if DONE.swap(true, Ordering::SeqCst) { return -16; }
    let cl = kmod_kapi::cmdline();
    let rc = if knob(cl, "mt7921.sim") == Some("1") {
        let radio = knob(cl, "mt7921.net") == Some("1");
        let rc = init_sim(radio);
        if rc == 0 && !radio {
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
        let on = knob(cl, "mt7921") == Some("1");
        let test = knob(cl, "mt7921.test").filter(|_| on);
        if let Some(d) = real.as_ref().filter(|_| on && test.is_none() && knob(cl, "mt7921.net") == Some("1")) {
            let rc = init_card(d);
            if rc != 0 { DONE.store(false, Ordering::SeqCst); }
            return rc;
        }
        if let Some(d) = real {
            match test.and_then(|t| Some((t, pci::Stage::parse(t)?))) {
                Some((name, stage)) => trial(&d, name, stage),
                None => kmod_rt::kwarn!("mt7921: {:04x}:{:04x} at {:02x}:{:02x}.{} found; dormant, the card is not touched (trials: mt7921=1 mt7921.test=bm1|bm2|bm3)",
                    d.vendor_id, d.device_id, d.bus, d.dev, d.func),
            }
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
    // Only when the connection manager is out of this code may it go.
    net::wait_manager();
    // It may have held the card for longer than `shutdown` waits.
    if let Some(m) = net::stop() { kmod_rt::kinfo!("{}", m); }
}
