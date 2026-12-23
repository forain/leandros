// SPDX-License-Identifier: BSD-3-Clause-Clear
//! MT7921 register map and the chip-address to BAR0 remap (lane `mtdma`).
//!
//! Translated from Linux's mt76: `mt792x_regs.h`, `mt7921/regs.h`,
//! `mt7921/mt7921.h` (`mt7921_reg_map_l1`) and `mt7921/pci.c`
//! (`__mt7921_reg_addr`, the fixed window table).
//!
//! Copyright (C) MediaTek Inc., Lorenzo Bianconi. Licensed under the Clear BSD
//! License (BSD-3-Clause-Clear): the full notice, conditions and disclaimer
//! are in drivers/src/mt76/LICENSE.mt76 and apply to this file.
//!
//! Two address spaces. The chip's own addresses (`MT_TOP_LPCR_HOST_BAND0 =
//! 0x18060010`) are what the register names carry. BAR0 is only 1 MiB, so
//! `RegMap` turns a chip address into a BAR0 offset the way `mt7921_rr/wr` do:
//! below 0x100000 as is, else through the fixed window table, else through
//! the 64 KiB `MT_HIF_REMAP_L1` window (the register at BAR0 0xfe24c selects
//! which 64 KiB of chip space the window at BAR0 0x40000 shows).
//!
//! The table walk is Linux's, boundary case included: `__mt7921_reg_addr`
//! skips a row only when `ofs > size`, so an address exactly one past the end
//! of a window still matches it. For the chip addresses Linux's mt7921 code
//! uses this is harmless (the next window starts at the matching BAR0 offset),
//! with six exceptions (0x74040000, 0x7c010000, 0x7c030000, 0x7c070000,
//! 0x820ce000 and 0x820e0000; the last is `WF_CFG`, directly after the 0x10000
//! long `WF_WTBLON` window, and resolves to BAR0 0x40000, the L1 window). None
//! is a register this driver or Linux's mt7921 is known to use, and Linux
//! works on real hardware, so we do the same rather than guess;
//! `reg_addr_strict` (the `>=` form) is kept for host tests and for finding
//! such accesses (a host test pins the list).

use super::bus::Mmio;

// ---- WFDMA0 (BAR0 offsets, `MT_WFDMA0(ofs)`) ---------------------------------

pub const WFDMA0_BASE: u32 = 0xd4000;
pub const fn wfdma0(ofs: u32) -> u32 {
    WFDMA0_BASE + ofs
}
pub const WFDMA0_RST: u32 = wfdma0(0x100);
pub const WFDMA0_RST_LOGIC_RST: u32 = 1 << 4;
pub const WFDMA0_RST_DMASHDL_ALL_RST: u32 = 1 << 5;
pub const MCU_CMD: u32 = wfdma0(0x1f0);
pub const MCU_CMD_WAKE_RX_PCIE: u32 = 1 << 0;
pub const MCU_CMD_STOP_DMA_FW_RELOAD: u32 = 1 << 1;
pub const MCU_CMD_STOP_DMA: u32 = 1 << 2;
pub const MCU_CMD_RESET_DONE: u32 = 1 << 3;
pub const MCU_CMD_RECOVERY_DONE: u32 = 1 << 4;
pub const MCU_CMD_NORMAL_STATE: u32 = 1 << 5;
pub const MCU_CMD_ERROR_MASK: u32 = 0x3e;
pub const MCU2HOST_SW_INT_ENA: u32 = wfdma0(0x1f4);
pub const WFDMA0_HOST_INT_STA: u32 = wfdma0(0x200);
pub const WFDMA0_HOST_INT_ENA: u32 = wfdma0(0x204);
pub const WFDMA0_GLO_CFG: u32 = wfdma0(0x208);
pub const GLO_CFG_TX_DMA_EN: u32 = 1 << 0;
pub const GLO_CFG_TX_DMA_BUSY: u32 = 1 << 1;
pub const GLO_CFG_RX_DMA_EN: u32 = 1 << 2;
pub const GLO_CFG_RX_DMA_BUSY: u32 = 1 << 3;
pub const GLO_CFG_DMA_SIZE_SHIFT: u32 = 4;
pub const GLO_CFG_TX_WB_DDONE: u32 = 1 << 6;
pub const GLO_CFG_FW_DWLD_BYPASS_DMASHDL: u32 = 1 << 9;
pub const GLO_CFG_FIFO_DIS_CHECK: u32 = 1 << 11;
pub const GLO_CFG_FIFO_LITTLE_ENDIAN: u32 = 1 << 12;
pub const GLO_CFG_RX_WB_DDONE: u32 = 1 << 13;
pub const GLO_CFG_CSR_DISP_BASE_PTR_CHAIN_EN: u32 = 1 << 15;
pub const GLO_CFG_OMIT_RX_INFO_PFET2: u32 = 1 << 21;
pub const GLO_CFG_OMIT_RX_INFO: u32 = 1 << 27;
pub const GLO_CFG_OMIT_TX_INFO: u32 = 1 << 28;
pub const GLO_CFG_CLK_GAT_DIS: u32 = 1 << 30;
pub const WFDMA0_RST_DTX_PTR: u32 = wfdma0(0x20c);
pub const WFDMA0_RST_DRX_PTR: u32 = wfdma0(0x280);
pub const WFDMA0_GLO_CFG_EXT0: u32 = wfdma0(0x2b0);
pub const GLO_CFG_EXT0_CSR_TX_DMASHDL_EN: u32 = 1 << 6;
pub const WFDMA0_PRI_DLY_INT_CFG0: u32 = wfdma0(0x2f0);
pub const WFDMA0_TX_RING_EXT_CTRL_BASE: u32 = wfdma0(0x600);
pub const WFDMA0_RX_RING_EXT_CTRL_BASE: u32 = wfdma0(0x680);
/// `MT_WFDMA0_TX_RING<n>_EXT_CTRL` / `RX_RING<n>_EXT_CTRL`.
pub const fn tx_ring_ext_ctrl(n: u32) -> u32 {
    WFDMA0_TX_RING_EXT_CTRL_BASE + 4 * n
}
pub const fn rx_ring_ext_ctrl(n: u32) -> u32 {
    WFDMA0_RX_RING_EXT_CTRL_BASE + 4 * n
}
/// `MT_TX_RING_BASE`, `MT_RX_EVENT_RING_BASE`, `MT_RX_DATA_RING_BASE` and the
/// TX-free ("WA") ring base: ring `i` of a bank has its registers at `base + 0x10 * i`.
pub const TX_RING_BASE: u32 = wfdma0(0x300);
pub const RX_EVENT_RING_BASE: u32 = wfdma0(0x500);
pub const RX_DATA_RING_BASE: u32 = wfdma0(0x520);
pub const RX_WA_RING_BASE: u32 = wfdma0(0x540);
pub const RING_SIZE: u32 = 0x10;
/// Offsets inside one ring's register block (`struct mt76_queue_regs`).
pub const RING_DESC_BASE: u32 = 0x0;
pub const RING_NDESC: u32 = 0x4;
pub const RING_CPU_IDX: u32 = 0x8;
pub const RING_DMA_IDX: u32 = 0xc;

/// `MT_WFDMA_DUMMY_CR` (MCU WPDMA0 window) and its re-init flag.
pub const WFDMA_DUMMY_CR: u32 = 0x5400_0120;
pub const WFDMA_NEED_REINIT: u32 = 1 << 1;
/// `MT_DMASHDL_SW_CONTROL` and its bypass bit.
pub const DMASHDL_SW_CONTROL: u32 = 0x7c02_6004;
pub const DMASHDL_BYPASS: u32 = 1 << 28;

// ---- interrupt bits ------------------------------------------------------------

pub const INT_RX_DONE_WM: u32 = 1 << 0;
pub const INT_RX_DONE_DATA: u32 = 1 << 2;
pub const INT_RX_DONE_WM2: u32 = 1 << 22;
pub const INT_RX_DONE_ALL: u32 = INT_RX_DONE_WM | INT_RX_DONE_DATA | INT_RX_DONE_WM2;
pub const INT_TX_DONE_BAND0: u32 = 1 << 4;
pub const INT_TX_DONE_FWDL: u32 = 1 << 26;
pub const INT_TX_DONE_MCU_WM: u32 = 1 << 27;
pub const INT_TX_DONE_MCU: u32 = INT_TX_DONE_MCU_WM | INT_TX_DONE_FWDL;
/// `MT_INT_TX_DONE_MCU_WM | BAND0 | GENMASK(18, 4)`.
pub const INT_TX_DONE_ALL: u32 = INT_TX_DONE_MCU_WM | INT_TX_DONE_BAND0 | 0x0007_fff0;
pub const INT_MCU_CMD: u32 = 1 << 29;

// ---- chip-space registers -------------------------------------------------------

pub const HIF_REMAP_L1: u32 = 0xfe24c;
pub const HIF_REMAP_L1_MASK: u32 = 0xffff;
pub const HIF_REMAP_BASE_L1: u32 = 0x40000;
pub const HIF_REMAP_WINDOW: u32 = 0x10000;
pub const PCIE_MAC_INT_ENABLE: u32 = 0x10188;
pub const PCIE_MAC_PM: u32 = 0x10194;
pub const PCIE_MAC_PM_L0S_DIS: u32 = 1 << 8;
pub const SWDEF_MODE: u32 = 0x41f23c;
pub const SWDEF_NORMAL_MODE: u32 = 0;
pub const HW_CHIPID: u32 = 0x7001_0200;
pub const HW_REV: u32 = 0x7001_0204;
/// `MT_HW_BOUND`: bit 7 set on a chip whose id reads 0x7961 = MT7920.
pub const HW_BOUND: u32 = 0x7001_0020;
pub const HW_BOUND_MT7920: u32 = 1 << 7;
pub const CONN_ON_LPCTL: u32 = 0x7c06_0010;
pub const PCIE_LPCR_HOST_SET_OWN: u32 = 1 << 0;
pub const PCIE_LPCR_HOST_CLR_OWN: u32 = 1 << 1;
pub const PCIE_LPCR_HOST_OWN_SYNC: u32 = 1 << 2;
pub const CONN_ON_MISC: u32 = 0x7c06_00f0;
pub const TOP_MISC2_FW_PWR_ON: u32 = 1 << 0;
pub const TOP_MISC2_FW_N9_ON: u32 = 1 << 1;
pub const TOP_MISC2_FW_N9_RDY: u32 = 0x3;
pub const TOP_LPCR_HOST_BAND0: u32 = 0x1806_0010;
pub const TOP_LPCR_HOST_FW_OWN: u32 = 1 << 0;
pub const TOP_LPCR_HOST_DRV_OWN: u32 = 1 << 1;
pub const WFSYS_SW_RST_B_REG: u32 = 0x1800_0140;
pub const WFSYS_SW_RST_B: u32 = 1 << 0;
pub const WFSYS_SW_INIT_DONE: u32 = 1 << 4;

// ---- MAC registers (`mt7921_mac_init`, `mt792x_mac_init_band`) --------------------

pub const MDP_DCR0: u32 = 0x820c_d000;
pub const MDP_DCR0_DAMSDU_EN: u32 = 1 << 15;
pub const MDP_DCR1: u32 = 0x820c_d004;
/// `MT_MDP_DCR1_MAX_RX_LEN` and `MT_DMA_DCR0_MAX_RX_LEN`: bits 15:3.
pub const MAX_RX_LEN_MASK: u32 = 0xfff8;
pub const MAX_RX_LEN_SHIFT: u32 = 3;
pub const WTBL_UPDATE: u32 = 0x820d_4230;
pub const WTBL_UPDATE_WLAN_IDX: u32 = 0x3ff;
pub const WTBL_UPDATE_ADM_COUNT_CLEAR: u32 = 1 << 12;
pub const WTBL_UPDATE_BUSY: u32 = 1 << 31;
/// Band 1's copy of a band 0 `0x820e_xxxx` MAC register sits 0x10000 above it.
pub const fn band_reg(base0: u32, band: u32) -> u32 {
    base0 + band * 0x1_0000
}
pub const TMAC_CTCR0: u32 = 0x820e_40f4;
/// CCK and OFDM timeouts: PLCP in bits 0-15, CCA in 16-31.
pub const TMAC_CDTR: u32 = 0x820e_4090;
pub const TMAC_ODTR: u32 = 0x820e_4094;
/// EIFS bits 0-8, RIFS 10-14, SIFS 16-22, slot 24-30.
pub const TMAC_ICR0: u32 = 0x820e_40a4;
pub const AGG_ACR0: u32 = 0x820e_2084;
pub const AGG_ACR_CFEND_RATE: u32 = 0x3fff;
/// `MT792x_CFEND_RATE_DEFAULT` (OFDM 24M) and `_11B` (long preamble 11M).
pub const CFEND_RATE_DEFAULT: u32 = 0x49;
pub const CFEND_RATE_11B: u32 = 0x03;
pub const ARB_SCR: u32 = 0x820e_3080;
pub const ARB_SCR_TX_DISABLE: u32 = 1 << 8;
pub const ARB_SCR_RX_DISABLE: u32 = 1 << 9;
pub const TMAC_CTCR0_INS_DDLMT_REFTIME: u32 = 0x3f;
pub const TMAC_CTCR0_INS_DDLMT_EN: u32 = 1 << 17;
pub const TMAC_CTCR0_INS_DDLMT_VHT_SMPDU_EN: u32 = 1 << 18;
pub const RMAC_MIB_TIME0: u32 = 0x820e_53c4;
pub const RMAC_MIB_AIRTIME0: u32 = 0x820e_5380;
pub const RMAC_MIB_RXTIME_EN: u32 = 1 << 30;
pub const DMA_DCR0: u32 = 0x820e_7000;
pub const DMA_DCR0_RXD_G5_EN: u32 = 1 << 23;
pub const WTBLOFF_TOP_RSCR: u32 = 0x820e_9008;
pub const RSCR_RCPI_MODE: u32 = 3 << 30;
pub const RSCR_RCPI_PARAM: u32 = 3 << 24;
pub const MIB_SCR1: u32 = 0x820e_d004;
pub const MIB_TXDUR_EN: u32 = 1 << 8;
pub const MIB_RXDUR_EN: u32 = 1 << 9;

// ---- the chip-address remap ---------------------------------------------------

/// `struct mt76_connac_reg_map`: chip address, BAR0 offset, window size.
#[derive(Clone, Copy, Debug)]
pub struct MapRow {
    pub phys: u32,
    pub maps: u32,
    pub size: u32,
}

const fn row(phys: u32, maps: u32, size: u32) -> MapRow {
    MapRow { phys, maps, size }
}

/// `fixed_map[]` of `__mt7921_reg_addr`, in Linux's order.
pub const FIXED_MAP: &[MapRow] = &[
    row(0x820d_0000, 0x30000, 0x10000), // WF_LMAC_TOP (WF_WTBLON)
    row(0x820e_d000, 0x24800, 0x00800), // WF_LMAC_TOP BN0 (WF_MIB)
    row(0x820e_4000, 0x21000, 0x00400), // BN0 (WF_TMAC)
    row(0x820e_7000, 0x21e00, 0x00200), // BN0 (WF_DMA)
    row(0x820e_b000, 0x24200, 0x00400), // BN0 (WF_LPON)
    row(0x820e_2000, 0x20800, 0x00400), // BN0 (WF_AGG)
    row(0x820e_3000, 0x20c00, 0x00400), // BN0 (WF_ARB)
    row(0x820e_5000, 0x21400, 0x00800), // BN0 (WF_RMAC)
    row(0x0040_0000, 0x80000, 0x10000), // WF_MCU_SYSRAM
    row(0x0041_0000, 0x90000, 0x10000), // WF_MCU_SYSRAM (configure register)
    row(0x4000_0000, 0x70000, 0x10000), // WF_UMAC_SYSRAM
    row(0x5400_0000, 0x02000, 0x01000), // WFDMA PCIE0 MCU DMA0
    row(0x5500_0000, 0x03000, 0x01000), // WFDMA PCIE0 MCU DMA1
    row(0x5800_0000, 0x06000, 0x01000), // WFDMA PCIE1 MCU DMA0 (MEM_DMA)
    row(0x5900_0000, 0x07000, 0x01000), // WFDMA PCIE1 MCU DMA1
    row(0x7c00_0000, 0xf0000, 0x10000), // CONN_INFRA
    row(0x7c02_0000, 0xd0000, 0x10000), // CONN_INFRA, WFDMA
    row(0x7c06_0000, 0xe0000, 0x10000), // CONN_INFRA, conn_host_csr_top
    row(0x8002_0000, 0xb0000, 0x10000), // WF_TOP_MISC_OFF
    row(0x8102_0000, 0xc0000, 0x10000), // WF_TOP_MISC_ON
    row(0x820c_0000, 0x08000, 0x04000), // WF_UMAC_TOP (PLE)
    row(0x820c_8000, 0x0c000, 0x02000), // WF_UMAC_TOP (PSE)
    row(0x820c_c000, 0x0e000, 0x01000), // WF_UMAC_TOP (PP)
    row(0x820c_d000, 0x0f000, 0x01000), // WF_MDP_TOP
    row(0x7403_0000, 0x10000, 0x10000), // PCIE_MAC_IREG
    row(0x820c_e000, 0x21c00, 0x00200), // WF_LMAC_TOP (WF_SEC)
    row(0x820c_f000, 0x22000, 0x01000), // WF_LMAC_TOP (WF_PF)
    row(0x820e_0000, 0x20000, 0x00400), // BN0 (WF_CFG)
    row(0x820e_1000, 0x20400, 0x00200), // BN0 (WF_TRB)
    row(0x820e_9000, 0x23400, 0x00200), // BN0 (WF_WTBLOFF)
    row(0x820e_a000, 0x24000, 0x00200), // BN0 (WF_ETBF)
    row(0x820e_c000, 0x24600, 0x00200), // BN0 (WF_INT)
    row(0x820f_0000, 0xa0000, 0x00400), // BN1 (WF_CFG)
    row(0x820f_1000, 0xa0600, 0x00200), // BN1 (WF_TRB)
    row(0x820f_2000, 0xa0800, 0x00400), // BN1 (WF_AGG)
    row(0x820f_3000, 0xa0c00, 0x00400), // BN1 (WF_ARB)
    row(0x820f_4000, 0xa1000, 0x00400), // BN1 (WF_TMAC)
    row(0x820f_5000, 0xa1400, 0x00800), // BN1 (WF_RMAC)
    row(0x820f_7000, 0xa1e00, 0x00200), // BN1 (WF_DMA)
    row(0x820f_9000, 0xa3400, 0x00200), // BN1 (WF_WTBLOFF)
    row(0x820f_a000, 0xa4000, 0x00200), // BN1 (WF_ETBF)
    row(0x820f_b000, 0xa4200, 0x00400), // BN1 (WF_LPON)
    row(0x820f_c000, 0xa4600, 0x00200), // BN1 (WF_INT)
    row(0x820f_d000, 0xa4800, 0x00800), // BN1 (WF_MIB)
];

/// Where a chip address lives in BAR0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegAddr {
    /// At this BAR0 offset, no window selection needed.
    Bar(u32),
    /// In the L1 window: set `HIF_REMAP_L1` to `base`, then access BAR0
    /// `HIF_REMAP_BASE_L1 + off`.
    L1 { base: u32, off: u32 },
    /// `__mt7921_reg_addr` logs "Access currently unsupported address".
    Unsupported,
}

/// `__mt7921_reg_addr` without touching the device (Linux's `ofs > size`).
pub fn reg_addr(addr: u32) -> RegAddr {
    reg_addr_with(addr, false)
}

/// The same walk with `ofs >= size` (an address one past a window is not in
/// it). Not used by the driver; see the module comment.
pub fn reg_addr_strict(addr: u32) -> RegAddr {
    reg_addr_with(addr, true)
}

fn reg_addr_with(addr: u32, strict: bool) -> RegAddr {
    if addr < 0x10_0000 {
        return RegAddr::Bar(addr);
    }
    for r in FIXED_MAP {
        if addr < r.phys {
            continue;
        }
        let ofs = addr - r.phys;
        if ofs > r.size || (strict && ofs == r.size) {
            continue;
        }
        return RegAddr::Bar(r.maps + ofs);
    }
    if (0x1800_0000..0x18c0_0000).contains(&addr) || (0x7000_0000..0x7800_0000).contains(&addr) || (0x7c00_0000..0x7c40_0000).contains(&addr) {
        return RegAddr::L1 { base: addr >> 16, off: addr & 0xffff };
    }
    RegAddr::Unsupported
}

/// Register access by chip address over a raw BAR0 `Mmio`: `mt7921_rr/wr/rmw`
/// plus the `mt76_poll` helpers. `unsupported` counts accesses to addresses no
/// window covers (Linux logs them and touches BAR0 offset 0; we refuse).
pub struct RegMap<B: Mmio> {
    pub bus: B,
    pub unsupported: u32,
}

impl<B: Mmio> RegMap<B> {
    pub fn new(bus: B) -> RegMap<B> {
        RegMap { bus, unsupported: 0 }
    }

    /// `mt7921_reg_map_l1`: select the window and return the BAR0 offset.
    fn l1(&mut self, base: u32, off: u32) -> u32 {
        let cur = self.bus.rr(HIF_REMAP_L1);
        self.bus.wr(HIF_REMAP_L1, (cur & !HIF_REMAP_L1_MASK) | (base & HIF_REMAP_L1_MASK));
        // "use read to push write"
        self.bus.rr(HIF_REMAP_L1);
        HIF_REMAP_BASE_L1 + off
    }

    fn bar(&mut self, addr: u32) -> Option<u32> {
        match reg_addr(addr) {
            RegAddr::Bar(a) => Some(a),
            RegAddr::L1 { base, off } => Some(self.l1(base, off)),
            RegAddr::Unsupported => {
                self.unsupported += 1;
                None
            }
        }
    }

    pub fn rr(&mut self, addr: u32) -> u32 {
        match self.bar(addr) {
            Some(a) => self.bus.rr(a),
            None => 0xffff_ffff,
        }
    }

    pub fn wr(&mut self, addr: u32, val: u32) {
        if let Some(a) = self.bar(addr) {
            self.bus.wr(a, val);
        }
    }

    /// `mt76_rmw`: returns the new value.
    pub fn rmw(&mut self, addr: u32, mask: u32, val: u32) -> u32 {
        match self.bar(addr) {
            Some(a) => {
                let v = (self.bus.rr(a) & !mask) | val;
                self.bus.wr(a, v);
                v
            }
            None => 0xffff_ffff,
        }
    }

    pub fn set(&mut self, addr: u32, bits: u32) -> u32 {
        self.rmw(addr, 0, bits)
    }

    pub fn clear(&mut self, addr: u32, bits: u32) -> u32 {
        self.rmw(addr, bits, 0)
    }

    /// `mt76_poll`: read until `reg & mask == val`, at most `tries` reads.
    pub fn poll(&mut self, addr: u32, mask: u32, val: u32, tries: u32) -> bool {
        for _ in 0..tries {
            if self.rr(addr) & mask == val {
                return true;
            }
            self.bus.pause();
        }
        false
    }
}
