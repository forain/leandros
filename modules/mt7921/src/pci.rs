//! The real card: BAR0, DMA memory below 4 GiB, and the bare-metal trials
//! (`mt7921=1 mt7921.test=bm1|bm2|bm3`). Polled, no interrupt is enabled.
//!
//! * `bm1`: firmware-own / driver-own handshake, chip id and revision, chip handed back. Nothing is reset or
//!   downloaded and the card never masters the bus.
//! * `bm2`: `bm1`, then WFSYS reset, DMA rings, patch + RAM download, N9 ready, `GET_NIC_CAPAB` (MAC address).
//! * `bm3`: `bm2`, then the country list, calibration, MAC set-up and one listen-only scan.
//!
//! Every trial ends with the shutdown order Linux's own driver uses, so mt7921e can probe the card afterwards.
use alloc::vec::Vec;
use kmod_kapi::mm::{self, buddy, kva::CacheMode};
use kmod_kapi::pci::{PciDevice, PciFunction};

use crate::mt76::bus::{Mmio, PagePool, Pages};
use crate::mt76::dma::{Dev, Layout};
use crate::mt76::op;

/// BAR0 is 1 MiB and every register offset the driver uses is below that.
const BAR_MIN: u64 = 0x10_0000;

pub struct Bar {
    va: usize,
}

impl Mmio for Bar {
    fn rr(&mut self, addr: u32) -> u32 {
        if addr as u64 > BAR_MIN - 4 {
            return 0xffff_ffff;
        }
        // SAFETY: inside the mapping (`open` checked its size).
        unsafe { ((self.va + addr as usize) as *const u32).read_volatile() }
    }
    fn wr(&mut self, addr: u32, val: u32) {
        if addr as u64 > BAR_MIN - 4 {
            return;
        }
        // Descriptors and buffers must be in memory before a doorbell.
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        // SAFETY: as above.
        unsafe { ((self.va + addr as usize) as *mut u32).write_volatile(val) }
    }
    fn pause(&mut self) {
        kmod_kapi::sched::kthread::msleep(1);
    }
}

pub struct LowPages;

impl Pages for LowPages {
    fn alloc(&mut self, order: usize) -> Option<u32> {
        buddy::alloc_below(order, 1 << 32).map(|p| p as u32)
    }
    fn free(&mut self, phys: u32, order: usize) {
        buddy::free(phys as usize, order)
    }
    fn ptr(&self, phys: u32) -> *mut u8 {
        mm::phys_to_virt(phys as usize) as *mut u8
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Identify,
    Firmware,
    Scan,
}

impl Stage {
    pub fn parse(s: &str) -> Option<Stage> {
        match s {
            "bm1" => Some(Stage::Identify),
            "bm2" => Some(Stage::Firmware),
            "bm3" => Some(Stage::Scan),
            _ => None,
        }
    }
}

/// D0, memory decoding on, no INTx, no MSI (nobody handles one), BAR0 mapped.
fn open(f: &PciFunction) -> Option<Bar> {
    if let Some(pm) = f.find_capability(0x01) {
        let s = f.read16(pm + 4);
        if s & 3 != 0 {
            f.write16(pm + 4, s & !3);
            kmod_kapi::sched::kthread::msleep(10);
        }
    }
    f.set_intx_disable(true);
    for (cap, enable) in [(0x05, 1u16), (0x11, 1 << 15)] {
        if let Some(c) = f.find_capability(cap) {
            let v = f.read16(c + 2);
            if v & enable != 0 {
                f.write16(c + 2, v & !enable);
            }
        }
    }
    let (va, size) = f.map_bar(0, CacheMode::Uncached)?;
    if size < BAR_MIN {
        kmod_rt::kerr!("mt7921: BAR0 is only {:#x} bytes", size);
        return None;
    }
    f.write16(0x04, f.read16(0x04) | 0x2);
    Some(Bar { va })
}

pub type RealDev = Dev<Bar, PagePool<LowPages>>;

fn run(d: &mut RealDev, stage: Stage, patch: &[u8], ram: &[u8]) -> Result<(), op::OpErr> {
    if stage == Stage::Identify {
        let (chip, rev) = op::probe_chip(d)?;
        kmod_rt::kinfo!("mt7921: chip {:04x} rev {:04x}, driver owns it", chip, rev);
        return Ok(());
    }
    if stage == Stage::Firmware {
        let (info, _) = op::run_firmware(d, patch, ram)?;
        kmod_rt::kinfo!("{}", info.proc_line());
        return Ok(());
    }
    let info = op::bring_up(d, patch, ram)?;
    kmod_rt::kinfo!("{}", info.proc_line());
    let req = crate::mt76::mcu::ScanReq { chans: op::world_channels(), ..Default::default() };
    let l = op::hw_scan(d, &mut 0, &req, 15_000)?;
    // counts only: names of networks do not belong in a log
    let on = |lo: u8, hi: u8| l.iter().filter(|b| (lo..=hi).contains(&b.chan)).count();
    kmod_rt::kinfo!("mt7921: scan: {} BSS ({} on 2.4 GHz, {} on 5 GHz), strongest {} dBm",
        l.len(), on(1, 14), on(32, 177), l.iter().map(|b| b.rssi).max().unwrap_or(0));
    Ok(())
}

/// The function the card in use sits on, for `off`.
static CARD: spin::Mutex<Option<PciFunction>> = spin::Mutex::new(None);

/// Off the bus: no DMA after this, so its pages may go back.
pub fn off() {
    if let Some(f) = CARD.lock().take() {
        f.set_bus_master(false);
    }
}

/// The card with its firmware running, for `net.rs`. On an error it is handed back.
pub fn bring_up(dev: &PciDevice, patch: &[u8], ram: &[u8]) -> Option<(RealDev, op::HwInfo)> {
    if cfg!(not(target_arch = "x86_64")) {
        kmod_rt::kerr!("mt7921: only for machines with DMA-coherent memory (x86_64)");
        return None;
    }
    let f = dev.function();
    let Some(bar) = open(&f) else {
        kmod_rt::kerr!("mt7921: BAR0 not usable");
        return None;
    };
    f.enable_mem_and_bus_master();
    let mut d = Dev::new(bar, PagePool::new(LowPages), Layout::default());
    *CARD.lock() = Some(f);
    match op::bring_up(&mut d, patch, ram) {
        Ok(info) => {
            kmod_rt::kinfo!("{}", info.proc_line());
            Some((d, info))
        }
        Err(e) => {
            let end = op::shutdown(&mut d);
            off();
            kmod_rt::kerr!("mt7921: bring-up failed: {:?}, hand-back {:?}", e, end);
            None
        }
    }
}

/// One trial on the real card. The module never stays loaded after it.
pub fn trial(dev: &PciDevice, stage: Stage, name: &str, patch: Vec<u8>, ram: Vec<u8>) {
    if cfg!(not(target_arch = "x86_64")) {
        kmod_rt::kerr!("mt7921: {}: only for machines with DMA-coherent memory (x86_64)", name);
        return;
    }
    let f = dev.function();
    let Some(bar) = open(&f) else {
        kmod_rt::kerr!("mt7921: {}: FAIL: BAR0 not usable", name);
        return;
    };
    if stage > Stage::Identify {
        f.enable_mem_and_bus_master();
    }
    let mut d = Dev::new(bar, PagePool::new(LowPages), Layout::default());
    let r = run(&mut d, stage, &patch, &ram);
    // bm1 changed nothing but the owner; everything else ends in a reset chip.
    let end = if stage == Stage::Identify { d.fw_pmctrl().map_err(op::OpErr::Dma) } else { op::shutdown(&mut d) };
    if stage > Stage::Identify {
        f.set_bus_master(false);
    }
    // Only now, with the device off the bus, may the DMA pages go back.
    drop(d);
    match (&r, &end) {
        (Ok(()), Ok(())) => kmod_rt::kinfo!("mt7921: {}: PASS, card handed back", name),
        _ => kmod_rt::kerr!("mt7921: {}: FAIL: {:?}, hand-back {:?}", name, r, end),
    }
}
