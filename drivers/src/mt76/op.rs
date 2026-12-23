// SPDX-License-Identifier: BSD-3-Clause-Clear
//! MT7921 operational-mode bring-up and shutdown (lane `mtup`), generic over
//! the register bus and DMA memory so the same code runs against the real
//! BAR0 and against `mt76/sim.rs` (`mt7921.sim=1`).
//!
//! Translated from Linux's mt76: `mt7921/pci.c` (`mt7921_pci_probe`,
//! `mt7921e_unregister_device`), `mt7921/pci_mcu.c` (`mt7921e_mcu_init`),
//! `mt7921/mcu.c` (`mt7921_run_firmware`) and `mt792x_core.c`.
//!
//! Copyright (C) MediaTek Inc., Lorenzo Bianconi. Licensed under the Clear BSD
//! License (BSD-3-Clause-Clear): the full notice, conditions and disclaimer
//! are in drivers/src/mt76/LICENSE.mt76 and apply to this file.
//!
//! Bring-up (design 2.1, steps 3-7) in three stages, so a bare-metal trial can
//! stop after each: `probe_chip` (firmware-own then driver-own, chip id),
//! `run_firmware` (WFSYS reset, `mt7921_dma_init`, normal mode, L0s off, the
//! second driver-own handshake, patch + RAM download, N9 ready,
//! `GET_NIC_CAPAB` with the MAC address) and `init_hardware` (country list,
//! `EFUSE_BUFFER_MODE`, `mt7921_mac_init`), then the station's device and BSS
//! records. `hw_scan` runs an offloaded scan. Left out on purpose:
//! `FWLOG_2_HOST` (nothing here reads the firmware's log).
//!
//! Shutdown (step 8) is `mt7921e_unregister_device`'s order: driver-own, DMA
//! and tokens cleaned up, WFSYS reset, then firmware-own. It runs on every exit
//! path, because it is what lets Linux re-probe the card after a warm reset.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::bus::{DmaPool, Mmio};
use super::dma::{parse_rx_normal, DmaErr, Dev};
use super::mcu::{self, ce, ext, uni, VifLink};
use super::regs::*;

/// `MT_HW_CHIPID` of the MT7921 / MT7961 family.
pub const CHIP_ID_7961: u32 = 0x7961;
/// What `mt7921_pci_probe` calls a 0x7961 with `MT_HW_BOUND` bit 7 set. It
/// takes other firmware files, so it is refused.
pub const CHIP_ID_7920: u32 = 0x7920;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpErr {
    Dma(DmaErr),
    /// Not an MT7961: the id read, or 0x7920.
    WrongChip(u32),
    /// `GET_NIC_CAPAB` carried no usable MAC address.
    NoMac,
    /// The patch or RAM file did not parse.
    BadFirmware,
}

impl From<DmaErr> for OpErr {
    fn from(e: DmaErr) -> OpErr {
        OpErr::Dma(e)
    }
}

/// What the probe learned; also what `/proc/net/wifi` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwInfo {
    pub chip: u32,
    pub rev: u32,
    pub mac: [u8; 6],
    /// RAM-code version string from the file trailer (`mt76_connac2_fw_trailer`).
    pub fw_ver: String,
    /// RAM-code build date.
    pub fw_build: String,
    /// Patch build date (patch header).
    pub patch_build: String,
    /// Spatial streams (1 or 2), one antenna each.
    pub nss: u8,
}

impl HwInfo {
    /// The `/proc/net/wifi` line.
    pub fn proc_line(&self) -> String {
        let m = &self.mac;
        format!(
            "mt7921: chip {:04x} rev {:04x} fw '{}' ({}) patch {} mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            self.chip, self.rev, self.fw_ver, self.fw_build, self.patch_build, m[0], m[1], m[2], m[3], m[4], m[5]
        )
    }
}

fn trim(s: &str) -> String {
    String::from(s.trim_end_matches('\0').trim())
}

/// The identification half of `mt7921_pci_probe`: firmware-own then driver-own
/// (a chip that already belongs to the driver answers the first at once), then
/// the chip id and revision. Nothing is reset or started; `fw_pmctrl` hands an
/// untouched chip back.
pub fn probe_chip<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>) -> Result<(u32, u32), OpErr> {
    d.fw_pmctrl()?;
    d.drv_pmctrl()?;
    let mut chip = d.chip_id() & 0xffff;
    if chip == CHIP_ID_7961 && d.r.rr(HW_BOUND) & HW_BOUND_MT7920 != 0 {
        chip = CHIP_ID_7920;
    }
    let rev = d.chip_rev();
    if chip != CHIP_ID_7961 {
        return Err(OpErr::WrongChip(chip));
    }
    Ok((chip, rev))
}

/// From an identified chip to firmware running: the rest of `mt7921_pci_probe`
/// and `mt7921_run_firmware` up to the NIC capabilities.
pub fn run_firmware<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>, patch: &[u8], ram: &[u8]) -> Result<(HwInfo, mcu::NicCapab), OpErr> {
    let pinfo = super::fw::parse_patch(patch).map_err(|_| OpErr::BadFirmware)?;
    let rinfo = super::fw::parse_ram(ram).map_err(|_| OpErr::BadFirmware)?;
    let (chip, rev) = probe_chip(d)?;
    // Whatever ran before (another system's driver, a warm reboot) may have left
    // firmware and DMA rings behind: start from the ROM, interrupts masked.
    d.wfsys_reset()?;
    d.r.wr(WFDMA0_HOST_INT_ENA, 0);
    d.dma_init()?;
    d.r.wr(SWDEF_MODE, SWDEF_NORMAL_MODE);
    // mt7921e_mcu_init: L0s off, then the second driver-own handshake.
    d.r.set(PCIE_MAC_PM, PCIE_MAC_PM_L0S_DIS);
    d.mcu_driver_own()?;
    // A ROM that already holds the patch answers PATCH_IS_DL: `load_patch`
    // reports Ok(false) and the RAM goes in anyway.
    d.load_patch(patch)?;
    d.load_ram(ram)?;
    if !d.wait_n9_ready(N9_READY_POLLS) {
        return Err(DmaErr::PollTimeout("N9 ready").into());
    }
    let rep = d.mcu_cmd(mcu::mcu_ce_query(ce::GET_NIC_CAPAB), &[])?;
    let cap = mcu::parse_nic_capab(&rep.payload).map_err(|e| OpErr::Dma(DmaErr::Mcu(e)))?;
    let mac = cap.mac_addr.ok_or(OpErr::NoMac)?;
    let info = HwInfo { chip, rev, mac, fw_ver: trim(&rinfo.fw_ver), fw_build: trim(&rinfo.build_date), patch_build: trim(&pinfo.build_date), nss: nss(&cap) };
    Ok((info, cap))
}

/// `mt76_connac_mcu_parse_phy_cap`: the fifth byte counts the streams; a card that names none has two.
fn nss(cap: &mcu::NicCapab) -> u8 {
    match cap.phy.as_ref().and_then(|p| p.get(4)) {
        Some(1) => 1,
        _ => 2,
    }
}

/// `mt792x_load_firmware` waits 1500 ms for the firmware; one poll is 1 ms on the real bus.
const N9_READY_POLLS: u32 = 1500;

/// The rest of `mt7921_run_firmware` and `__mt7921_init_hardware`: country
/// list ("00", indoor), calibration from the efuse, MAC registers.
/// Returns the channel set the firmware allows (`clc_chan_conf`, 0xff = all).
pub fn init_hardware<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>, ram: &[u8], cap: &mcu::NicCapab) -> Result<u8, OpErr> {
    let chan_conf = load_clc(d, ram, cap)?;
    d.mcu_cmd(mcu::mcu_ext_cmd(ext::EFUSE_BUFFER_MODE), &mcu::efuse_buffer_mode())?;
    mac_init(d)?;
    Ok(chan_conf)
}

/// `mt7921_load_clc` + `mt7921_mcu_set_clc("00", ENVIRON_INDOOR)`: the first
/// list per index counts, and the power list must fit the chip's package type.
fn load_clc<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>, ram: &[u8], cap: &mcu::NicCapab) -> Result<u8, OpErr> {
    let mut chan_conf = 0xff;
    let info = super::fw::parse_ram(ram).map_err(|_| OpErr::BadFirmware)?;
    let Some(blob) = info.clc().and_then(|r| ram.get(r.data())) else { return Ok(chan_conf) };
    let rep = d.mcu_cmd(mcu::mcu_ext_query(ext::EFUSE_ACCESS), &mcu::efuse_access(mcu::EE_HW_TYPE))?;
    let encap = mcu::parse_efuse_access(&rep.payload, mcu::EE_HW_TYPE).ok_or(DmaErr::BadPacket)? & mcu::EE_HW_TYPE_ENCAP;
    let evt = cap.chip_cap.unwrap_or(0) & mcu::CHIP_CAP_CLC_EVT_EN != 0;
    let mut seen = 0u32;
    for l in super::fw::clc_lists(blob) {
        if l.idx >= super::fw::CLC_MAX_NUM || seen & (1 << l.idx) != 0 {
            continue;
        }
        if l.idx == super::fw::CLC_POWER && l.kind & mcu::EE_HW_TYPE_ENCAP != encap {
            continue;
        }
        seen |= 1 << l.idx;
        for rule in super::fw::clc_rules(l.data).filter(|r| r.alpha2 == *b"00") {
            let msg = mcu::set_clc(l.idx, mcu::ENVIRON_INDOOR, evt, &rule);
            let rep = d.mcu_send(mcu::mcu_ce_cmd(ce::SET_CLC), &msg, evt)?;
            if let Some(c) = mcu::parse_clc_info(&rep.payload) {
                chan_conf = c;
            }
        }
    }
    Ok(chan_conf)
}

/// `MT792x_WTBL_SIZE`.
const WTBL_SIZE: u32 = 20;

/// `mt7921_mac_init`, with one difference: receive header translation stays
/// off, because our data path takes 802.11 frames.
fn mac_init<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>) -> Result<(), OpErr> {
    d.r.rmw(MDP_DCR1, MAX_RX_LEN_MASK, 1536 << MAX_RX_LEN_SHIFT);
    d.r.set(MDP_DCR0, MDP_DCR0_DAMSDU_EN);
    for i in 0..WTBL_SIZE {
        d.r.rmw(WTBL_UPDATE, WTBL_UPDATE_WLAN_IDX, i | WTBL_UPDATE_ADM_COUNT_CLEAR);
        d.r.poll(WTBL_UPDATE, WTBL_UPDATE_BUSY, 0, 5);
    }
    for band in 0..2 {
        let r = |a: u32| band_reg(a, band);
        d.r.rmw(r(TMAC_CTCR0), TMAC_CTCR0_INS_DDLMT_REFTIME, 0x3f);
        d.r.set(r(TMAC_CTCR0), TMAC_CTCR0_INS_DDLMT_VHT_SMPDU_EN | TMAC_CTCR0_INS_DDLMT_EN);
        d.r.set(r(RMAC_MIB_TIME0), RMAC_MIB_RXTIME_EN);
        d.r.set(r(RMAC_MIB_AIRTIME0), RMAC_MIB_RXTIME_EN);
        d.r.set(r(MIB_SCR1), MIB_TXDUR_EN | MIB_RXDUR_EN);
        d.r.rmw(r(DMA_DCR0), MAX_RX_LEN_MASK, 1536 << MAX_RX_LEN_SHIFT);
        d.r.clear(r(DMA_DCR0), DMA_DCR0_RXD_G5_EN);
        d.r.rmw(r(WTBLOFF_TOP_RSCR), RSCR_RCPI_MODE | RSCR_RCPI_PARAM, RSCR_RCPI_PARAM);
    }
    d.mcu_cmd(mcu::mcu_ext_cmd(ext::PROTECT_CTRL), &mcu::rts_thresh(0x92b, 0))?;
    Ok(())
}

/// `mt76_connac_mcu_set_channel_domain` with cfg80211's world domain: no
/// transmission before an AP was heard on 12, 13 and all of 5 GHz.
fn set_world_domain<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>) -> Result<(), OpErr> {
    const NO_IR: u32 = 1 << 1;
    const RADAR: u32 = 1 << 3;
    let mut l: Vec<(u16, u32)> = (1..=13).map(|c| (c, if c > 11 { NO_IR } else { 0 })).collect();
    let n2 = l.len() as u8;
    l.extend((36..=48).step_by(4).chain((149..=165).step_by(4)).map(|c| (c, NO_IR)));
    l.extend((52..=64).step_by(4).chain((100..=144).step_by(4)).map(|c| (c, NO_IR | RADAR)));
    l[n2 as usize..].sort_unstable();
    let n5 = l.len() as u8 - n2;
    d.mcu_send(mcu::mcu_ce_cmd(ce::SET_CHAN_DOMAIN), &mcu::channel_domain(*b"00", &l, n2, n5, 0), false)?;
    Ok(())
}

/// Every channel of that domain, for `hw_scan`.
pub fn world_channels() -> Vec<(u8, u8)> {
    let five = (36..=64).step_by(4).chain((100..=144).step_by(4)).chain((149..=165).step_by(4));
    (1..=13).map(|c| (1, c)).chain(five.map(|c| (2, c))).collect()
}

/// `__mt7921_start`: the MAC on, the channel list, the receive path on channel 1, and a receive
/// filter that passes what is addressed to us (the firmware's own default).
fn start_mac<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>, nss: u8) -> Result<(), OpErr> {
    d.mcu_cmd(mcu::mcu_ext_cmd(ext::MAC_INIT_CTRL), &mcu::mac_enable(0, true))?;
    set_world_domain(d)?;
    d.mcu_cmd(mcu::mcu_ext_cmd(ext::SET_RX_PATH), &mcu::rx_path(1, 0, chains(nss)))?;
    d.mcu_send(mcu::mcu_ce_cmd(ce::SET_RX_FILTER), &mcu::rx_filter(1 << 31), false)?;
    Ok(())
}

/// The antenna mask for a number of streams.
pub fn chains(nss: u8) -> u8 {
    (1u8 << nss.clamp(1, 2)) - 1
}

/// The station interface (`bss_idx`, `omac_idx`, ... all 0).
pub const STA_VIF: VifLink = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };

/// Bring the chip from reset to firmware running with the station device
/// created. On error the caller runs `shutdown` (always safe, whatever state
/// the chip is in).
pub fn bring_up<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>, patch: &[u8], ram: &[u8]) -> Result<HwInfo, OpErr> {
    let (info, cap) = run_firmware(d, patch, ram)?;
    init_hardware(d, ram, &cap)?;
    start_mac(d, info.nss)?;
    // add_interface: the station's own device and BSS records.
    d.mcu_cmd(mcu::mcu_uni_cmd(uni::DEV_INFO_UPDATE), &mcu::uni_dev_info(&STA_VIF, &info.mac, true))?;
    d.mcu_cmd(mcu::mcu_uni_cmd(uni::BSS_INFO_UPDATE), &mcu::uni_bss_basic_sta(&STA_VIF, 19, true))?;
    Ok(info)
}

// ---- scan --------------------------------------------------------------------------

/// One BSS a scan heard (the strongest frame of it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bss {
    pub bssid: [u8; 6],
    /// From the DS parameter set when there is one, else the channel of the receiver.
    pub chan: u8,
    pub rssi: i8,
    pub beacon_int: u16,
    pub capability: u16,
    pub ies: Vec<u8>,
}

impl Bss {
    /// Body of the first element `id`.
    pub fn ie(&self, id: u8) -> Option<&[u8]> {
        find_ie(&self.ies, id)
    }
    pub fn ssid(&self) -> &[u8] {
        self.ie(0).unwrap_or(&[])
    }
}

fn find_ie(ies: &[u8], id: u8) -> Option<&[u8]> {
    let mut o = 0;
    while o + 2 <= ies.len() {
        let len = ies[o + 1] as usize;
        let body = ies.get(o + 2..o + 2 + len)?;
        if ies[o] == id {
            return Some(body);
        }
        o += 2 + len;
    }
    None
}

/// A beacon or probe response as a `Bss`, `None` for any other frame.
pub fn parse_beacon(f: &[u8], chan: u8, rssi: i8) -> Option<Bss> {
    if f.len() < 36 || !matches!(f[0], 0x80 | 0x50) {
        return None;
    }
    let ies = f[36..].to_vec(); // bounded: a frame
    let chan = find_ie(&ies, 3).and_then(|d| d.first().copied()).unwrap_or(chan);
    Some(Bss {
        bssid: [f[16], f[17], f[18], f[19], f[20], f[21]],
        chan,
        rssi,
        beacon_int: u16::from_le_bytes([f[32], f[33]]),
        capability: u16::from_le_bytes([f[34], f[35]]),
        ies,
    })
}

/// Most BSSs one scan keeps.
const MAX_BSS: usize = 256;

/// `scan_frames` with the BSSs of the beacons and probe responses as the result.
pub fn hw_scan<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>, seq: &mut u8, req: &mcu::ScanReq, polls: u32) -> Result<Vec<Bss>, OpErr> {
    let mut out: Vec<Bss> = Vec::new();
    scan_frames(d, seq, req, polls, &|| false, &mut |f, chan, rssi| {
        let Some(b) = parse_beacon(f, chan, rssi) else { return };
        match out.iter().position(|o| o.bssid == b.bssid && o.chan == b.chan) {
            Some(i) => {
                let o = &mut out[i];
                if b.rssi > o.rssi || (o.ssid().is_empty() && !b.ssid().is_empty()) {
                    *o = b;
                }
            }
            None if out.len() < MAX_BSS => out.push(b),
            None => {}
        }
    })?;
    Ok(out)
}

/// `mt76_connac_mcu_hw_scan` and its completion: start an offloaded scan and
/// give `heard` every frame (with channel and dBm) until the firmware's
/// SCAN_DONE with our sequence number. After `polls` pauses without it, or
/// when `stop` says so, the scan is cancelled and the call fails (`stop`: with
/// `Ok(false)`). `seq` is the interface's scan sequence number. Other MCU
/// events stay queued in `d.unsol`.
pub fn scan_frames<B: Mmio, P: DmaPool>(
    d: &mut Dev<B, P>,
    seq: &mut u8,
    req: &mcu::ScanReq,
    polls: u32,
    stop: &dyn Fn() -> bool,
    heard: &mut dyn FnMut(&[u8], u8, i8),
) -> Result<bool, OpErr> {
    *seq = (*seq + 1) & 0x7f;
    let id = *seq | (STA_VIF.band_idx << 7);
    d.mcu_send(mcu::mcu_ce_cmd(ce::START_HW_SCAN), &mcu::hw_scan(id, STA_VIF.bss_idx, req), false)?;
    let mut stopped = false;
    for _ in 0..polls {
        d.irq_poll();
        d.service_rx();
        while let Some(p) = d.frames.pop_front() {
            let Ok(rx) = parse_rx_normal(&p) else { continue };
            if rx.fcs_err {
                continue;
            }
            let rssi = rx.rssi.map_or(-128, |r| r[0].max(r[1]));
            heard(rx.frame(&p), rx.chfreq, rssi);
        }
        if let Some(i) = d.unsol.iter().position(|e| mcu::parse_scan_done(e) == Some(id)) {
            d.unsol.remove(i);
            return Ok(true);
        }
        if d.fw_assert {
            return Err(DmaErr::FwAssert.into());
        }
        if stop() {
            stopped = true;
            break;
        }
        d.r.bus.pause();
    }
    d.mcu_send(mcu::mcu_ce_cmd(ce::CANCEL_HW_SCAN), &mcu::cancel_hw_scan(id), false)?;
    if stopped {
        return Ok(false);
    }
    Err(DmaErr::PollTimeout("scan done").into())
}

/// Design 2.1 step 8, `mt7921e_unregister_device`: driver-own, DMA off and
/// rings / tokens released, WFSYS reset, firmware-own. Every step runs even
/// when an earlier one failed (the chip must end up reset and handed back);
/// the first error is returned.
pub fn shutdown<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>) -> Result<(), OpErr> {
    let mut first: Option<OpErr> = None;
    let mut keep = |r: Result<(), DmaErr>| {
        if let Err(e) = r {
            if first.is_none() {
                first = Some(OpErr::Dma(e));
            }
        }
    };
    keep(d.drv_pmctrl());
    d.dma_cleanup();
    keep(d.wfsys_reset());
    keep(d.fw_pmctrl());
    match first {
        None => Ok(()),
        Some(e) => Err(e),
    }
}
