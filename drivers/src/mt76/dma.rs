// SPDX-License-Identifier: BSD-3-Clause-Clear
//! WFDMA rings of the MT7921 (lane `mtdma`): descriptor rings in below-4 GiB
//! DMA memory, DMA enable / disable / prefetch, MCU send / wait over TX rings
//! 16 (firmware download) and 17 (WM commands) and RX ring 0 (events), the
//! TX data path (TXD + hardware TXP, tokens), TX-free notifications on RX ring
//! 4, the driver / firmware ownership handshake and the WFSYS reset.
//!
//! Everything runs against the `Mmio` / `DmaMem` seams of `bus.rs`, so the same
//! code drives the real BAR0 and the `sim.rs` mock.
//!
//! Translated from Linux's mt76: `dma.c`, `dma.h`, `mt792x_dma.c`,
//! `mt792x_core.c` (`mt792xe_mcu_*_pmctrl`), `mt7921/pci.c` (`mt7921_dma_init`),
//! `mt7921/pci_mcu.c`, `mt7921/pci_mac.c` (`mt7921e_tx_prepare_skb`),
//! `mt7921/mac.c` (`mt7921_queue_rx_skb`, `mt7921_mac_fill_rx`,
//! `mt7921_mac_tx_free`), `mt76_connac_mac.c` (`mt76_connac_write_hw_txp`),
//! `mt76_connac_mcu.c` (`mt76_connac2_load_patch/ram`).
//!
//! Copyright (C) MediaTek Inc., Lorenzo Bianconi. Licensed under the Clear BSD
//! License (BSD-3-Clause-Clear): the full notice, conditions and disclaimer
//! are in drivers/src/mt76/LICENSE.mt76 and apply to this file.
//!
//! Polled design: nothing here sleeps or waits for an interrupt. A wait is a
//! bounded number of register polls (`Mmio::pause` between them); the mock
//! advances its clock on every read, so timeouts are deterministic.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use super::bus::{DmaPool, Mmio};
use super::fw;
use super::mcu::{self, cmd, event, McuErr, McuRxd, McuSeq, RxClass};
use super::regs::*;

// ---- descriptor and ring constants (dma.h, mt7921.h) ------------------------------

pub const DESC_LEN: u32 = 16;
pub const CTL_SD_LEN1: u32 = 0x3fff;
pub const CTL_LAST_SEC1: u32 = 1 << 14;
pub const CTL_SD_LEN0_SHIFT: u32 = 16;
pub const CTL_SD_LEN0: u32 = 0x3fff << 16;
pub const CTL_LAST_SEC0: u32 = 1 << 30;
pub const CTL_DMA_DONE: u32 = 1 << 31;

pub const TX_RING_SIZE: u32 = 2048;
pub const TX_MCU_RING_SIZE: u32 = 256;
pub const TX_FWDL_RING_SIZE: u32 = 128;
pub const RX_RING_SIZE: u32 = 1536;
pub const RX_MCU_RING_SIZE: u32 = 8;
pub const RX_MCU_WA_RING_SIZE: u32 = 512;
/// `MT_RX_BUF_SIZE`.
pub const RX_BUF_SIZE: u32 = 2048;
/// `MT7921_TOKEN_SIZE`.
pub const TOKEN_SIZE: usize = 8192;
/// `MT_TXD_SIZE` + `sizeof(struct mt76_connac_hw_txp)`.
pub const TXD_LEN: usize = 32;
pub const HW_TXP_LEN: usize = 32;
pub const TXWI_LEN: usize = TXD_LEN + HW_TXP_LEN;
pub const MSDU_ID_VALID: u16 = 1 << 15;
pub const TXD_LEN_LAST: u16 = 1 << 15;
pub const TXD_LEN_MASK: u16 = 0x0fff;

pub const PKT_TYPE_TXS: u32 = 0;
/// `MT_PACKET_ID_FIRST` and `MT_PACKET_ID_MASK`: the packet ids the card reports on.
pub const PACKET_ID_FIRST: u8 = 3;
pub const PACKET_ID_LAST: u8 = 0x7f;
pub const PKT_TYPE_NORMAL: u32 = 2;
pub const PKT_TYPE_TXRX_NOTIFY: u32 = 6;
pub const PKT_TYPE_RX_EVENT: u32 = 7;
pub const PKT_TYPE_NORMAL_MCU: u32 = 8;

/// Ring sizes. `Default` is exactly what `mt7921_dma_init` uses; tests that do
/// not care shrink it to keep the simulated memory small.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub tx_data: u32,
    pub tx_mcu: u32,
    pub tx_fwdl: u32,
    pub rx_mcu: u32,
    pub rx_wa: u32,
    pub rx_data: u32,
    pub rx_buf: u32,
}

impl Default for Layout {
    fn default() -> Self {
        Layout { tx_data: TX_RING_SIZE, tx_mcu: TX_MCU_RING_SIZE, tx_fwdl: TX_FWDL_RING_SIZE, rx_mcu: RX_MCU_RING_SIZE, rx_wa: RX_MCU_WA_RING_SIZE, rx_data: RX_RING_SIZE, rx_buf: RX_BUF_SIZE }
    }
}

impl Layout {
    pub fn small() -> Layout {
        Layout { tx_data: 64, tx_mcu: 32, tx_fwdl: 32, rx_mcu: 8, rx_wa: 16, rx_data: 32, rx_buf: RX_BUF_SIZE }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DmaErr {
    /// Out of below-4 GiB DMA memory.
    NoMem,
    /// A ring has no room (`queued + 1 >= ndesc - 1`).
    QueueFull,
    /// A ring was used before `dma_init`.
    NoRing,
    /// Frame too long for the TXP length field, or empty.
    BadFrame,
    /// All 8192 TX tokens are in flight.
    NoToken,
    /// A `DmaMem` access outside the backed range.
    DmaFault,
    /// A bounded register poll did not reach its value.
    PollTimeout(&'static str),
    /// No response within the poll budget (Linux: `mt792x_reset`, -ETIMEDOUT).
    McuTimeout { cmd: u32, seq: u8 },
    /// The firmware reported a coredump (assert) while we waited.
    FwAssert,
    /// mcu.rs refused the response.
    Mcu(McuErr),
    /// The firmware answered but with a non-zero status.
    McuRet { cmd: u32, ret: i32 },
    /// Firmware download step failed (message).
    Fw(&'static str),
    /// A packet that is not what its ring carries.
    BadPacket,
}

/// The queues of `mt7921_dma_init`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Q {
    TxData = 0,
    TxWm = 1,
    TxFwdl = 2,
    RxMcu = 3,
    RxWa = 4,
    RxData = 5,
}

const NQ: usize = 6;
/// Pauses (1 ms on the real bus) `send_firmware` waits for one free download descriptor.
const FWDL_ROOM_POLLS: u32 = 1000;

#[derive(Clone, Copy, Default)]
struct Slot {
    /// RX: the buffer on this descriptor. TX raw: the buffer to free when the
    /// device is done with it.
    buf: u32,
    len: u32,
}

struct Ring {
    regs: u32,
    ndesc: u32,
    desc: u32,
    buf_size: u32,
    head: u32,
    tail: u32,
    queued: u32,
    slots: Vec<Slot>,
}

/// One TX data frame in flight, owned until its TX-free notification.
struct TokenEnt {
    txwi: u32,
    frame: u32,
    frame_len: u32,
    wcid: u16,
}

/// What a TX-free notification said about one msdu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxDone {
    pub token: u16,
    /// Station of the preceding "pair" word.
    pub wcid: Option<u16>,
    /// `MT_TX_FREE_STATUS`: 0 success, others dropped.
    pub status: u8,
    /// Transmission count (retries + 1).
    pub count: u16,
    /// The token was in flight (false: stale or unknown, ignored).
    pub known: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub rx_events: u32,
    pub rx_frames: u32,
    pub rx_txs: u32,
    pub rx_tx_free: u32,
    pub rx_dropped: u32,
    pub stale_responses: u32,
    pub dma_faults: u32,
}

/// An answer to an MCU command (`mt76_mcu_send_and_get_msg`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub ret: i32,
    pub payload: Vec<u8>,
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

const fn prefetch(base: u32, depth: u32) -> u32 {
    (base << 16) | depth
}

/// The MT7921 device: register map, DMA memory and the six rings.
pub struct Dev<B: Mmio, P: DmaPool> {
    pub r: RegMap<B>,
    pub pool: P,
    pub layout: Layout,
    rings: [Option<Ring>; NQ],
    seq: McuSeq,
    irqmask: u32,
    tokens: Vec<Option<TokenEnt>>,
    token_hint: usize,
    n_tokens: usize,
    res_q: VecDeque<Vec<u8>>,
    /// Unsolicited MCU events (scan done, beacon loss, ROC grant, ...), raw
    /// from the RXD; the op mode consumes them.
    pub unsol: VecDeque<Vec<u8>>,
    /// Received packets of type NORMAL (802.11 frames), raw from the RXD.
    pub frames: VecDeque<Vec<u8>>,
    /// TX status packets (`PKT_TYPE_TXS`), raw.
    pub txs: VecDeque<Vec<u8>>,
    /// Completed TX data frames, in notification order.
    pub tx_done: VecDeque<TxDone>,
    /// A coredump event was seen; cleared by `wfsys_reset`.
    pub fw_assert: bool,
    /// Poll budget of `mcu_send` waits.
    pub mcu_polls: u32,
    pub stats: Stats,
}

impl<B: Mmio, P: DmaPool> Dev<B, P> {
    pub fn new(bus: B, pool: P, layout: Layout) -> Dev<B, P> {
        Dev {
            r: RegMap::new(bus),
            pool,
            layout,
            rings: [None, None, None, None, None, None],
            seq: McuSeq::new(),
            irqmask: 0,
            tokens: Vec::new(),
            token_hint: 0,
            n_tokens: 0,
            res_q: VecDeque::new(),
            unsol: VecDeque::new(),
            frames: VecDeque::new(),
            txs: VecDeque::new(),
            tx_done: VecDeque::new(),
            fw_assert: false,
            mcu_polls: 4096,
            stats: Stats::default(),
        }
    }

    // ---- ownership (mt792x_core.c, mt7921/pci_mcu.c) -------------------------------

    /// `__mt792xe_mcu_drv_pmctrl`: ask for driver ownership, wait for the sync bit to drop.
    pub fn drv_pmctrl(&mut self) -> Result<(), DmaErr> {
        for _ in 0..10 {
            self.r.wr(CONN_ON_LPCTL, PCIE_LPCR_HOST_CLR_OWN);
            if self.r.poll(CONN_ON_LPCTL, PCIE_LPCR_HOST_OWN_SYNC, 0, 50) {
                return Ok(());
            }
        }
        Err(DmaErr::PollTimeout("driver own"))
    }

    /// `mt792xe_mcu_fw_pmctrl`: hand the chip back to the firmware (sync bit 4... reads as 4).
    pub fn fw_pmctrl(&mut self) -> Result<(), DmaErr> {
        for _ in 0..10 {
            self.r.wr(CONN_ON_LPCTL, PCIE_LPCR_HOST_SET_OWN);
            if self.r.poll(CONN_ON_LPCTL, PCIE_LPCR_HOST_OWN_SYNC, PCIE_LPCR_HOST_OWN_SYNC, 50) {
                return Ok(());
            }
        }
        Err(DmaErr::PollTimeout("firmware own"))
    }

    /// `mt7921e_driver_own`: the second handshake, through `MT_TOP_LPCR_HOST_BAND0`.
    pub fn mcu_driver_own(&mut self) -> Result<(), DmaErr> {
        self.r.wr(TOP_LPCR_HOST_BAND0, TOP_LPCR_HOST_DRV_OWN);
        if self.r.poll(TOP_LPCR_HOST_BAND0, TOP_LPCR_HOST_FW_OWN, 0, 500) {
            Ok(())
        } else {
            Err(DmaErr::PollTimeout("mcu driver own"))
        }
    }

    pub fn chip_id(&mut self) -> u32 {
        self.r.rr(HW_CHIPID)
    }

    pub fn chip_rev(&mut self) -> u32 {
        self.r.rr(HW_REV)
    }

    /// `mt792x_wfsys_reset` (connac2 address): hold WFSYS in reset, release it,
    /// wait for `INIT_DONE`. The ROM is back afterwards: the firmware must be
    /// downloaded again. Pending events and the assert flag are dropped.
    pub fn wfsys_reset(&mut self) -> Result<(), DmaErr> {
        self.r.clear(WFSYS_SW_RST_B_REG, WFSYS_SW_RST_B);
        // msleep(50)
        for _ in 0..50 {
            self.r.bus.pause();
        }
        self.r.set(WFSYS_SW_RST_B_REG, WFSYS_SW_RST_B);
        self.res_q.clear();
        self.unsol.clear();
        self.fw_assert = false;
        if self.r.poll(WFSYS_SW_RST_B_REG, WFSYS_SW_INIT_DONE, WFSYS_SW_INIT_DONE, 500) {
            Ok(())
        } else {
            Err(DmaErr::PollTimeout("wfsys reset"))
        }
    }

    // ---- ring primitives ------------------------------------------------------------

    fn desc_write(&mut self, ring_desc: u32, idx: u32, d: [u32; 4]) -> Result<(), DmaErr> {
        let mut b = [0u8; 16];
        for i in 0..4 {
            b[i * 4..i * 4 + 4].copy_from_slice(&d[i].to_le_bytes());
        }
        if self.pool.write(ring_desc as u64 + idx as u64 * DESC_LEN as u64, &b) {
            Ok(())
        } else {
            self.stats.dma_faults += 1;
            Err(DmaErr::DmaFault)
        }
    }

    fn desc_read(&mut self, ring_desc: u32, idx: u32) -> Result<[u32; 4], DmaErr> {
        let mut b = [0u8; 16];
        if !self.pool.read(ring_desc as u64 + idx as u64 * DESC_LEN as u64, &mut b) {
            self.stats.dma_faults += 1;
            return Err(DmaErr::DmaFault);
        }
        Ok([le32(&b, 0), le32(&b, 4), le32(&b, 8), le32(&b, 12)])
    }

    fn alloc_ring(&mut self, regs: u32, ndesc: u32, buf_size: u32) -> Result<Ring, DmaErr> {
        let desc = self.pool.alloc(ndesc as usize * DESC_LEN as usize, 16).ok_or(DmaErr::NoMem)?;
        Ok(Ring { regs, ndesc, desc, buf_size, head: 0, tail: 0, queued: 0, slots: alloc::vec![Slot::default(); ndesc as usize] })
    }

    fn release_ring(&mut self, ring: Ring) {
        for s in ring.slots.iter() {
            if s.buf != 0 {
                self.pool.free(s.buf, s.len as usize);
            }
        }
        self.pool.free(ring.desc, ring.ndesc as usize * DESC_LEN as usize);
    }

    /// `mt76_dma_sync_idx`: program size and base, adopt the device's index.
    fn sync_idx(&mut self, q: Q) {
        let (regs, ndesc, desc) = {
            let r = self.rings[q as usize].as_ref().unwrap();
            (r.regs, r.ndesc, r.desc)
        };
        self.r.wr(regs + RING_NDESC, ndesc);
        self.r.wr(regs + RING_DESC_BASE, desc);
        let mut head = self.r.rr(regs + RING_DMA_IDX);
        if head >= ndesc {
            head = 0;
        }
        let r = self.rings[q as usize].as_mut().unwrap();
        r.head = head;
        r.tail = head;
    }

    /// `mt76_dma_queue_reset(reset_idx = true)`.
    fn queue_reset(&mut self, q: Q) -> Result<(), DmaErr> {
        let (regs, ndesc, desc) = {
            let r = self.rings[q as usize].as_ref().unwrap();
            (r.regs, r.ndesc, r.desc)
        };
        for i in 0..ndesc {
            self.desc_write(desc, i, [0, CTL_DMA_DONE, 0, 0])?;
        }
        self.r.wr(regs + RING_CPU_IDX, 0);
        self.r.wr(regs + RING_DMA_IDX, 0);
        self.sync_idx(q);
        Ok(())
    }

    /// `mt76_dma_rx_fill`: give the device `ndesc - 1` buffers.
    fn rx_fill(&mut self, q: Q) -> Result<(), DmaErr> {
        let (regs, ndesc, desc, bsz) = {
            let r = self.rings[q as usize].as_ref().unwrap();
            (r.regs, r.ndesc, r.desc, r.buf_size)
        };
        let mut head = self.rings[q as usize].as_ref().unwrap().head;
        let mut queued = 0;
        while queued < ndesc - 1 {
            let buf = self.pool.alloc(bsz as usize, 64).ok_or(DmaErr::NoMem)?;
            self.desc_write(desc, head, [buf, bsz << CTL_SD_LEN0_SHIFT, 0, 0])?;
            let r = self.rings[q as usize].as_mut().unwrap();
            r.slots[head as usize] = Slot { buf, len: bsz };
            head = (head + 1) % ndesc;
            queued += 1;
        }
        let r = self.rings[q as usize].as_mut().unwrap();
        r.head = head;
        r.queued = queued;
        self.r.wr(regs + RING_CPU_IDX, head);
        Ok(())
    }

    fn alloc_queue(&mut self, q: Q, idx: u32, base: u32, ndesc: u32, rx: bool) -> Result<(), DmaErr> {
        let bsz = if rx { self.layout.rx_buf } else { 0 };
        let ring = self.alloc_ring(base + idx * RING_SIZE, ndesc, bsz)?;
        self.rings[q as usize] = Some(ring);
        self.queue_reset(q)?;
        if rx {
            self.rx_fill(q)?;
        }
        Ok(())
    }

    // ---- DMA control (mt792x_dma.c) ---------------------------------------------------

    /// `mt792x_dma_disable`.
    pub fn dma_disable(&mut self, force: bool) -> Result<(), DmaErr> {
        let en = GLO_CFG_TX_DMA_EN | GLO_CFG_RX_DMA_EN | GLO_CFG_CSR_DISP_BASE_PTR_CHAIN_EN | GLO_CFG_OMIT_TX_INFO | GLO_CFG_OMIT_RX_INFO | GLO_CFG_OMIT_RX_INFO_PFET2;
        self.r.clear(WFDMA0_GLO_CFG, en);
        if !self.r.poll(WFDMA0_GLO_CFG, GLO_CFG_TX_DMA_BUSY | GLO_CFG_RX_DMA_BUSY, 0, 100) {
            return Err(DmaErr::PollTimeout("dma busy"));
        }
        self.r.clear(WFDMA0_GLO_CFG_EXT0, GLO_CFG_EXT0_CSR_TX_DMASHDL_EN);
        self.r.set(DMASHDL_SW_CONTROL, DMASHDL_BYPASS);
        if force {
            let rst = WFDMA0_RST_DMASHDL_ALL_RST | WFDMA0_RST_LOGIC_RST;
            self.r.clear(WFDMA0_RST, rst);
            self.r.set(WFDMA0_RST, rst);
        }
        Ok(())
    }

    /// The MT7921 branch of `mt792x_dma_prefetch`.
    fn dma_prefetch(&mut self) {
        for (n, base) in [(0u32, 0x0u32), (2, 0x40), (3, 0x80), (4, 0xc0), (5, 0x100)] {
            self.r.wr(rx_ring_ext_ctrl(n), prefetch(base, 4));
        }
        for (n, base) in [(0u32, 0x140u32), (1, 0x180), (2, 0x1c0), (3, 0x200), (4, 0x240), (5, 0x280), (6, 0x2c0), (16, 0x340), (17, 0x380)] {
            self.r.wr(tx_ring_ext_ctrl(n), prefetch(base, 4));
        }
    }

    /// `mt76_connac_irq_enable`.
    pub fn irq_enable(&mut self, mask: u32) {
        self.irqmask |= mask;
        self.r.wr(WFDMA0_HOST_INT_ENA, self.irqmask);
    }

    /// `mt792x_dma_enable`: prefetch, rewind the TX pointers, GLO_CFG, interrupts.
    pub fn dma_enable(&mut self) -> Result<(), DmaErr> {
        self.dma_prefetch();
        self.r.wr(WFDMA0_RST_DTX_PTR, !0);
        self.r.wr(WFDMA0_PRI_DLY_INT_CFG0, 0);
        self.r.set(
            WFDMA0_GLO_CFG,
            GLO_CFG_TX_WB_DDONE
                | GLO_CFG_FIFO_LITTLE_ENDIAN
                | GLO_CFG_CLK_GAT_DIS
                | GLO_CFG_OMIT_TX_INFO
                | (3 << GLO_CFG_DMA_SIZE_SHIFT)
                | GLO_CFG_FIFO_DIS_CHECK
                | GLO_CFG_RX_WB_DDONE
                | GLO_CFG_CSR_DISP_BASE_PTR_CHAIN_EN
                | GLO_CFG_OMIT_RX_INFO_PFET2,
        );
        self.r.set(WFDMA0_GLO_CFG, GLO_CFG_TX_DMA_EN | GLO_CFG_RX_DMA_EN);
        self.r.set(WFDMA_DUMMY_CR, WFDMA_NEED_REINIT);
        self.irq_enable(INT_TX_DONE_ALL | INT_RX_DONE_ALL | INT_MCU_CMD);
        self.r.set(MCU2HOST_SW_INT_ENA, MCU_CMD_WAKE_RX_PCIE);
        Ok(())
    }

    /// `mt7921_dma_init`: disable (with reset), allocate the rings below 4 GiB
    /// (`DmaPool` hands out `u32` bus addresses only), enable.
    pub fn dma_init(&mut self) -> Result<(), DmaErr> {
        self.dma_disable(true)?;
        let l = self.layout;
        let res = (|| {
            self.alloc_queue(Q::TxData, 0, TX_RING_BASE, l.tx_data, false)?;
            self.r.wr(tx_ring_ext_ctrl(0), 0x4);
            self.alloc_queue(Q::TxWm, 17, TX_RING_BASE, l.tx_mcu, false)?;
            self.alloc_queue(Q::TxFwdl, 16, TX_RING_BASE, l.tx_fwdl, false)?;
            self.alloc_queue(Q::RxMcu, 0, RX_EVENT_RING_BASE, l.rx_mcu, true)?;
            self.alloc_queue(Q::RxWa, 0, RX_WA_RING_BASE, l.rx_wa, true)?;
            self.alloc_queue(Q::RxData, 0, RX_DATA_RING_BASE, l.rx_data, true)?;
            self.dma_enable()
        })();
        if res.is_err() {
            self.free_rings();
        }
        res
    }

    fn free_rings(&mut self) {
        for i in 0..NQ {
            if let Some(ring) = self.rings[i].take() {
                self.release_ring(ring);
            }
        }
    }

    /// `mt792x_dma_cleanup` (+ the token release of `mt76_connac2_tx_token_put`).
    pub fn dma_cleanup(&mut self) {
        let en = GLO_CFG_TX_DMA_EN | GLO_CFG_RX_DMA_EN | GLO_CFG_CSR_DISP_BASE_PTR_CHAIN_EN | GLO_CFG_OMIT_TX_INFO | GLO_CFG_OMIT_RX_INFO | GLO_CFG_OMIT_RX_INFO_PFET2;
        self.r.clear(WFDMA0_GLO_CFG, en);
        self.r.poll(WFDMA0_GLO_CFG, GLO_CFG_TX_DMA_BUSY | GLO_CFG_RX_DMA_BUSY, 0, 100);
        let rst = WFDMA0_RST_DMASHDL_ALL_RST | WFDMA0_RST_LOGIC_RST;
        self.r.clear(WFDMA0_RST, rst);
        self.r.set(WFDMA0_RST, rst);
        self.release_tokens();
        self.free_rings();
        self.res_q.clear();
        self.irqmask = 0;
    }

    /// `mt792x_dma_need_reinit`: the firmware clears the flag when it lost the DMA setup.
    pub fn dma_need_reinit(&mut self) -> bool {
        self.r.rr(WFDMA_DUMMY_CR) & WFDMA_NEED_REINIT == 0
    }

    pub fn ring_sizes(&self) -> [(Q, u32); NQ] {
        let n = |q: Q| self.rings[q as usize].as_ref().map_or(0, |r| r.ndesc);
        [(Q::TxData, n(Q::TxData)), (Q::TxWm, n(Q::TxWm)), (Q::TxFwdl, n(Q::TxFwdl)), (Q::RxMcu, n(Q::RxMcu)), (Q::RxWa, n(Q::RxWa)), (Q::RxData, n(Q::RxData))]
    }

    /// Descriptors the host still has queued on `q` (TX: not yet reclaimed).
    pub fn queued(&self, q: Q) -> u32 {
        self.rings[q as usize].as_ref().map_or(0, |r| r.queued)
    }

    // ---- interrupts (polled) ---------------------------------------------------------

    /// The head of `mt792x_irq_tasklet`: read the latched status, mask it with
    /// what is enabled, acknowledge it, and handle the MCU software interrupt.
    /// Returns the handled bits (`MT_INT_RX_DONE_*`, `MT_INT_TX_DONE_*`).
    pub fn irq_poll(&mut self) -> u32 {
        let mut intr = self.r.rr(WFDMA0_HOST_INT_STA) & self.irqmask;
        self.r.wr(WFDMA0_HOST_INT_STA, intr);
        if intr & INT_MCU_CMD != 0 {
            let sw = self.r.rr(MCU_CMD);
            self.r.wr(MCU_CMD, sw);
            if sw & MCU_CMD_WAKE_RX_PCIE != 0 {
                intr |= INT_RX_DONE_DATA;
            }
        }
        intr
    }

    // ---- TX raw / MCU ------------------------------------------------------------------

    /// `mt76_dma_tx_cleanup`: reclaim what the device has consumed (`flush`:
    /// everything, then rewind the ring).
    pub fn tx_cleanup(&mut self, q: Q, flush: bool) {
        let Some(ring) = self.rings[q as usize].as_ref() else { return };
        let (regs, ndesc) = (ring.regs, ring.ndesc);
        let last: i64 = if flush {
            -1
        } else {
            let d = self.r.rr(regs + RING_DMA_IDX);
            if d < ndesc {
                d as i64
            } else {
                -1
            }
        };
        loop {
            let (tail, queued) = {
                let r = self.rings[q as usize].as_ref().unwrap();
                (r.tail, r.queued)
            };
            if queued == 0 || tail as i64 == last {
                break;
            }
            let s = {
                let r = self.rings[q as usize].as_mut().unwrap();
                let s = r.slots[tail as usize];
                r.slots[tail as usize] = Slot::default();
                r.tail = (tail + 1) % ndesc;
                r.queued -= 1;
                s
            };
            if s.buf != 0 {
                self.pool.free(s.buf, s.len as usize);
            }
        }
        if flush {
            self.sync_idx(q);
            let (regs, head) = {
                let r = self.rings[q as usize].as_ref().unwrap();
                (r.regs, r.head)
            };
            self.r.wr(regs + RING_CPU_IDX, head);
        }
    }

    /// `mt76_dma_tx_queue_skb_raw`: one buffer, one descriptor.
    pub fn tx_raw(&mut self, q: Q, data: &[u8]) -> Result<(), DmaErr> {
        if self.rings[q as usize].is_none() {
            return Err(DmaErr::NoRing);
        }
        self.tx_cleanup(q, false);
        {
            let r = self.rings[q as usize].as_ref().unwrap();
            if r.queued + 1 >= r.ndesc - 1 {
                return Err(DmaErr::QueueFull);
            }
        }
        let addr = self.pool.alloc(data.len(), 4).ok_or(DmaErr::NoMem)?;
        if !self.pool.write(addr as u64, data) {
            self.pool.free(addr, data.len());
            return Err(DmaErr::DmaFault);
        }
        let (desc, head) = {
            let r = self.rings[q as usize].as_ref().unwrap();
            (r.desc, r.head)
        };
        let ctrl = ((data.len() as u32) << CTL_SD_LEN0_SHIFT) | CTL_LAST_SEC0;
        if let Err(e) = self.desc_write(desc, head, [addr, ctrl, 0, 0]) {
            self.pool.free(addr, data.len());
            return Err(e);
        }
        let r = self.rings[q as usize].as_mut().unwrap();
        r.slots[head as usize] = Slot { buf: addr, len: data.len() as u32 };
        r.head = (head + 1) % r.ndesc;
        r.queued += 1;
        let (regs, nh) = (r.regs, r.head);
        self.r.wr(regs + RING_CPU_IDX, nh);
        Ok(())
    }

    /// `mt76_mcu_send_and_get_msg`: build the message, queue it on ring 17
    /// (`FW_SCATTER`: ring 16, never waited), and, when `wait`, poll for the
    /// answer with the matching sequence number. Stale answers are dropped
    /// (`-EAGAIN`), unsolicited events are routed to `unsol`.
    pub fn mcu_send(&mut self, key: u32, payload: &[u8], wait: bool) -> Result<Reply, DmaErr> {
        let (msg, seq) = mcu::fill_message(&mut self.seq, key, payload);
        let scatter = key == mcu::mcu_cmd(cmd::FW_SCATTER);
        self.tx_raw(if scatter { Q::TxFwdl } else { Q::TxWm }, &msg)?;
        if !wait || scatter {
            return Ok(Reply { ret: 0, payload: Vec::new() });
        }
        for _ in 0..self.mcu_polls {
            self.irq_poll();
            self.service_rx();
            while let Some(ev) = self.res_q.pop_front() {
                match mcu::parse_response(key, Some(&ev), seq) {
                    Ok(resp) => return Ok(Reply { ret: resp.ret, payload: resp.payload.to_vec() }),
                    Err(McuErr::Again) => self.stats.stale_responses += 1,
                    Err(e) => return Err(DmaErr::Mcu(e)),
                }
            }
            if self.fw_assert {
                return Err(DmaErr::FwAssert);
            }
            self.r.bus.pause();
        }
        Err(DmaErr::McuTimeout { cmd: key, seq })
    }

    /// `mcu_send` that also demands a zero status.
    pub fn mcu_cmd(&mut self, key: u32, payload: &[u8]) -> Result<Reply, DmaErr> {
        let rep = self.mcu_send(key, payload, true)?;
        if rep.ret != 0 {
            return Err(DmaErr::McuRet { cmd: key, ret: rep.ret });
        }
        Ok(rep)
    }

    // ---- RX ------------------------------------------------------------------------------

    /// `mt76_dma_dequeue` + immediate refill: the next completed packet of an
    /// RX ring, or `None`.
    fn rx_dequeue(&mut self, q: Q) -> Option<Vec<u8>> {
        let (desc, tail, queued, ndesc, regs) = {
            let r = self.rings[q as usize].as_ref()?;
            (r.desc, r.tail, r.queued, r.ndesc, r.regs)
        };
        if queued == 0 {
            return None;
        }
        let d = self.desc_read(desc, tail).ok()?;
        if d[1] & CTL_DMA_DONE == 0 {
            return None;
        }
        let len = ((d[1] & CTL_SD_LEN0) >> CTL_SD_LEN0_SHIFT) as usize;
        let more = d[1] & CTL_LAST_SEC0 == 0;
        let slot = self.rings[q as usize].as_ref().unwrap().slots[tail as usize];
        let mut out = Vec::new();
        // Without memory the packet is lost, its buffer is not.
        if out.try_reserve_exact(len.min(slot.len as usize)).is_ok() {
            out.resize(len.min(slot.len as usize), 0);
        }
        if !out.is_empty() && !self.pool.read(slot.buf as u64, &mut out) {
            self.stats.dma_faults += 1;
            out.clear();
        }
        // The buffer goes straight back on the descriptor at the head.
        let head = self.rings[q as usize].as_ref().unwrap().head;
        let bsz = slot.len;
        if self.desc_write(desc, head, [slot.buf, bsz << CTL_SD_LEN0_SHIFT, 0, 0]).is_err() {
            return None;
        }
        let r = self.rings[q as usize].as_mut().unwrap();
        r.slots[tail as usize] = Slot::default();
        r.slots[head as usize] = slot;
        r.tail = (tail + 1) % ndesc;
        r.head = (head + 1) % ndesc;
        let nh = r.head;
        self.r.wr(regs + RING_CPU_IDX, nh);
        if more || out.len() < 4 {
            // multi-segment packets do not exist on this chip; do not misparse one
            self.stats.rx_dropped += 1;
            return Some(Vec::new());
        }
        Some(out)
    }

    /// Drain RX rings 0 (events), 4 (TX-free) and 2 (data) and dispatch like
    /// `mt7921_queue_rx_skb`. Returns the number of packets handled, at most
    /// `RX_BUDGET` per ring: a ring filled as fast as it is read must not hold
    /// the caller.
    pub fn service_rx(&mut self) -> u32 {
        let mut n = 0;
        for q in [Q::RxMcu, Q::RxWa, Q::RxData] {
            for _ in 0..RX_BUDGET {
                let Some(p) = self.rx_dequeue(q) else { break };
                n += 1;
                if !p.is_empty() {
                    self.rx_dispatch(p);
                }
            }
        }
        n
    }

    fn rx_dispatch(&mut self, p: Vec<u8>) {
        let rxd0 = le32(&p, 0);
        let mut ty = rxd0 >> 27;
        let flag = (rxd0 >> 16) & 0xf;
        if ty == PKT_TYPE_RX_EVENT && flag == 1 {
            ty = PKT_TYPE_NORMAL_MCU;
        }
        match ty {
            PKT_TYPE_TXRX_NOTIFY => {
                self.stats.rx_tx_free += 1;
                match parse_tx_free(&p) {
                    Ok(list) => {
                        self.tx_cleanup(Q::TxData, false);
                        for e in list {
                            let known = self.release_token(e.token);
                            push_capped(&mut self.tx_done, TxDone { known, ..e }, TX_DONE_MAX);
                        }
                    }
                    Err(_) => self.stats.rx_dropped += 1,
                }
            }
            PKT_TYPE_RX_EVENT => {
                self.stats.rx_events += 1;
                let Ok(rxd) = McuRxd::parse(&p) else {
                    self.stats.rx_dropped += 1;
                    return;
                };
                match mcu::classify_rx_event(&rxd) {
                    RxClass::Response => { push_capped(&mut self.res_q, p, EVENTS_MAX); }
                    c => {
                        if (c == RxClass::Unsolicited && rxd.eid == event::COREDUMP) || (c == RxClass::UniUnsolicited && rxd.eid == event::UNI_COREDUMP) {
                            self.fw_assert = true;
                        }
                        self.stats.rx_dropped += push_capped(&mut self.unsol, p, EVENTS_MAX) as u32;
                    }
                }
            }
            PKT_TYPE_TXS => {
                self.stats.rx_txs += 1;
                push_capped(&mut self.txs, p, TXS_MAX);
            }
            PKT_TYPE_NORMAL | PKT_TYPE_NORMAL_MCU => {
                self.stats.rx_frames += 1;
                self.stats.rx_dropped += push_capped(&mut self.frames, p, FRAMES_MAX) as u32;
            }
            _ => self.stats.rx_dropped += 1,
        }
    }

    // ---- TX data -------------------------------------------------------------------------

    /// Frames still waiting for their TX-free notification.
    pub fn tokens_in_flight(&self) -> usize {
        self.n_tokens
    }

    fn token_alloc(&mut self) -> Option<u16> {
        if self.n_tokens >= TOKEN_SIZE {
            return None;
        }
        let n = self.tokens.len();
        for k in 0..TOKEN_SIZE {
            let i = (self.token_hint + k) % TOKEN_SIZE;
            if i >= n {
                self.tokens.resize_with(i + 1, || None);
            }
            if self.tokens[i].is_none() {
                self.token_hint = i + 1;
                return Some(i as u16);
            }
        }
        None
    }

    /// `mt76_token_release` + `mt76_connac2_txwi_free`. False: unknown token.
    fn release_token(&mut self, token: u16) -> bool {
        let Some(slot) = self.tokens.get_mut(token as usize) else { return false };
        let Some(t) = slot.take() else { return false };
        self.n_tokens -= 1;
        self.pool.free(t.txwi, TXWI_LEN);
        self.pool.free(t.frame, t.frame_len as usize);
        true
    }

    fn release_tokens(&mut self) {
        for i in 0..self.tokens.len() {
            self.release_token(i as u16);
        }
    }

    /// `mt76_dma_tx_queue_skb` + `mt7921e_tx_prepare_skb` for one 802.11 frame
    /// on the data ring. `txd` is the 32-byte TXD the MAC layer built
    /// (`mt76_connac2_mac_write_txwi`); this adds the hardware TXP and the
    /// descriptor. Layout, confirmed from the Linux sources: ONE descriptor
    /// buffer, `LAST_SEC0`, 64 bytes = TXD ++ TXP; the frame is not a
    /// descriptor buffer but is pointed to by `txp.ptr[0].buf0/len0` (length
    /// `& 0xfff`, `MT_TXD_LEN_LAST` set) and `txp.msdu_id[0] = token |
    /// MT_MSDU_ID_VALID`. Returns the token; the frame (and its txwi) stay
    /// allocated until the TX-free notification names it.
    pub fn tx_data(&mut self, txd: &[u8; TXD_LEN], frame: &[u8]) -> Result<u16, DmaErr> {
        if self.rings[Q::TxData as usize].is_none() {
            return Err(DmaErr::NoRing);
        }
        if frame.is_empty() || frame.len() > TXD_LEN_MASK as usize {
            return Err(DmaErr::BadFrame);
        }
        self.tx_cleanup(Q::TxData, false);
        {
            let r = self.rings[Q::TxData as usize].as_ref().unwrap();
            if r.queued + 1 >= r.ndesc - 1 {
                return Err(DmaErr::QueueFull);
            }
        }
        let token = self.token_alloc().ok_or(DmaErr::NoToken)?;
        let txwi = self.pool.alloc(TXWI_LEN, 4).ok_or(DmaErr::NoMem)?;
        let fbuf = match self.pool.alloc(frame.len(), 4) {
            Some(a) => a,
            None => {
                self.pool.free(txwi, TXWI_LEN);
                return Err(DmaErr::NoMem);
            }
        };
        let mut w = [0u8; TXWI_LEN];
        w[..TXD_LEN].copy_from_slice(txd);
        let txp = &mut w[TXD_LEN..];
        txp[0..2].copy_from_slice(&(token | MSDU_ID_VALID).to_le_bytes());
        // ptr[0] starts after msdu_id[4]: buf0 (4), len0 (2), len1 (2), buf1 (4)
        txp[8..12].copy_from_slice(&fbuf.to_le_bytes());
        txp[12..14].copy_from_slice(&((frame.len() as u16 & TXD_LEN_MASK) | TXD_LEN_LAST).to_le_bytes());
        let ok = self.pool.write(fbuf as u64, frame) && self.pool.write(txwi as u64, &w);
        let (desc, head) = {
            let r = self.rings[Q::TxData as usize].as_ref().unwrap();
            (r.desc, r.head)
        };
        let ctrl = ((TXWI_LEN as u32) << CTL_SD_LEN0_SHIFT) | CTL_LAST_SEC0;
        if !ok || self.desc_write(desc, head, [txwi, ctrl, 0, 0]).is_err() {
            self.pool.free(txwi, TXWI_LEN);
            self.pool.free(fbuf, frame.len());
            return Err(DmaErr::DmaFault);
        }
        self.tokens[token as usize] = Some(TokenEnt { txwi, frame: fbuf, frame_len: frame.len() as u32, wcid: le32(txd, 4) as u16 & 0x3ff });
        self.n_tokens += 1;
        let r = self.rings[Q::TxData as usize].as_mut().unwrap();
        // the txwi stays owned by the token (MT_DRV_TXWI_NO_FREE), not by the slot
        r.slots[head as usize] = Slot::default();
        r.head = (head + 1) % r.ndesc;
        r.queued += 1;
        let (regs, nh) = (r.regs, r.head);
        self.r.wr(regs + RING_CPU_IDX, nh);
        Ok(token)
    }

    /// The wlan index recorded for an in-flight token.
    pub fn token_wcid(&self, token: u16) -> Option<u16> {
        self.tokens.get(token as usize)?.as_ref().map(|t| t.wcid)
    }

    // ---- firmware download (mt76_connac2_load_patch / load_ram) ---------------------------

    /// `__mt76_mcu_send_firmware`: `FW_SCATTER` chunks of `4096 - headroom`.
    fn send_firmware(&mut self, data: &[u8]) -> Result<(), DmaErr> {
        for ch in data.chunks(4096 - mcu::MCU_TXD_LEN) {
            // The RAM code is more chunks than the ring has descriptors, and the
            // host queues faster than the chip copies: wait for room.
            let mut left = FWDL_ROOM_POLLS;
            loop {
                match self.mcu_send(mcu::mcu_cmd(cmd::FW_SCATTER), ch, false) {
                    Err(DmaErr::QueueFull) if left > 0 => {
                        left -= 1;
                        self.r.bus.pause();
                    }
                    r => {
                        r?;
                        break;
                    }
                }
            }
        }
        // let the ring drain before the next request (Linux does this from the TX-done interrupt)
        self.tx_cleanup(Q::TxFwdl, false);
        Ok(())
    }

    fn init_download(&mut self, addr: u32, len: u32, mode: u32) -> Result<(), DmaErr> {
        let (c, p) = mcu::init_download(addr, len, mode);
        self.mcu_cmd(c, &p).map(|_| ())
    }

    /// `mt76_connac2_load_patch`. `Ok(true)`: downloaded and started,
    /// `Ok(false)`: the ROM said it already has the patch.
    pub fn load_patch(&mut self, file: &[u8]) -> Result<bool, DmaErr> {
        let p = fw::parse_patch(file).map_err(|_| DmaErr::Fw("bad patch file"))?;
        let sem = self.mcu_send(mcu::mcu_cmd(cmd::PATCH_SEM_CONTROL), &mcu::patch_sem_ctrl(true), true)?.ret;
        match sem {
            mcu::PATCH_IS_DL => return Ok(false),
            mcu::PATCH_NOT_DL_SEM_SUCCESS => {}
            _ => return Err(DmaErr::Fw("patch semaphore")),
        }
        let mut res: Result<(), DmaErr> = Ok(());
        for s in p.sections.iter() {
            let mut mode = mcu::DL_MODE_NEED_RSP;
            match s.enc() {
                fw::PatchEnc::Plain => {}
                fw::PatchEnc::Aes(k) => mode |= mcu::DL_MODE_ENCRYPT | mcu::DL_MODE_RESET_SEC_IV | (((k as u32) << mcu::DL_MODE_KEY_IDX_SHIFT) & mcu::DL_MODE_KEY_IDX),
                _ => mode |= mcu::DL_MODE_ENCRYPT | mcu::DL_MODE_RESET_SEC_IV,
            }
            let r = s.data();
            let Some(data) = file.get(r.start..r.start + s.len as usize) else {
                res = Err(DmaErr::Fw("patch section outside file"));
                break;
            };
            res = self.init_download(s.addr, s.len, mode).and_then(|_| self.send_firmware(data));
            if res.is_err() {
                break;
            }
        }
        if res.is_ok() {
            res = self.mcu_cmd(mcu::mcu_cmd(cmd::PATCH_FINISH_REQ), &mcu::start_patch()).map(|_| ());
        }
        // always give the semaphore back
        let rel = self.mcu_send(mcu::mcu_cmd(cmd::PATCH_SEM_CONTROL), &mcu::patch_sem_ctrl(false), true);
        res?;
        match rel?.ret {
            mcu::PATCH_REL_SEM_SUCCESS => Ok(true),
            _ => Err(DmaErr::Fw("patch semaphore release")),
        }
    }

    /// `mt76_connac_mcu_send_ram_firmware` (WM): every downloadable region, then `FW_START_REQ`.
    pub fn load_ram(&mut self, file: &[u8]) -> Result<(), DmaErr> {
        let ram = fw::parse_ram(file).map_err(|_| DmaErr::Fw("bad ram file"))?;
        let mut ov = 0u32;
        for reg in ram.regions.iter() {
            if !reg.downloadable() {
                continue;
            }
            let mut mode = mcu::DL_MODE_NEED_RSP;
            if reg.encrypted() {
                mode |= mcu::DL_MODE_ENCRYPT | mcu::DL_MODE_RESET_SEC_IV | (((reg.key_idx() as u32) << mcu::DL_MODE_KEY_IDX_SHIFT) & mcu::DL_MODE_KEY_IDX);
            }
            if reg.override_addr() {
                ov = reg.addr;
            }
            let Some(data) = file.get(reg.data()) else { return Err(DmaErr::Fw("ram region outside file")) };
            self.init_download(reg.addr, reg.len, mode)?;
            self.send_firmware(data)?;
        }
        let opt = if ov != 0 { mcu::FW_START_OVERRIDE } else { 0 };
        self.mcu_cmd(mcu::mcu_cmd(cmd::FW_START_REQ), &mcu::start_firmware(ov, opt)).map(|_| ())
    }

    /// Poll `MT_CONN_ON_MISC` for `FW_N9_RDY` (`mt7921_run_firmware`).
    pub fn wait_n9_ready(&mut self, tries: u32) -> bool {
        self.r.poll(CONN_ON_MISC, TOP_MISC2_FW_N9_RDY, TOP_MISC2_FW_N9_RDY, tries)
    }
}

// ---- pure parsers ---------------------------------------------------------------------------

/// `mt7921_mac_tx_free` parser. Layout (`struct mt76_connac_tx_free` + words):
/// dword 0 = `rx_byte_cnt` (le16) | `ctrl` (le16: `MT_TX_FREE_MSDU_CNT` in
/// bits 9:0, packet type 6 in bits 15:11), dword 1 `txd`, then words: a "pair"
/// word (bit 31, `MT_TX_FREE_WLAN_ID` bits 23:14) names the station of the
/// msdu words that follow; an msdu word has `MT_TX_FREE_MSDU_ID` (30:16),
/// `MT_TX_FREE_STATUS` (14:13), `MT_TX_FREE_COUNT` (12:0). The msdu count
/// excludes the pair words.
pub fn parse_tx_free(b: &[u8]) -> Result<Vec<TxDone>, DmaErr> {
    if b.len() < 8 || (le32(b, 0) >> 27) != PKT_TYPE_TXRX_NOTIFY {
        return Err(DmaErr::BadPacket);
    }
    let mut count = (le16(b, 2) & 0x3ff) as usize;
    let mut out = Vec::new();
    let mut wcid = None;
    let mut i = 0;
    while i < count {
        let o = 8 + i * 4;
        if o + 4 > b.len() {
            return Err(DmaErr::BadPacket);
        }
        let info = le32(b, o);
        if info & (1 << 31) != 0 {
            count += 1;
            wcid = Some(((info >> 14) & 0x3ff) as u16);
        } else {
            out.push(TxDone { token: ((info >> 16) & 0x7fff) as u16, wcid, status: ((info >> 13) & 3) as u8, count: (info & 0x1fff) as u16, known: false });
        }
        i += 1;
    }
    Ok(out)
}

/// One TX status report (`MT_TXS*`): what became of a frame sent with a packet id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxStatus {
    pub wcid: u16,
    pub pid: u8,
    /// The receiver acknowledged the frame (no `MT_TXS0_ACK_ERROR_MASK` bit).
    pub acked: bool,
}

/// `mt7921_mac_add_txs`: one record. `None`: too short, a report per PPDU, or
/// no packet id a host asked for.
pub fn parse_txs_record(b: &[u8]) -> Option<TxStatus> {
    if b.len() < 16 || (le32(b, 0) >> 23) & 3 > 1 {
        return None;
    }
    let pid = (le32(b, 12) >> 24) as u8;
    (pid >= PACKET_ID_FIRST).then(|| TxStatus { wcid: ((le32(b, 8) >> 16) & 0x3ff) as u16, pid, acked: le32(b, 0) & (7 << 16) == 0 })
}

/// The records of a `PKT_TYPE_TXS` packet: 8 dwords each behind 2 dwords; an
/// incomplete last one is left out.
pub fn parse_txs(p: &[u8]) -> impl Iterator<Item = TxStatus> + '_ {
    p.get(8..).unwrap_or(&[]).chunks_exact(32).filter_map(parse_txs_record)
}

/// What `mt7921_mac_fill_rx` extracts from the RXD of a NORMAL packet (the
/// parts the connect path needs; rate decoding for `/proc` comes with the
/// data-path lane).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RxFrame {
    pub wlan_idx: u16,
    /// `RXD3.CH_FREQ` (channel number).
    pub chfreq: u8,
    /// `RXD3.ADDR_TYPE == U2M`.
    pub unicast: bool,
    pub sec_mode: u8,
    /// Hardware decrypted (`RX_FLAG_DECRYPTED`): `SEC_MODE != 0` and not CM/CLM.
    pub decrypted: bool,
    pub icv_err: bool,
    /// The Michael check of a TKIP frame failed.
    pub mic_err: bool,
    pub fcs_err: bool,
    pub hdr_trans: bool,
    /// `RXD4.PAYLOAD_FORMAT` (A-MSDU position).
    pub amsdu: u8,
    pub key_id: u8,
    /// Group 4: frame control, sequence control, QoS control, transmitter.
    pub fc: Option<u16>,
    pub seq_ctrl: Option<u16>,
    pub qos_ctl: Option<u16>,
    pub ta: Option<[u8; 6]>,
    /// Group 1: the packet number, most significant byte first (`status->iv`).
    pub pn: Option<[u8; 6]>,
    /// Group 2: TSF.
    pub timestamp: Option<u32>,
    /// Group 3: P-RXV dwords (rate, RCPI).
    pub prxv: Option<[u32; 2]>,
    /// Chain RSSI in dBm from the RCPI bytes of group 3 (`to_rssi`), `None` when absent.
    pub rssi: Option<[i8; 4]>,
    /// Offset and length of the 802.11 frame in the packet (`hdr_gap`).
    pub frame_off: usize,
    pub frame_len: usize,
}

impl RxFrame {
    pub fn frame<'a>(&self, pkt: &'a [u8]) -> &'a [u8] {
        &pkt[self.frame_off..self.frame_off + self.frame_len]
    }
}

/// Most packets one `service_rx` takes from one ring.
const RX_BUDGET: usize = 1024;
/// Most packets that wait for a reader; the oldest goes first.
const FRAMES_MAX: usize = 4096;
const EVENTS_MAX: usize = 256;
const TXS_MAX: usize = 64;
const TX_DONE_MAX: usize = 2 * TOKEN_SIZE;

/// Append `v`; true when the oldest entry had to go, or `v` for want of memory.
fn push_capped<T>(q: &mut VecDeque<T>, v: T, max: usize) -> bool {
    let full = q.len() >= max;
    if full {
        q.pop_front();
    }
    if q.try_reserve(1).is_err() {
        return true;
    }
    q.push_back(v);
    full
}

pub const RXD1_BAND_IDX: u32 = 1 << 28;
pub const RXD2_AMSDU_ERR: u32 = 1 << 23;
pub const RXD2_MAX_LEN_ERROR: u32 = 1 << 24;

/// `to_rssi(MT_PRXV_RCPIn, v)`.
pub fn rcpi_to_dbm(rcpi: u8) -> i8 {
    ((rcpi as i32 - 220) / 2) as i8
}

/// Parse the RXD of a `PKT_TYPE_NORMAL` packet in the group order
/// `mt7921_mac_fill_rx` walks them: the six fixed dwords, then group 4 (4
/// dwords), 1 (4), 2 (2), 3 (P-RXV, 2) and 5 (18, skipped; the RCPI of the
/// first dword replaces group 3's). `Err` = the packet Linux drops.
pub fn parse_rx_normal(b: &[u8]) -> Result<RxFrame, DmaErr> {
    if b.len() < 24 {
        return Err(DmaErr::BadPacket);
    }
    let (rxd1, rxd2, rxd3, rxd4) = (le32(b, 4), le32(b, 8), le32(b, 12), le32(b, 16));
    if rxd1 & RXD1_BAND_IDX != 0 || rxd2 & RXD2_AMSDU_ERR != 0 || rxd2 & RXD2_MAX_LEN_ERROR != 0 {
        return Err(DmaErr::BadPacket);
    }
    let hdr_trans = rxd2 & (1 << 13) != 0;
    let cm = rxd1 & (1 << 23) != 0;
    let clm = rxd1 & (1 << 24) != 0;
    if hdr_trans && cm {
        return Err(DmaErr::BadPacket);
    }
    let sec_mode = ((rxd1 >> 16) & 0x1f) as u8;
    let mut f = RxFrame {
        wlan_idx: (rxd1 & 0x3ff) as u16,
        chfreq: ((rxd3 >> 8) & 0xff) as u8,
        unicast: (rxd3 >> 16) & 3 == 1,
        sec_mode,
        decrypted: sec_mode != 0 && !(cm || clm),
        icv_err: rxd1 & (1 << 25) != 0,
        mic_err: rxd1 & (1 << 26) != 0,
        fcs_err: rxd1 & (1 << 27) != 0,
        hdr_trans,
        amsdu: (rxd4 & 3) as u8,
        key_id: ((rxd1 >> 21) & 3) as u8,
        fc: None,
        seq_ctrl: None,
        qos_ctl: None,
        ta: None,
        pn: None,
        timestamp: None,
        prxv: None,
        rssi: None,
        frame_off: 0,
        frame_len: 0,
    };
    let remove_pad = ((rxd2 >> 14) & 3) as usize;
    let mut o = 24;
    let more = |o: usize| o < b.len();
    if rxd1 & (1 << 14) != 0 {
        if o + 16 > b.len() {
            return Err(DmaErr::BadPacket);
        }
        f.fc = Some(le16(b, o));
        let mut ta = [0u8; 6];
        ta[0..2].copy_from_slice(&b[o + 2..o + 4]);
        ta[2..6].copy_from_slice(&b[o + 4..o + 8]);
        f.ta = Some(ta);
        f.seq_ctrl = Some(le16(b, o + 8));
        f.qos_ctl = Some(le16(b, o + 10));
        o += 16;
        if !more(o) {
            return Err(DmaErr::BadPacket);
        }
    }
    if rxd1 & (1 << 11) != 0 {
        if o + 16 > b.len() {
            return Err(DmaErr::BadPacket);
        }
        if f.decrypted && matches!(sec_mode, 2 | 3 | 4 | 9 | 10 | 11) {
            let mut pn = [0u8; 6];
            for i in 0..6 {
                pn[i] = b[o + 5 - i];
            }
            f.pn = Some(pn);
        }
        o += 16;
        if !more(o) {
            return Err(DmaErr::BadPacket);
        }
    }
    if rxd1 & (1 << 12) != 0 {
        if o + 8 > b.len() {
            return Err(DmaErr::BadPacket);
        }
        f.timestamp = Some(le32(b, o));
        o += 8;
        if !more(o) {
            return Err(DmaErr::BadPacket);
        }
    }
    if rxd1 & (1 << 13) != 0 {
        if o + 8 > b.len() {
            return Err(DmaErr::BadPacket);
        }
        let v0 = le32(b, o);
        let mut v1 = le32(b, o + 4);
        f.prxv = Some([v0, v1]);
        o += 8;
        if !more(o) {
            return Err(DmaErr::BadPacket);
        }
        if rxd1 & (1 << 15) != 0 {
            o += 24;
            if o + 4 > b.len() {
                return Err(DmaErr::BadPacket);
            }
            v1 = le32(b, o);
            o += 48;
            if !more(o) {
                return Err(DmaErr::BadPacket);
            }
        }
        let c = |s: u32| rcpi_to_dbm(((v1 >> s) & 0xff) as u8);
        f.rssi = Some([c(0), c(8), c(16), c(24)]);
    }
    let off = o + 2 * remove_pad;
    if off > b.len() {
        return Err(DmaErr::BadPacket);
    }
    f.frame_off = off;
    f.frame_len = b.len() - off;
    Ok(f)
}
