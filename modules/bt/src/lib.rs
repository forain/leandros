//! Bluetooth over USB (btusb) as a loadable module. The Intel and MediaTek set-up (`btintel`, `btmtk`) and
//! the H4 reassembly (`usb_reasm`) are the SAME source as the built-in (`drivers/src/bt`); the transport is
//! the kapi USB BT pipe and the node is the kernel's /dev/hci0 through `kapi_hci_*`. Bound by the
//! `usb * * e0 01 01` alias through the class registry. HCI core, the Pi UART transport, btd and
//! bthid stay in the kernel. Command line: `bt=0` skips the driver, `bt.skip=<vendor id, hex>` leaves one
//! vendor's controllers alone, `btusb.fw=0` skips the Intel/MediaTek download. The MediaTek set-up of this module
//! has not run on a real controller yet: it needs `bt.mtk=1`, without it the controller is used as found. Firmware:
//! /lib/firmware/intel/ibt-<variant>-<revid>.{sfi,ddc}, /lib/firmware/mediatek/BT_RAM_CODE_MT7961_1[a]_2_hdr.bin.
#![no_std]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::format;
use alloc::vec::Vec;
use kmod_abi::KUsbIf;
use kmod_kapi::{hci, usb as kusb};

#[path = "../../../drivers/src/bt/btintel.rs"]
mod btintel;
#[path = "../../../drivers/src/bt/btmtk.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod btmtk;
#[path = "../../../drivers/src/bt/usb_reasm.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod usb_reasm;

use usb_reasm::{Reasm, H4_ACL, H4_EVENT};

macro_rules! blog { ($($a:tt)*) => { kmod_rt::kinfo!("[btusb] {}", format!($($a)*)) } }

fn now_ms() -> u64 { kmod_kapi::sched::monotonic_ns() / 1_000_000 }
fn msleep(ms: u64) { kmod_kapi::sched::kthread::msleep(ms) }
fn yield_now() { kmod_kapi::sys_common::yield_now() }

fn opt<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline.split_whitespace().find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

const FW_DIR: &str = "/lib/firmware/intel/";
const FW_DIR_MTK: &str = "/lib/firmware/mediatek/";

fn load_fw(dir: &str, name: &str) -> Option<Vec<u8>> {
    let t0 = now_ms();
    while !kmod_kapi::sys_common::fw_root_ready() {
        if now_ms() - t0 > 120_000 { blog!("root filesystem not mounted within 120 s"); return None; }
        msleep(250);
    }
    let (h, p, n) = kmod_kapi::sys_common::fw_request(&format!("{}{}", dir, name), 4 << 20)?;
    let v = unsafe { core::slice::from_raw_parts(p, n) }.to_vec();
    kmod_kapi::sys_common::fw_release(h);
    Some(v)
}

/// Receive side shared by the set-up link and the pump: raw chunks -> H4 packets.
struct Rx { pipe: u64, ev: Reasm, bev: Reasm, acl: Reasm, buf: [u8; 1024], gone: bool }

impl Rx {
    /// Poll once; completed H4 packets go to `out` as (is_acl, packet). false = nothing/busy.
    fn pull(&mut self, boot: bool, out: &mut Vec<Vec<u8>>) -> bool {
        match kusb::bt_poll(self.pipe, &mut self.buf) {
            Ok((n, fl)) => {
                if fl & kusb::BT_RESET_EV != 0 { self.ev.reset(); }
                if fl & kusb::BT_RESET_ACL != 0 { self.bev.reset(); self.acl.reset(); }
                if n == 0 { return false; }
                let c = &self.buf[..n.min(self.buf.len())];
                if fl & kusb::BT_BULK == 0 { self.ev.push(c, out) }
                else if boot { self.bev.push(c, out) }
                else { self.acl.push(c, out) }
                true
            }
            Err(-19) => { self.gone = true; false }
            Err(_) => false,
        }
    }
}

struct Link { rx: Rx, handle: u64, q: VecDeque<Vec<u8>>, boot: bool }

impl btintel::Link for Link {
    fn send_cmd(&mut self, pkt: &[u8], bulk: bool) -> bool {
        let r = kusb::bt_send(self.rx.pipe, bulk as u32, pkt);
        if let Err(e) = r { blog!("send {:02x}{:02x} failed: {}", pkt[1], pkt[0], e); }
        r.is_ok()
    }
    fn event(&mut self, timeout_ms: u32) -> Option<Vec<u8>> {
        let (t0, end) = (now_ms(), now_ms() + timeout_ms as u64);
        loop {
            if let Some(e) = self.q.pop_front() { return Some(e[1..].to_vec()); }
            if self.rx.gone { return None; }
            let mut out = Vec::new();
            let any = self.rx.pull(self.boot, &mut out);
            self.q.extend(out);
            if any { continue; }
            let now = now_ms();
            if now >= end { return None; }
            if now - t0 < 3 { yield_now() } else { msleep(1) }
        }
    }
    fn now_ms(&mut self) -> u64 { now_ms() }
    fn operational(&mut self) { self.boot = false; self.rx.bev.reset(); }
    fn bootloader(&mut self) { self.boot = true; self.rx.bev.reset(); self.rx.ev.reset(); }
    fn log(&mut self, msg: &str) { blog!("{}", msg) }
}

impl Link {
    /// Vendor control IN on EP0; the bytes the controller sent.
    fn vendor_in(&mut self, request: u8, value: u16, index: u16, buf: &mut [u8]) -> Result<usize, i32> {
        let s = kmod_abi::KUsbSetup { request_type: 0xC0, request, value, index, length: buf.len() as u16 };
        kusb::ctrl(self.handle, &s, buf, 2000)
    }
}

impl btmtk::Link for Link {
    fn reg_read(&mut self, reg: u32) -> Option<u32> {
        let mut b = [0u8; 4];
        match self.vendor_in(0x63, (reg >> 16) as u16, reg as u16, &mut b) {
            Ok(4) => Some(u32::from_le_bytes(b)),
            _ => None,
        }
    }
    fn send_cmd(&mut self, pkt: &[u8]) -> bool { btintel::Link::send_cmd(self, pkt, false) }
    fn wmt_recv(&mut self) -> Option<Vec<u8>> {
        let mut b = [0u8; 64];
        match self.vendor_in(1, 0x30, 0, &mut b) {
            Ok(n) if n > 0 => Some(b[..n].to_vec()),
            _ => None,
        }
    }
    fn event(&mut self, timeout_ms: u32) -> Option<Vec<u8>> { btintel::Link::event(self, timeout_ms) }
    fn now_ms(&mut self) -> u64 { now_ms() }
    fn sleep_ms(&mut self, ms: u32) { msleep(ms as u64) }
    fn log(&mut self, msg: &str) { blog!("{}", msg) }
}

fn park() -> ! { loop { msleep(3_600_000); } }

fn run(pipe: u64, handle: u64, vid: u16, fw: bool, mtk: bool) {
    let rx = Rx { pipe, ev: Reasm::new(H4_EVENT), bev: Reasm::new(H4_EVENT), acl: Reasm::new(H4_ACL), buf: [0; 1024], gone: false };
    let mut link = Link { rx, handle, q: VecDeque::new(), boot: true };
    if vid == 0x8087 && fw {
        let t = now_ms();
        match btintel::setup(&mut link, &mut |n| load_fw(FW_DIR, n)) {
            Ok(r) => blog!("intel set-up done in {} ms ({}{} DDC records)", now_ms() - t,
                           if r.already_operational { "firmware already running, " } else { "" }, r.ddc_records),
            Err(e) => { blog!("fail stage=intel {}", e.describe()); park(); }
        }
    }
    if vid == 0x0e8d && fw && !mtk {
        blog!("MediaTek set-up is off (bt.mtk=1 turns it on)");
    }
    if vid == 0x0e8d && fw && mtk {
        link.boot = false; // MediaTek answers on EP0/interrupt, never on bulk IN
        let t = now_ms();
        match btmtk::setup(&mut link, &mut |n| load_fw(FW_DIR_MTK, n)) {
            Ok(r) => blog!("mediatek set-up done in {} ms ({}: {} sections, {} already in the chip, {} bytes in {} chunks)",
                           now_ms() - t, r.fw, r.sections, r.already_done, r.downloaded_bytes, r.chunks),
            Err(e) => { blog!("fail stage=mediatek {}", e.describe()); park(); }
        }
    }
    let leftover = link.q.len();
    let mut rx = link.rx;
    rx.ev.reset(); rx.acl.reset();
    let h = match hci::register() {
        Ok(h) => h,
        Err(e) => { blog!("/dev/hci0 not available ({})", e); park(); }
    };
    blog!("/dev/hci0 ready ({} stale set-up events dropped)", leftover);
    pump(&mut rx, h)
}

fn pump(rx: &mut Rx, h: u64) -> ! {
    let (mut idle, mut send_errs, mut sco_drops, mut logged) = (0u32, 0u32, 0u64, 0u64);
    let mut out = Vec::new();
    let mut tx = alloc::vec![0u8; 70_000];
    loop {
        let mut changed = false;
        rx.pull(false, &mut out);
        for p in out.drain(..) { hci::rx(h, &p); changed = true; }
        if rx.gone {
            blog!("controller gone: /dev/hci0 dead");
            hci::unregister(h);
            loop { msleep(1000); }
        }
        while let Some(n) = hci::tx_pop(h, &mut tx) {
            changed = true;
            let r = match tx[0] {
                0x01 => kusb::bt_send(rx.pipe, 0, &tx[1..n]),
                0x02 => kusb::bt_send(rx.pipe, 1, &tx[1..n]),
                _ => { sco_drops += 1; Ok(()) }
            };
            if let Err(e) = r {
                send_errs += 1;
                if send_errs <= 16 { blog!("send type {} failed: {}", tx[0], e); }
            }
        }
        let drops = hci::rx_drops(h);
        if drops != logged { blog!("rx drop n={} (sco tx dropped {})", drops, sco_drops); logged = drops; }
        if changed { hci::notify(h); idle = 0; } else { idle = idle.saturating_add(1); }
        if idle < 64 { yield_now() } else { msleep(if !hci::is_open(h) { 100 } else if idle < 2000 { 1 } else { 20 }) }
    }
}

extern "C" fn probe(intf: *const KUsbIf, _ctx: usize) -> i32 {
    let i = unsafe { &*intf };
    let cl = kmod_kapi::cmdline();
    if opt(cl, "bt") == Some("0") { return -19; }
    if opt(cl, "bt.skip").and_then(|v| u16::from_str_radix(v, 16).ok()) == Some(i.vid) {
        blog!("controller {:04x}:{:04x} left alone (bt.skip)", i.vid, i.pid);
        return -19;
    }
    let fw = opt(cl, "btusb.fw") != Some("0");
    let mtk = opt(cl, "bt.mtk") == Some("1");
    let pipe = match kusb::bt_open(i.handle) {
        Ok(p) => p,
        Err(e) => { blog!("slot {}: no usable HCI interface ({})", i.slot, e); return -19; }
    };
    blog!("controller {:04x}:{:04x} on slot {}", i.vid, i.pid, i.slot);
    let (vid, handle) = (i.vid, i.handle);
    if kmod_kapi::sched::kthread::spawn("btusb", move || run(pipe, handle, vid, fw, mtk)).is_none() {
        blog!("thread spawn failed");
        kusb::bt_close(pipe);
        return -5;
    }
    0
}

/// The controller left the bus: the pump sees `Gone` on its next poll and marks /dev/hci0 dead.
extern "C" fn detach(_handle: u64, _ctx: usize) {}

const IDS: [kmod_abi::KmodDevId; 1] = [kmod_rt::usb(0xffff, 0xffff, 0xE0_01_01, 0xFF_FF_FF)];

kmod_rt::module! {
    name: "bt",
    init: init,
    ids: [kmod_rt::usb(0xffff, 0xffff, 0xE0_01_01, 0xFF_FF_FF)],
}

fn init() -> i32 {
    if let Err(e) = kusb::class_register(&IDS, probe, Some(detach), 0) {
        kmod_rt::kerr!("usb_class_register failed: {}", e);
        return e;
    }
    0
}
