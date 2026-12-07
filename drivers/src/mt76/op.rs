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
//! Bring-up (design 2.1, steps 3-7): firmware-own then driver-own, chip id
//! check, `mt7921_dma_init`, normal mode, L0s off, the second driver-own
//! handshake, patch + RAM download, N9 ready, `GET_NIC_CAPAB` (MAC address),
//! then the station's device and BSS records. Not yet: `EFUSE_BUFFER_MODE`,
//! `mt7921_mac_init`, CLC, `FWLOG_2_HOST` (lanes mtreg / mtscan).
//!
//! Shutdown (step 8) is `mt7921e_unregister_device`'s order: driver-own, DMA
//! and tokens cleaned up, WFSYS reset, then firmware-own. It runs on every exit
//! path, because it is what lets Linux re-probe the card after a warm reset.

use alloc::format;
use alloc::string::String;

use super::bus::{DmaPool, Mmio};
use super::dma::{DmaErr, Dev};
use super::mcu::{self, ce, uni, VifLink};
use super::regs::*;

/// `MT_HW_CHIPID` of the MT7921 / MT7961 family.
pub const CHIP_ID_7961: u32 = 0x7961;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpErr {
    Dma(DmaErr),
    /// `MT_HW_CHIPID` is not 0x7961 (value read).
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

/// `mt7921_pci_probe` after the PCI part: bring the chip from reset to
/// firmware running with the station device created. On error the caller runs
/// `shutdown` (always safe, whatever state the chip is in).
pub fn bring_up<B: Mmio, P: DmaPool>(d: &mut Dev<B, P>, patch: &[u8], ram: &[u8]) -> Result<HwInfo, OpErr> {
    let pinfo = super::fw::parse_patch(patch).map_err(|_| OpErr::BadFirmware)?;
    let rinfo = super::fw::parse_ram(ram).map_err(|_| OpErr::BadFirmware)?;
    // fw_pmctrl then drv_pmctrl (mt792x_core.c); a chip that already belongs to
    // the driver answers the first at once.
    d.fw_pmctrl()?;
    d.drv_pmctrl()?;
    let chip = d.chip_id() & 0xffff;
    let rev = d.chip_rev();
    if chip != CHIP_ID_7961 {
        return Err(OpErr::WrongChip(chip));
    }
    d.dma_init()?;
    d.r.wr(SWDEF_MODE, SWDEF_NORMAL_MODE);
    // mt7921e_mcu_init: L0s off, then the second driver-own handshake.
    d.r.set(PCIE_MAC_PM, PCIE_MAC_PM_L0S_DIS);
    d.mcu_driver_own()?;
    // mt7921_run_firmware. A ROM that already holds the patch answers
    // PATCH_IS_DL: `load_patch` reports Ok(false) and the RAM goes in anyway.
    d.load_patch(patch)?;
    d.load_ram(ram)?;
    if !d.wait_n9_ready(100) {
        return Err(DmaErr::PollTimeout("N9 ready").into());
    }
    let rep = d.mcu_cmd(mcu::mcu_ce_query(ce::GET_NIC_CAPAB), &[])?;
    let cap = mcu::parse_nic_capab(&rep.payload).map_err(|e| OpErr::Dma(DmaErr::Mcu(e)))?;
    let mac = cap.mac_addr.ok_or(OpErr::NoMac)?;
    // add_interface: the station's own device and BSS records.
    let v = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };
    d.mcu_cmd(mcu::mcu_uni_cmd(uni::DEV_INFO_UPDATE), &mcu::uni_dev_info(&v, &mac, true))?;
    d.mcu_cmd(mcu::mcu_uni_cmd(uni::BSS_INFO_UPDATE), &mcu::uni_bss_basic_sta(&v, 19, true))?;
    Ok(HwInfo { chip, rev, mac, fw_ver: trim(&rinfo.fw_ver), fw_build: trim(&rinfo.build_date), patch_build: trim(&pinfo.build_date) })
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
